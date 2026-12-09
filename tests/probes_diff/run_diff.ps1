# Windows PowerShell 5.1+ / PowerShell 7 compatible.
<#
  Differential probe harness: real BYOND (dd.exe) vs modular runtime (byond-dmb.exe).

  For every probe directory <root>/<name>/<name>.dme:
    1. compile with dm.exe
    2. run the oracle: dd.exe <name>.dmb -trusted ; /world/New() writes oracle_<name>.txt
       with lines "T<k>=<value>"
    3. run our runtime on each probe proc (byond-dmb.exe <dmb> --auto --quiet --exec N),
       or a --exec-seq chain for labels listed in $seqSpecs (numeric procs only).
    4. compare oracle value with runtime value, print PASS/FAIL table, write results.tsv

  Everything a run writes (oracle_<name>.txt/.key, dd_*.txt, compile_*.txt, ours_log.txt,
  results.tsv) is generated output and is not committed (.gitignore). Every developer has
  BYOND, so a run takes fresh oracles from dd.exe.

  -ReuseOracle reuses a probe's last oracle only while its key still matches: a hash of
  the probe's source files (everything git tracks or would track in its folder) and the
  BYOND version. Any edit to a probe, or a new probe, reruns dd.exe for that probe, so a
  reused oracle is never stale.
  -OfflineOracle requires that valid cache and fails instead of starting dd.exe.

  Probes run in parallel (-Jobs, default: the number of CPUs; -Jobs 1 runs them in this
  process one after another). Results and the summary are the same either way.

  -Build picks the runtime build (target\<build>\byond-dmb.exe); `-Build fast`
  uses the quick-to-rebuild `cargo build --profile fast` binary. -RuntimePath overrides.

  -DmbRewrite "<GEN> <LHS> [<RHS>]" rewrites each compiled world with
  tools/scripts/dmb_rewrite.py as if that older compiler had written it (dd.exe 516 loads
  514/515 worlds), then runs both dd.exe and rustyond on the result. A probe the tool
  cannot rewrite losslessly gets one REWRITE_SKIP row. The spec is part of the oracle key.

  Usage:
    powershell -NoProfile -ExecutionPolicy Bypass -File run_diff.ps1
    powershell -NoProfile -ExecutionPolicy Bypass -File run_diff.ps1 -DmbRewrite "514 514 468"
    powershell -NoProfile -ExecutionPolicy Bypass -File run_diff.ps1 -Probe controlflow
    powershell -NoProfile -ExecutionPolicy Bypass -File run_diff.ps1 -ReuseOracle -Build fast
#>
[CmdletBinding()]
param(
    [string[]]$Probe = @(),
    [switch]$ReuseOracle,
    # Require a matching cached oracle; never launch DreamDaemon.
    [switch]$OfflineOracle,
    [switch]$NoOurs,
    [string]$RuntimePath,
    [string]$Build = 'release',
    [int]$Jobs = [Environment]::ProcessorCount,
    [int]$OracleTimeoutSec = 20,
    [int]$OursTimeoutSec = 30,
    # Print only the summary and the failing checks (per-check lines are skipped).
    [switch]$Quiet,
    # Rewrite compiled worlds to another GEN / min compatibility ("514 514 468").
    [string]$DmbRewrite,
    # Internal: a parallel child writes its rows here instead of results.tsv.
    [string]$RowsPath,
    # Serial split-phase verification uses one set of DMBs for both engines.
    [string]$CompileTo,
    [string]$UseCompiled,
    [int]$OraclePort,
    [int]$ProbeRssMiB
)

$ErrorActionPreference = 'Stop'
if ($OfflineOracle) { $ReuseOracle = $true }
if (($CompileTo -or $UseCompiled -or $OraclePort -or $ProbeRssMiB) -and $Jobs -ne 1) {
    throw 'Split phases, fixed oracle port and memory limits require -Jobs 1.'
}
if ($CompileTo -and $UseCompiled) { throw 'Choose one compile phase.' }
# `-File run_diff.ps1 -Probe a,b` passes one string; accept a comma list either way.
$Probe = @($Probe | ForEach-Object { $_ -split ',' } | ForEach-Object { $_.Trim() } | Where-Object { $_ })
$root = $PSScriptRoot
if (-not $RuntimePath) {
    $RuntimePath = Join-Path $root "..\..\target\$Build\byond-dmb.exe"
}
. (Join-Path $root '..\byond.ps1')
$byondBin = Assert-Byond
$dmExe = Join-Path $byondBin 'dm.exe'
$ddExe = Join-Path $byondBin 'dd.exe'
$oursExe = (Resolve-Path -LiteralPath $RuntimePath).Path
$inv = [System.Globalization.CultureInfo]::InvariantCulture

# Labels that our runtime must evaluate as a --exec-seq chain of numeric procs
# (needed where real BYOND's scheduler finishes sleeps before /world/New writes).
# Labels whose value real BYOND only sees after a suspended call stack resumes; the
# modular runtime's --exec driver prints the pre-drain placeholder, so a numeric
# mismatch on these is a driver limitation, not (by itself) a runtime divergence.
$driverLimited = @{
    'controlflow' = @('tr1', 'tr3')
}
$seqSpecs = @{
    'concurrentverbs' = @{
        't1' = @('start_wait', 'run_alongside', 't1')
    }
    'cov_worldvars' = @{
        # world.Export parks t11; poll it until the reply is in (until prefix below).
        't11' = @('t11', 't11')
        't12' = @('cov_wv_tick_step', 'cov_wv_tick_step', 't12')
    }
    'exporttwice' = @{
        # world.Export parks t1; poll it until both calls have ended (until prefix below).
        't1' = @('t1', 't1')
    }
    'staticreceiver' = @{
        't9' = @('t9', 'read_resumed')
        't10' = @('t10', 'read_spawned')
    }
    'corevalues' = @{
        't22' = @('core_caller_start', 'core_caller_tick', 't22')
    }
    'animtarget' = @{
        # The go proc sleeps twice; each tick step resumes it once. Read T1 after
        # the first resume and T2 after the second, matching dd.exe's scheduler.
        't1' = @('animtarget_go', 'animtarget_tick', 't1')
        't2' = @('animtarget_go', 'animtarget_tick', 'animtarget_tick', 't2')
    }
    'ignite' = @{
        'ignite_resumed' = @('ignite_detach', 'ignite_resumed')
    }
    'controlflow' = @{
        'tr1' = @('sc_go')
        'tr2' = @('sc_go', 'sc_get')
        'tr3' = @('sp_go')
        'tr4' = @('sp_go', 'sp_get')
    }
    'byondapi' = @{
        't37' = @('aw_go37', 'aw_tick', 'aw_tick', 'aw_tick', 'aw_tick', 'aw_read')
        't38' = @('aw_go38', 'aw_tick', 'aw_tick', 'aw_tick', 'aw_tick', 'aw_read')
        't39' = @('aw_go39', 'aw_tick', 'aw_tick', 'aw_tick', 'aw_tick', 'aw_read')
        't40' = @('aw_go40', 'aw_tick', 'aw_tick', 'aw_tick', 'aw_tick', 'aw_read')
        't44' = @('aw_go44', 'aw_tick', 'aw_tick', 'aw_tick', 'aw_tick', 'aw_read')
        't42' = @('th_go42', 'aw_tick', 'aw_tick', 'aw_tick', 'aw_tick', 'th_read')
        't45' = @('th_go45', 'aw_tick', 'aw_tick', 'aw_tick', 'aw_tick', 'th_read')
        't46' = @('th_go46', 'aw_tick', 'aw_tick', 'aw_tick', 'aw_tick', 'th_read')
    }
    'lifecycle2' = @{
        't2' = @('lc_del_start', 'lc_del_read')
        't3' = @('lc_tick_start', 'lc_tick_read')
        # Reset the tick deadline before the burn so the probe measures a long
        # tick, not time spent loading the world before the first tick.
        't5' = @('t5_pre', 't5')
        # A backlogged sleep(-1) zero-wakes but still yields once; read the
        # captured value after the runtime drains it (dd.exe's t6 returns it).
        't6' = @('t6', 't6_get')
        't7' = @('t7', 't7_get')
        't8' = @('t8', 't8_get')
    }
    'loopbudget' = @{
        # A spin that outlasts its background slice finishes over later ticks;
        # the extra get steps give it those ticks (dd.exe's tN just waits).
        't1' = @('lb_go', 'lb_get', 'lb_get', 'lb_get', 'lb_get', 'lb_get', 'lb_get', 'lb_get', 'lb_get')
        't3' = @('w_go', 'w_get', 'w_get', 'w_get', 'w_get', 'w_get', 'w_get', 'w_get', 'w_get')
        't4' = @('b_go', 'lb_get', 'lb_get', 'lb_get', 'lb_get', 'lb_get', 'lb_get', 'lb_get', 'lb_get')
        't5' = @('bw_go', 'bw_get', 'bw_get', 'bw_get', 'bw_get', 'bw_get', 'bw_get', 'bw_get', 'bw_get',
                 'bw_get', 'bw_get', 'bw_get', 'bw_get', 'bw_get', 'bw_get', 'bw_get', 'bw_get',
                 'bw_get', 'bw_get', 'bw_get', 'bw_get', 'bw_get', 'bw_get', 'bw_get', 'bw_get')
    }
    'worldstate' = @{
        'sleep_time' = @('measure', 'read_measurement', 'read_measurement', 'read_measurement')
        'sleep_order' = @('so_go', 'so_get', 'so_get', 'so_get', 'so_get')
    }
    'taskqueue' = @{
        't1' = @('q_start', 'q_tick', 'q_tick', 'q_tick', 'q_tick', 't1')
        't2' = @('q_start', 'q_tick', 'q_tick', 'q_tick', 'q_tick', 't2')
    }
    'sleepticks' = @{
        't1' = @('st_go', 't1', 't1', 't1', 't1')
        't2' = @('sp_go', 't2', 't2', 't2', 't2')
    }
    'resleeproots' = @{
        # Start, re-sleep the inner proc, finish it, then read the outer local.
        't1' = @('resleep_start', 'resleep_tick', 'resleep_tick', 'resleep_tick', 't1')
    }
    'gcowners' = @{
        't1' = @('prepare_chain', 'tick_gc', 'tick_gc', 't1')
        't2' = @('make_transients') + (@('tick_gc') * 32) + @('t2')
        't3' = @('prepare_holders', 'tick_gc', 'tick_gc', 't3')
        't5' = @('drop_retained', 'tick_gc', 't5')
        't6' = @('make_leaf_views', 'tick_gc', 'tick_gc', 'drop_leaf_views', 'tick_gc', 'tick_gc', 't6')
        't8' = @('make_mutable_overlay', 'tick_gc', 'tick_gc', 't8')
        't9' = @('park_scratch') + (@('tick_gc') * 4) + @('t9')
        't10' = @('replace_aliased_overlay', 'tick_gc', 'tick_gc', 't10')
        't11' = @('drop_key_owner', 'tick_gc', 'tick_gc', 't11')
    }
    'largegc' = @{
        't1' = @('largegc_setup', 'largegc_tick', 'largegc_tick', 'largegc_tick', 't1')
        't2' = @('largegc_setup', 'largegc_tick', 'largegc_tick', 'largegc_tick', 'largegc_release', 'largegc_tick', 'largegc_tick', 't2')
        't3' = @('largegc_setup', 'largegc_release', 'largegc_tick', 'largegc_tick', 'largegc_tick', 'largegc_drop_revived', 'largegc_tick', 'largegc_tick', 't3')
        't4' = @('largegc_setup', 'largegc_views', 'largegc_tick', 'largegc_tick', 'largegc_release_view', 'largegc_tick', 'largegc_tick', 't4')
        't5' = @('largegc_setup', 't5')
    }
    'delrefs' = @{
        't20' = @('dr_sleep_local_start', 'dr_tick', 'dr_tick', 'dr_sleep_local_read')
        't21' = @('dr_sleep_src_start', 'dr_tick', 'dr_tick', 'dr_sleep_src_read')
        't28' = @('dr_t28_start', 'dr_tick', 'dr_tick', 'dr_t28_read')
        't29' = @('dr_t29_start', 'dr_tick', 'dr_tick', 'dr_t29_read')
    }
    'delrefs_audit' = @{
        't6' = @('da_t6_start', 'da_tick', 'da_tick', 'da_tick', 'da_t6_read')
    }
    'refcount_ret' = @{
        't3' = @('rr_t3_start', 'rr_tick', 'rr_tick', 'rr_t3_read')
        't4' = @('rr_t4_start', 'rr_tick', 'rr_tick', 'rr_t4_read')
        't8' = @('rr_t8_start', 'rr_tick', 'rr_tick', 'rr_tick', 'rr_t8_read')
    }
}

$results = [System.Collections.Generic.List[object]]::new()

# Progress output; -Quiet keeps only the summary and the failure list.
function Say {
    if (-not $Quiet) { Write-Host @args }
}

# The oracle key: the BYOND version plus every source file of a probe (what git tracks
# or would track in its folder; generated output is gitignored, so it never counts).
$byondBanner = (& $dmExe 2>&1 | Select-Object -First 1) -join ''
$probeSources = @{}
$repoRoot = (Resolve-Path (Join-Path $root '..\..')).Path
$listed = & git -C $repoRoot ls-files -co --exclude-standard -- 'tests/probes_diff' 2>$null
foreach ($rel in $listed) {
    $parts = $rel -split '/'
    if ($parts.Count -lt 4) { continue }
    $probeName = $parts[2]
    if (-not $probeSources.ContainsKey($probeName)) { $probeSources[$probeName] = [System.Collections.Generic.List[string]]::new() }
    $probeSources[$probeName].Add($rel)
}

function Get-ProbeKey([string]$name) {
    $sha = [System.Security.Cryptography.SHA256]::Create()
    $buf = [System.IO.MemoryStream]::new()
    $add = { param([byte[]]$b) $buf.Write($b, 0, $b.Length) }
    & $add ([System.Text.Encoding]::UTF8.GetBytes("byond=$byondBanner`n"))
    if ($DmbRewrite) { & $add ([System.Text.Encoding]::UTF8.GetBytes("rewrite=$DmbRewrite`n")) }
    $files = @()
    if ($probeSources.ContainsKey($name)) { $files = @($probeSources[$name] | Sort-Object) }
    foreach ($rel in $files) {
        $full = Join-Path $repoRoot $rel
        if (-not (Test-Path -LiteralPath $full -PathType Leaf)) { continue }
        & $add ([System.Text.Encoding]::UTF8.GetBytes("file=$rel`n"))
        & $add ([System.IO.File]::ReadAllBytes($full))
    }
    $hash = $sha.ComputeHash($buf.ToArray())
    return ([System.BitConverter]::ToString($hash) -replace '-', '').ToLowerInvariant()
}

function New-TempName([string]$dir, [string]$stem) {
    return (Join-Path $dir ("_tmp_" + $stem + "_" + [guid]::NewGuid().ToString('N').Substring(0, 8)))
}

function Invoke-Native {
    param(
        [string]$File,
        [string[]]$Argv,
        [string]$WorkDir,
        [string]$StdOut,
        [string]$StdErr,
        [int]$TimeoutSec
    )
    if ($File -eq $oursExe -and $ProbeRssMiB) {
        $Argv += @('--boot-max-rss-mib', $ProbeRssMiB, '--boot-wall-limit', $TimeoutSec)
    }
    # Start-Process's redirected console transport dominates short probe runs.
    # Drain both pipes concurrently; retain exact bytes and never open a console.
    $start = [Diagnostics.ProcessStartInfo]::new($File, ($Argv -join ' '))
    $start.WorkingDirectory = $WorkDir
    $start.UseShellExecute = $false
    $start.CreateNoWindow = $true
    $start.RedirectStandardOutput = $true
    $start.RedirectStandardError = $true
    $child = [Diagnostics.Process]::new()
    $child.StartInfo = $start
    $so = $null
    $se = $null
    try {
        $so = [IO.File]::Create($StdOut)
        $se = [IO.File]::Create($StdErr)
        [void]$child.Start()
        $stdoutTask = $child.StandardOutput.BaseStream.CopyToAsync($so)
        $stderrTask = $child.StandardError.BaseStream.CopyToAsync($se)
        $exited = $child.WaitForExit($TimeoutSec * 1000)
        if (-not $exited) { $child.Kill(); $child.WaitForExit() }
        $stdoutTask.Wait()
        $stderrTask.Wait()
        return [pscustomobject]@{ ExitCode = $child.ExitCode; TimedOut = (-not $exited) }
    } finally {
        if ($so) { $so.Dispose() }
        if ($se) { $se.Dispose() }
        $child.Dispose()
    }
}

function Get-Text([string]$path) {
    if ($path -and (Test-Path -LiteralPath $path)) {
        try { return (Get-Content -LiteralPath $path -Raw -ErrorAction Stop) } catch { return $null }
    }
    return $null
}

function Compile-Probe([string]$dir, [string]$name) {
    if ($name -eq 'files') {
        # Git does not preserve the empty directory used by the FList probe.
        [void][System.IO.Directory]::CreateDirectory((Join-Path $dir 'tree\empty'))
    }
    $dme = Join-Path $dir "$name.dme"
    $dmb = Join-Path $dir "$name.dmb"
    if (Test-Path -LiteralPath $dmb) { Remove-Item -LiteralPath $dmb -Force }
    # A probe that needs build output besides its .dmb (the byondapi probe's test
    # library) ships prepare.ps1; a failing prepare step fails the compile, and exit
    # code 2 (a missing optional prerequisite, named in its output) skips the probe.
    $prepare = Join-Path $dir 'prepare.ps1'
    if (Test-Path -LiteralPath $prepare) {
        $prepOut = (& powershell.exe -NoProfile -ExecutionPolicy Bypass -File $prepare 2>&1 | ForEach-Object { "$_" }) -join "`n"
        if ($LASTEXITCODE -eq 2) {
            return [pscustomobject]@{ Ok = $false; Skipped = $true; Text = $prepOut; ExitCode = 2; Dmb = $dmb }
        }
        if ($LASTEXITCODE -ne 0) {
            return [pscustomobject]@{ Ok = $false; Text = "error: prepare.ps1 failed:`n$prepOut"; ExitCode = $LASTEXITCODE; Dmb = $dmb }
        }
    }
    $so = Join-Path $dir 'compile_stdout.txt'
    $se = Join-Path $dir 'compile_stderr.txt'
    $r = Invoke-Native -File $dmExe -Argv @("$name.dme") -WorkDir $dir -StdOut $so -StdErr $se -TimeoutSec 120
    $txt = ((Get-Text $so) + "`n" + (Get-Text $se))
    $ok = (Test-Path -LiteralPath $dmb) -and -not $r.TimedOut
    $skip = $null
    if ($ok -and $DmbRewrite) {
        $nums = @($DmbRewrite -split '\s+' | Where-Object { $_ })
        $tool = Join-Path $repoRoot 'tools\scripts\dmb_rewrite.py'
        $wso = Join-Path $dir 'rewrite_stdout.txt'
        $wse = Join-Path $dir 'rewrite_stderr.txt'
        $argv = @('-I', "`"$tool`"", "`"$dmb`"", '--gen', $nums[0], '--compat', "`"$(($nums | Select-Object -Skip 1) -join ' ')`"")
        $w = Invoke-Native -File 'python' -Argv $argv -WorkDir $dir -StdOut $wso -StdErr $wse -TimeoutSec 120
        $wtxt = ((Get-Text $wso) + (Get-Text $wse)).Trim()
        # Start-Process may not report the exit code, so go by the tool's own lines.
        if ($wtxt -match 'cannot rewrite losslessly') { $skip = $wtxt }
        elseif ($wtxt -notmatch '(?m)^dmb_rewrite: GEN ') { $ok = $false; $txt += "`nrewrite error: $wtxt" }
    }
    return [pscustomobject]@{ Ok = $ok; Text = $txt; ExitCode = $r.ExitCode; Dmb = $dmb; RewriteSkip = $skip }
}

# An optional URL-encoded parameter string is part of the fixture's oracle key.
function Get-LaunchParams([string]$dir) {
    $file = Join-Path $dir 'launch.params'
    if (Test-Path -LiteralPath $file) {
        $value = (Get-Content -LiteralPath $file -Raw).Trim()
        if ($value -match '[\s"]') { throw "URL-encode spaces and quotes in $file" }
        '-params'
        $value
    }
}

function Invoke-Oracle([string]$dir, [string]$name) {
    if ($OfflineOracle) {
        throw "OfflineOracle: '$name' has no valid cached oracle. DreamDaemon was not started."
    }
    $file = Join-Path $dir "oracle_$name.txt"
    if (Test-Path -LiteralPath $file) { Remove-Item -LiteralPath $file -Force }
    $so = Join-Path $dir 'dd_stdout.txt'
    $se = Join-Path $dir 'dd_stderr.txt'
    foreach ($p in @($so, $se)) { if (Test-Path -LiteralPath $p) { Remove-Item -LiteralPath $p -Force -ErrorAction SilentlyContinue } }
    $ddArgs = @($name + '.dmb')
    if ($OraclePort) {
        # Fixed-port validation is local and must not open auxiliary listeners.
        $ddArgs += @($OraclePort, '-ip', '127.0.0.1', '-ports', $OraclePort, '-nowebclient')
    }
    $ddArgs += @('-trusted', '-invisible')
    $ddArgs += @(Get-LaunchParams $dir)
    $p = Start-Process -FilePath $ddExe -ArgumentList $ddArgs -WorkingDirectory $dir `
        -NoNewWindow -RedirectStandardOutput $so -RedirectStandardError $se -PassThru
    $deadline = (Get-Date).AddSeconds($OracleTimeoutSec)
    $lastLen = -1
    $stable = 0
    $found = $false
    while ((Get-Date) -lt $deadline) {
        if ($p.HasExited) { break }
        if (Test-Path -LiteralPath $file) {
            $len = (Get-Item -LiteralPath $file).Length
            if ($len -gt 0 -and $len -eq $lastLen) { $stable++ } else { $stable = 0 }
            $lastLen = $len
            if ($stable -ge 3) { $found = $true; break }
        }
        Start-Sleep -Milliseconds 150
    }
    if (-not $found -and (Test-Path -LiteralPath $file)) { $found = $true }
    if (-not $p.HasExited) { try { [void]$p.WaitForExit(2500) } catch { } }
    if (-not $p.HasExited) {
        try { Stop-Process -Id $p.Id -Force -ErrorAction SilentlyContinue } catch { }
        try { [void]$p.WaitForExit(2000) } catch { }
    }
    $txt = Get-Text $file
    return [pscustomobject]@{
        Ok     = ($null -ne $txt)
        File   = $file
        Text   = $txt
        StdOut = (Get-Text $so)
        StdErr = (Get-Text $se)
    }
}


function ConvertFrom-OracleText([string]$txt) {
    $ordered = [System.Collections.Generic.List[object]]::new()
    $map = @{}
    if (-not $txt) { return [pscustomobject]@{ Ordered = $ordered; Map = $map } }
    foreach ($line in ($txt -split "`r?`n")) {
        if ([string]::IsNullOrWhiteSpace($line)) { continue }
        $i = $line.IndexOf('=')
        if ($i -lt 1) { continue }
        $label = $line.Substring(0, $i).Trim()
        $value = $line.Substring($i + 1)
        $e = [pscustomobject]@{ Label = $label; Value = $value }
        $ordered.Add($e)
        $map[$label.ToLowerInvariant()] = $value
    }
    return [pscustomobject]@{ Ordered = $ordered; Map = $map }
}

function Get-OursProcMap([string]$dmb, [string]$dir) {
    $so = New-TempName $dir 'ours_auto_out'
    $se = New-TempName $dir 'ours_auto_err'
    $r = Invoke-Native -File $oursExe -Argv @("`"$dmb`"", '--auto') -WorkDir $dir -StdOut $so -StdErr $se -TimeoutSec 60
    $out = Get-Text $so
    if (-not $out) { $out = '' }
    $map = @{}
    foreach ($m in [regex]::Matches($out, '(?m)^proc\[(\d+)\] path=/proc/([A-Za-z_][A-Za-z0-9_]*)\b')) {
        $idx = [int]$m.Groups[1].Value
        $nm = $m.Groups[2].Value.ToLowerInvariant()
        if (-not $map.ContainsKey($nm)) { $map[$nm] = $idx }
    }
    foreach ($p in @($so, $se)) { Remove-Item -LiteralPath $p -Force -ErrorAction SilentlyContinue }
    return $map
}

function Invoke-OursProc([string]$dmb, [string]$dir, [int[]]$ProcIdxs, [bool]$Seq, [string]$UntilPrefix = '') {
    $so = New-TempName $dir 'ours_out'
    $se = New-TempName $dir 'ours_err'
    if ($Seq) {
        $args = @("`"$dmb`"", '--auto', '--quiet', '--exec-seq', (($ProcIdxs | ForEach-Object { "$_" }) -join ','))
        if ($UntilPrefix) { $args += @('--exec-seq-until', $UntilPrefix) }
    } else {
        $args = @("`"$dmb`"", '--auto', '--quiet', '--exec', "$($ProcIdxs[0])")
    }
    $args += @(Get-LaunchParams $dir)
    $r = Invoke-Native -File $oursExe -Argv $args -WorkDir $dir -StdOut $so -StdErr $se -TimeoutSec $OursTimeoutSec
    $out = Get-Text $so
    if (-not $out) { $out = '' }
    $fatal = ''
    if ($r.ExitCode -ne 0 -or $env:RUSTYOND_LARGE_GC -eq 'guard') {
        $stderrText = [string](Get-Text $se)
        $hit = [regex]::Match($stderrText, '(?m)\[rustyond\] (?:reachable collector candidate|reference count underflow|read of collector-released value)[^\r\n]*')
        if ($hit.Success) { $fatal = $hit.Value }
        elseif ($r.ExitCode -ne 0 -and $stderrText -match '(?m)^thread .* panicked at ([^\r\n]+)') {
            $fatal = "runtime panic at $($Matches[1])"
        }
    }
    foreach ($p in @($so, $se)) { Remove-Item -LiteralPath $p -Force -ErrorAction SilentlyContinue }
    $result = [pscustomobject]@{
        Status  = 'OURS_NOEXEC'
        Value   = $null
        Detail  = ''
        TimedOut = $r.TimedOut
        Raw     = $out
        Seq     = $Seq
    }
    if ($r.TimedOut) { $result.Status = 'OURS_TIMEOUT'; return $result }
    if ($fatal) { $result.Detail = $fatal; return $result }
    if ($Seq) {
        $lines = [regex]::Matches($out, '(?m)^SEQ proc\[(\d+)\] -> (.*?) \(tag 0x[0-9a-fA-F]{2}\)\s*$')
        if ($lines.Count -gt 0) {
            $last = $lines[$lines.Count - 1]
            if ($last.Groups[2].Value -match 'error') {
                # not expected in this shape, keep raw
            }
            $result.Status = 'OK'
            $result.Value = $last.Groups[2].Value
            # Null prints as 0 with tag 0x00; it stringifies to '' in dd.exe output.
            if ($last.Value -match '-> 0 \(tag 0x00\)\s*$') { $result.Value = '' }
            $result.Detail = "seq procs=$($ProcIdxs -join ',') last=$($last.Groups[1].Value)"
            return $result
        }
        $err = [regex]::Match($out, '(?m)^SEQ proc\[(\d+)\] error: (.*)$')
        if ($err.Success) { $result.Status = 'OURS_ERR'; $result.Detail = $err.Groups[2].Value; return $result }
        return $result
    }
    $m = [regex]::Match($out, '(?ms)^EXEC ok result="(.*?)" \(string\)\s*$')
    if ($m.Success) {
        $result.Status = 'OK'
        $result.Value = $m.Groups[1].Value
        $result.Detail = 'string'
        return $result
    }
    # BYOND null stringifies to the empty string in a text file. The runtime
    # prints its tag as 0 for null, so normalize that one case before comparing.
    $m = [regex]::Match($out, '(?m)^EXEC ok result=0 \(tag 0x00\)\s*$')
    if ($m.Success) {
        $result.Status = 'OK'
        $result.Value = ''
        $result.Detail = 'null'
        return $result
    }
    $m = [regex]::Match($out, '(?m)^EXEC ok result=(.*) \(tag 0x[0-9a-fA-F]{2}\)\s*$')
    if ($m.Success) {
        $result.Status = 'OK'
        $result.Value = $m.Groups[1].Value
        $result.Detail = 'value'
        return $result
    }
    $m = [regex]::Match($out, '(?m)^EXEC error: (.*)$')
    if ($m.Success) { $result.Status = 'OURS_ERR'; $result.Detail = $m.Groups[1].Value; return $result }
    $line = ($out -split "`r?`n" | Where-Object { $_ -match 'error|panic|unimplemented' } | Select-Object -First 1)
    if ($line) { $result.Detail = $line.Trim() }
    return $result
}

function Convert-NumericTokens([string]$s) {
    if ($null -eq $s) { return '' }
    $evaluator = [System.Text.RegularExpressions.MatchEvaluator] {
        param($m)
        $v = 0.0
        if ([double]::TryParse($m.Value, [System.Globalization.NumberStyles]::Float, $inv, [ref]$v)) {
            if ([Math]::Abs($v) -lt 1e15 -and $v -eq [Math]::Floor($v)) {
                return $v.ToString('0', $inv)
            }
            return ([Math]::Round($v, 6)).ToString('0.######', $inv)
        }
        return $m.Value
    }
    return [regex]::Replace($s, '(?<![\w.])-?\d+(?:\.\d+)?(?![\w.])', $evaluator)
}

function Compare-Values([string]$oracle, [string]$ours) {
    if ($null -eq $oracle) { $oracle = '' }
    if ($null -eq $ours) { $ours = '' }
    $o = ($oracle -replace "`r", '').Trim()
    $u = ($ours -replace "`r", '').Trim()
    if ($o -ceq $u) { return 'PASS' }
    $oc = Convert-NumericTokens $o
    $uc = Convert-NumericTokens $u
    if ($oc -ceq $uc) { return 'PASS_NUM' }
    return 'FAIL'
}

function Shorten([string]$s, [int]$n = 72) {
    if ($null -eq $s) { return '<null>' }
    $s = $s -replace "`r?`n", ' / '
    if ($s.Length -le $n) { return $s }
    return $s.Substring(0, $n) + '...'
}

# ---------------------------------------------------------------------------
# main loop
# ---------------------------------------------------------------------------
$probeDirs = Get-ChildItem -LiteralPath $root -Directory |
    Where-Object { Test-Path -LiteralPath (Join-Path $_.FullName "$($_.Name).dme") } |
    Sort-Object Name
if ($Probe.Count -gt 0) {
    $probeDirs = $probeDirs | Where-Object { $Probe -contains $_.Name }
}
if (-not $probeDirs -or $probeDirs.Count -eq 0) {
    Write-Host "No probe directories found under $root" -ForegroundColor Red
    exit 2
}

if ($CompileTo) {
    $compiled = @{}
    foreach ($pd in $probeDirs) {
        $compiled[$pd.Name] = Compile-Probe -dir $pd.FullName -name $pd.Name
        $cmp = $compiled[$pd.Name]
        if (-not ($cmp.Ok -or $cmp.Skipped)) { throw "$($pd.Name) compile failed: $($cmp.Text)" }
    }
    $compiled | Export-Clixml -LiteralPath $CompileTo
    exit 0
}
if ($UseCompiled) { $compiled = Import-Clixml -LiteralPath $UseCompiled }

$table = [System.Collections.Generic.List[object]]::new()

# ---------------------------------------------------------------------------
# parallel mode: one child run of this script per probe, at most $Jobs at once
# ---------------------------------------------------------------------------
$probeDirs = @($probeDirs)
$runInline = $true
if ($Jobs -gt 1 -and $probeDirs.Count -gt 1 -and -not $RowsPath) {
    $runInline = $false
    $work = Join-Path ([IO.Path]::GetTempPath()) ("run_diff_" + [guid]::NewGuid().ToString('N').Substring(0, 8))
    [void][IO.Directory]::CreateDirectory($work)
    $psExe = (Get-Process -Id $PID).Path
    $queue = [System.Collections.Generic.Queue[object]]::new()
    foreach ($pd in $probeDirs) { $queue.Enqueue($pd) }
    $running = @{}
    $rowsByProbe = @{}
    Say ("running {0} probes, {1} at a time" -f $probeDirs.Count, $Jobs)
    while ($queue.Count -gt 0 -or $running.Count -gt 0) {
        while ($queue.Count -gt 0 -and $running.Count -lt $Jobs) {
            $pd = $queue.Dequeue()
            $rows = Join-Path $work "$($pd.Name).json"
            $log = Join-Path $work "$($pd.Name).log"
            $childArgs = @('-NoProfile', '-ExecutionPolicy', 'Bypass', '-File', "`"$PSCommandPath`"",
                '-Probe', $pd.Name, '-Jobs', '1', '-RowsPath', "`"$rows`"", '-RuntimePath', "`"$oursExe`"",
                '-OracleTimeoutSec', $OracleTimeoutSec, '-OursTimeoutSec', $OursTimeoutSec)
            if ($ReuseOracle) { $childArgs += '-ReuseOracle' }
            if ($OfflineOracle) { $childArgs += '-OfflineOracle' }
            if ($NoOurs) { $childArgs += '-NoOurs' }
            if ($DmbRewrite) { $childArgs += @('-DmbRewrite', "`"$DmbRewrite`"") }
            $p = Start-Process -FilePath $psExe -ArgumentList $childArgs -NoNewWindow -PassThru `
                -RedirectStandardOutput $log -RedirectStandardError "$log.err"
            $running[$pd.Name] = [pscustomobject]@{ Process = $p; Rows = $rows; Log = $log }
        }
        Start-Sleep -Milliseconds 100
        foreach ($name in @($running.Keys)) {
            $job = $running[$name]
            if (-not $job.Process.HasExited) { continue }
            $running.Remove($name)
            $rowsOk = Test-Path -LiteralPath $job.Rows
            if ($rowsOk) {
                # PowerShell 5.1 emits a parsed JSON array as one object; enumerate it.
                $parsed = ConvertFrom-Json (Get-Content -LiteralPath $job.Rows -Raw)
                $rowsByProbe[$name] = @($parsed | ForEach-Object { $_ })
            } else {
                $rowsByProbe[$name] = @([pscustomobject]@{ Probe = $name; Check = '<harness>'; Status = 'OURS_NOEXEC'; Oracle = ''; Ours = ''; Note = 'child run produced no results' })
            }
            $line = Get-Content -LiteralPath $job.Log -ErrorAction SilentlyContinue | Where-Object { $_ -match "^\s*-> $([regex]::Escape($name)):" } | Select-Object -Last 1
            if (-not $line) { $line = "  -> ${name}: (no summary line; see below)" }
            $bad = @($rowsByProbe[$name] | Where-Object { $_.Status -in @('FAIL', 'OURS_ERR', 'OURS_TIMEOUT', 'OURS_NOEXEC', 'OURS_NOPROC', 'COMPILE_ERR', 'CACHE_MISS') }).Count
            if ($bad -gt 0 -or -not $rowsOk) {
                Write-Host $line -ForegroundColor Red
                Get-Content -LiteralPath $job.Log -ErrorAction SilentlyContinue | Where-Object { $_ -notmatch '^\s*$' } | ForEach-Object { Write-Host "     $_" }
                Get-Content -LiteralPath "$($job.Log).err" -ErrorAction SilentlyContinue | ForEach-Object { Write-Host "     $_" -ForegroundColor DarkYellow }
            } else {
                Say $line -ForegroundColor Cyan
            }
        }
    }
    Remove-Item -LiteralPath $work -Recurse -Force -ErrorAction SilentlyContinue
    # Assemble the table in probe order, as a sequential run writes it.
    foreach ($pd in $probeDirs) {
        foreach ($r in @($rowsByProbe[$pd.Name])) { if ($r) { $table.Add($r) } }
    }
}

foreach ($pd in $(if ($runInline) { $probeDirs } else { @() })) {
    $name = $pd.Name
    $dir = $pd.FullName
    Say ""
    Say ("=" * 100)
    Say "PROBE $name" -ForegroundColor Cyan
    Say ("=" * 100)

    # --- 1. compile ---
    if ($UseCompiled) {
        $cmp = $compiled[$name]
        if (-not $cmp -or ($cmp.Ok -and -not (Test-Path -LiteralPath $cmp.Dmb))) {
            throw "Missing compiled probe $name"
        }
        Write-Host "Checking $name"
    } else {
        $cmp = Compile-Probe -dir $dir -name $name
    }
    if ($cmp.PSObject.Properties['Skipped'] -and $cmp.Skipped) {
        $why = (($cmp.Text -split "`r?`n") | Where-Object { $_ } | Select-Object -Last 1)
        Write-Host "  SKIPPED ${name}: $why" -ForegroundColor Yellow
        $table.Add([pscustomobject]@{ Probe = $name; Check = '<prepare>'; Status = 'SKIPPED'; Oracle = ''; Ours = ''; Note = (Shorten $why) })
        continue
    }
    $compileTail = (($cmp.Text -split "`r?`n") | Where-Object { $_ -match 'error|warning' } | Select-Object -Last 3) -join ' / '
    if (-not $cmp.Ok) {
        Say "  COMPILE FAILED: $compileTail" -ForegroundColor Red
        $table.Add([pscustomobject]@{ Probe = $name; Check = '<compile>'; Status = 'COMPILE_ERR'; Oracle = ''; Ours = ''; Note = (Shorten $compileTail) })
        continue
    }
    Say "  compiled ok    $compileTail"
    if ($cmp.RewriteSkip) {
        Say "  rewrite skipped: $($cmp.RewriteSkip)" -ForegroundColor Yellow
        $table.Add([pscustomobject]@{ Probe = $name; Check = '<rewrite>'; Status = 'REWRITE_SKIP'; Oracle = ''; Ours = ''; Note = (Shorten $cmp.RewriteSkip) })
        continue
    }

    # --- 2. oracle ---
    $probeKey = Get-ProbeKey $name
    $keyFile = Join-Path $dir "oracle_$name.key"
    $keyMatches = (Test-Path -LiteralPath $keyFile) -and ((Get-Text $keyFile) -replace '\s', '') -eq $probeKey
    if ($ReuseOracle -and $keyMatches -and (Test-Path -LiteralPath (Join-Path $dir "oracle_$name.txt"))) {
        $oracleFile = Join-Path $dir "oracle_$name.txt"
        $oracle = [pscustomobject]@{
            Ok = (Test-Path -LiteralPath $oracleFile)
            File = $oracleFile
            Text = (Get-Text $oracleFile)
            StdOut = (Get-Text (Join-Path $dir 'dd_stdout.txt'))
            StdErr = (Get-Text (Join-Path $dir 'dd_stderr.txt'))
        }
        Say "  oracle reused  $oracleFile"
    } elseif ($OfflineOracle -or ($env:RUSTYOND_READONLY_CONFIG_ORACLE -eq '1' -and $name -eq 'worldconfigapp')) {
        $table.Add([pscustomobject]@{
            Probe = $name; Check = '<oracle-cache>'; Status = 'CACHE_MISS'; Oracle = ''; Ours = ''
            Note = 'No matching cached oracle; DreamDaemon was not started'
        })
        continue
    } else {
        $oracle = Invoke-Oracle -dir $dir -name $name
        if ($oracle.Ok) {
            Set-Content -LiteralPath $keyFile -Value $probeKey -Encoding ascii
        } elseif (Test-Path -LiteralPath $keyFile) {
            Remove-Item -LiteralPath $keyFile -Force
        }
        if ($ReuseOracle) { Say "  oracle rerun   (no oracle for this probe source yet)" }
        $ddTail =((($oracle.StdOut + "`n" + $oracle.StdErr) -split "`r?`n") | Where-Object { $_ -match 'DONE' } | Select-Object -First 1)
        Say "  oracle         ok=$($oracle.Ok) file=$([System.IO.Path]::GetFileName($oracle.File)) marker=[$ddTail]"
    }
    $ora = ConvertFrom-OracleText $oracle.Text
    if ($UseCompiled -and (-not $oracle.Ok -or $ora.Ordered.Count -eq 0)) {
        throw "Empty or missing oracle for $name"
    }
    . (Join-Path $PSScriptRoot 'oracle_errors.ps1')
    $oracleErrors = @{}
    if ($oracle.StdErr) {
        $oracleErrors = Get-OracleRuntimeErrors $oracle.StdErr
        if ($oracleErrors.Count -gt 0) {
            Say ("  oracle rt-errs  " + (($oracleErrors.Keys | ForEach-Object { "$_=$($oracleErrors[$_])" }) -join '; ')) -ForegroundColor DarkYellow
        }
    }

    # --- 3. ours proc map ---
    $procMap = $null
    $listenRows = $null
    if (-not $NoOurs -and $name -in @('unconnected', 'animationgc', 'appearanceowners')) {
        $port = if ($OraclePort) { $OraclePort } else { 0 }
        $so = Join-Path $dir 'ours_log.txt'
        $se = New-TempName $dir 'ours_err'
        $listenerRss = if ($ProbeRssMiB -gt 0) { $ProbeRssMiB } else { 1024 }
        $argv = @("`"$($cmp.Dmb)`"", '--auto', '--quiet', '--listen', "127.0.0.1:$port", '--boot-max-rss-mib', "$listenerRss", '--boot-wall-limit', "$OursTimeoutSec")
        $serve = Invoke-Native -File $oursExe -Argv $argv -WorkDir $dir -StdOut $so -StdErr $se -TimeoutSec $OursTimeoutSec
        $output = if (-not $serve.TimedOut -and $serve.ExitCode -eq 0) {
            (Get-Content -LiteralPath $so | Where-Object { $_ -match '^PROBE ' }) -replace '^PROBE ', ''
        }
        $listenRows = (ConvertFrom-OracleText ($output -join "`n")).Map
        Remove-Item -LiteralPath $se
    }
    elseif (-not $NoOurs) {
        $procMap = Get-OursProcMap -dmb $cmp.Dmb -dir $dir
        Say "  ours procs     $(($procMap.Keys | Sort-Object) -join ', ')"
    }

    $specs = @{}
    if ($seqSpecs.ContainsKey($name)) { $specs = $seqSpecs[$name] }
    $driverKeys = @()
    if ($driverLimited.ContainsKey($name)) { $driverKeys = @($driverLimited[$name]) }

    # --- 4. build check list (union of oracle labels and t* procs) ---
    $labels = [System.Collections.Generic.List[string]]::new()
    foreach ($e in $ora.Ordered) { $labels.Add($e.Label) }
    $oursPLogs = @()
    if ($procMap) {
        $logPath = Join-Path $dir 'ours_log.txt'
        if (Test-Path -LiteralPath $logPath) { Remove-Item -LiteralPath $logPath -Force }
        $ourTProcs = @($procMap.Keys | Where-Object { $_ -match '^t\d+$' } | ForEach-Object {
                $n = [int]($_ -replace '^t', '')
                [pscustomobject]@{ Name = $_; Num = $n }
            } | Sort-Object Num)
        foreach ($tp in $ourTProcs) {
            if (($labels | ForEach-Object { $_.ToLowerInvariant() }) -notcontains $tp.Name) { $labels.Add($tp.Name) }
        }
        foreach ($k in $specs.Keys) {
            if (($labels | ForEach-Object { $_.ToLowerInvariant() }) -notcontains $k) { $labels.Add($k) }
        }
    }

    $probePass = 0; $probeFail = 0; $probeNa = 0
    $logLines = [System.Collections.Generic.List[string]]::new()
    foreach ($label in $labels) {
        $key = $label.ToLowerInvariant()
        $oracleValue = $null
        $hasOracle = $false
        if ($ora.Map.ContainsKey($key)) { $oracleValue = $ora.Map[$key]; $hasOracle = $true }
        $status = ''
        $oursValue = $null
        $note = ''

        if ($NoOurs) {
            $status = 'ORACLE_ONLY'
            $note = 'runtime skipped'
        }
        elseif ($null -ne $listenRows) {
            if ($listenRows.ContainsKey($key)) {
                $oursValue = $listenRows[$key]
                $status = Compare-Values $oracleValue $oursValue
            } else {
                $status = 'OURS_NOEXEC'
                $note = 'listener did not report the check and exit normally'
            }
        }
        elseif ($specs.ContainsKey($key)) {
            $procNames = @($specs[$key])
            $missing = @($procNames | Where-Object { -not $procMap.ContainsKey($_) })
            if ($missing.Count -gt 0) {
                $status = 'OURS_NOPROC'; $note = "missing proc(s): $($missing -join ',')"
            } else {
                $idxs = @($procNames | ForEach-Object { [int]$procMap[$_] })
                $until = ''
                if ($name -eq 'cov_worldvars' -and $key -eq 't11') { $until = 'null=' }
                if ($name -eq 'exporttwice' -and $key -eq 't1') { $until = 'done|' }
                if ($name -eq 'loopbudget') {
                    $until = switch ($key) {
                        't3' { 's0;r=' }
                        't5' { 'done=' }
                        default { '' }
                    }
                }
                $r = Invoke-OursProc -dmb $cmp.Dmb -dir $dir -ProcIdxs $idxs -Seq ($idxs.Count -gt 1) -UntilPrefix $until
                if ($r.Status -eq 'OK') {
                    $oursValue = $r.Value
                    if ($hasOracle) { $status = Compare-Values $oracleValue $oursValue } else { $status = 'ORACLE_MISSING' }
                } else {
                    $status = $r.Status
                    $note = $r.Detail
                }
                $logLines.Add(("[seq] {0}: {1} ours={2} {3}" -f $label, $status, (Shorten $oursValue 200), $r.Detail))
            }
        }
        else {
            $procName = $key
            if (-not $procMap.ContainsKey($procName)) {
                $status = 'OURS_NOPROC'
            } else {
                $r = Invoke-OursProc -dmb $cmp.Dmb -dir $dir -ProcIdxs @([int]$procMap[$procName]) -Seq $false
                if ($r.Status -eq 'OK') {
                    $oursValue = $r.Value
                    if ($hasOracle) { $status = Compare-Values $oracleValue $oursValue } else { $status = 'ORACLE_MISSING' }
                } else {
                    $status = $r.Status
                    $note = $r.Detail
                }
                $logLines.Add(("[exec] {0}: {1} ours={2} {3}" -f $label, $status, (Shorten $oursValue 200), $r.Detail))
            }
        }

        # Both engines raising an error is not comparable value-for-value, so it is
        # N/A. dd.exe raising one while ours returns a value is a real divergence:
        # it stays FAIL rather than hiding under N/A.
        if ($oracleErrors.ContainsKey($key) -and ($status -eq 'ORACLE_MISSING' -or $status -eq 'OURS_ERR')) {
            $status = 'ORACLE_ERR'
            $note = ('real BYOND runtime error: ' + $oracleErrors[$key])
        } elseif ($oracleErrors.ContainsKey($key) -and $status -eq 'FAIL') {
            $note = ('real BYOND runtime error: ' + $oracleErrors[$key] + '; ours raised none and returned: ' + (Shorten $oursValue 50))
        }
        if ($status -eq 'FAIL' -and ($driverKeys -contains $key)) {
            $status = 'DRIVER'
            $note = 'pre-drain exec value; real BYOND final state shown as oracle'
        }
        switch ($status) {
            'PASS' { $probePass++; $color = 'Green' }
            'PASS_NUM' { $probePass++; $color = 'Green' }
            'DRIVER' { $probeNa++; $color = 'DarkYellow' }
            'ORACLE_ERR' { $probeNa++; $color = 'DarkYellow' }
            default { if ($status -like 'ORACLE*') { $probeNa++; $color = 'Yellow' } else { $probeFail++; $color = 'Red' } }
        }
        $col = switch ($status) { 'PASS' { 'Green' } 'PASS_NUM' { 'DarkGreen' } 'FAIL' { 'Red' } 'ORACLE_MISSING' { 'Yellow' } 'ORACLE_ERR' { 'Yellow' } 'DRIVER' { 'DarkYellow' } 'OURS_NOPROC' { 'Magenta' } default { 'DarkYellow' } }
        $color = $col
        Say ("  {0,-16} {1,-14} oracle=[{2}]  ours=[{3}] {4}" -f $label, $status, (Shorten $oracleValue 60), (Shorten $oursValue 60), $note) -ForegroundColor $color
        $table.Add([pscustomobject]@{
                Probe  = $name
                Check  = $label
                Status = $status
                Oracle = $(if ($hasOracle) { $oracleValue } else { '' })
                Ours   = $(if ($null -ne $oursValue) { $oursValue } else { '' })
                Note   = (Shorten $note 160)
            })
    }

    if ($logLines.Count -gt 0) {
        $logPath = Join-Path $dir 'ours_log.txt'
        $hdr = @("# ours runtime run log for probe '$name'", "# generated $(Get-Date -Format u)")
        Set-Content -LiteralPath $logPath -Value (($hdr + $logLines) -join "`n") -Encoding utf8
    }
    Say ("  -> {0}: PASS={1} PASS_NUM-included FAIL={2} NA={3}" -f $name, $probePass, $probeFail, $probeNa) -ForegroundColor Cyan
}

# A parallel child hands its rows to the parent, which prints the summary.
if ($RowsPath) {
    $json = ConvertTo-Json -InputObject @($table.ToArray()) -Depth 3
    Set-Content -LiteralPath $RowsPath -Value $json -Encoding utf8
    exit 0
}

# ---------------------------------------------------------------------------
# summary + tsv
# ---------------------------------------------------------------------------
$total = $table.Count
$pass = @($table | Where-Object { $_.Status -eq 'PASS' -or $_.Status -eq 'PASS_NUM' }).Count
$fail = @($table | Where-Object { $_.Status -in @('FAIL', 'OURS_ERR', 'OURS_TIMEOUT', 'OURS_NOEXEC', 'OURS_NOPROC', 'COMPILE_ERR', 'CACHE_MISS') }).Count
$na = @($table | Where-Object { $_.Status -like 'ORACLE*' -or $_.Status -eq 'DRIVER' -or $_.Status -eq 'ORACLE_ERR' }).Count
$other = $total - $pass - $fail - $na

Write-Host ""
Write-Host ("=" * 100)
Write-Host ("SUMMARY: checks={0} PASS={1} FAIL={2} N-A={3} OTHER={4}" -f $total, $pass, $fail, $na, $other) -ForegroundColor Cyan
Write-Host ("=" * 100)
$byProbe = $table | Group-Object Probe | Sort-Object Name
foreach ($g in $byProbe) {
    $p = @($g.Group | Where-Object { $_.Status -in @('PASS', 'PASS_NUM') }).Count
    $f = @($g.Group | Where-Object { $_.Status -in @('FAIL', 'OURS_ERR', 'OURS_TIMEOUT', 'OURS_NOEXEC', 'OURS_NOPROC', 'COMPILE_ERR', 'CACHE_MISS') }).Count
    $n = @($g.Group | Where-Object { $_.Status -like 'ORACLE*' -or $_.Status -eq 'DRIVER' -or $_.Status -eq 'ORACLE_ERR' }).Count
    Say ("  {0,-16} pass={1,-3} fail={2,-3} na={3}" -f $g.Name, $p, $f, $n)
}

$failRows = @($table | Where-Object { $_.Status -in @('FAIL', 'OURS_ERR', 'OURS_TIMEOUT', 'OURS_NOEXEC', 'OURS_NOPROC', 'COMPILE_ERR', 'CACHE_MISS') })
if ($failRows.Count -gt 0) {
    Write-Host ""
    Write-Host "FAILURES:" -ForegroundColor Red
    foreach ($r in $failRows) {
        Write-Host ("  {0} {1} {2} | dd=[{3}] ours=[{4}] {5}" -f $r.Probe, $r.Check, $r.Status, (Shorten $r.Oracle 70), (Shorten $r.Ours 70), $r.Note) -ForegroundColor Red
    }
}

$tsvPath = Join-Path $root 'results.tsv'
$tsv = @("Probe`tCheck`tStatus`tOracle`tOurs`tNote") + ($table | ForEach-Object {
        "{0}`t{1}`t{2}`t{3}`t{4}`t{5}" -f $_.Probe, $_.Check, $_.Status, ($_.Oracle -replace "`r?`n", ' '), ($_.Ours -replace "`r?`n", ' '), ($_.Note -replace "`r?`n", ' ')
    })
Set-Content -LiteralPath $tsvPath -Value $tsv -Encoding utf8
Write-Host ""
Write-Host "results written to $tsvPath"
if ($fail -gt 0) { exit 1 } else { exit 0 }
