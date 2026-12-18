param([string]$Type = "patch")
node (Join-Path $PSScriptRoot "scripts\bump.mjs") $Type
exit $LASTEXITCODE
