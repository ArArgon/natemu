# The Windows 3D drivers for Neptune and Venera

Neptune carries Direct3D calls from Windows to a Mac-side library (DXMT or D3DMetal). Inside Windows it needs a display driver.
`tools/windows-driver/build.py` builds ours and an installer onto a disc image, on the user's Mac: Microsoft's packages may not be
passed on, so there is no ready-made one. [The guide](../guide/windows-3d.md) is for the user of the disc.

**The disc** (`lib/windows/natemu-neptune.iso` in a workspace, about 3 MB):

| File | From |
|---|---|
| `driver/viogpu3d.sys` | kernel driver, our fork of viogpu-wddm |
| `driver/neptune_umd.dll`, `neptune_umd_x86.dll` | Direct3D driver for 64-bit and 32-bit programs, our fork of Mesa (`src/virtio/neptune`) |
| `driver/vgpusrv.exe`, `viogpuap.exe` | a service and its helper: Windows follows the size of the viewer's window |
| `driver/viogpu3d.inf` | the fork's template, filled in by `build.py` |
| `install.cmd`, `install.ps1` | the installer |
| `windows7/` | the driver for 64-bit Windows 7 SP1 and its installer: [below](#windows-7) |
| `licenses/` | the licence texts of the forks, and the copyright notices of the Mesa files that were compiled |

Both backends use this one driver. It and the renderer on the Mac are a pair: the protocol between them has no version check that
catches every change, so their pins move together. Neptune's Vulkan driver is left out of the package.

The other disc, `natemu-venera.iso`, has [Venera's driver](#venera).

## Building it

`tools/windows-driver/pins.toml` holds the revision, the date, the commits and the SHA-512 of the two packages. The build unpacks from
the packages only what it reads, fetches the three commits, compiles with LLVM's `clang-cl` and `lld-link` (on PATH, or Homebrew's `llvm` and `lld`) in Visual C++'s mode, and
replaces the disc only when everything has passed. The same inputs give the same driver files.

Microsoft's two packages lack what belongs to Visual Studio, so the user-mode parts take it from this folder:

- `include/`: `vcruntime.h` and its few companions, which Microsoft's C headers ask for, and as much of `std::wstring` and `std::list` as
  the two helper programs use;
- `imports.txt`: which Windows DLL has which function. The build makes import libraries from it (Microsoft's are in two more packages);
  the C library is Windows' own `ucrtbase.dll`, and the compiler's helper functions come from `ntdll.dll`;
- `runtime.cpp`: the entry points, thread-local data, and `new` and `delete`.

A function missing from `imports.txt` stops the link with its name. The interface identifiers of Microsoft's
`dxguid.lib` are made from the headers.

Experiment with revision 9 (December 27, 2026, M2 Max, copies of Windows 10 build 19044, discs built by `tools/workspace build` from the packages
as Microsoft publishes them): installed as the guide says; of the 36 small Direct3D and Vulkan programs of a test panel (from the Venera project)
21 pass with DXMT, all 21 for Direct3D 11, and after changing only `backend` in `vm.toml` 32 with D3DMetal. The panel's two Vulkan tests fail
with both. 32-bit programs, which crashed as they ended with D3DMetal up to revision 8, end normally: a function that Windows calls at the end of
a thread has to be `WINAPI`, which the compiler now checks.

**Still open:** when the driver is replaced while Windows runs, programs that use the old one can crash, the desktop's `dwm.exe` among them. They
read a ring in memory that went away with the adapter (`npt_ring_wait_space`, seen once with revision 8; revision 9 has the same code). The
installer restarts Windows seconds later.

In the 32-bit driver, one stub that several slots of the driver's function tables share (`tritonStubVoid`) has the wrong argument size for some of
them, so a call there would leave the stack wrong. No known program reaches those slots.

**Versions.** The version is `100.7.<revision>.1`, the same in the INF and in `viogpu3d.sys`: `dxgkrnl` leaves the device off (code 31, status
0xC0000182) if they differ, although the package installs without complaint. The build refuses a mismatch. Among drivers of the same rank Windows
takes the newest date, then the highest version, and virtio-win's plain display driver has our rank. So a change to the driver's own files or to
the pinned sources raises the revision; a change only to the installer does not. The date never goes back, and the build refuses a date that is
not after virtio-win's.

**Paths.** No file on the disc may contain a folder of the Mac it was built on; the build looks for them and refuses.

## The installer

It checks for 64-bit Windows 10 (build 16299 to 21999) and for Secure Boot being off, asks, turns on test signing, sets
`GraphicsDrivers\DisablePagingContextGpuVa` = 1 and restarts Windows. A task at the next sign-in goes on: it makes a certificate, trusts it,
signs the files and a catalog with it, deletes its private key whether that went well or not, installs with `pnputil` and restarts. With both
settings in place it goes straight to the second part, which is the update.

Normally one certificate of ours stays trusted: the one that signed the driver Windows uses afterwards. That is not always the new one: for a
package of a version it has, `pnputil` reports success and Windows keeps its own. When Windows takes the new driver only with the restart
(`pnputil` says 3010), the old certificate stays trusted beside the new one until the installer runs again. A key that an interrupted run left
behind goes with the next run.

It signs a copy of the files in `C:\Program Files\natemu-3d`, where its log `install.log` also is. Only the files that the INF names are copied: when
the disc's folder was copied to a disk, others can be in it, such as `vgpusvp.log`, which the two helper programs write into the folder they are started from. Only administrators can write there. In
`C:\ProgramData` any user can make the folder first, keep it, and swap a file before it is signed and loaded into the kernel. Whether it has
administrator rights is asked by role, because Windows translates the name of the Administrators group.

The registry value has to be there before the driver: without it Windows 10 ended on its Recovery screen (one run, December 26, 2026;
the stop code was not read).

**Two settings are left out** that the fork's template writes for the whole of Windows. Both date from the first draft of the
driver (July 2023), which could neither preempt nor recover:

- `GraphicsDrivers\TdrDebugMode` = 1: Windows ignores every graphics time-out, so a hung driver is never reset. Microsoft documents it for
  driver development only and says that users should not set it.
- `GraphicsDrivers\Scheduler\EnablePreemption` = 0: Windows' scheduler does not ask the driver to give way. Also a debugging setting.

The driver has since learned both: it answers a preemption at the next packet boundary, recovers from a reset, and lets no packet wait
longer than 1.2 s for the host, inside Windows' limit of 2 s. An update does not remove the values from a Windows that has them.

Experiments on Windows 10 build 19044 with DXMT (December 27, 2026, M2 Max) showed no difference. The Direct3D tests gave the same results
with the values and without them. So did single GPU jobs of growing length, three runs each way in one guest: jobs of up to 2 s finished, and
macOS ended all ten longer ones in every run ("Impacting Interactivity" in the host's log). Windows logged no graphics time-out. In one
earlier run with the values, jobs of up to 4.5 s went through; it did not happen again. As macOS ends long jobs first, these runs do not show
what Windows would do with a job that really hangs. The Windows program is not told that its job was ended: it reads old or partial results.

## Venera

Venera's drivers turn Direct3D into Vulkan inside Windows (DXVK for 10 and 11, vkd3d-proton for 12; 9 goes through Windows' own Direct3D 12 layer) and send it through Venus, as Linux guests do. On the Mac it needs
nothing of its own, only `[display.acceleration.venus]`. `build.py --venera SETUP.exe` makes its disc, `lib/windows/natemu-venera.iso` (22 MB):

| File in `driver` | From |
|---|---|
| `venera.wim` | the driver package, cut unchanged out of the installer that Venera released; `pins.toml` has its SHA-256 and the place of the package in it |
| `natemu_d3d12.dll`, `natemu_d3d12_32.dll` | `venera12.cpp` |
| `DriverVer.txt` | the date and version for the INF |

**The user supplies the installer.** Venera is MIT, but the vkd3d-proton in it is LGPL, and natemu passes neither on.

**`venera12.cpp`** stands before Venera's Direct3D 12 driver. That one offers a single version of the driver interface, 0092, which Windows 10 does not know, so
Direct3D 12, and 9 on top of it, did not start. The DLL offers 0075 too and translates the one structure that differs, the description of a resource.

**The installer** is the same `install.ps1`; it knows the disc by `venera.wim`. It has Windows unpack the image, changes the INF (Windows 10 from build 19041, natemu's
display adapter, the DLL before `venera_d3d12.dll`, date and name) and then signs and installs as for Neptune. Before that it removes the other disc's driver, because
Windows would keep the one with the newer date.

**Versions.** The version stays Venera's, which its `viogpu3d.sys` carries, so a change to what is on the disc raises the `date` under `[venera]` in `pins.toml`.

Its INF is otherwise Venera's own. So it writes `TdrDebugMode` = 1 for the whole of Windows, which natemu's INF for Windows 10 [leaves out](#the-installer).

Experiment with Venera v0.2.5 (December 27, 2026, M2 Max, a copy of Windows 10 build 19044, virglrenderer 64f55855 and Mesa bafecf22): installed from the disc with one
"y" and two restarts; 34 of the test panel's 36 programs pass, all of those for Direct3D 9, 11 and 12. The two Vulkan window tests fail because
Windows has no `vulkan-1.dll`. Then Neptune's disc went over it: the installer removed Venera's driver and its
certificate, and with DXMT the panel gave the usual 21. On another copy Venera's disc went over Neptune's the same day: the panel gave 34 of 36, and Heaven in Direct3D 11 drew for about five minutes.

An earlier experiment found that Unigine Heaven in Direct3D 11 crashes Mesa on the Mac: its blend equations read a fourth component of a second blend colour that has three.
The two-line fix is in the Mesa natemu builds (7d04a3c8).

## Windows 7

`install.cmd` asks `ver` and runs `windows7/install.ps1` on version 6.1. The folder has a driver of its own, with the same version number:

| File in `windows7/driver` | From |
|---|---|
| `viogpu3d.sys`, `vgpusrv.exe`, `viogpuap.exe` | branch `windows7` of our fork viogpu-wddm: Venera v0.2.5's kernel driver and helpers (MIT and BSD), changed for WDDM 1.1 |
| `npt7umd.dll`, `npt7umd_x86.dll` | the disc's own `neptune_umd` DLLs; the build only changes the two DLL names they ask for calls that Windows 7 lacks to `npt7.dll` |
| `npt7.dll`, `npt7_x86.dll` | `npt7/npt7.c` on the same branch: what Windows 7 loads as its Direct3D driver |
| `viogpu3d.inf` | `tools/windows-driver/windows7/viogpu3d.inf` |

`npt7.dll` stands between Windows 7 and Neptune's driver. It provides `WaitOnAddress`, translates Neptune's private kernel calls to this kernel
driver's, offers the Direct3D 10.x interface that Aero's compositor asks for, and presents.

**Presenting is a copy through the processor**, because Windows 7 lets only the owner of a shared surface lock it: the picture is read back, put into a named piece
of shared memory, and uploaded by the compositor. **That memory is open to every program of the same Windows session**, also to a browser's
sandboxed processes, which have to reach it: another program in the session can read, and change, what a Direct3D window shows.

**The start code of the kernel driver** comes from Microsoft's `BufferOverflowK`. The library the Windows 10 driver uses, `bufferoverflowfastfailk`,
leaves a value to the loader of Windows 8 and later and stops Windows 7 as the driver loads.

**The installer** does the same as the other, with what Windows 7 has. PowerShell 2 can make neither a certificate nor a catalog, and its
`Set-AuthenticodeSignature` failed for every file on the tested Windows ("The parameter is incorrect"). So the certificate comes from Windows' enrolment objects,
and signatures and catalog from the functions behind Microsoft's `signtool` and `makecat`. Signatures are SHA-1, which Windows 7 takes for drivers without
an update. The key has a fixed name, so that a later run finds and deletes one that an interrupted run left behind, and the run fails if the key is still there.
`pnputil` reported failure (259) on both tested installations although Windows had taken the driver, so the installer asks for the version of the adapter's driver instead.
Without `ucrtbase.dll` it names Microsoft's update KB2999226 and changes nothing.

The INF writes two settings for the whole of Windows: `Force10OnWDDM1_0` = 1, because Windows rates the driver WDDM 1.0 and would otherwise want a
Direct3D 9 driver for Aero; and `TdrDebugMode` = 1, as in the trial this comes from: Windows then never resets a graphics chip that hangs.
Interrupts are line interrupts: with message interrupts Windows 7 stopped at "Starting Windows".

Experiment with revision 10 (December 27, 2026, M2 Max, one fresh copy of an updated Windows 7 SP1, DXMT): installed from the disc with one "y" and two restarts;
the trial's small Direct3D 11 test passes in 64-bit and 32-bit, off screen; Unigine Heaven 4.0 (32-bit, Direct3D 11, 960x600, a window under Aero) ran its whole
benchmark at 35.9 frames a second with the right picture, one run with other work on the Mac; Windows followed two changes of the window's size under Aero.
Not tested: a Windows 7 without later updates, an update over an installed driver, D3DMetal, full screen, long sessions. There is no Direct3D 9 driver, and none for Windows Vista.

## Direct3D 9

It goes through Windows' own Direct3D 12 layer to our driver. DXMT offers no Direct3D 12, so with it Direct3D 9 programs fail,
also those that ran on Windows' software renderer before. With D3DMetal they work
but are slow: in an experiment with Unigine Heaven on an M4, about half of Direct3D 11's speed or less. The cause is not known yet.
