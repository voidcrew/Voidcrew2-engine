param(
    [Parameter(Mandatory)][ValidateSet('start', 'waitlog', 'shot', 'keys', 'text', 'click', 'move', 'list', 'close', 'cleanup')][string]$Action,
    [int]$Port,
    [string]$Out,
    [string[]]$Keys = @(),
    # click / move: window coordinates of the map point (as in a shot PNG).
    [int]$X = 0,
    [int]$Y = 0,
    [string]$Title = 'Live Test',
    [string]$Text = '',
    # start / waitlog: how long to wait (server port, game window, log line).
    [int]$WaitSec = 60,
    # waitlog: wait until this file has a line matching -Pattern.
    [string]$Log,
    [string]$Pattern,
    # Use when a single-connection relay is already listening.
    [switch]$SkipPortCheck,
    # The never-shown desktop the client runs on.
    [string]$Desktop = 'rustyond-live',
    # start: open WebView2's remote-debugging port on 127.0.0.1 so devtools.py
    # can read the client's browser controls (0 = off).
    [int]$DevTools = 0,
    # shot / keys / text / close: act on this client when several run (the pid
    # `start` printed). Without it the first matching window is used.
    [int]$ClientPid = 0,
    # start: a topic for the connection URL (byond://host:port?<Query>), which the
    # built-in client/New passes to client.Topic.
    [string]$Query = ''
)
# Drives a stock DreamSeeker for live tests WITHOUT touching the user's session:
# the client runs on a separate desktop that is never shown, input is posted to
# its window handles, and screenshots come from the window itself (PrintWindow),
# so there is no focus change, no cursor movement, no visible window or console,
# and nothing the user types can reach the test. See DesktopDriver.cs.
$ErrorActionPreference = 'Stop'
# `-File seeker.ps1 -Keys up,right` passes one string; accept a comma list either way.
$Keys = @($Keys | ForEach-Object { $_ -split ',' } | ForEach-Object { $_.Trim() } | Where-Object { $_ })
Add-Type -AssemblyName System.Drawing
if (-not ('DesktopDriver' -as [type])) {
    Add-Type -Path (Join-Path $PSScriptRoot 'DesktopDriver.cs') -ReferencedAssemblies System.Drawing
}
$webviewRoot = Join-Path $env:TEMP "rustyond-live-webview\$Desktop"

# -Title matches anywhere in the title (`-Title 'Station 13'`; from Git Bash a
# leading `/` would be rewritten into a path).
function Game-Windows {
    [DesktopDriver]::Windows($Desktop) | Where-Object { $_.Visible -and $_.Title -like "*$Title*" -and (-not $ClientPid -or $_.Pid -eq $ClientPid) }
}

function Game-Window {
    Game-Windows | Select-Object -First 1
}

function Require-Window {
    $w = Game-Window
    if (-not $w) { throw "no '$Title' window on desktop $Desktop" }
    return $w
}

# Mouse coordinates in the harness are window coordinates, as in a shot PNG.
# Map input goes to the Static pane, so subtract the pane's offset in the
# window before posting client coordinates to it.
function Map-Pane([object]$Window) {
    $pane = [DesktopDriver]::Children($Window.Handle) | Where-Object {
        $_.Visible -and $_.Class -eq 'Static' -and
        ($_.Rect.Right - $_.Rect.Left) -gt 100 -and ($_.Rect.Bottom - $_.Rect.Top) -gt 100
    } | Sort-Object { -(($_.Rect.Right - $_.Rect.Left) * ($_.Rect.Bottom - $_.Rect.Top)) } |
        Select-Object -First 1
    if (-not $pane) { throw "no map pane in '$($Window.Title)'" }
    return @{
        Handle = $pane.Handle
        X = $X - ($pane.Rect.Left - $Window.Rect.Left)
        Y = $Y - ($pane.Rect.Top - $Window.Rect.Top)
    }
}

$vk = @{ up = 0x26; down = 0x28; left = 0x25; right = 0x27; enter = 0x0D; escape = 0x1B; tab = 0x09
    northeast = 0x21; southeast = 0x22; southwest = 0x23; northwest = 0x24 }

switch ($Action) {
    'start' {
        $deadline = (Get-Date).AddSeconds($WaitSec)
        $listening = $SkipPortCheck.IsPresent
        while (-not $listening -and (Get-Date) -lt $deadline) {
            $tcp = New-Object System.Net.Sockets.TcpClient
            try { $tcp.Connect('127.0.0.1', $Port); $listening = $true } catch { Start-Sleep -Milliseconds 300 } finally { $tcp.Close() }
        }
        if (-not $listening) { throw "nothing is listening on 127.0.0.1:$Port after $WaitSec s" }
        # WebView2 controls that share a data folder share one browser process.
        # DreamSeeker's default folder is the one the user's BYOND pager uses, and
        # that browser process lives on the user's desktop: a client here would
        # join it and its browser controls could not attach across desktops. A
        # folder of our own starts a browser process on this desktop. Each client
        # gets its own: a second client joining the first one's browser process
        # with different arguments (-DevTools) gets no browser controls at all.
        $env:WEBVIEW2_USER_DATA_FOLDER = Join-Path $webviewRoot ([DateTime]::Now.Ticks)
        if ($DevTools) { $env:WEBVIEW2_ADDITIONAL_BROWSER_ARGUMENTS = "--remote-debugging-port=$DevTools --remote-allow-origins=*" }
        $url = "byond://127.0.0.1:$Port"
        if ($Query) { $url += "?$Query" }
        $id = & "$PSScriptRoot/start_client.ps1" -Desktop $Desktop -Url $url -WorkingDirectory $env:TEMP
        $win = $null
        while (-not $win -and (Get-Date) -lt $deadline) {
            Start-Sleep -Milliseconds 300
            $win = Game-Windows | Where-Object { $_.Pid -eq $id } | Select-Object -First 1
        }
        if ($win) { "window '$($win.Title)' up on $Desktop (pid $($win.Pid))" } else { throw "launched pid $id; no new '$Title' window after $WaitSec s" }
    }
    'waitlog' {
        # The game window appears before the client has the world; wait for a
        # server log line before relying on what the client shows.
        $deadline = (Get-Date).AddSeconds($WaitSec)
        $hit = $null
        while (-not $hit -and (Get-Date) -lt $deadline) {
            $hit = Select-String -LiteralPath $Log -Pattern $Pattern -ErrorAction SilentlyContinue | Select-Object -First 1
            if (-not $hit) { Start-Sleep -Milliseconds 300 }
        }
        if ($hit) { "found: $($hit.Line)" } else { throw "no line matching '$Pattern' in $Log after $WaitSec s" }
    }
    'list' {
        [DesktopDriver]::Windows($Desktop) | Where-Object { $_.Visible } | ForEach-Object { "$_" }
    }
    'shot' {
        $win = Require-Window
        # 2 = PW_RENDERFULLCONTENT: the map is DirectX-drawn and comes out blank otherwise.
        "saved " + [DesktopDriver]::Capture($win.Handle, $Out, 2)
    }
    'keys' {
        # Arrow keys go to a pane of the game window, not the input bar (where they
        # would move the caret); DreamSeeker routes them to its movement macros.
        $win = Require-Window
        $pane = [DesktopDriver]::Children($win.Handle) | Where-Object { $_.Visible -and $_.Class -ne 'Edit' -and $_.Class -notlike '*Button*' } |
            Sort-Object { -(($_.Rect.Right - $_.Rect.Left) * ($_.Rect.Bottom - $_.Rect.Top)) } | Select-Object -First 1
        $target = if ($pane) { $pane.Handle } else { $win.Handle }
        foreach ($k in $Keys) {
            if (-not $vk.ContainsKey($k)) { throw "unknown key '$k' (known: $($vk.Keys -join ', '))" }
            [DesktopDriver]::Key($target, $vk[$k])
            Start-Sleep -Milliseconds 350
        }
        "sent $($Keys -join ',')"
    }
    'move' {
        $win = Require-Window
        $pane = Map-Pane $win
        [DesktopDriver]::MouseMove($pane.Handle, $pane.X, $pane.Y)
        "moved mouse to $X,$Y"
    }
    'click' {
        $win = Require-Window
        $pane = Map-Pane $win
        [DesktopDriver]::LeftClick($pane.Handle, $pane.X, $pane.Y)
        "clicked $X,$Y"
    }
    'text' {
        # Type into the command bar and press Enter, as a player would.
        $win = Require-Window
        $edit = [DesktopDriver]::Children($win.Handle) | Where-Object { $_.Visible -and $_.Class -eq 'Edit' } | Select-Object -First 1
        if (-not $edit) { throw "no command bar in '$($win.Title)'" }
        [DesktopDriver]::Text($edit.Handle, $Text)
        [DesktopDriver]::Key($edit.Handle, 0x0D)
        "typed '$Text'"
    }
    'close' {
        $win = Game-Window
        if (-not $win) { "no window"; break }
        [DesktopDriver]::Close($win.Handle)
        # DreamSeeker keeps running after its window closes; end it once it has
        # no window left on this desktop.
        for ($i = 0; $i -lt 20; $i++) {
            Start-Sleep -Milliseconds 250
            if (-not (Get-Process -Id $win.Pid -ErrorAction SilentlyContinue)) { break }
            if (-not ([DesktopDriver]::Windows($Desktop) | Where-Object { $_.Pid -eq $win.Pid -and $_.Visible })) {
                Stop-Process -Id $win.Pid -Force -ErrorAction SilentlyContinue
                break
            }
        }
        "closed '$($win.Title)'"
    }
    'cleanup' {
        # Ends the DreamSeeker processes that own a window on the test desktop.
        # Nothing of the user's runs there, and system helpers are never matched.
        $ids = @([DesktopDriver]::Windows($Desktop) | ForEach-Object { $_.Pid } | Sort-Object -Unique)
        $ended = 0
        foreach ($id in $ids) {
            $p = Get-Process -Id $id -ErrorAction SilentlyContinue
            if ($p -and $p.ProcessName -eq 'dreamseeker') { Stop-Process -Id $id -Force; $ended++ }
        }
        # Their WebView2 browser processes exit with them; then drop the profiles.
        for ($i = 0; $i -lt 20 -and (Test-Path $webviewRoot); $i++) {
            try { Remove-Item -LiteralPath $webviewRoot -Recurse -Force -ErrorAction Stop } catch { Start-Sleep -Milliseconds 250 }
        }
        if (Test-Path $webviewRoot) { "warning: could not remove $webviewRoot (a browser process still holds it)" }
        "ended $ended DreamSeeker process(es) on $Desktop"
    }
}
