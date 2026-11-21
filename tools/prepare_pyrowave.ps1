# Prepare the optional Vulkan runtime for the Windows x64 desktop bundle.
$ErrorActionPreference = 'Stop'
$root = Split-Path -Parent $PSScriptRoot
$deps = Join-Path $root '.deps'
$source = Join-Path $deps 'pyrowave'
$granite = Join-Path $source 'Granite'
$build = Join-Path $deps 'pyrowave-build'
$stage = Join-Path $root 'target/release'

function Invoke-Checked($program, [string[]]$arguments) {
    & $program @arguments
    if ($LASTEXITCODE -ne 0) { throw "$program exited with code $LASTEXITCODE" }
}

function Get-PinnedSource($path, $url, $revision) {
    if (!(Test-Path (Join-Path $path '.git'))) {
        Invoke-Checked git @('init', $path)
    }
    $head = git -C $path rev-parse --verify --quiet HEAD
    if ($head -eq $revision) { return }
    if ($head) { throw "Unexpected revision at $path. Expected $revision, found $head." }
    Invoke-Checked git @('-C', $path, 'fetch', '--depth=1', $url, $revision)
    Invoke-Checked git @('-C', $path, 'checkout', '--detach', $revision)
}

Get-PinnedSource $source 'https://github.com/Themaister/pyrowave.git' 'a32b05e03d70826b19d4d11ff74fe166ed74371b'
Get-PinnedSource $granite 'https://github.com/Themaister/Granite.git' '53090429539bf3404250d18fe58db971f0907c04'
Invoke-Checked git @('-C', $granite, 'submodule', 'update', '--init', '--depth=1', '--', 'third_party/volk', 'third_party/khronos/vulkan-headers')
Invoke-Checked cmake @('-S', $source, '-B', $build, '-A', 'x64', '-DCMAKE_MSVC_RUNTIME_LIBRARY=MultiThreaded')
Invoke-Checked cmake @('--build', $build, '--config', 'Release', '--target', 'pyrowave-shared', '--parallel', '4')
New-Item -ItemType Directory -Force $stage | Out-Null
Copy-Item -LiteralPath (Join-Path $build 'Release/libpyrowave-shared-1.dll') -Destination $stage
$notices = foreach ($item in @('LICENSE', 'Granite/LICENSE', 'Granite/third_party/volk/LICENSE.md',
    'Granite/third_party/khronos/vulkan-headers/LICENSE.md', 'Granite/third_party/khronos/vulkan-headers/LICENSES/Apache-2.0.txt',
    'Granite/third_party/khronos/vulkan-headers/LICENSES/MIT.txt')) {
    $item
    Get-Content -Raw -LiteralPath (Join-Path $source $item)
}
$notices | Set-Content -Encoding UTF8 -LiteralPath (Join-Path $stage 'PyroWave-LICENSES.txt')
