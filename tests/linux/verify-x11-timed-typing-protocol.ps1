param([string]$BuildDirectory = '')
$ErrorActionPreference = 'Stop'
$root = (Resolve-Path (Join-Path $PSScriptRoot '../..')).Path
if (-not $BuildDirectory) {
    $BuildDirectory = Join-Path ([IO.Path]::GetTempPath()) ('aad-typing-protocol-' + [guid]::NewGuid().ToString('N'))
}
New-Item -ItemType Directory -Force -Path $BuildDirectory | Out-Null
$binary = Join-Path (Resolve-Path $BuildDirectory).Path 'x11_timed_typing_protocol'
$flags = ((& pkg-config --cflags --libs x11 xtst xext) -split '\s+') | Where-Object { $_ }
if ($LASTEXITCODE -ne 0) { throw 'X11/XTest development packages unavailable' }
& g++ -std=c++17 -O2 -Wall -Wextra -Werror (Join-Path $PSScriptRoot 'x11_timed_typing_protocol.cpp') -o $binary @flags
if ($LASTEXITCODE -ne 0) { throw 'timed typing protocol build failed' }
& env -u DISPLAY -u XAUTHORITY $binary
if ($LASTEXITCODE -ne 0) { throw 'timed typing protocol checks failed' }
