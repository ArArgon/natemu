# 3D graphics in Windows 10

With this driver, programs in a Windows 10 guest draw on the Mac's GPU: games, browsers and anything else that uses Direct3D. It is
experimental. This page is about the part inside Windows: a disc with a driver and an installer, which is built on your Mac.

Before you start:

- It is for 64-bit Windows 10, version 1709 or newer. It was tried on Windows 10 LTSC (build 19044) only.
- **It lowers the security of that Windows.** Microsoft has not signed the driver, so Windows must be put into its test-signing mode, in
  which it loads drivers that Microsoft has not signed. "Test Mode" then stands in the corner of the desktop.
- Shut Windows down and copy its disk file first. If something goes wrong, the copy is the way back.
- With the DXMT backend, Direct3D 10 and 11 programs work. Direct3D 9 programs stop working in that Windows, also those that ran
  slowly without the driver. Direct3D 12 programs do not work.

## Building the disc

You need two packages from Microsoft, whose licences you accept by using them. Open each page and choose "Download package":

- [Microsoft.Windows.WDK.x64 10.0.26100.6584](https://www.nuget.org/packages/Microsoft.Windows.WDK.x64/10.0.26100.6584) (111 MB)
- [Microsoft.Windows.SDK.CPP 10.0.26100.6584](https://www.nuget.org/packages/Microsoft.Windows.SDK.CPP/10.0.26100.6584) (160 MB)

and the compiler, about 1.5 GB:

```sh
brew install llvm@22 lld@22
```

Then, in natemu's folder, with the paths of the two files:

```sh
tools/windows-driver/build.py microsoft.windows.wdk.x64.10.0.26100.6584.nupkg \
    microsoft.windows.sdk.cpp.10.0.26100.6584.nupkg natemu-neptune.iso
```

It downloads the driver's source and takes about a minute. If something is missing or damaged, it says what and where to get it.

## Installing

1. Give the disc to the VM, in its file, and start it:

   ```toml
   [[disk]]
   id = "driver"
   bus = "sata"
   path = "natemu-neptune.iso"
   media = "cdrom"
   readonly = true
   ```

2. In Windows, open the disc "NATEMU3D" in the Explorer and double-click `install`. Agree when Windows asks for permission.
3. The installer says what it is about to do and asks. Save your work, type `y` and
   press Enter. Windows restarts.
4. Sign in. The installer goes on by itself, and Windows restarts once more.

Afterwards the Device Manager shows "VirtIO GPU 3D (natemu, Neptune)" under "Display adapters", and Windows changes its resolution when you change
the size of the viewer's window.

**Updating:** put the new disc in the old one's place, start Windows and run `install` again. It names the new version and asks;
Windows restarts once.

## If it does not work

- What the installer did is in `C:\ProgramData\natemu-3d\install.log`.
- "Secure Boot is on": turn it off in the firmware's settings and run the installer again.
- The Device Manager shows an error at the display adapter: run the installer of a freshly built disc. If that does not help, go back to the
  copy of the disk.
- To leave test-signing mode, uninstall the display adapter in the Device Manager with "Delete the driver software for this device" ticked,
  run `bcdedit /set testsigning off` in a Command Prompt opened as administrator, and restart. Nobody has tried this yet.
