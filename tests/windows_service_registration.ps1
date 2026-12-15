$ErrorActionPreference = 'Stop'
$tokens = $null
$errors = $null
$ast = [System.Management.Automation.Language.Parser]::ParseFile($env:ZDIRSTAT_WINDOWS_SCRIPT, [ref]$tokens, [ref]$errors)
if ($errors.Count) { throw 'Could not parse the Windows service script.' }
$function = $ast.Find({ param($node) $node -is [System.Management.Automation.Language.FunctionDefinitionAst] -and $node.Name -eq 'Update-SystemRegistration' }, $true)
if (!$function) { throw 'System registration update function missing.' }
Invoke-Expression $function.Extent.Text
$script:current = [pscustomobject]@{ PathName = 'old'; StartName = 'LocalSystem' }
$script:count = 0
$script:resultCode = 0
function Find-Service { $script:current }
function Invoke-CimMethod {
    param($InputObject, $MethodName, $Arguments)
    if ($InputObject -ne $script:current -or $MethodName -ne 'Change' -or $Arguments.PathName -ne 'new') { throw 'Unexpected SCM change request.' }
    $script:count++
    [pscustomobject]@{ ReturnValue = $script:resultCode }
}
$existing = [pscustomobject]@{ PathName = 'old'; StartName = 'LocalSystem' }
Update-SystemRegistration $existing 'old'
if ($script:count -ne 0) { throw 'An unchanged registration was modified.' }
Update-SystemRegistration $existing 'new'
if ($script:count -ne 1) { throw 'The changed registration was not updated.' }
$script:current = [pscustomobject]@{ PathName = 'other'; StartName = 'LocalSystem' }
try { Update-SystemRegistration $existing 'new'; throw 'A changed registration was accepted.' }
catch { if ($_.Exception.Message -notlike '*changed during reinstall*') { throw } }
if ($script:count -ne 1) { throw 'A changed registration was overwritten.' }
$script:current = [pscustomobject]@{ PathName = 'old'; StartName = 'LocalSystem' }
$script:resultCode = 5
try { Update-SystemRegistration $existing 'new'; throw 'An SCM failure was accepted.' }
catch { if ($_.Exception.Message -notlike '*failed with code 5*') { throw } }
Write-Output 'PASS: system registration updates are fenced and failures are reported'
