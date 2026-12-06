# Run the AT-SPI `within` acceptance under the exclusive GUI lock.
#
# This is the pwsh7 dispatch entry for both Python scripts:
#
#   pwsh -File tests/linux/verify-atspi-within.ps1 -Suite X11  -Artifacts /path/to/T7
#   pwsh -File tests/linux/verify-atspi-within.ps1 -Suite X11  -Artifacts /path/to/T7 -Only stale
#   pwsh -File tests/linux/verify-atspi-within.ps1 -Suite KWin -Artifacts /path/to/T7
#
# Only run after the supervisor confirms the GUI handoff.  The two suites are
# serial: each invocation holds /tmp/aad-study-gui.lock for its whole run, and
# neither touches DISPLAY=:10 (the X11 suite starts its own Xvfb/D-Bus session,
# the KWin suite its own dbus-run-session + kwin_wayland --virtual).  `-Only
# stale` reruns just the three stale write cases after a handoff.
param(
    [ValidateSet('X11', 'KWin')][string]$Suite = 'X11',
    [string]$Artifacts = $env:OMEM_ARTIFACTS,
    [string]$AadBin = '',
    [string]$LockFile = '/tmp/aad-study-gui.lock',
    [string]$Python = '/usr/bin/python3',
    [string]$Only = ''
)
$ErrorActionPreference = 'Stop'
if ([string]::IsNullOrWhiteSpace($Artifacts)) {
    throw 'Pass -Artifacts (or set OMEM_ARTIFACTS) to the T7 output directory.'
}
$repo = Split-Path -Parent (Split-Path -Parent $PSScriptRoot)
$output = [System.IO.Path]::GetFullPath($Artifacts)
$null = New-Item -ItemType Directory -Force -Path $output
$env:OMEM_ARTIFACTS = $output
if (-not [string]::IsNullOrWhiteSpace($AadBin)) {
    $env:AAD_BIN = (Resolve-Path $AadBin).Path
}
if ($Suite -eq 'X11') {
    $env:T7_PHASES = $Only
} else {
    Remove-Item Env:T7_PHASES -ErrorAction SilentlyContinue
}
$script = if ($Suite -eq 'KWin') {
    Join-Path $PSScriptRoot 'verify_atspi_within_kwin.py'
} else {
    Join-Path $PSScriptRoot 'verify_atspi_within.py'
}
if (-not (Test-Path $script)) { throw "missing acceptance script: $script" }
$command = if ($Suite -eq 'KWin') {
    @('flock', '-x', $LockFile, 'dbus-run-session', '--', $Python, $script)
} else {
    @('flock', '-x', $LockFile, $Python, $script)
}
Write-Host ("[{0}] artifacts={1}" -f $Suite, $output)
Write-Host ($command -join ' ')
$program = $command[0]
$arguments = @($command[1..($command.Count - 1)])
Push-Location $repo
try {
    & $program @arguments
    $code = $LASTEXITCODE
} finally {
    Pop-Location
}
exit $code
