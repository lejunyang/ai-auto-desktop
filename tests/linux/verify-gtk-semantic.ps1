param([switch]$BuildOnly, [string]$Artifacts = $env:OMEM_ARTIFACTS, [string]$AadBin = '')
$ErrorActionPreference = 'Stop'
$repo = Split-Path -Parent (Split-Path -Parent $PSScriptRoot)
Push-Location $repo
try {
    if ([string]::IsNullOrWhiteSpace($Artifacts)) { throw 'OMEM_ARTIFACTS is required' }
    $null = New-Item -ItemType Directory -Force -Path $Artifacts
    $env:OMEM_ARTIFACTS = [System.IO.Path]::GetFullPath($Artifacts)
    if ($AadBin) {
        # Compare another build (for example the pre-fix baseline) with the same fixture.
        $env:AAD_BIN = (Resolve-Path $AadBin).Path
    } else {
        & cargo build --locked -p aad-cli 1> (Join-Path $Artifacts 'build.stdout') 2> (Join-Path $Artifacts 'build.stderr')
        $code = $LASTEXITCODE
        Set-Content (Join-Path $Artifacts 'build.exit') $code
        if ($code -ne 0) { exit $code }
    }
    if ($BuildOnly) { exit 0 }
    $flags = & pkg-config --cflags --libs x11 xtst xext
    if ($LASTEXITCODE -ne 0) { throw 'X11/XTest development libraries are required' }
    $helper = Join-Path $repo 'target/debug/x11_xtest_helper'
    $arguments = @('-std=c++17', '-O2', '-Wall', '-Wextra', '-Werror',
        (Join-Path $repo 'plugins/linux_atspi/x11_xtest_helper.cpp'), '-o', $helper)
    $arguments += @(($flags -join ' ') -split '\s+' | Where-Object { $_ })
    & g++ @arguments 1> (Join-Path $Artifacts 'helper-build.stdout') 2> (Join-Path $Artifacts 'helper-build.stderr')
    $code = $LASTEXITCODE
    Set-Content (Join-Path $Artifacts 'helper-build.exit') $code
    if ($code -ne 0) { exit $code }
    $env:AAD_LINUX_XTEST_HELPER = $helper
    & flock -x /tmp/aad-study-gui.lock /usr/bin/python3 (Join-Path $PSScriptRoot 'verify_gtk_semantic.py')
    exit $LASTEXITCODE
} finally { Pop-Location }
