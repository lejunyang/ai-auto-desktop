param([string]$BuildDirectory = '')

$ErrorActionPreference = 'Stop'
$root = (Resolve-Path (Join-Path $PSScriptRoot '../..')).Path
if (-not $BuildDirectory) { $BuildDirectory = Join-Path $root 'target/timed-scroll-offline' }
New-Item -ItemType Directory -Path $BuildDirectory -Force | Out-Null
$binary = Join-Path (Resolve-Path $BuildDirectory).Path 'x11-timed-scroll-plan-test'
$flags = ((& pkg-config --cflags --libs x11 xtst xext) -split '\s+') | Where-Object { $_ }
if ($LASTEXITCODE -ne 0) { throw 'X11/XTest development packages unavailable' }
& g++ -std=c++17 -O2 -Wall -Wextra -Werror `
    (Join-Path $root 'tests/linux/x11_timed_scroll_plan_test.cpp') -o $binary @flags
if ($LASTEXITCODE -ne 0) { throw 'scroll protocol test build failed' }
& env -u DISPLAY -u XAUTHORITY $binary
if ($LASTEXITCODE -ne 0) { throw 'offline scroll protocol test failed' }
