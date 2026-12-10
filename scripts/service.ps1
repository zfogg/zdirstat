# Compatibility entry point. The implementation lives with the Windows service assets.
& (Join-Path $PSScriptRoot '..\service\windows\service.ps1') @args
exit $LASTEXITCODE
