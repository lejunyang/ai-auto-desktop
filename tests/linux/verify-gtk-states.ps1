param([string]$Artifacts = $env:OMEM_ARTIFACTS,
      [string]$AadBin = '', [switch]$NegativeRecorderCheck)
$ErrorActionPreference = 'Stop'
if ([string]::IsNullOrWhiteSpace($Artifacts)) { throw 'Artifacts is required' }
$out = [System.IO.Path]::GetFullPath($Artifacts)
New-Item -ItemType Directory -Force $out | Out-Null
$env:OMEM_ARTIFACTS = $out
if ($AadBin) { $env:AAD_BIN = (Resolve-Path $AadBin).Path }
$script = Join-Path $PSScriptRoot 'verify_gtk_states.py'
$arguments = @($script)
if ($NegativeRecorderCheck) { $arguments += '--negative-recorder-check' }
& flock -x /tmp/aad-study-gui.lock /usr/bin/python3 @arguments
exit $LASTEXITCODE
