param([Parameter(Mandatory=$true)][string]$Harness)
$ErrorActionPreference = 'Stop'
$Harness = (Resolve-Path -LiteralPath $Harness).Path

function New-TestProcess([string]$Arguments) {
    $info = New-Object System.Diagnostics.ProcessStartInfo
    $info.FileName = $Harness
    $info.Arguments = $Arguments # Only fixed verbs, numeric PIDs and generated test names.
    $info.UseShellExecute = $false
    $info.CreateNoWindow = $true
    $info.RedirectStandardInput = $true
    $info.RedirectStandardOutput = $true
    $info.RedirectStandardError = $true
    $process = New-Object System.Diagnostics.Process
    $process.StartInfo = $info
    if (-not $process.Start()) { throw 'Unable to start test fixture' }
    return $process
}
function Read-TestLine($Process) {
    $pending = $Process.StandardOutput.ReadLineAsync()
    if (-not $pending.Wait(15000)) { throw 'Guardian handshake timed out' }
    return $pending.Result
}
function Expect-Exit($Process, [int]$Code) {
    if (-not $Process.WaitForExit(15000)) { throw 'Test process did not exit' }
    if ($Process.ExitCode -ne $Code) { throw "Unexpected exit code: $($Process.ExitCode)" }
}

foreach ($scenario in @('normal-exit', 'forced-exit', 'cancel-before-stop')) {
    $app = 'MiniSmokeTest' + [guid]::NewGuid().ToString('N')
    # A real service is never created or controlled. Abort before TAKE_OVER if
    # the generated name somehow exists; the guardian also reports installation.
    if (Get-Service -Name $app -ErrorAction SilentlyContinue) { throw 'Test service name collision' }
    $parent = $null; $guard = $null; $duplicate = $null
    try {
        $parent = New-TestProcess 'parent'
        $guard = New-TestProcess "guard $($parent.Id) $app"
        $info = (Read-TestLine $guard) | ConvertFrom-Json
        if ($info.installed -or $info.running) { throw 'Refusing to control an installed service' }

        $duplicate = New-TestProcess "guard $($parent.Id) $app"
        if (-not (Read-TestLine $duplicate).StartsWith('ERROR ')) { throw 'Duplicate guardian was admitted' }
        Expect-Exit $duplicate 1

        if ($scenario -eq 'cancel-before-stop') {
            $guard.StandardInput.Close()
            Expect-Exit $guard 0
            if ($parent.HasExited) { throw 'Cancelling recovery terminated the parent' }
            $parent.StandardInput.WriteLine('exit')
            Expect-Exit $parent 0
        } else {
            $guard.StandardInput.WriteLine('TAKE_OVER')
            $guard.StandardInput.Flush()
            if ((Read-TestLine $guard) -ne 'READY') { throw 'Guardian did not become ready' }
            Start-Sleep -Milliseconds 150
            if ($guard.HasExited -or $parent.HasExited) { throw 'Guardian must stay alive while Mini runs' }
            if ($scenario -eq 'forced-exit') {
                $parent.Kill() # Only this test's dummy process, held by its Process object.
                if (-not $parent.WaitForExit(15000)) { throw 'Dummy process did not exit' }
            } else {
                $parent.StandardInput.WriteLine('exit')
                Expect-Exit $parent 0
            }
            Expect-Exit $guard 0
        }
        Write-Output "PASS: $scenario; exclusive lease; recovery waits for the exact process object"
    } finally {
        foreach ($fixture in @($duplicate, $guard, $parent)) {
            if ($null -ne $fixture) {
                if (-not $fixture.HasExited) { $fixture.Kill(); $fixture.WaitForExit() }
                $fixture.Dispose()
            }
        }
    }
}
