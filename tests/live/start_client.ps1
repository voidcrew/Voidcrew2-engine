# Start only the stock client, on a desktop that is never shown. WebView2 needs
# the ordinary interactive user's integrity level, even when the test runner
# is elevated. The pipe transfers launch arguments and returns the owned PID.
[CmdletBinding(DefaultParameterSetName='Start')]
param(
    [Parameter(Mandatory,ParameterSetName='Start')][string]$Desktop,
    [Parameter(Mandatory,ParameterSetName='Start')][string]$Url,
    [Parameter(Mandatory,ParameterSetName='Start')][string]$WorkingDirectory,
    [Parameter(Mandatory,ParameterSetName='Worker')][ValidatePattern('^rustyond-client-[a-f0-9]{32}$')][string]$WorkerPipe
)
$ErrorActionPreference='Stop'

function Start-Client($request) {
    if ($request.desktop -in @('Default','Winlogon','Disconnect') -or $request.desktop -match '[/\\]') {
        throw 'A separate test desktop is required'
    }
    $env:TEMP=$request.temp
    $env:TMP=$request.temp
    $env:WEBVIEW2_USER_DATA_FOLDER=$request.profile
    $env:WEBVIEW2_ADDITIONAL_BROWSER_ARGUMENTS=$request.browserArgs
    Add-Type -AssemblyName System.Drawing
    if (!('DesktopDriver' -as [type])) {
        Add-Type -Path "$PSScriptRoot/DesktopDriver.cs" -ReferencedAssemblies System.Drawing
    }
    $mine=@([DesktopDriver]::Windows($request.desktop) | ForEach-Object { $_.Pid })
    if (Get-Process DreamSeeker -ErrorAction SilentlyContinue | Where-Object { $_.Id -notin $mine }) {
        throw 'A DreamSeeker is already open outside the test desktop'
    }
    if ($request.url -notmatch '^byond://[^"\s]+$') { throw 'Invalid DreamSeeker URL' }
    $exe=Join-Path $request.bin 'dreamseeker.exe'
    $id = [DesktopDriver]::Launch($request.desktop,('"{0}" {1}' -f $exe,$request.url),$request.cwd)
    # Keep the launching desktop handle alive until the child attaches its GUI.
    $child = Get-Process -Id $id -ErrorAction SilentlyContinue
    if ($child) {
        try { $null = $child.WaitForInputIdle(3000) } catch [InvalidOperationException] {}
    }
    return $id
}

$user=[Security.Principal.WindowsPrincipal]::new([Security.Principal.WindowsIdentity]::GetCurrent())
$admin=$user.IsInRole([Security.Principal.WindowsBuiltInRole]::Administrator)
if ($WorkerPipe) {
    $pipe=[IO.Pipes.NamedPipeServerStream]::new($WorkerPipe,[IO.Pipes.PipeDirection]::InOut,1,
        [IO.Pipes.PipeTransmissionMode]::Byte,[IO.Pipes.PipeOptions]::Asynchronous)
    try {
        $waiting=$pipe.BeginWaitForConnection($null,$null)
        if (!$waiting.AsyncWaitHandle.WaitOne(10000)) { return }
        $pipe.EndWaitForConnection($waiting)
        $writer=[IO.StreamWriter]::new($pipe)
        $writer.AutoFlush=$true
        $reader=[IO.StreamReader]::new($pipe)
        try {
            if ($admin) { throw 'The interactive shell is elevated. Run the live kit as a standard user.' }
            $clientId=Start-Client ($reader.ReadLine() | ConvertFrom-Json)
            $writer.WriteLine([string]$clientId)
        } catch {
            if ($clientId) { Stop-Process -Id $clientId -ErrorAction SilentlyContinue }
            # The exception from CreateProcess can contain the connection URL.
            $writer.WriteLine('failed')
        }
    } finally { $pipe.Dispose() }
    return
}

$request=@{desktop=$Desktop; url=$Url; cwd=$WorkingDirectory; temp=$env:TEMP
    profile=$env:WEBVIEW2_USER_DATA_FOLDER; browserArgs=$env:WEBVIEW2_ADDITIONAL_BROWSER_ARGUMENTS
    bin=$(if ($env:BYOND_BIN) {$env:BYOND_BIN} else {'C:\Program Files (x86)\BYOND\bin'})}
if (!$admin) { Start-Client $request; return }

$name='rustyond-client-'+[Guid]::NewGuid().ToString('N')
$pipe=[IO.Pipes.NamedPipeClientStream]::new('.', $name, [IO.Pipes.PipeDirection]::InOut,
    [IO.Pipes.PipeOptions]::None, [Security.Principal.TokenImpersonationLevel]::Anonymous)
try {
    $shell=New-Object -ComObject Shell.Application
    $hwnd=0
    $desktopShell=$shell.Windows().FindWindowSW(0,0,8,[ref]$hwnd,1)
    $command='-NoProfile -WindowStyle Hidden -ExecutionPolicy Bypass -File "{0}" -WorkerPipe {1}' -f $PSCommandPath,$name
    $desktopShell.Document.Application.ShellExecute("$env:SystemRoot\System32\WindowsPowerShell\v1.0\powershell.exe",$command,$PSScriptRoot,'open',0)
    $pipe.Connect(15000)
    $writer=[IO.StreamWriter]::new($pipe)
    $writer.AutoFlush=$true
    $writer.WriteLine(($request | ConvertTo-Json -Compress))
    $reader=[IO.StreamReader]::new($pipe)
    $reply=$reader.ReadLine()
    if ($reply -notmatch '^[1-9][0-9]*$') {
        throw 'The standard-user client launcher failed. Check the interactive shell and other DreamSeeker windows.'
    }
    return [int]$reply
} finally { $pipe.Dispose() }
