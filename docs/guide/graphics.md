# 3D graphics

With 3D on, programs in a Linux guest draw on the Mac's GPU: Vulkan programs, OpenGL programs, the desktop itself and
web pages in Chromium. Without it the guest's processors draw everything. 3D is new and off by default.

## Turning it on

Say yes to 3D graphics in `tools/workspace init`, or turn it on in a workspace you have:

```sh
tools/workspace config graphics.enabled=true
```

This saves the choice in the workspace's `workspace.toml` and offers to build the part that runs on the Mac, a folder of about 25 MB
(15 MB on macOS 15) in the workspace's `lib/renderer`; `natemu-run` tells natemu where it is. From then on `tools/workspace build` and
`tools/workspace update` look after it: they build it again when something it is made from has changed, such as its sources, the compiler
or the macOS SDK, and otherwise leave it alone. If that fails, the old one stays and the command ends with an error.

What it needs depends on the Mac. Once 3D is on, `tools/workspace check` lists it and says how to get what is missing:

- **macOS 26 or later:** what building natemu needs, Python 3.11 or later, and Linux for one step. Apple's `container` provides
  it:

  ```sh
  brew install container
  container system start      # the first time it asks to download a Linux kernel
  ```

  The first build takes less than 10 minutes on an M2 Max. While it runs, it uses up to 5 GB of memory and 4 GB of disk, of which
  less than 1 GB stays in caches. `container system stop` ends the service afterwards. If you have an x86-64 Linux machine with Docker
  that you reach over ssh, it can do the step instead; name it in `.natemu/config.toml`:

  ```toml
  [build]
  builder = "ssh:user@host"
  ```

- **macOS 15:** what building natemu needs and Python 3.11 or later. It takes a minute or two.

Turn on "Vulkan (Venus)" under 3D graphics in `tools/workspace vm`, for a new VM or one you have; the tool also offers to build the part above if it is not there. To
create a VM without the window, add `--3d` (`--3d=moltenvk` for that driver). In a VM's file it is:

```toml
[display]
device = "virtio-gpu"

[display.acceleration.venus]
enabled = true
```

`backend` in the same table chooses the Mac's Vulkan driver. The default, `"auto"`, is right for nearly everyone:

| `backend` | Driver |
|---|---|
| `"auto"` | KosmicKrisp on macOS 26 and later, MoltenVK on macOS 15 |
| `"kosmickrisp"` | KosmicKrisp; needs macOS 26 or later |
| `"moltenvk"` | MoltenVK, on any macOS; [some things are missing](#macos-15) |

natemu says at start what it uses:

```text
natemu: 3D: virglrenderer 64f55855 with KosmicKrisp (Mesa bafecf22) on macOS 26.1
```

If 3D was turned on with `enabled` directly under `[display.acceleration]`, natemu stops and shows the lines to write instead.

If something is missing or was built for another version of natemu, natemu does not start and says what to do. You can
leave 3D on for a guest that is not set up for it: Debian 13 as installed shows its desktop, drawn by the guest's
processors.

## Direct3D in Windows

With a second switch, programs in Windows 10 that use Direct3D draw on the Mac's GPU. This is experimental and needs macOS 26 or later,
the Neptune driver inside Windows, and a renderer built with the backend you choose. [3D graphics in Windows 10](windows-3d.md) goes through all
of it. **Use it only with a Windows and programs you trust:** a hostile program in that Windows could take over the program that draws on the Mac,
which runs as you. This is the switch in `vm.toml`:

```toml
[display.acceleration.neptune]
enabled = true
backend = "dxmt"
```

| `backend` | Direct3D | Needs |
|---|---|---|
| `"dxmt"` | 10 and 11 | |
| `"d3dmetal"` | 10, 11 and 12; 9 works but is slow | Rosetta, and Apple's Game Porting Toolkit 3.0, which you download |

`[display.acceleration.venus]` is not needed for it. Both may be on; a guest uses the one its driver knows. A change takes a restart of the VM.
If the backend was not built, natemu does not start and names the command that adds it.

Venera is another driver for Windows 10, for Direct3D 9 to 12. It draws through Vulkan, so it needs `[display.acceleration.venus]` and not Neptune:
[choosing and building](windows-3d.md#choosing-and-building).

## macOS 15

On macOS 15, 3D is limited. It uses MoltenVK, a community-maintained driver that lacks some features. The desktop,
Chromium and WebGL 1 work; some OpenGL programs and WebGL 2 do not. For the full experience use macOS 26 or newer, where
natemu can use KosmicKrisp.

With the MoltenVK version natemu uses, OpenGL stops at 3.2, and geometry shaders (`glxgears` has one) and custom border
colours are missing.

## Setting up a Debian guest

The guest needs Mesa, the graphics drivers of Linux, with its Venus driver (Vulkan) and its Zink driver (OpenGL on top of
Vulkan).

**1. A new enough Mesa.** Use 26.3.3 or later. A newer Debian, or another distribution, that already has it needs nothing from
this step. Debian 13 comes with 25.0.7, with which KDE's screen stays black once Zink
is on. Its backports have 26.1.6 (December 2026), with which programs can crash when they end and an OpenGL game sometimes hangs at
its start. Debian unstable has 26.3.3. In Debian 13, as root, this takes Mesa and the few libraries it needs (the C library is one
of them) from unstable and leaves every other package alone:

```sh
echo 'deb http://deb.debian.org/debian unstable main' > /etc/apt/sources.list.d/unstable.list
printf 'Package: *\nPin: release a=unstable\nPin-Priority: 100\n' > /etc/apt/preferences.d/unstable
apt update
apt install -t unstable mesa-vulkan-drivers libgl1-mesa-dri libegl-mesa0 libglx-mesa0 libgbm1
```

Take a copy of the disk first: going back to Debian 13's own C library is hard.

**2. OpenGL through Zink.** Add this line to `/etc/environment` and restart the guest:

```text
MESA_LOADER_DRIVER_OVERRIDE=zink
```

Without it Mesa looks for a driver natemu does not have and then draws OpenGL, the desktop included, on the guest's
processors. Vulkan programs do not need the line.

**3. Check it.** `eglinfo -B` (package `mesa-utils`) must name `zink Vulkan 1.4 (Virtio-GPU Venus (Apple ...))`; `llvmpipe`
means the processors draw. For Vulkan, `vulkaninfo --summary` (package `vulkan-tools`) lists `Virtio-GPU Venus`.

**32-bit programs** need the 32-bit drivers too: `dpkg --add-architecture i386`, `apt update`, then
install `mesa-vulkan-drivers:i386` and, for OpenGL, `libgl1-mesa-dri:i386` the same way. Their version must be the 64-bit ones'.

**A Vulkan game that freezes for seconds.** A game on a Wayland desktop can stop for about 5 seconds, again and again, while the
guest's processors have little to do (seen with Minecraft 26.4.1 on GNOME). Two threads of Mesa's Venus driver then wait for
each other (seen in 26.3.3). Start the game with `VN_PERF=no_async_present` in its environment. The freezes stop; the game may
draw fewer frames per second.

**A faster KDE.** KWin, KDE's window manager, works more than it needs to on this display. With this file, moving and resizing
windows is smoother and a game in a window gets more frames; video plays as before with less work. Create
`/etc/systemd/user/plasma-kwin_wayland.service.d/natemu.conf` and restart the guest:

```ini
[Service]
Environment=KWIN_DRM_DISABLE_TRIPLE_BUFFERING=1 MESA_GL_VERSION_OVERRIDE=3.2 MESA_EXTENSION_OVERRIDE=-GL_ARB_timer_query
```

## What works in a Linux guest

| Works | Does not |
|---|---|
| Vulkan programs, 64-bit and 32-bit | Chromium's WebGPU on the GPU |
| OpenGL programs, through Zink | Chromium's own Vulkan mode on Wayland |
| KDE Plasma and Weston | Decoding video on the Mac: the guest's processors do it, fast enough for 1080p |
| WebGL and WebGL 2 in Chromium | |
| Direct3D 9 and 11 through DXVK, tried with small tests only | |

On a Mac before macOS 26 the limits above come on top.

## Memory

GPU memory that guest programs use is the Mac's memory, on top of the guest's RAM. 3D by itself reserves 4 GiB of address
space, which costs nothing until it is used. A KDE desktop takes roughly 1 GB this way, and each program that draws adds to
it: a small game about 400 MB. A guest can hold 4096 pieces of GPU memory at a time; a program that asks for more is told
that memory ran out. Their number is limited, their size is not: a program in the guest that uses 3D can make the renderer
take any amount of the Mac's memory.
