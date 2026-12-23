param([Parameter(Mandatory)][string]$Candidate,[Parameter(Mandatory)][string]$NativeExe)
$ErrorActionPreference='Stop'
if($env:GITHUB_ACTIONS -ne 'true' -or $env:RUNNER_ENVIRONMENT -ne 'github-hosted' -or $env:RUNNER_OS -ne 'Windows' -or $env:GITHUB_REPOSITORY -ne 'agbowley/Savage2-Launcher' -or $env:GITHUB_REF -ne 'refs/heads/review/website-join-ci-20261223'){throw 'Disposable allowlisted GitHub-hosted Windows runner required'}
if(![Environment]::Is64BitProcess){throw '64-bit registry view required'}
$wi=New-Object -ComObject WindowsInstaller.Installer
function MsiProp($file,$name) {
 $db=$wi.OpenDatabase($file,0);$view=$db.OpenView("SELECT Value FROM Property WHERE Property = '$name'");[void]$view.Execute();$r=$view.Fetch();if(!$r){throw 'Missing MSI property'};$v=$r.StringData(1);[void]$view.Close();return [string]$v
}
function State($code){return [int]$wi.GetType().InvokeMember('ProductState','GetProperty',$null,$wi,@($code))}
function Tx([string[]]$Arguments) {
 $p=Start-Process -FilePath "$env:SystemRoot\System32\msiexec.exe" -ArgumentList $Arguments -WindowStyle Hidden -PassThru -Wait
 return $p.ExitCode
}
function ReadClass($key,$name=''){
 $k=[Microsoft.Win32.Registry]::ClassesRoot.OpenSubKey($key);if(!$k){return $null};try{return $k.GetValue($name,$null)}finally{$k.Close()}
}
$base=Join-Path ([IO.Path]::GetFullPath($env:RUNNER_TEMP)) 's2-join-installed-acceptance'
if(Test-Path -LiteralPath $base){throw 'Fixture path must be fresh'}
[void][IO.Directory]::CreateDirectory($base)
$dest=Join-Path $base 'Launcher With Spaces';$exe=Join-Path $dest 'Savage 2 Launcher.exe';$old=Join-Path $base 'public-1.2.9.msi'
$new=(Resolve-Path -LiteralPath $Candidate).Path;$built=(Resolve-Path -LiteralPath $NativeExe).Path;$nativeHash=(Get-FileHash -LiteralPath $built).Hash
$oldHash='2E511E4D398AC427C4D4AB4A428C996104A90FD3B296CE6ABFD349833CBC5DF5'
Invoke-WebRequest -Uri 'https://github.com/agbowley/Savage2-Launcher/releases/download/v1.2.9/Savage.2.Launcher_1.2.9_x64_en-US.msi' -OutFile $old
if((Get-FileHash -LiteralPath $old).Hash -ne $oldHash){throw 'Public v1.2.9 MSI digest mismatch'}
$oldCode=MsiProp $old 'ProductCode';$newCode=MsiProp $new 'ProductCode'
if((MsiProp $new 'ProductVersion') -notmatch '^1\.2\.10(?:\.0)?$' -or (MsiProp $old 'ProductVersion') -notmatch '^1\.2\.9(?:\.0)?$' -or (MsiProp $new 'UpgradeCode') -ne (MsiProp $old 'UpgradeCode') -or $oldCode -eq $newCode){throw 'Unexpected package identities or upgrade path'}
if((State $oldCode) -eq 5 -or (State $newCode) -eq 5 -or (ReadClass 'savage2-launcher') -or (ReadClass 'savage2-launcher\shell\open\command')){throw 'Runner already owns a tested product or protocol'}
$legacy=ReadClass 'savage2\shell\open\command'
$report=[ordered]@{priorPublicDigestVerified=$true;oldInstalled=$false;upgraded=$false;shellDispatch=$false;warmSingleInstance=$false;signInMessageObserved=$false;reinstall=$false;cleanUninstall=$false}
$ruleGroup="S2JoinInstalled-$env:GITHUB_RUN_ID-$env:GITHUB_RUN_ATTEMPT"
function ReadyWebViews {
 $roots=@((Join-Path ([Environment]::GetFolderPath('ProgramFilesX86')) 'Microsoft\EdgeWebView\Application'),"$env:ProgramFiles\Microsoft\EdgeWebView\Application","$env:LOCALAPPDATA\Microsoft\EdgeWebView\Application")
 @($roots|Where-Object {Test-Path -LiteralPath $_}|ForEach-Object {Get-ChildItem -LiteralPath $_ -Recurse -File -Filter 'msedgewebview2.exe' -ErrorAction Stop}|Select-Object -ExpandProperty FullName -Unique)
}
function StopFixture {
 @(Get-CimInstance Win32_Process -Filter "Name = 'Savage 2 Launcher.exe'"|Where-Object {$_.ExecutablePath -eq $exe})|ForEach-Object {Stop-Process -Id ([int]$_.ProcessId) -Force -ErrorAction SilentlyContinue}
}
function InstallMsi($f){return Tx @('/i',('"{0}"' -f $f),'/qn','/norestart',('INSTALLDIR="{0}"' -f $dest))}
function CheckOwnership {
 if((ReadClass 'savage2-launcher\shell\open\command') -cne ('"{0}" "%1"' -f $exe) -or $null -eq (ReadClass 'savage2-launcher' 'URL Protocol') -or (ReadClass 'savage2\shell\open\command') -ne $legacy){throw 'Unexpected URL ownership, argv quoting or legacy scheme change'}
 if((Get-FileHash -LiteralPath $exe).Hash -ne $nativeHash){throw 'Installed payload differs from QA native executable'}
}
function RemoveOwned($p) {if((State $p) -eq 5){$v=Tx @('/x',$p,'/qn','/norestart');if($v -ne 0){throw "Fixture MSI uninstall exit $v"}}}
try {
 $views=@(ReadyWebViews);if(!$views.Count){throw 'Installed WebView2 runtime required before running any MSI'}
 $fw=@(Get-NetFirewallProfile -PolicyStore ActiveStore);if(!$fw.Count -or @($fw|Where-Object {!$_.Enabled}).Count){throw 'All firewall profiles must enforce the process-specific outbound block'}
 # No changes to the host-wide outbound policy or CI runner connectivity.
 $apps=@($exe)+$views;foreach($app in $apps){New-NetFirewallRule -DisplayName "$ruleGroup guard $([IO.Path]::GetFileName($app))" -Group $ruleGroup -Direction Outbound -Action Block -Program $app -Profile Any -Enabled True |Out-Null}
 $active=@(Get-NetFirewallRule -PolicyStore ActiveStore -Group $ruleGroup |Where-Object {$_.Enabled -eq 'True' -and $_.Action -eq 'Block' -and $_.Direction -eq 'Outbound'})
 if($active.Count -ne $apps.Count){throw 'No verified per-process egress isolation'}
 $env:WEBVIEW2_ADDITIONAL_BROWSER_ARGUMENTS='--disable-background-networking --force-renderer-accessibility'
 $env:WEBVIEW2_USER_DATA_FOLDER=Join-Path $base 'fresh-webview'
 $oldResult=InstallMsi $old;if($oldResult -ne 0 -or (State $oldCode) -ne 5 -or !(Test-Path -LiteralPath $exe) -or (ReadClass 'savage2-launcher\shell\open\command')){throw "Fresh v1.2.9/ownership failed: MSI $oldResult"}
 $report.oldInstalled=$true
 $upgrade=InstallMsi $new;if($upgrade -ne 0 -or (State $newCode) -ne 5 -or (State $oldCode) -eq 5){throw "Upgrade did not replace the v1.2.9 product: MSI $upgrade"}
 CheckOwnership;$report.upgraded=$true
 $url='savage2-launcher://join/'+[guid]::NewGuid().ToString('N')
 $ps=[Diagnostics.ProcessStartInfo]::new($url);$ps.UseShellExecute=$true
 $first=[Diagnostics.Process]::Start($ps)
 $live=$null;for($i=0;$i -lt 40 -and !$live;$i++){Start-Sleep -Milliseconds 400;$live=@(Get-CimInstance Win32_Process -Filter "Name = 'Savage 2 Launcher.exe'"|Where-Object {$_.ExecutablePath -eq $exe -and $_.CommandLine.Contains($url)})|Select-Object -First 1}
 if(!$live){throw 'Native OS URL activation of the exact installed executable/URI was not observed'}
 $report.shellDispatch=$true;$firstId=[int]$live.ProcessId
 $window=$null
 for($i=0;$i -lt 36 -and !$window;$i++){ $p=Get-Process -Id $firstId -ErrorAction SilentlyContinue;if($p -and $p.MainWindowHandle -ne 0){$window=$p.MainWindowHandle};if(!$window){Start-Sleep -Milliseconds 500}}
 $report['windowObserved']=($null -ne $window)
 if($window){try{
  Add-Type -AssemblyName UIAutomationClient,UIAutomationTypes
  $tree=[Windows.Automation.AutomationElement]::FromHandle($window);$cond=[Windows.Automation.PropertyCondition]::new([Windows.Automation.AutomationElement]::NameProperty,'Sign in to the launcher with your website account, then choose Join on the website again.')
  for($i=0;$i -lt 10 -and !$report.signInMessageObserved;$i++){if($tree.FindFirst([Windows.Automation.TreeScope]::Descendants,$cond)){$report.signInMessageObserved=$true}else{Start-Sleep -Milliseconds 500}}
 }catch{Write-Host 'UI Automation could not attest the signed-out message (not counted).'}}
 $ps2=[Diagnostics.ProcessStartInfo]::new('savage2-launcher://join/'+[guid]::NewGuid().ToString('N'));$ps2.UseShellExecute=$true;$second=[Diagnostics.Process]::Start($ps2)
 if(!$second -or $second.Id -eq $firstId -or !$second.WaitForExit(15000)){throw 'No verifiable secondary OS dispatch/exit'}
 Start-Sleep -Milliseconds 500
 $still=@(Get-CimInstance Win32_Process -Filter "Name = 'Savage 2 Launcher.exe'"|Where-Object {$_.ExecutablePath -eq $exe})
 if($still.Count -ne 1 -or [int]$still[0].ProcessId -ne $firstId){throw 'Warm activation did not preserve one original launcher'}
 $report.warmSingleInstance=$true
 StopFixture;Start-Sleep -Milliseconds 700
 $down=InstallMsi $old;$report['oldInstallerReturnOnDowngrade']=$down
 if($down -eq 0){if((State $oldCode) -ne 5 -or (State $newCode) -eq 5 -or (ReadClass 'savage2-launcher\shell\open\command') -or (ReadClass 'savage2\shell\open\command') -ne $legacy){throw 'Downgrade left stale handler or product'};RemoveOwned $oldCode;$report['downgrade']='allowed, own handler removed'}
 else {if((State $newCode) -ne 5 -or (State $oldCode) -eq 5){throw 'Refused downgrade did not preserve the candidate'};CheckOwnership;RemoveOwned $newCode;$report['downgrade']='refused, candidate preserved'}
 if((ReadClass 'savage2-launcher\shell\open\command') -or (Test-Path -LiteralPath $exe)){throw 'Rollback/uninstall left protocol or native payload'}
 if((InstallMsi $new) -ne 0){throw 'Fresh candidate MSI install failed'};CheckOwnership;$report.reinstall=$true
 RemoveOwned $newCode;if((ReadClass 'savage2-launcher\shell\open\command') -or (Test-Path -LiteralPath $exe) -or (ReadClass 'savage2\shell\open\command') -ne $legacy){throw 'Fresh uninstall failed to clean only its own registration'}
 $report.cleanUninstall=$true
}finally{
 StopFixture
 try{RemoveOwned $newCode;RemoveOwned $oldCode}finally{if(Get-NetFirewallRule -Group $ruleGroup -ErrorAction SilentlyContinue){Remove-NetFirewallRule -Group $ruleGroup};$report|ConvertTo-Json -Compress|Write-Host}
}