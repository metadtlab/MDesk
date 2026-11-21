param(
    [ValidateSet('x86', 'x64')][string]$Architecture = 'x86',
    [Parameter(Mandatory = $true)][string]$OutputDirectory
)
$ErrorActionPreference = 'Stop'
$taskRepoRoot = Split-Path -Parent $PSScriptRoot
$taskOutput = [IO.Path]::GetFullPath($OutputDirectory)
New-Item -ItemType Directory -Path $taskOutput -Force | Out-Null
$taskBindings = Get-Content -LiteralPath (Join-Path $taskRepoRoot 'libs/clipboard/src/platform/windows.rs') -Raw
$taskAlias = [regex]::Match($taskBindings, '(?m)^pub type size_t = [^;]+;').Value
if (!$taskAlias) { throw 'The production size_t alias was not found.' }
[IO.File]::WriteAllText((Join-Path $taskOutput 'clipboard_size_t_alias.rs'), $taskAlias)
Copy-Item -LiteralPath (Join-Path $PSScriptRoot 'test_clipboard_files_abi.rs') -Destination $taskOutput -Force
$taskObject = Join-Path $taskOutput 'clipboard_files_abi.obj'
$taskLibrary = Join-Path $taskOutput 'clipboard_files_abi.lib'
$taskExecutable = Join-Path $taskOutput 'clipboard_files_abi.exe'
& cl.exe /nologo /W0 /MT /c (Join-Path $PSScriptRoot 'clipboard_files_abi.c') "/Fo:$taskObject"
if ($LASTEXITCODE) { throw 'C ABI fixture compilation failed.' }
& lib.exe /nologo "/OUT:$taskLibrary" $taskObject
if ($LASTEXITCODE) { throw 'C ABI fixture library failed.' }
$taskTarget = if ($Architecture -eq 'x86') { 'i686-pc-windows-msvc' } else { 'x86_64-pc-windows-msvc' }
& rustc.exe --edition 2021 --test --target $taskTarget (Join-Path $taskOutput 'test_clipboard_files_abi.rs') -L "native=$taskOutput" -l static=clipboard_files_abi -o $taskExecutable
if ($LASTEXITCODE) { throw 'Rust ABI fixture compilation failed.' }
& $taskExecutable
if ($LASTEXITCODE) { throw 'Clipboard C/Rust ABI regression failed.' }
