# 3D graphics in Windows 10 and Windows 7

natemu can use the Mac's GPU for Direct3D in 64-bit Windows 10 (version 1709 or later;
version 2004 / build 19041 or later for Venera) and [Windows 7 SP1](#windows-7).
All three backends currently require macOS 26 or later.
The workspace builds the renderer for your Mac and a driver CD for Windows.
Install the driver once in each guest.

Windows 10 testing used LTSC build 19044. Before you enable Direct3D, consider both risks.

- **Windows must allow test-signed drivers.** Microsoft has not signed natemu's driver.
  The installer enables test-signing mode, which lowers guest security. “Test Mode” appears on the desktop.
- **Use Direct3D only with trusted guests and apps.** All three backends share a renderer with
  [known vulnerabilities](../roadmap.md#3d-in-windows-and-older-windows). Once Direct3D is enabled,
  a malicious guest could take control of that process and read or change files on your Mac.

## Choosing and building

Three backends can carry out Direct3D. `dxmt` and `d3dmetal` run on the Mac and share one Neptune driver CD in Windows.
`venera` uses the [Venera project](https://github.com/Aleksanaa/Venera) driver CD in Windows 10, turning Direct3D into Vulkan through Venus.
Choose one or more for the workspace; each VM uses one at a time:

| Choice | Direct3D in Windows 10 | You supply |
| --- | --- | --- |
| `dxmt` | 10 and 11 | Windows Driver Kit (WDK) and Windows SDK |
| `d3dmetal` | 9, 10, 11 and 12 | WDK, SDK, Apple’s Game Porting Toolkit 3.0 and Rosetta |
| `venera` | 9, 10, 11 and 12 (Windows 10 only; [known faults](#venera)) | WDK, SDK and Venera’s installer |

**For Direct3D 9, choose D3DMetal or Venera.** Windows 10 uses [D3D9On12](https://github.com/microsoft/D3D9On12)
to translate those calls to Direct3D 12 (which is [slow with D3DMetal](../design/windows-3d-driver.md#direct3d-9)).
DXMT lacks Direct3D 12, so installing the driver with DXMT can break Direct3D 9 apps that previously
used software rendering. For Windows 7 SP1, use DXMT for Direct3D 10 and 11.

Choose a driver in the [workspace settings](setup.md#change-workspace-settings) with `tools/workspace config`, or run the following commands.

```sh
tools/workspace config graphics.windows=dxmt            # or d3dmetal, or venera, or several: dxmt,d3dmetal
tools/workspace check
```

`check` lists what is missing and how to get it: a command to copy, or a link and the setting that takes the file's path. It installs
nothing. Microsoft's packages are [Microsoft.Windows.WDK.x64 10.0.26100.6584](https://www.nuget.org/packages/Microsoft.Windows.WDK.x64/10.0.26100.6584)
(111 MB) and [Microsoft.Windows.SDK.CPP 10.0.26100.6584](https://www.nuget.org/packages/Microsoft.Windows.SDK.CPP/10.0.26100.6584) (160 MB):
choose "Download package" on each page. They come under Microsoft's licence. For `d3dmetal`, download `Game_Porting_Toolkit_3.0.dmg` from
[Apple](https://developer.apple.com/games/game-porting-toolkit/) and leave it closed.
For `venera`, download `venera-setup-0.2.5.193.c71bd5d.exe` (24 MB) from [Venera's page](https://github.com/Aleksanaa/Venera/releases/tag/v0.2.5) and do not run it: the tool takes the
driver out of it. Give the files as you downloaded them, on the page or with:

```sh
tools/workspace config files.microsoft_wdk=PATH files.microsoft_sdk=PATH files.apple_toolkit=PATH files.venera=PATH
```

The tool copies them into the workspace's `resources/supplied`, and you can then delete the downloads. It opens Apple's disk image itself, shows
you Apple's licence in the terminal and asks whether you agree. If you do, it copies `D3DMetal.framework`, the one part that is needed, and
closes the image. If you do not, `d3dmetal` is left out and the rest is built. A version from 4.0 on is not supported: the tool tells you and
asks before it uses one. You can also give a `D3DMetal.framework` folder that you have already. Then:

```sh
tools/workspace build
```

This takes a few minutes the first time. Later builds make a part again only when something it is made from has changed, and no longer
need Microsoft's packages until then.

## The VM

For a new VM, `tools/workspace vm iso NAME --iso /path/to/windows.iso --os windows` writes one with the driver's disc and Direct3D turned on
([installing from an ISO](uefi-and-installers.md#windows-10)). `--direct3d` chooses when you have more than one.

For a VM that you have, open it in `tools/workspace vm`: under 3D graphics turn on "Direct3D (Neptune)" and choose
"Attach driver CD" at "Neptune driver". For `venera` choose it at "Venera driver" instead, which turns on "Vulkan (Venus)". Or write these lines in its `vm.toml`:

```toml
[[disk]]
id = "natemu3d"
path = "../../lib/windows/natemu-neptune.iso"
media = "cdrom"
readonly = true

[display.acceleration.neptune]
enabled = true
backend = "dxmt"              # or d3dmetal
```

To change between `dxmt` and `d3dmetal` later, change `backend` and start the VM again. Nothing changes inside Windows.

For `venera` the lines are these. Windows can have only one of the two drivers, so to change to or from `venera`, attach the other disc and run its
installer, which removes the driver that is there. Both directions were tried once each. The first start with the other disc, before
its installer ran, can stay black for about a minute: wait.

```toml
[[disk]]
id = "natemu3d"
path = "../../lib/windows/natemu-venera.iso"
media = "cdrom"
readonly = true

[display.acceleration.venus]
enabled = true
```

## Installing the driver

1. Shut Windows down and copy the VM's disk file. If something goes wrong, the copy is the way back.
2. Start the VM. In Windows, open the disc "NATEMU3D" in the Explorer and double-click `install`, the one of type "Windows Command Script".
   Agree when Windows asks for permission.
3. The installer says what it is about to do and asks. Save your work, type `y` and press Enter. Windows restarts.
4. Sign in. The installer goes on by itself, and Windows restarts once more.

Afterwards the Device Manager shows "VirtIO GPU 3D (natemu, Neptune)", or "(natemu, Venera)", under "Display adapters", and Windows changes its resolution when you change
the size of the viewer's window.

**Updating:** when `tools/workspace build` has made a new driver, it names the VMs that have the disc. Start each, close your programs and
run `install` again. It names the new version and asks; Windows restarts once. Close the programs first because some can crash while the driver
is replaced, just before the restart.

## Venera

natemu offers Venera's released driver as it is, with one addition: a small file that lets Direct3D 12, and Direct3D 9 on top of it, start in Windows 10.
What is known not to work:

- Vulkan programs in Windows cannot open a window: Windows lacks the Vulkan loader, which Venera does not bring.
- A 32-bit test program could not start Direct3D 9.
- It was slower than `dxmt` in Heaven at a large picture size.

## Windows 7

The disc of `dxmt` and the same steps serve 64-bit Windows 7 with Service Pack 1. In `vm.toml` it also needs the settings on
[the page about Windows guests](uefi-and-installers.md#windows-7), and `backend = "dxmt"`; `d3dmetal` was not tried.

- If the installer says that Microsoft's update KB2999226 is missing, install that update first, then run the installer again.
- For the see-through windows of Aero, right-click the desktop, choose "Personalize" and then the theme "Windows 7".
- **Other programs can see your Direct3D windows.** Any program that runs in the same Windows session can read, and change, the picture of a window drawn
  with Direct3D.
- Programs that use Direct3D 9 get no help from the Mac's GPU. Full screen was not tried.
- To remove the driver, go back to the copy of the VM's disk. The commands at the end of this page are for Windows 10.

## Known faults

In Direct3D through Neptune, as seen on Windows 10 with `dxmt`:

- A window with a 16-bit float format shows black.
- A program with an old-style (blt model) window that switches to full screen does not draw correctly: with a 2560x1440
  desktop, the screen showed the desktop.

## If it does not work

- What the installer did is in `C:\Program Files\natemu-3d\install.log`.
- "Secure Boot is on": turn it off in the firmware's settings and run the installer again.
- The Device Manager shows an error at the display adapter: run `tools/workspace build` and then the installer again. If that does not help, go back to the
  copy of the disk.
- To remove the driver from Windows 10 and leave test-signing mode, right-click the Start button, choose "Windows PowerShell (Admin)", run these three lines, and
  restart Windows. They remove every version of the driver, the certificate that Windows trusts it by, and the mode:

  ```powershell
  Get-WindowsDriver -Online | Where-Object ProviderName -in 'natemu', 'Venera project' | ForEach-Object { pnputil /delete-driver $_.Driver /uninstall /force }
  Get-ChildItem Cert:\LocalMachine -Recurse | Where-Object Subject -like 'CN=natemu 3D driver*' | Remove-Item
  bcdedit /set testsigning off
  ```
