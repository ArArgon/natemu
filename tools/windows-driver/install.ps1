# install.ps1 [-Yes]: natemu's 3D graphics driver for Windows 10 (64 bit), from this disc.
# First run: checks, asks, turns on test signing and one registry value, restarts, then goes on by itself after the next sign-in.
param([switch]$Yes, [switch]$Resumed, [switch]$Elevated)
$ErrorActionPreference = 'Stop'
$me = $MyInvocation.MyCommand.Path; $src = Join-Path (Split-Path $me) 'driver'
# not ProgramData: a user without administrator rights could make the folder there first, and swap files in it before they are signed
$work = Join-Path ([Environment]::GetFolderPath('ProgramFiles')) 'natemu-3d'; $task = 'natemu 3D driver setup'; $subject = 'CN=natemu 3D driver (made on this PC)'
$gfx = 'HKLM:\SYSTEM\CurrentControlSet\Control\GraphicsDrivers'

# the role, not the group's name: Windows translates that
$admin = ([Security.Principal.WindowsPrincipal][Security.Principal.WindowsIdentity]::GetCurrent()).IsInRole([Security.Principal.WindowsBuiltInRole]::Administrator)
if (-not $admin) {
    if ($Elevated) { Write-Host 'Windows did not give this administrator rights. Nothing was changed.'; if (-not $Yes) { Read-Host 'Press Enter to close' }; exit 1 }
    $a = "-NoProfile -ExecutionPolicy Bypass -File `"$me`" -Elevated"; if ($Yes) { $a += ' -Yes' }
    Start-Process powershell.exe -Verb RunAs -ArgumentList $a; exit
}
New-Item -ItemType Directory -Force $work | Out-Null
Start-Transcript -Append "$work\install.log" | Out-Null
function Done($code, $text) { Write-Host $text; Stop-Transcript | Out-Null; if (-not $Yes) { Read-Host 'Press Enter to close' }; exit $code }
function Native { $c = $args[0]; $r = $args[1..($args.Count - 1)]; $o = & $c $r 2>&1 | Out-String; Write-Host "$c $r -> $LASTEXITCODE`n$o"; return $LASTEXITCODE }
function Certificates($stores) { foreach ($s in $stores) { Get-ChildItem "Cert:\LocalMachine\$s" | Where-Object { $_.Subject -eq $subject } } }
function Sign($file) { $r = Set-AuthenticodeSignature "$pkg\$file" $cert -HashAlgorithm SHA256; Write-Host "$file signature: $($r.Status)"; if ($r.Status -ne 'Valid') { throw "$file could not be signed: $($r.StatusMessage)" } }
function Restart { Write-Host 'Windows restarts now.'; Stop-Transcript | Out-Null; & shutdown.exe /r /t 5; exit 0 }

try {
    Unregister-ScheduledTask -TaskName $task -Confirm:$false -ErrorAction SilentlyContinue
    $v = [Environment]::OSVersion.Version
    if ($v.Build -lt 16299 -or $v.Build -ge 22000 -or -not [Environment]::Is64BitOperatingSystem) { Done 1 "This driver is for Windows 10, 64 bit, version 1709 or newer; this is build $($v.Build)." }
    $sb = $false; try { $sb = Confirm-SecureBootUEFI } catch { }      # throws where the firmware has no Secure Boot
    if ($sb) { Done 1 'Secure Boot is on. Windows then refuses this driver. Turn Secure Boot off in the firmware settings and run this again.' }

    # what the running Windows was started with, not what bcdedit is set to for the next start
    $testing = (Get-ItemProperty 'HKLM:\SYSTEM\CurrentControlSet\Control').SystemStartOptions -match 'TESTSIGNING'
    $value = (Get-ItemProperty $gfx -ErrorAction SilentlyContinue).DisablePagingContextGpuVa -eq 1
    Write-Host "build $($v.Build), test signing $testing, registry value $value, resumed $Resumed"
    if (-not $testing -or -not $value) {
        if ($Resumed) { Done 1 'Test signing is still off after the restart. No driver was installed.' }
        if (-not $Yes) {
            Write-Host "`nnatemu's 3D graphics driver for Windows 10`n"
            Write-Host "WARNING: this lowers the security of this Windows. Microsoft has not signed the driver, so Windows`nis put into its test-signing mode, in which it also loads other drivers that Microsoft has not signed."
            Write-Host "`nSave your work first: Windows restarts now, and once more after you sign in again.`n"
            if ((Read-Host 'Go on? (y/n)') -notmatch '^y') { Done 1 'Nothing was changed.' }
        }
        if ((Native bcdedit.exe /set testsigning on) -ne 0) { Done 1 'Test signing could not be turned on.' }
        # before the driver goes in: without it Windows ended on its Recovery screen
        New-ItemProperty $gfx -Name DisablePagingContextGpuVa -PropertyType DWord -Value 1 -Force | Out-Null
        $act = New-ScheduledTaskAction -Execute powershell.exe -Argument ("-NoProfile -ExecutionPolicy Bypass -File `"$me`" -Resumed" + $(if ($Yes) { ' -Yes' }))
        $who = [Security.Principal.WindowsIdentity]::GetCurrent().Name
        Register-ScheduledTask -TaskName $task -Action $act -Trigger (New-ScheduledTaskTrigger -AtLogOn -User $who) `
            -Principal (New-ScheduledTaskPrincipal -UserId $who -LogonType Interactive -RunLevel Highest) `
            -Settings (New-ScheduledTaskSettingsSet -AllowStartIfOnBatteries -DontStopIfGoingOnBatteries) | Out-Null
        Restart
    }

    $new = (Select-String -Path "$src\viogpu3d.inf" -Pattern '^DriverVer.*,([\d.]+)').Matches[0].Groups[1].Value
    if (-not $Yes -and -not $Resumed) {
        Write-Host "`nThis installs version $new of natemu's 3D graphics driver.`nSave your work first: Windows restarts afterwards.`n"
        if ((Read-Host 'Go on? (y/n)') -notmatch '^y') { Done 1 'Nothing was changed.' }
    }
    Write-Host "Installing version $new. The screen may go black for a moment."

    # a copy that can be signed (the disc cannot be written)
    # of the files the INF names: a copy of the disc's folder can hold others (the helper programs write a log where they are started)
    $inf = [IO.File]::ReadAllText("$src\viogpu3d.inf")
    $files = @('viogpu3d.inf') + @([regex]::Matches([regex]::Match($inf, '(?s)\[SourceDisksFiles\](.*?)\n\[').Groups[1].Value, '(?m)^([^\s;=]+)\s*=') | ForEach-Object { $_.Groups[1].Value })
    $pkg = "$work\driver"; Remove-Item -Recurse -Force $pkg -ErrorAction SilentlyContinue; New-Item -ItemType Directory $pkg | Out-Null
    $files | ForEach-Object { Copy-Item "$src\$_" $pkg }
    Get-ChildItem $pkg | ForEach-Object { $_.IsReadOnly = $false }
    $cert = $null; $e = $null
    try {
        try {
            $cert = New-SelfSignedCertificate -Type CodeSigningCert -Subject $subject -CertStoreLocation Cert:\LocalMachine\My -HashAlgorithm SHA256 -NotAfter (Get-Date).AddYears(20)
            foreach ($s in 'Root', 'TrustedPublisher') {
                $t = New-Object Security.Cryptography.X509Certificates.X509Store $s, 'LocalMachine'; $t.Open('ReadWrite')
                $t.Add((New-Object Security.Cryptography.X509Certificates.X509Certificate2 @(, $cert.RawData))); $t.Close()
            }
            $files | Where-Object { $_ -notlike '*.inf' } | ForEach-Object { Sign $_ }
            New-FileCatalog -Path $pkg -CatalogFilePath "$work\viogpu3d.cat" -CatalogVersion 2.0 | Out-Null
            Move-Item -Force "$work\viogpu3d.cat" "$pkg\viogpu3d.cat"; Sign 'viogpu3d.cat'
        } finally { Certificates My | ForEach-Object { Remove-Item $_.PSPath -DeleteKey } }      # and the key of a run that was cut off: nothing else can be signed with them
        $e = Native pnputil.exe /add-driver "$pkg\viogpu3d.inf" /install
    } finally {
        # Trusted stays only what signed the driver Windows has now. pnputil also says 0 when it keeps the package of the same version. (CA: Windows itself puts a copy there.)
        $keep = @(Get-CimInstance Win32_SystemDriver -Filter "Name='VioGpu3D'" | ForEach-Object { (Get-AuthenticodeSignature $_.PathName).SignerCertificate.Thumbprint })
        if ($e -eq 3010) { $keep += $cert.Thumbprint }      # the new driver comes with the restart
        Certificates Root, TrustedPublisher, CA | Where-Object { $_.Thumbprint -notin $keep } | ForEach-Object { Remove-Item $_.PSPath }
    }
    if ($e -notin 0, 3010, 259) { Done 1 "Windows refused the driver (pnputil $e). See $work\install.log." }
    if ($e -eq 259) { Done 0 'Windows kept the driver it has: it is this version or a newer one.' }
    Restart
} catch { Write-Host ($_ | Out-String); Done 1 "The setup failed. See $work\install.log." }
