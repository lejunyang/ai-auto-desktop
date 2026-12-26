param([string]$Artifacts = $env:OMEM_ARTIFACTS, [string]$AadBin = '')
$ErrorActionPreference = 'Stop'
$repo = Split-Path -Parent (Split-Path -Parent $PSScriptRoot)
Push-Location $repo
try {
    if ([string]::IsNullOrWhiteSpace($Artifacts)) { throw 'OMEM_ARTIFACTS is required' }
    $null = New-Item -ItemType Directory -Force -Path $Artifacts
    $env:OMEM_ARTIFACTS = [System.IO.Path]::GetFullPath($Artifacts)
    if ($AadBin) {
        $env:AAD_BIN = (Resolve-Path $AadBin).Path
    } else {
        & cargo build --offline --locked -p aad-cli 1> (Join-Path $Artifacts 'build.stdout') 2> (Join-Path $Artifacts 'build.stderr')
        $code = $LASTEXITCODE
        Set-Content (Join-Path $Artifacts 'build.exit') $code
        if ($code -ne 0) { exit $code }
    }
    & flock -x /tmp/aad-study-gui.lock /usr/bin/python3 (Join-Path $PSScriptRoot 'verify_gtk_visibility.py') 1> (Join-Path $Artifacts 'trial.stdout') 2> (Join-Path $Artifacts 'trial.stderr')
    $code = $LASTEXITCODE
    Set-Content (Join-Path $Artifacts 'trial.exit') $code
    # A completed collection writes summary.json; re-judge it from the saved
    # evidence so that an ineffective or noisy cell also fails this entry.
    if (-not (Test-Path (Join-Path $Artifacts 'summary.json'))) { exit $code }
    & /usr/bin/python3 (Join-Path $PSScriptRoot 'check_gtk_visibility.py') 1> (Join-Path $Artifacts 'check.stdout') 2> (Join-Path $Artifacts 'check.stderr')
    $check = $LASTEXITCODE
    Set-Content (Join-Path $Artifacts 'check.exit') $check
    Get-Content (Join-Path $Artifacts 'check.stdout'), (Join-Path $Artifacts 'check.stderr')
    if ($code -ne 0) { exit $code }
    exit $check
} finally { Pop-Location }
