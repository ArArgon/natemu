# windows7\install.ps1 [-Yes]: natemu's 3D graphics driver for 64-bit Windows 7 SP1. What ..\install.ps1 does on Windows 10, with what Windows 7 has:
# PowerShell 2, which can neither make a certificate nor a catalog. Signatures are SHA-1: a plain SP1 knows no other for drivers.
param([switch]$Yes, [switch]$Resumed, [switch]$Elevated)
$ErrorActionPreference = 'Stop'
$me = $MyInvocation.MyCommand.Path; $src = Join-Path (Split-Path $me) 'driver'
# not ProgramData: a user without administrator rights could make the folder there first, and swap files in it before they are signed
$work = Join-Path $env:ProgramFiles 'natemu-3d'; $pkg = "$work\driver"; $task = 'natemu 3D driver setup'; $subject = 'CN=natemu 3D driver (made on this PC)'
$provider = 'Microsoft Enhanced RSA and AES Cryptographic Provider'; $keyname = 'natemu-3d'

$admin = ([Security.Principal.WindowsPrincipal][Security.Principal.WindowsIdentity]::GetCurrent()).IsInRole([Security.Principal.WindowsBuiltInRole]::Administrator)
if (-not $admin) {
    if ($Elevated) { Write-Host 'Windows did not give this administrator rights. Nothing was changed.'; if (-not $Yes) { Read-Host 'Press Enter to close' }; exit 1 }
    $a = "-NoProfile -ExecutionPolicy Bypass -File `"$me`" -Elevated"; if ($Yes) { $a += ' -Yes' }
    Start-Process powershell.exe -Verb RunAs -ArgumentList $a; exit
}
New-Item -ItemType Directory -Force $work | Out-Null
Start-Transcript -Append "$work\install.log" | Out-Null
function Done($code, $text) { Write-Host $text; Stop-Transcript | Out-Null; if (-not $Yes) { Read-Host 'Press Enter to close' }; exit $code }
function Native($line) { $o = & cmd.exe /c "$line 2>&1" | Out-String; $e = $LASTEXITCODE; Write-Host "$line -> $e`n$o"; return $e }
function Store($name) { $s = New-Object Security.Cryptography.X509Certificates.X509Store $name, 'LocalMachine'; $s.Open('ReadWrite'); return $s }
function RemoveCertificates($stores, $keep) {
    foreach ($n in $stores) { $s = Store $n; foreach ($c in @($s.Certificates)) { if ($c.Subject -eq $subject -and $keep -notcontains $c.Thumbprint) { $s.Remove($c) } }; $s.Close() }
}
function OpenKey {      # the signing key, or nothing
    $p = New-Object Security.Cryptography.CspParameters 24, $provider, $keyname; $p.KeyNumber = 2; $p.Flags = 'UseMachineKeyStore, UseExistingKey'
    try { return New-Object Security.Cryptography.RSACryptoServiceProvider $p } catch { return $null }
}
function DeleteKey {
    $k = OpenKey; if ($k) { $k.PersistKeyInCsp = $false; $k.Clear() }
    if (OpenKey) { throw 'The signing key could not be deleted.' }
    RemoveCertificates 'My' @()
}
function NewCertificate {
    $o = @{}; foreach ($n in 'CX509PrivateKey', 'CX500DistinguishedName', 'CObjectId', 'CObjectIds', 'CX509ExtensionEnhancedKeyUsage', 'CX509CertificateRequestCertificate', 'CX509Enrollment') { $o[$n] = New-Object -ComObject "X509Enrollment.$n.1" }
    $k = $o.CX509PrivateKey; $k.ProviderName = $provider; $k.ProviderType = 24; $k.ContainerName = $keyname; $k.KeySpec = 2; $k.Length = 2048; $k.MachineContext = $true; $k.ExportPolicy = 0; $k.Create()
    $o.CX500DistinguishedName.Encode($subject, 0)
    $o.CObjectId.InitializeFromValue('1.3.6.1.5.5.7.3.3'); $o.CObjectIds.Add($o.CObjectId); $o.CX509ExtensionEnhancedKeyUsage.InitializeEncode($o.CObjectIds)     # signs programs, nothing else
    $r = $o.CX509CertificateRequestCertificate; $r.InitializeFromPrivateKey(2, $k, ''); $r.Subject = $o.CX500DistinguishedName; $r.Issuer = $r.Subject
    $r.NotBefore = (Get-Date).AddDays(-1); $r.NotAfter = (Get-Date).AddYears(20); $r.X509Extensions.Add($o.CX509ExtensionEnhancedKeyUsage); $r.Encode()
    $e = $o.CX509Enrollment; $e.InitializeFromRequest($r); $e.InstallResponse(2, $e.CreateRequest(1), 1, '')
    $s = Store 'My'; $c = @($s.Certificates | Where-Object { $_.Subject -eq $subject })[0]; $s.Close(); return $c
}
# The functions of Windows behind Microsoft's signtool and makecat; PowerShell 2's own Set-AuthenticodeSignature signs nothing here ("The parameter is incorrect").
Add-Type -Namespace natemu -Name Win -UsingNamespace System.Collections.Generic -MemberDefinition @'
[DllImport("mssign32")] static extern int SignerSign(long[] subject, long[] cert, long[] signature, IntPtr provider, IntPtr time, IntPtr request, IntPtr sip);
public static int Sign(string file, IntPtr cert) {      // the structures of a 64-bit Windows, eight bytes an entry
    List<GCHandle> pins = new List<GCHandle>(); IntPtr name = Marshal.StringToHGlobalUni(file);
    Converter<object, long> at = delegate(object o) { GCHandle h = GCHandle.Alloc(o, GCHandleType.Pinned); pins.Add(h); return h.AddrOfPinnedObject().ToInt64(); };
    long fileInfo = at(new long[] { 24, name.ToInt64(), 0 }), store = at(new long[] { 32, cert.ToInt64(), 2, 0 });
    int r = SignerSign(new long[] { 32, at(new int[1]), 1, fileInfo }, new long[] { 24 | 2L << 32, store, 0 }, new long[] { 40 | 0x8004L << 32, 0, 0, 0, 0 }, IntPtr.Zero, IntPtr.Zero, IntPtr.Zero, IntPtr.Zero);
    foreach (GCHandle h in pins) h.Free();
    Marshal.FreeHGlobal(name); return r;
}
[DllImport("wintrust", CharSet = CharSet.Unicode)] static extern IntPtr CryptCATCDFOpen(string file, IntPtr errors);
[DllImport("wintrust")] static extern bool CryptCATCDFClose(IntPtr cdf);
[DllImport("wintrust")] static extern IntPtr CryptCATCDFEnumCatAttributes(IntPtr cdf, IntPtr last, IntPtr errors);
[DllImport("wintrust")] static extern IntPtr CryptCATCDFEnumMembersByCDFTagEx(IntPtr cdf, IntPtr last, IntPtr errors, ref IntPtr member, bool goOn, IntPtr reserved);
public static int Catalog(string list) {
    IntPtr cdf = CryptCATCDFOpen(list, IntPtr.Zero), at = IntPtr.Zero, member = IntPtr.Zero; int n = 0;
    if (cdf == IntPtr.Zero) return -1;
    while ((at = CryptCATCDFEnumCatAttributes(cdf, at, IntPtr.Zero)) != IntPtr.Zero) { }
    while ((at = CryptCATCDFEnumMembersByCDFTagEx(cdf, at, IntPtr.Zero, ref member, true, IntPtr.Zero)) != IntPtr.Zero) if (member != IntPtr.Zero) n++;
    return CryptCATCDFClose(cdf) ? n : -2;
}
'@
function Sign($file) {
    $r = [natemu.Win]::Sign("$pkg\$file", $cert.Handle); $s = Get-AuthenticodeSignature "$pkg\$file"; Write-Host ("$file signature: 0x{0:x8} $($s.Status)" -f $r)
    if ($r -ne 0 -or $s.Status -ne 'Valid') { throw "$file could not be signed: $($s.StatusMessage)" }
}
function NewCatalog($files) {
    $list = "[CatalogHeader]", "Name=$pkg\viogpu3d.cat", "PublicVersion=0x1", "EncodingType=0x00010001", "CATATTR1=0x10010001:OSAttr:2:6.1", "[CatalogFiles]"
    $list += $files | ForEach-Object { "<HASH>$_=$pkg\$_" }
    [IO.File]::WriteAllLines("$work\viogpu3d.cdf", $list, [Text.Encoding]::ASCII)
    $n = [natemu.Win]::Catalog("$work\viogpu3d.cdf"); Write-Host "catalog: $n files"
    if ($n -ne @($files).Count) { throw "The catalog could not be made ($n)." }
}
function Restart { Write-Host 'Windows restarts now.'; Stop-Transcript | Out-Null; & shutdown.exe /r /t 5; exit 0 }

try {
    & cmd.exe /c "schtasks.exe /delete /tn `"$task`" /f >nul 2>&1"
    $v = [Environment]::OSVersion.Version
    if ($v.Build -ne 7601 -or [IntPtr]::Size -ne 8) { Done 1 "This driver is for Windows 7, 64 bit, with Service Pack 1; this is build $($v.Build)." }
    foreach ($d in 'System32', 'SysWOW64') {
        if (-not (Test-Path "$env:SystemRoot\$d\ucrtbase.dll")) { Done 1 "Microsoft's update KB2999226 (Universal C Runtime) is missing in this Windows. Install it and run this again. Nothing was changed." }
    }

    # what the running Windows was started with, not what bcdedit is set to for the next start
    $testing = (Get-ItemProperty 'HKLM:\SYSTEM\CurrentControlSet\Control').SystemStartOptions -match 'TESTSIGNING'
    Write-Host "build $($v.Build), test signing $testing, resumed $Resumed"
    if (-not $testing) {
        if ($Resumed) { Done 1 'Test signing is still off after the restart. No driver was installed.' }
        if (-not $Yes) {
            Write-Host "`nnatemu's 3D graphics driver for Windows 7`n"
            Write-Host "WARNING: this lowers the security of this Windows. Microsoft has not signed the driver, so Windows`nis put into its test-signing mode, in which it also loads other drivers that Microsoft has not signed."
            Write-Host "`nSave your work first: Windows restarts now, and once more after you sign in again.`n"
            if ((Read-Host 'Go on? (y/n)') -notmatch '^y') { Done 1 'Nothing was changed.' }
        }
        if ((Native 'bcdedit.exe /set testsigning on') -ne 0) { Done 1 'Test signing could not be turned on.' }
        $run = "powershell.exe -NoProfile -ExecutionPolicy Bypass -File \`"$me\`" -Resumed" + $(if ($Yes) { ' -Yes' })
        if ((Native "schtasks.exe /create /f /tn `"$task`" /sc onlogon /rl highest /it /ru `"$([Security.Principal.WindowsIdentity]::GetCurrent().Name)`" /tr `"$run`"") -ne 0) { Done 1 'After the restart, run this again: it could not be set to go on by itself.' }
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
    if (Test-Path $pkg) { Remove-Item -Recurse -Force $pkg }; New-Item -ItemType Directory $pkg | Out-Null
    $files | ForEach-Object { Copy-Item "$src\$_" $pkg }
    Get-ChildItem $pkg | ForEach-Object { $_.IsReadOnly = $false }
    $cert = $null; $done = $false
    try {
        try {
            DeleteKey       # of a run that was cut off
            $cert = NewCertificate
            foreach ($n in 'Root', 'TrustedPublisher') { $s = Store $n; $s.Add((New-Object Security.Cryptography.X509Certificates.X509Certificate2 @(, $cert.RawData))); $s.Close() }
            $files | Where-Object { $_ -notlike '*.inf' } | ForEach-Object { Sign $_ }
            NewCatalog $files; Sign 'viogpu3d.cat'
        } finally { DeleteKey }
        $e = Native "pnputil.exe -i -a `"$pkg\viogpu3d.inf`""
        $have = @(Get-WmiObject Win32_PnPSignedDriver | Where-Object { $_.DeviceID -like 'PCI\VEN_1AF4&DEV_1050*' } | ForEach-Object { $_.DriverVersion })
        Write-Host "the display adapter's driver is now version $have"; $done = $have -contains $new
    } finally {
        # Trusted stays only what signed the driver Windows has now.
        $keep = @(Get-WmiObject Win32_SystemDriver -Filter "Name='VioGpu3D'" | ForEach-Object { (Get-AuthenticodeSignature $_.PathName).SignerCertificate.Thumbprint })
        if ($done) { $keep += $cert.Thumbprint }
        RemoveCertificates ('Root', 'TrustedPublisher', 'CA') $keep
    }
    if (-not $done) { Done 1 "Windows did not take the driver (pnputil $e). See $work\install.log." }
    Restart
} catch { Write-Host ($_ | Out-String); Done 1 "The setup failed. See $work\install.log." }
