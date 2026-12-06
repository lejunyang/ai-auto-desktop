# Accept the X11 human-like drag in a private X11/D-Bus session.
#
# Reuses the original minimal GTK drag sample unchanged: a source row and a
# destination slot in one window, with GTK's default drag icon and hotspot.
# The default icon covers the held path exactly like the original T10 failure,
# so a passing run proves the feedback window is no longer mistaken for a
# target change. Never run this against DISPLAY=:10.
param(
    [Parameter(Mandatory = $true)][string]$Output,
    [string]$Aad = 'target/debug/aad',
    [string]$InputHelper = 'plugins/linux_atspi/.build/x11_xtest_helper',
    [int]$SampleCount = 5,
    [ValidateSet('all', 'mcp-and-workflow')][string]$Only = 'all',
    [switch]$BuildHelper
)
$ErrorActionPreference = 'Stop'
$root = (Get-Location).Path
if ($BuildHelper) {
    & sh (Join-Path $root 'plugins/linux_atspi/build_x11_xtest_helper.sh')
    if ($LASTEXITCODE -ne 0) { throw 'X11 XTest helper build failed' }
}
$aadPath = (Resolve-Path $Aad).Path
$helperPath = (Resolve-Path $InputHelper).Path
$null = New-Item -ItemType Directory -Force -Path $Output
$outputPath = (Resolve-Path $Output).Path
$scratch = Join-Path $root ('target/timed-drag-' + [Guid]::NewGuid().ToString('N'))
$null = New-Item -ItemType Directory -Path $scratch
try {
    chmod 700 $scratch
    foreach ($name in 'TMPDIR','XDG_RUNTIME_DIR','XDG_CONFIG_HOME','XDG_DATA_HOME','XDG_CACHE_HOME',
                     'XDG_STATE_HOME','AAD_CONTROL_LEASE_DIR','AAD_RECORDINGS_DIR') {
        $path = Join-Path $scratch $name
        $null = New-Item -ItemType Directory -Path $path
        chmod 700 $path
        Set-Item -Path "Env:$name" -Value $path
    }
    foreach ($name in 'DISPLAY','XAUTHORITY','DBUS_SESSION_BUS_ADDRESS','AT_SPI_BUS_ADDRESS','WAYLAND_DISPLAY',
                     'GDK_SCALE','GDK_DPI_SCALE','NO_AT_BRIDGE','GTK_MODULES','AAD_CDP_PORT','OMEM_URL','OMEM_TOKEN') {
        Remove-Item "Env:$name" -ErrorAction SilentlyContinue
    }
    $env:XDG_SESSION_TYPE = 'x11'
    $env:XDG_CURRENT_DESKTOP = 'XFCE'
    $env:GDK_BACKEND = 'x11'
    $env:GTK_A11Y = 'atspi'
    $env:LC_ALL = 'C.UTF-8'
    $script = Join-Path $PSScriptRoot 'verify_x11_timed_drag.py'
    $arguments = @($script, $aadPath, $helperPath, $outputPath, '--sample-count', $SampleCount,
                   '--only', $Only)
    $xvfbLog = Join-Path $outputPath 'xvfb.log'
    & xvfb-run --auto-servernum --server-num=118 '--server-args=-screen 0 1024x768x24 -nolisten tcp -noreset' "--error-file=$xvfbLog" dbus-run-session -- /usr/bin/python3 @arguments
    exit $LASTEXITCODE
} finally {
    Remove-Item -Recurse -Force $scratch
}
