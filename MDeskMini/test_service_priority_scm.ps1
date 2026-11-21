# Elevated integration test. Creates ONLY randomly named, demand-start fixture
# services. Never opens or controls the installed MDesk service.
param(
    [Parameter(Mandatory=$true)][string]$GuardHarness,
    [Parameter(Mandatory=$true)][string]$ServiceHarness,
    [Parameter(Mandatory=$true)][string]$Artifacts
)
$ErrorActionPreference = 'Stop'
$GuardHarness = (Resolve-Path -LiteralPath $GuardHarness).Path
$ServiceHarness = (Resolve-Path -LiteralPath $ServiceHarness).Path
$Artifacts = (Resolve-Path -LiteralPath $Artifacts).Path
function New-Fixture([string]$Exe, [string]$Arguments) {
    $info = New-Object System.Diagnostics.ProcessStartInfo
    $info.FileName=$Exe; $info.Arguments=$Arguments
    $info.UseShellExecute=$false; $info.CreateNoWindow=$true
    $info.RedirectStandardInput=$true; $info.RedirectStandardOutput=$true; $info.RedirectStandardError=$true
    $process=New-Object System.Diagnostics.Process
    $process.StartInfo=$info
    if (-not $process.Start()) { throw 'Fixture start failed' }
    return $process
}
function Read-Line($Process) {
    $line=$Process.StandardOutput.ReadLineAsync()
    if (-not $line.Wait(15000)) { throw 'Guardian response timed out' }
    return $line.Result
}
function Wait-Exit($Process) {
    if (-not $Process.WaitForExit(15000)) { throw 'Guardian did not restore/exit' }
    if ($Process.ExitCode -ne 0) { throw "Guardian error: $($Process.StandardOutput.ReadToEnd())" }
}
foreach ($scenario in @('normal-exit','forced-exit','cancel-before-stop','originally-stopped')) {
    $app='MiniSmokeTest'+[guid]::NewGuid().ToString('N')
    if (Get-Service -Name $app -ErrorAction SilentlyContinue) { throw 'Name collision' }
    $case=Join-Path $Artifacts $app
    New-Item -ItemType Directory -Path $case | Out-Null
    $miniDir=Join-Path $case 'mini'; $serviceDir=Join-Path $case 'service'
    New-Item -ItemType Directory -Path $miniDir,$serviceDir | Out-Null
    $miniExe=Join-Path $miniDir "$app.exe"; $serviceExe=Join-Path $serviceDir "$app.exe"
    Copy-Item -LiteralPath $GuardHarness -Destination $miniExe
    Copy-Item -LiteralPath $ServiceHarness -Destination $serviceExe
    $binary='"'+$serviceExe+'" --service'
    $service=$null; $parent=$null; $guard=$null
    try {
        $service=New-Service -Name $app -BinaryPathName $binary -StartupType Manual -DisplayName "MDeskMini disposable test $scenario"
        $wasRunning=$scenario -ne 'originally-stopped'
        if ($wasRunning) { $service.Start(); $service.WaitForStatus('Running',[TimeSpan]::FromSeconds(15)) }
        $originalPid=(Get-CimInstance Win32_Service -Filter "Name='$app'").ProcessId
        $parent=New-Fixture $miniExe 'parent'
        $guard=New-Fixture $miniExe "guard $($parent.Id) $app"
        $info=(Read-Line $guard) | ConvertFrom-Json
        if (-not $info.installed -or $info.running -ne $wasRunning) { throw 'Wrong initial SCM state' }
        if ($scenario -eq 'cancel-before-stop') {
            $guard.StandardInput.Close(); Wait-Exit $guard
            $service.Refresh()
            if ($service.Status -ne 'Running') { throw 'Cancellation stopped the service' }
            if ((Get-CimInstance Win32_Service -Filter "Name='$app'").ProcessId -ne $originalPid) { throw 'Cancellation restarted the service' }
            $parent.StandardInput.WriteLine('exit'); Wait-Exit $parent
        } else {
            $guard.StandardInput.WriteLine('TAKE_OVER'); $guard.StandardInput.Flush()
            if ((Read-Line $guard) -ne 'READY') { throw 'Takeover failed' }
            $service.Refresh()
            if ($service.Status -ne 'Stopped') { throw 'Host admitted before SCM stopped' }
            if ($scenario -eq 'forced-exit') { $parent.Kill(); $parent.WaitForExit() }
            else { $parent.StandardInput.WriteLine('exit'); Wait-Exit $parent }
            Wait-Exit $guard
            $service.Refresh()
            if ($wasRunning -and $service.Status -ne 'Running') { throw 'Running service was not restored' }
            if (-not $wasRunning -and $service.Status -ne 'Stopped') { throw 'Stopped service was unexpectedly started' }
            if ($wasRunning -and (Get-CimInstance Win32_Service -Filter "Name='$app'").ProcessId -eq $originalPid) { throw 'Expected a restored service process' }
        }
        Write-Output "PASS SCM: $scenario; installed state preserved and temporary service recovered"
    } finally {
        # Only handles created above; parent exit first lets recovery finish.
        if ($parent -and -not $parent.HasExited) { $parent.Kill(); $parent.WaitForExit() }
        if ($guard -and -not $guard.HasExited -and -not $guard.WaitForExit(15000)) { $guard.Kill(); $guard.WaitForExit() }
        if ($service) {
            $actual=Get-CimInstance Win32_Service -Filter "Name='$app'"
            if ($actual -and $actual.PathName -ne $binary) { throw 'Fixture path changed; refusing cleanup' }
            $service.Refresh()
            if ($service.Status -ne 'Stopped') { $service.Stop(); $service.WaitForStatus('Stopped',[TimeSpan]::FromSeconds(15)) }
            & sc.exe delete $app | Out-Null
            if ($LASTEXITCODE -ne 0) { throw 'Fixture service deletion failed' }
            $service.Dispose()
        }
        if ($guard) { $guard.Dispose() }; if ($parent) { $parent.Dispose() }
    }
}
