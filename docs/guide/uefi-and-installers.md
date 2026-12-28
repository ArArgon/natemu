# Install Windows or Linux

Already have a bootable disk? [Import it](vms.md#import-a-disk) to skip installation.

For a fresh install, use a **64-bit PC ISO** marked **x64**, **x86-64** or **amd64**, even on an Apple Silicon Mac.

[Windows 10](#windows-10) · [Windows 7](#windows-7) · [Windows Vista](#windows-vista) · [Debian and Fedora](#debian-and-fedora) · [Troubleshooting](#troubleshooting)

## Start the installer

1. After [setting up natemu](setup.md), run `tools/workspace vm` in the source folder.
2. Choose **New: Install from ISO**. Pick **Windows 10**, **Windows 7** or **Linux** under
   **Template** and name the VM. [Vista has no preset](#windows-vista).
3. Open **CD/DVD → ISO image** and choose your installer. Check **Hard disk → Size**.
   The wizard creates an empty disk for you.
4. Choose **Save and start**. Click inside the VM window to send it keystrokes.
   Press **Control–Option** to release the mouse.

If the wizard asks for firmware, [set up UEFI](#uefi-firmware) and try again.
After setup, [remove the installer CD](#remove-the-installer) before moving or deleting the ISO.

## Windows 10

1. When **Press any key to boot from CD or DVD** appears, press **Enter**. You have a few seconds.
2. In Windows Setup, choose **Custom** and select the empty drive. The Windows template
   creates a 64 GB drive by default.
3. Windows restarts several times. **Let the DVD prompt pass** on each restart so setup continues from disk.
4. If Windows asks for a network, choose **I don't have internet**, then **Continue with limited setup**.
5. On the desktop, open the [virtio-win CD](#windows-networking) in File Explorer and run
   `virtio-win-guest-tools.exe` to get online.

Tested with Windows 10 Enterprise LTSC 2021. Windows 11 is untested.

## Windows 7

Installation was tested with a **Windows 7 SP1 x64** ISO. The Windows 7 template turns on **Boot → Legacy video**
and turns off **System → Hyper-V features**. Check both settings if you imported a disk.

![Windows 7 boot settings with UEFI firmware set to Automatic and Legacy video enabled.](../images/vm-boot.png)

1. Press **Enter** at the first DVD prompt. Choose **Custom** and install to the empty drive.
   On restart, let Windows boot from disk.
2. To get online, open **Device Manager → Other devices**. Right-click **Ethernet Controller**
   and choose **Update Driver Software → Browse my computer for driver software**.
3. Select the `NetKVM\w7\amd64` folder on the [virtio-win CD](#windows-networking).
   For Aero, follow the [Windows 7 graphics guide](windows-3d.md#windows-7).

## Windows Vista

64-bit Vista boots from an ISO or an installed disk. The wizard has no Vista template yet.
GPU acceleration is unavailable.

## Debian and Fedora

1. Choose the install option in the boot menu. If the countdown seems stuck, press **Enter**.
2. Select the empty virtual disk as the installation destination. If the installer asks where
   to put the bootloader, choose that same disk. The ISO is read-only.
3. Choose a desktop environment if you want a graphical login and the installer offers one.
   When installation finishes, [remove the installer](#remove-the-installer).

Tested with Debian 13 netinst and Fedora 45 Server.

## Remove the installer

Once installation finishes, shut down the guest. Run `tools/workspace vm`, select your VM,
then select the **CD/DVD** entry showing the installer filename. Choose **Remove**, then
**Save and start**. You should see your installed system boot from disk.

You can now move or delete the installer ISO (if left attached after the file is gone, the CD drive starts empty and natemu notes it in the terminal). Leave any driver CDs attached until you've used them.

## Windows networking

The **virtio-win CD** contains the network driver. If you selected
[virtio-win.iso](setup.md#change-workspace-settings) before creating the Windows VM, look for it
in the guest's CD drives.

If it's missing, shut down Windows. Open your VM in `tools/workspace vm`, choose **Add... → CD/DVD**
and select [virtio-win.iso](https://fedorapeople.org/groups/virt/virtio-win/direct-downloads/stable-virtio/virtio-win.iso)
as the **ISO image**. Choose **Save and start** and follow the driver steps for your version of Windows.

[Direct3D](windows-3d.md) uses a separate driver CD. The Windows templates also set **System → Hardware clock** to **Local time** (`machine.rtc = "localtime"`); for older VMs where Windows shows the wrong time zone, change that setting in `tools/workspace vm`.

## Troubleshooting

### UEFI firmware

UEFI is the software that starts the virtual PC. Leave **Boot → UEFI firmware** on **Automatic**.
If the wizard can't find firmware, run `brew install qemu` and reopen the wizard.
natemu uses the firmware that comes with QEMU.

Already have firmware? Choose **Single file** for `OVMF.fd` or **Code + variables** for
`OVMF_CODE.fd` and `OVMF_VARS.fd`. Secure Boot images are unsupported.

### The boot menu takes a long time

Press **Enter** to skip the countdown. With QEMU's firmware, a two-second timeout can take over
a minute. For normal countdowns, [build 24 MHz OVMF](configuration.md#booting-through-uefi).

### Windows shows “Start PXE”

You may have missed the DVD prompt. In Terminal, press **Ctrl-A**, then **x** to stop this boot.
Start the VM again, click inside its window and press **Enter** at the prompt.

### The installer starts over

[Remove the installer CD](#remove-the-installer) and boot again. Leave **Boot → NVRAM file**
set to `nvram.bin` so the VM remembers which disk to boot.
