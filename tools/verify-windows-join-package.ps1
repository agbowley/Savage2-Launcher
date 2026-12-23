# Read-only review of a full, successfully validated Tauri Windows MSI (not a
# fragment-only test). No msiexec invocation, registry writes or launcher start.
[CmdletBinding()]
param(
  [Parameter(Mandatory=$true)][string]$Msi,
  [Parameter(Mandatory=$true)][string]$NativeExe,
  [Parameter(Mandatory=$true)][string]$Evidence,
  [string]$WixTools = "$env:LOCALAPPDATA\tauri\WixTools"
)
$ErrorActionPreference='Stop'
$msiPath=(Resolve-Path -LiteralPath $Msi).Path
$exePath=(Resolve-Path -LiteralPath $NativeExe).Path
$null=New-Item -ItemType Directory -Force -Path $Evidence
$ew=(Resolve-Path -LiteralPath $Evidence).Path
$ws=Join-Path $ew 'join-product.wxs'
$extract=Join-Path $ew 'join-payload'
& "$WixTools\dark.exe" -nologo -x $extract -o $ws $msiPath | Out-Null
if($LASTEXITCODE){throw 'Could not extract the packaged product'}
[xml]$xml=[IO.File]::ReadAllText($ws)
$ns=New-Object Xml.XmlNamespaceManager($xml.NameTable)
$ns.AddNamespace('w','http://schemas.microsoft.com/wix/2006/wi')
$component=$xml.SelectSingleNode("//w:Component[@Id='Savage2WebJoin']",$ns)
if(!$component -or $component.Guid.Trim('{}').ToUpperInvariant() -ne 'F6C0841D-8406-4FA4-B196-A9A3E6E20FB9'){throw 'Missing stable URI component'}
$file=$xml.SelectSingleNode("//w:File[@Id='Path']",$ns)
$dir=if($file){$file.SelectSingleNode("ancestor::w:Directory[@Id='INSTALLDIR'] | ancestor::w:DirectoryRef[@Id='INSTALLDIR']",$ns)}
if(!$dir -or $file.Name -ne 'Savage 2 Launcher.exe'){throw 'The installed launcher path and registered command must agree'}
$payload=@(Get-ChildItem -LiteralPath $extract -File -Recurse | Where-Object {$_.Name -eq 'Path'})
if($payload.Count -ne 1){throw 'Expected one extracted launcher payload'}
$exeHash=(Get-FileHash -LiteralPath $exePath -Algorithm SHA256).Hash
if((Get-FileHash -LiteralPath $payload[0].FullName -Algorithm SHA256).Hash -ne $exeHash){throw 'MSI did not embed this native launcher'}
$installer=New-Object -ComObject WindowsInstaller.Installer
$db=$installer.OpenDatabase($msiPath,0)
$v=$db.OpenView('SELECT * FROM Registry');[void]$v.Execute()
$owned=@()
while($r=$v.Fetch()){
  $key=$r.StringData(3)
  if($key -match '^Software\\Classes\\savage2(?:\\|$)'){throw 'This package would take the existing game protocol'}
  if($r.StringData(6) -eq 'Savage2WebJoin'){
    if($key -ne 'Software\Classes\savage2-launcher' -and $key -ne 'Software\Classes\savage2-launcher\shell\open\command'){throw 'Unexpected registration ownership'}
    $owned+=($key+'|'+$r.StringData(4)+'|'+$r.StringData(5))
  }
}
$expected='"[INSTALLDIR]Savage 2 Launcher.exe" "%1"'
if($owned.Count -ne 3 -or ('Software\Classes\savage2-launcher\shell\open\command||'+$expected) -notin $owned -or 'Software\Classes\savage2-launcher|URL Protocol|' -notin $owned){throw 'Missing argv-safe launcher URI command'}
$v=$db.OpenView('SELECT * FROM FeatureComponents');[void]$v.Execute();$included=$false
while($r=$v.Fetch()){if($r.StringData(2) -eq 'Savage2WebJoin'){$included=$true}}
if(!$included){throw 'Missing main feature association'}
$v=$db.OpenView('SELECT * FROM InstallExecuteSequence');[void]$v.Execute();$actions=@()
while($r=$v.Fetch()){$actions+=$r.StringData(1)}
foreach($action in 'RemoveExistingProducts','RemoveRegistryValues','WriteRegistryValues'){if($action -notin $actions){throw "Missing $action"}}
[ordered]@{msi=$msiPath;msiSHA256=(Get-FileHash -LiteralPath $msiPath).Hash;nativePayloadSHA256=$exeHash;launchPath=$file.Name;command=$expected;component=$component.Guid;installed=$false;launched=$false}|ConvertTo-Json
