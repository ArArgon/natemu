# Set up natemu

Run the wizard once on an Apple Silicon Mac with macOS 15 or later. It checks the tools
your choices require, then builds and signs natemu. All your [VMs](vms.md) share that build.

## Open the wizard

To open the wizard, you need Git, Python 3.9 or later and `uv`. If you're missing Git or Python,
run `xcode-select --install` to get Apple's Command Line Tools. If you don't have `uv`, install it
with [Homebrew](https://brew.sh/) (`brew install uv`). You can also [skip the wizard](#without-the-wizard).

In Terminal, get the source and open the wizard. If you already have the source, run just the
last command from your checkout.

```sh
git clone https://github.com/ArArgon/natemu.git ~/natemu
cd ~/natemu
tools/workspace init
```

## Build your workspace

Keep the default **Workspace folder** (`~/natemu-workspace`) or choose a folder with room for
your VM disks. A Linux desktop works with both boxes unchecked. For Windows or GPU acceleration,
select the [features you want](#change-workspace-settings). You can add them later.

![Workspace Setup with the default folder, optional features and the Requirements list above Check again and Build.](../images/workspace-setup.png)

1. Under **Requirements**, start with **For natemu**. Run any suggested install commands
   in another Terminal window, then choose **Check again**. **For some VMs** lists tools you
   can defer until you create a VM that needs them.
2. Choose **Build**. If an optional feature is missing a dependency, the wizard tells you
   which feature it skipped.
3. When Terminal says **natemu is ready**, run `tools/workspace vm` to [create your first VM](vms.md).

## Change workspace settings

Run `tools/workspace config` from the source folder. Use **Tab** to move between fields
and **Space** to toggle a checkbox. The requirements change with your selections.

| If you want… | Choose… | What you'll need |
| --- | --- | --- |
| Windows networking | **Enable Windows guests** | [virtio-win.iso](https://fedorapeople.org/groups/virt/virtio-win/direct-downloads/stable-virtio/virtio-win.iso) contains the network driver. Select it under **Windows**. |
| [Linux 3D](graphics.md#turning-it-on) | **Enable 3D graphics** | Python 3.11+. macOS 15 uses MoltenVK. On macOS 26+, KosmicKrisp also needs a Linux build step, usually via Apple's `container`. |
| Windows Direct3D | **Both boxes**, then **DXMT**, **D3DMetal** or **Venera** | macOS 26+ and the [driver files below](#windows-graphics-files). Choose several if you want to switch between them. |

Choose **Save** and accept the offer to build the new components. Then [enable 3D in the VM](vms.md#enable-3d-graphics)
that needs it. You can inspect the saved settings with `tools/workspace config --show`.

### Windows graphics files

**Use Direct3D only with trusted guests and apps.** Read the [security warnings](windows-3d.md)
before enabling it. Choose **DXMT** for Windows 7 SP1 or for Direct3D 10 and 11 on Windows 10.
Choose **D3DMetal** or **Venera** (Windows 10 only) if you also need Direct3D 9 or 12.

![Workspace Settings with both Direct3D backends selected and the WDK, SDK and Game Porting Toolkit download fields visible.](../images/workspace-files.png)

Your Mac builds a Windows driver CD. For **any backend**, choose **Download package** on
each Microsoft page below and give the wizard the two unopened `.nupkg` files. Both must be
version `10.0.26100.6584`.

- [Windows Driver Kit (WDK)](https://www.nuget.org/packages/Microsoft.Windows.WDK.x64/10.0.26100.6584)
  supplies the headers and libraries for the Windows kernel driver.
- [Windows SDK](https://www.nuget.org/packages/Microsoft.Windows.SDK.CPP/10.0.26100.6584)
  supplies Windows, Direct3D and C runtime headers.

The wizard checks for LLVM and LLD to compile and link the driver. **DXMT** also needs LLVM 15.
**D3DMetal** needs [Apple’s Game Porting Toolkit (GPTK) 3.0](https://developer.apple.com/games/game-porting-toolkit/)
and Rosetta to run its Intel code. Select `Game_Porting_Toolkit_3.0.dmg` without opening it.
The wizard opens the image, presents the license and copies the framework if you accept.
**Venera** needs `venera-setup-0.2.5.193.c71bd5d.exe` from
[Venera’s release page](https://github.com/Aleksanaa/Venera/releases/tag/v0.2.5), also left unopened.

Wait for the workspace to confirm it copied your files before deleting the downloads.
After the build, [install the driver in Windows](windows-3d.md#installing-the-driver).

### Switch workspaces

Run `tools/workspace path` to see which workspace is active. Use `tools/workspace path DIR` to
switch to another existing workspace, or add `--path DIR` to a single command.

## Update natemu

From a clean checkout, run `tools/workspace update` to pull the current branch and rebuild in
the active workspace. Use `tools/workspace update --rev REV` to switch to a particular branch,
tag or commit. To rebuild local edits without pulling, run `tools/workspace build`.

## Without the wizard

From the source folder, run `tools/workspace check`. It lists missing tools and how to get them
without installing anything. Install the items under **For natemu**. You can skip `uv`.

```sh
tools/workspace init ~/natemu-workspace --no-guide
```

This builds natemu with the default settings. You can now [create a VM from the command line](vms.md#create-a-vm-from-the-command-line).
Use `tools/workspace config KEY=VALUE` to change a workspace setting later, for example
`tools/workspace config graphics.enabled=true`.
