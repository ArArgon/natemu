# Create or edit a VM

Once you've [set up natemu](setup.md), open the VM editor from the source folder.

```sh
tools/workspace vm
```

Use the arrow keys and Enter to select a **New** option or an existing VM by name.

![Virtual Machines menu with Install from ISO highlighted above Import disk image, Debian 13 cloud image and Blank vm.toml.](../images/vm-menu.png)

Select a device on the left to edit its settings on the right. **Save** writes the
configuration. **Save and start** also boots the VM.

![The VM editor showing memory and CPU settings for a new Linux VM.](../images/vm-editor.png)

## Create a VM

### Install from an ISO

Choose **New: Install from ISO**, select the operating system under **Template** and name the VM.
Under **CD/DVD**, select your 64-bit PC installer, then choose **Save and start**.

![Windows 7 template with CD/DVD selected and the Choose button beside ISO image.](../images/vm-iso.png)

Continue with [Windows 10](uefi-and-installers.md#windows-10), [Windows 7](uefi-and-installers.md#windows-7)
or [Debian and Fedora](uefi-and-installers.md#debian-and-fedora). If the wizard asks for firmware,
[set up UEFI](uefi-and-installers.md#uefi-firmware).

### Import a disk

Choose **New: Import disk image**, select the matching template, then open **Hard disk** and choose
a raw or qcow2 disk that boots through [UEFI](uefi-and-installers.md#uefi-firmware).
Check **Import mode** before starting the VM.

**The default, Use in place, writes to your original disk image.** To try a VM while preserving the
original, choose **Linked clone (overlay)**. Changes go into a separate file. Keep the original in
place and unchanged. Choose **Full clone** to work on a copy instead.

![The Hard disk panel with the Import mode menu open and Linked clone (overlay) highlighted.](../images/disk-import.png)

### Download a Debian cloud image

Choose **New: Debian 13 cloud image** and then **Save and start**. The wizard downloads the
image on first use. If it asks for `e2fsprogs`, install it so natemu can read the kernel from
the image. With **Display** set to **None**, Debian asks you to choose a language, keyboard,
time zone and password in Terminal.

For SSH access, run `apt update`, `apt install openssh-server` and `adduser guest` as root in
Debian. Set a password for the new account. From a second Mac terminal, use `ssh -p 2222 guest@127.0.0.1`. The Debian preset forwards
Mac port 2222 to guest port 22. Give each running VM a [different Mac port](running.md#reaching-the-guest-from-the-mac).

### Start with a blank configuration

Choose **New: Blank vm.toml** to create a [configuration file](configuration.md) from scratch.
Set the boot device before starting the VM.

## Enable 3D graphics

Open **3D graphics** on the left. If the editor says **Not built**, finish
[workspace setup](setup.md#change-workspace-settings) first.

![The Windows 7 3D graphics panel showing DXMT, Attach driver CD and a prompt to build the missing backend.](../images/vm-graphics.png)

- **Linux** — Enable **Vulkan (Venus)** and leave **Vulkan backend** on **Automatic**.
  See [Linux graphics](graphics.md) for guest requirements.
- **Windows** — Use only [trusted guests and apps](windows-3d.md). For DXMT or D3DMetal, enable
  **Direct3D (Neptune)**, choose a backend and select **Neptune driver** under **Attach driver CD**.
  For Venera (Windows 10 only), select **Venera driver** under **Attach driver CD** (which enables
  **Vulkan (Venus)**). Start the VM and [install the driver](windows-3d.md#installing-the-driver).
  The `virtio-win.iso` network driver is separate.

## Stop and restart

Shut down from the guest as usual. Closing the [viewer](viewer.md) leaves the VM running.
To force a stop from the interactive console, press **Ctrl-A**, then **x**. Ctrl-C goes to the guest.

With the default workspace, these commands work from any directory on your Mac.

```sh
~/natemu-workspace/bin/natemu-run --list
~/natemu-workspace/bin/natemu-run desktop
```

Replace `desktop` with the name you chose. If a display and control socket are enabled,
`natemu-run` opens a viewer. Add `--no-viewer` to skip the window. See [Running a VM](running.md)
if the guest seems stuck.

## Change settings

- **For one VM**, run `tools/workspace vm` and select its name, or edit `vms/<name>/vm.toml`
  in the workspace. The editor preserves comments and settings you leave alone.
- **For one launch**, add `--set` to the launch command. For example,
  `~/natemu-workspace/bin/natemu-run desktop --set machine.ram=8G` gives the VM named
  `desktop` 8 GiB of memory for this run.
- **For all VMs**, see [workspace settings](setup.md#change-workspace-settings) for shared files
  and optional features.

The [VM configuration reference](configuration.md) covers storage, networking, input, sound and
other settings. Paths in `vm.toml` are relative to that file. Paths passed with `--set` are relative
to your current directory. natemu reads settings from the file and command line.

## Create a VM from the command line

From the source folder, choose one command and substitute your own image paths.

```sh
tools/workspace vm iso desktop --iso ~/Downloads/installer.iso --disk-size 40G
tools/workspace vm disk trial --disk ~/Downloads/linux.qcow2 --disk-mode overlay
tools/workspace vm debian
tools/workspace vm template custom
```

Start a VM with `~/natemu-workspace/bin/natemu-run NAME`, replacing `NAME` with the VM name.
The template only creates a starter `vm.toml`. Fill in its boot settings before starting it.
Use `tools/workspace vm iso --help` or `tools/workspace vm disk --help` for the full set of options.
