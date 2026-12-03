# Requires the browser_ready.dme fixture already running on loopback. Accept only
# a fresh marker written by the callback, even if a previous run used the directory.
param([Parameter(Mandatory)][int]$Port,[Parameter(Mandatory)][string]$WorldDirectory)
$ErrorActionPreference='Stop'
$marker=Join-Path $WorldDirectory 'browser-ready.ok'
$previous=(Get-Item -LiteralPath $marker -ErrorAction SilentlyContinue).Length
$desktop='rustyond-browser-'+[Guid]::NewGuid().ToString('N')
$tempRoot=[IO.Path]::GetFullPath($env:TEMP)
$browserDirectory=[IO.Path]::GetFullPath((Join-Path $tempRoot $desktop))
if ([IO.Path]::GetDirectoryName($browserDirectory) -ne $tempRoot.TrimEnd('\','/') -or (Test-Path -LiteralPath $browserDirectory)) {
    throw 'Expected a fresh, private browser profile in the temporary directory'
}
$env:WEBVIEW2_USER_DATA_FOLDER=$browserDirectory
$clientId=& "$PSScriptRoot/start_client.ps1" -Desktop $desktop -Url "byond://127.0.0.1:$Port" -WorkingDirectory $env:TEMP
Write-Output "Hidden browser test client PID $clientId"
try {
    $watch=[Diagnostics.Stopwatch]::StartNew()
    while ($watch.Elapsed.TotalSeconds -lt 30) {
        if ((Get-Item -LiteralPath $marker -ErrorAction SilentlyContinue).Length -gt $previous) {
            'PASS: browser page sent a Topic to the game'
            return
        }
        if (!(Get-Process -Id $clientId -ErrorAction SilentlyContinue)) { throw 'DreamSeeker exited before the browser callback' }
        Start-Sleep -Milliseconds 200
    }
    throw 'The browser page did not return a Topic'
} finally {
    Stop-Process -Id $clientId -ErrorAction SilentlyContinue
    if (Test-Path -LiteralPath $browserDirectory) {
        # WebView2 may still be releasing this client's profile after the host exits.
        for ($attempt=0;$attempt -lt 20;$attempt++) {
            try { Remove-Item -LiteralPath $browserDirectory -Recurse -Force -ErrorAction Stop; break }
            catch { Start-Sleep -Milliseconds 250 }
        }
    }
}
