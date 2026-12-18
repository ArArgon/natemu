# virtio tablet: absolute pointing without capture (design, December 18, 2026)

Status: built on branch `dd-tablet-gpu` ([the build plan](../plans/2026-12-18-virtio-tablet-plan.md) records the runs,
the Windows proof and the deviations); revised the same day after an independent review (accept with fixes). One of four parallel
desktop-device designs (virtio tablet, virtio-gpu 2D, HDA playback, 64-bit PCI window). The owner decided the device: a
virtio-input tablet (virtio 1.2 §5.8 "Input Device"), not a USB tablet and not VMware's backdoor port. PS/2 stays for
firmware and installers.

Evidence labels: **[code]** natemu's code, with file:line; **[spec]** OASIS virtio 1.2 cs01; **[src]** a guest driver's
source, read; **[inf]** inferred from read sources; **[hyp]** a hypothesis no run has shown yet.

## 1. Intent

Today the viewer must capture the Mac pointer, hide it and send relative motion, because the guest's only mouse is
PS/2 ([viewer guide](../../guide/viewer.md), "How it works"). The guest's acceleration then decides where its pointer
goes, and the user presses Control-Option to get the Mac pointer back. With a tablet the viewer sends where the
pointer is, the guest puts its pointer exactly there, and the Mac pointer moves in and out of the window freely.

- **Goals.** Linux (stock `virtio_input`) and Windows 10/11 (virtio-win `vioinput`) guests put their pointer where the
  Mac pointer is, with left, right and middle buttons and the wheel. It works at any viewer scale, with letterboxing,
  and after the guest changes resolution (Bochs mode set today, virtio-gpu resize later). The viewer stops capturing
  when the guest's tablet driver runs, and falls back to capture when it does not.
- **Non-goals.** A virtio keyboard (PS/2 keeps the keyboard); multitouch, pens, pressure; horizontal wheel and side
  buttons; several screens; an MMIO tablet; drawing the guest cursor on the Mac side (a virtio-gpu cursor matter).
- **Anti-goals.** No change to any existing launch (slots, lines, devices) unless the tablet is turned on. No second
  input stack: the tablet reuses the control API's input delivery. No GPL/LGPL code copied or adapted.

## 2. Current state

- **Control API input is relative and PS/2 only.** `InputEvent` has `key`, `pointer_motion {dx, dy}`, `button`,
  `scroll` [code] `crates/host/src/control/protocol.rs:55-60`. `send_input` needs the 8042 and answers -32001
  `{"device":"ps2"}` without it [code] `crates/host/src/control/mod.rs:692-700`; without PS/2 no input delivery is
  built at all [code] `control/mod.rs:142-145`. `query_status` reports `devices.ps2` and `devices.display` [code]
  `mod.rs:716-731`.
- **Delivery.** `control::ps2::Input` runs one thread per device (`control-keyboard`, `control-mouse`), queues one
  event at a time per client (a client's next event is queued only once the previous one is delivered), waits for the
  8042 to have room, and fails an event with -32003 after 5 s without progress [code]
  `crates/host/src/control/ps2.rs:34`, `:378-396`, `:399-424`, `:468-510`. Held keys and buttons are server-wide and
  released when a client leaves (`Held`) [code] `ps2.rs:209-288`. The server holds an `Irqs::busy` guard so an idle
  guest in HLT is not ended while a client may still send [code] `control/mod.rs:200`.
- **Notifications.** `display_changed` is sent to every client by one watcher thread that waits on the display's
  change counter, at most once per 50 ms, always ending with the latest state [code] `control/mod.rs:323-345`.
- **Viewer.** A left click captures the pointer (`CursorGrabMode::Locked`, cursor hidden) [code]
  `crates/viewer/src/app.rs:354-370`, `:503-509`; raw `DeviceEvent::MouseMotion` deltas become `pointer_motion`
  [code] `app.rs:539-553`; consecutive motions merge before sending [code] `app.rs:270-290`; one `send_input` is in
  flight at a time [code] `app.rs:194-246`. The picture is drawn scaled to fit, centred, by `picture::fit` [code]
  `crates/viewer/src/picture.rs:110-120`. The guide lists absolute pointing under "Not yet".
- **virtio model interface.** A `Model` gives device ID, features, `config()`, queues, PCI class, and handles requests
  [code] `crates/host/src/virtio/model.rs:58-90`. Device configuration is **read-only**: `config()` is "read-only to
  the guest" [code] `model.rs:65-66`; MMIO `read_config` refuses any write [code] `crates/host/src/virtio/mod.rs:781-791`;
  the PCI front end ignores writes to the device-config window [code] `crates/host/src/virtio/pci.rs:539-546` (test
  `device_config_writes_are_ignored`, `pci.rs:1269`). `config_generation` always reads 0 [code] `pci.rs:444`.
  virtio-input needs the driver to write `select` and `subsel` (§5.8.4).
- **Device-to-driver data.** `ModelPort::deliver` puts bytes into posted DeviceWrites buffers; on a message queue
  (`stream: false`) each call is one message written whole into one chain, and up to 64 messages / 64 KiB wait beyond
  posted buffers [code] `model.rs:27-33`, `:101-156`. A delivery rings the owner, which copies and interrupts [code]
  `model.rs:149-154`; that is how the console's socket backend reaches a halted guest [code]
  `crates/host/src/virtio/console.rs:1-13`. `on_ready` gives a model a doorbell when backlog room frees [code]
  `model.rs:157-167`. There is no all-or-nothing multi-message delivery.
- **PCI identity.** Device ID 1040H + virtio ID, revision 1, subsystem the virtio ID (kernel boot) or 40H + it
  (firmware boot, for OVMF) [code] `pci.rs:58-63`, `:299-313`. For input: 1052H, subsystem 0012H or 0052H.
- **Placement.** `machine.transport` has `disk`, `nic`, `rng`, `console` only [code] `crates/host/src/linux.rs:38-59`.
  INTx lines are assigned to the virtio and AHCI functions in slot order [code] `linux.rs:374-404`; then the test
  functions and the display are placed, each at the lowest free slot and without a line, so turning one on moves no
  other device [code] `linux.rs:405-430`. Consoles are wired as models [code] `linux.rs:1095-1104`.
- **qcow2 overlays.** Every disk, SATA included, opens through `DiskSpec::open` [code] `linux.rs:104-135`, `:1058`,
  which takes `backing`; only CD-ROM media refuse it [code] `crates/launch/src/config.rs:985-991`. A new overlay is
  created at first launch over a base opened read-only with a shared lock ([configuration](../../guide/configuration.md),
  Limits, "Overlays").
- **VMs outside the framework** start through `tools/vmlock.py shared|exclusive COMMAND`, which queues in the machine's
  one scheduler like any framework run ([testing](../../dev/testing.md), line 35; `tools/vmlock.py` docstring).

## 3. Approaches considered

**A. Which events the device advertises.**
1. *Absolute mouse* (QEMU's virtio-tablet layout): EV_ABS {ABS_X, ABS_Y} 0..32767, EV_KEY {BTN_LEFT, BTN_RIGHT,
   BTN_MIDDLE}, EV_REL {REL_WHEEL}. Windows `vioinput` turns ABS_X/Y plus any mouse button (and no REL_X/Y) into an
   absolute HID mouse, wheel included [src] `vioinput/sys/HidMouse.c`, `vioinput/sys/vioinput.h:34-36`
   (`EXPOSE_ABS_AXES_WITH_BUTTONS_AS_MOUSE`). systemd's `input_id` marks ABS_X/Y with a mouse button and no pen or
   finger tool as `ID_INPUT_MOUSE` (the "absolute mouse" branch) [src] `src/udev/udev-builtin-input_id.c`
   `test_pointers`.
2. *Touchscreen* (crosvm's single-touch: INPUT_PROP_DIRECT, BTN_TOUCH, no mouse buttons). Windows takes the
   Digitizer path (no wheel; right button only as a pen barrel) [src] `vioinput/sys/HidTablet.c`; Linux makes it a
   touchscreen, whose pointer moves only while touching [inf]. Hovering would not work.
3. *Pen tablet* (BTN_TOOL_PEN). Linux tablet-tool semantics with proximity events; nothing gained for a pointer.

**Pick 1.** It is the one layout both drivers turn into "a mouse that knows positions", and the one QEMU guests have
used for years. With exactly 0..32767 `vioinput` adds no Physical items: it copies min/max straight into a 16-bit HID
field [src] `HidMouse.c` (the `AbsInfo.max != MAXSHORT` test).

**B. One tablet, or tablet plus virtio keyboard.** A virtio keyboard adds a device and buys nothing: PS/2 already
types in firmware, installers and both OSes. **Pick: one tablet.**

**C. How the viewer hands over between capture and absolute.** 1. Automatic, from the tablet's liveness (the device
reached DRIVER_OK). 2. A user toggle. 3. Always capture, send positions anyway. **Pick 1**, with the rules of §4.4, so
the Windows installer, OVMF and a Linux without `virtio_input` keep today's behaviour with no setting.

**D. Coordinates on the wire.** Guest pixels need natemu to know the guest's mode, which a virtio-gpu guest may change
at any time; raw device units leak the device's range. **Pick: fractions of the picture, 0.0 to 1.0.** Neither natemu
nor the client needs the guest's mode, so a resize needs no new rule (the virtio-gpu design's §4.6 relies on exactly
this: positions are relative to the picture the viewer drew, never to the size it asked for).

**E. How a client learns the tablet came or went.** Poll `query_status`, or a notification. **Pick a notification**,
`tablet_changed`, on the `display_changed` pattern (a watcher on a change counter, sent to every client); liveness
changes rarely, so it costs nothing, and the viewer needs no timer.

## 4. The design

### 4.1 Device: `crates/host/src/virtio/input.rs` (new), a `Model`

- Device ID 18, no feature bits besides VERSION_1 (§5.8.1, §5.8.3) [spec]. Queues (§5.8.2): 0 `eventq` DeviceWrites,
  message queue (`stream: false`), size 64; 1 `statusq` DeviceReads, size 64, every request answered `Done(None)` and
  ignored (it carries LED feedback for keyboards; neither driver sends any for a device without EV_LED [inf]). PCI
  class 09H (input) subclass 80H (other), as QEMU's tablet.
- **Config space** (§5.8.4) [spec]: `select` u8, `subsel` u8, `size` u8, 5 reserved, then a 128-byte union; 136 bytes.
  The model keeps (select, subsel) under its own small mutex; `config()` renders the answer for the current pair;
  `reset()` sets both to 0. Answers:

  | select | subsel | size | payload |
  | --- | --- | --- | --- |
  | ID_NAME 01H | 0 | 20 | `natemu Virtio Tablet` (no NUL, §5.8.4) |
  | ID_SERIAL 02H | 0 | 7 | `tablet0` |
  | ID_DEVIDS 03H | 0 | 8 | bustype 0006H (BUS_VIRTUAL), vendor 0627H, product 0003H, version 0002H (QEMU's numbers, so guest hwdb entries match [hyp]) |
  | PROP_BITS 10H | 0 | 0 | none |
  | EV_BITS 11H | EV_KEY 01H | 35 | bits BTN_LEFT 110H, BTN_RIGHT 111H, BTN_MIDDLE 112H |
  | EV_BITS 11H | EV_REL 02H | 2 | bit REL_WHEEL 08H |
  | EV_BITS 11H | EV_ABS 03H | 1 | bits ABS_X 00H, ABS_Y 01H |
  | ABS_INFO 12H | ABS_X, ABS_Y | 20 | min 0, max 32767, fuzz 0, flat 0, res 0 |
  | anything else (EV_REP, EV_MSC, EV_LED, ...) | | 0 | zeros (§5.8.5.2: size 0 for an unsupported pair) |

  `size` is the bitmap's length up to its last set byte. EV_SYN is not advertised (Linux's input core sets it [inf]).
- **Transport change: writable device config, PCI only.** Add `Model::config_write(offset, bytes)`, default: ignore.
  The PCI DEVICE window passes a 1-, 2- or 4-byte write inside `config().len()` to it for `Profile::Model`; block and
  network keep ignoring writes (their test stays). Both drivers write `select` and `subsel` one byte each [src]
  `virtio_input.c:138-139`, `vioinput/sys/Hid.c:384-387`. The MMIO front end is unchanged (still refuses): the tablet
  is PCI only, so an MMIO path would have no user. `config_generation` stays 0: content changes only because the
  driver wrote `select`, as in QEMU [inf].
- **Events** (§5.8.6) [spec]: 8 bytes each, `le16 type, le16 code, le32 value`. A *report* is one or more of ABS_X,
  ABS_Y, EV_KEY (1 down, 0 up), REL_WHEEL (positive up, so the API's `dy` is negated, as PS/2's wheel already is),
  always ended by EV_SYN/SYN_REPORT. Each event is one 8-byte message (Linux posts up to 64 8-byte buffers, one per
  event [src] `virtio_input.c:210-218`, behaviour reference only).
- **All or nothing.** §5.8.6.2: the device SHOULD NOT drop single events of a sequence; it buffers or drops the whole
  sequence [spec]. Add `ModelPort::deliver_all(queue, &[&[u8]]) -> bool`: under the one device lock it takes every
  message of a report into the backlog, or none.

### 4.2 How host input reaches it

- `input.rs` also exports `TabletInput` (cloneable, `Send`), the tablet's counterpart of `Ps2Input`:
  - `try_report(events) -> bool`: `deliver_all` once.
  - `wait_report(events, deadline, stop) -> bool`: `try_report`, and while it fails, wait on a condvar the model's
    `on_ready` doorbell notifies (backlog room, DRIVER_OK, stop), until the deadline.
  - `is_live()` and a change counter with `wait_change(seen, timeout)`: `Model::started` stores the new `ModelPort`
    and bumps the counter; `reset` clears it and bumps the counter.
- **The control input delivery becomes device-neutral.** `control/ps2.rs` is renamed `control/input.rs` (it is no
  longer PS/2 only); `Input::start` takes `Option<Ps2Input>` and `Option<TabletInput>`, so a VM with
  `machine.ps2 = false` and a tablet still gets input; it starts only the threads of the devices present. No device
  thread of its own: the calling thread or a `control-*` thread waits, never a vCPU; the owner thread copies and
  interrupts as for any model.
- **Positions never wait (latest wins).** A `pointer_position` the tablet takes only replaces one server-wide
  *pending position* and completes at once. The `control-tablet` thread delivers the newest pending position with
  `try_report` (ABS_X, ABS_Y, SYN) whenever the backlog has room; an older pending position is simply superseded
  (§5.8.6.2 allows dropping whole sequences). So hovering over a guest that stops draining never blocks that client's
  keys behind a 5-second stall.
- **Buttons and wheel wait, in order.** A `button` or `scroll` routed to the tablet is a job on the tablet's queue,
  with the PS/2 rules: ticket, order, held state, stall 5 s, -32003. Every such report carries the client's last
  accepted position (ABS_X, ABS_Y, then the key or wheel, then SYN) as one all-or-nothing sequence, whether or not that
  position was already delivered, so a click lands where the client last pointed and the tablet never sends a
  button-only report. Each client keeps its last accepted position for this; the server-wide pending position is
  cleared when a report carries a newer one.
- **Routing (per client, by its last pointer event).** Each client has a route, PS/2 at connect:
  - an accepted `pointer_position` (the tablet was live and took it) sets the client's route to the tablet;
  - a `pointer_motion` sets it to PS/2;
  - `button` and `scroll` go to the tablet only while the client's route is the tablet **and** the tablet is live;
    otherwise to PS/2.

  So no client ever sends the tablet a button without a position of its own before it. This matters on Windows:
  `vioinput`'s HID report is one persistent buffer whose absolute fields keep the last ABS_X/ABS_Y (zero at start),
  and every absolute report is a move, so a button-only report would first move the pointer to the tablet's old
  position [inf] `HidMouse.c` `HIDMouseEventToReport`. Linux is unaffected (an evdev button carries no position).
  Held buttons stay server-wide; what each device was last sent is tracked per device (`Held` gains a second sent
  mask beside `ps2.rs:262-288`'s), so a button pressed on one device is released on that device.
- **A halted guest wakes** because a delivery rings the owner, which copies and raises the used-buffer interrupt
  (MSI-X, or INTx), as the console socket backend does [code] `model.rs:149-154`; the server's busy guard keeps an
  all-HLT guest alive meanwhile [code] `control/mod.rs:200`.
- A guest reset, driver unbind or reload starts a new incarnation: the tablet is not live until the next DRIVER_OK,
  its sent state restarts at "all up", the pending position and every client's last accepted position are discarded,
  and **every client's route resets to PS/2**. A client reaches the tablet again only with a new `pointer_position`,
  so a driver restart can never lead to a button-only report.
- "Live" means DRIVER_OK, not "something moves a pointer": an OVMF build with a virtio-input driver would start the
  tablet in firmware [hyp]. With per-client routing this is harmless; the Windows proof records what `query_status`
  says before `vioinput` loads.

### 4.3 Control API (protocol 1, additions only; names aligned with the virtio-gpu design)

1. **New input event** `pointer_position`: `{"type":"pointer_position","x":0.25,"y":0.5}`. `x`, `y` are numbers from
   0 to 1: fractions of the guest's picture, 0 the left/top edge, 1 the right/bottom edge. natemu sends
   `min(floor(f * 32768), 32767)`. Outside 0..1 or not finite: -32602 naming the field, the whole request refused,
   as the motion cap does today [code] `control/mod.rs:736-750`. Done once the tablet holds it as its pending
   position (it reaches the guest as soon as the guest has room; a newer one replaces it). (`InputEvent` loses `Eq`;
   `SendInput` already derives only `PartialEq`.)
2. **`query_status`**: `devices.tablet`, absent without the device (as `devices.display`), else `true` once the
   guest's driver started it, `false` before. Flat under `devices`, like the virtio-gpu design's
   `devices.display_resizable`.
3. **Notification** `tablet_changed`: `{"jsonrpc":"2.0","method":"tablet_changed","params":{"live":true}}`, sent to
   every client when liveness changes, by a watcher on the tablet's change counter, with `display_changed`'s rules
   (at most one per 50 ms, the last always the current state; only changes after the client connected).
4. **Routing and errors.** `button` and `scroll` follow §4.2. A `pointer_position` when the tablet is absent or not
   live: -32001 `{"device":"tablet"}`, and the client's route goes back to PS/2. The PS/2 -32001 applies only to
   events routed to PS/2.

### 4.4 Viewer (`crates/viewer`)

- **State.** `tablet_live` comes from `query_status` at connect and from `tablet_changed` on the display connection,
  which already reads notifications. The viewer has three pointer modes: *absolute*, *free* ("click to capture") and
  *captured*.
- **Hand-over rules.**
  - `tablet_live` turns true: if captured, release the capture and send releases for the buttons the viewer holds;
    go absolute.
  - `tablet_live` turns false, or a `pointer_position` answers -32001: go free. A free viewer never grabs the pointer
    on a hover; only a click captures, as today.
  - A `button` or `scroll` answers -32003 in absolute mode (the guest stopped draining the tablet): go free. Retry
    absolute mode after a quiet interval (10 s, a starting value) or at once on a `tablet_changed` with `live: true`;
    a retry sends positions only (they never stall, §4.2) and returns to absolute mode on the first one answered `{}`
    while the tablet is live. An answered position does not prove the guest drains (positions complete when held), so
    the interval is what bounds the cost: a guest that stays stuck costs at most one 5-second click stall per
    interval. Whether 10 s is right is settled by step 2's stall experiment (§6).
- **Absolute mode.** No capture: a click is a click. `WindowEvent::CursorMoved` (physical pixels of the window's inner
  area, the space `fit` and the surface use) maps through the picture rectangle `(ox, oy, ow, oh) =
  picture::fit(mode.width, mode.height, w, h)` of the mode it currently shows: `fx = (px - ox) / ow`,
  `fy = (py - oy) / oh`, clamped to 0..1. Inside the picture, send `pointer_position` and hide the Mac cursor (the
  guest draws its own); outside it (letterbox, title bar), show the Mac cursor and send nothing, unless a button is
  held, then send the clamped value so drags reach the edges. With virtio-gpu, the guest's hardware cursor is drawn by
  the viewer under the virtio-gpu design's one pointer and cursor rule (its §4.6). Buttons and wheel go as today, without capture.
  Consecutive positions merge to the last one, as motions do.
- A resize or mode change needs nothing new: the next `CursorMoved` uses the new `fit`. The inverse mapping is a pure
  function beside `fit`, unit-tested in `picture.rs`.
- Control-Option, the focus-loss release of held keys and buttons, and captured mode stay as they are.

### 4.5 Launch, placement, transport

- **Key:** `machine.tablet` (bool, default `false`), beside `machine.ps2`; `--set machine.tablet=true`. Default off, so
  no existing launch, benchmark or gate case changes; the viewer guide's example turns it on. (The owner may prefer
  default-on for UEFI boots later.)
- **Transport: PCI only.** Windows needs PCI (the INF matches `PCI\VEN_1AF4&DEV_1052` only [src]
  `vioinput/sys/vioinput.inx:56-58`), Linux binds either. No `machine.transport.tablet`. A kernel boot with every other
  device on MMIO still gets a bus, as with the display.
- **Slot:** after the display, the lowest free slot, as the display's loop does [code] `linux.rs:405-430`.
- **Line:** the tablet takes its INTx line after every other function has its own (after `linux.rs:374-404`), with a
  `_PRT` entry, so no existing line moves even with the tablet on: where lines are shared the round robin continues
  from where it stopped; otherwise the lowest of 16-23 still free. If none is free, the launch fails naming
  `machine.tablet` ("no interrupt line left for the tablet (lines 16-23 are all held)"), as the consoles do. Placement
  unit tests show every slot and line unchanged with and without the tablet.
- Wiring as a console's: `Virtio::model(irqs, gsi, tablet)`, then `pci` or `pci_firmware` [code] `linux.rs:1104-1110`.
  `Prepared` exposes `tablet()` like `ps2()` [code] `linux.rs:1847-1851`; the CLI puts it in the control `Target`.

### 4.6 Docs to update in the same change

`docs/design/devices.md` (a Tablet bullet under "Input, platform devices"; the PCI model config-write rule under
virtio; the control internals paragraph: `control/input.rs`, the tablet thread, `tablet_changed`),
`crates/host/src/virtio/README.md` (code map: `input.rs`), `docs/guide/control-api.md` (`pointer_position`,
`devices.tablet`, `tablet_changed`, routing, errors, flow control), `docs/guide/viewer.md` (absolute mode and the
hand-over rules; remove it from "Not yet"; rewrite the "PS/2 reports movement" paragraph),
`docs/guide/configuration.md` (`machine.tablet`; also fix the stale `ps2` row, line 80, which still says "no host input
reaches them yet"). The device is written from the virtio spec; no source is adapted, so no provenance header is needed.

## 5. Guest driver facts

| Claim | Label | Source |
| --- | --- | --- |
| Linux `virtio_input` refuses a device without VERSION_1 | [src] | `drivers/virtio/virtio_input.c:232` (GPL, read only) |
| Linux reads ID_NAME, ID_SERIAL, ID_DEVIDS, PROP_BITS, EV_BITS per type (EV_REP included, `:284`), and ABS_INFO for each set ABS bit | [src] | same file, probe |
| Linux writes select and subsel one byte each; fills eventq with up to 64 8-byte buffers | [src] | `:138-139`, `:210-218` |
| Linux injects each event with `input_event` and reposts the buffer; statusq carries LED/sound only | [src] | same file |
| udev: ABS_X/Y + a BTN_MOUSE-range button, no pen/finger tool → `ID_INPUT_MOUSE` | [src] | systemd `udev-builtin-input_id.c:239-242`, `:314` |
| libinput then treats it as an absolute pointer and KDE's pointer follows it | [inf] | QEMU's identical tablet works under Wayland desktops; not run on natemu |
| The devices-control kernel has virtio_pci built in; Debian builds `virtio_input` as a module | [src] / [hyp] | `tests/devices/run_console.py:6` / to check when `prepare` takes the module |
| `vioinput` matches `PCI\VEN_1AF4&DEV_1052` (with or without SUBSYS); no legacy ID | [src] | `vioinput/sys/vioinput.inx:56-58,85-95` |
| `vioinput` installs `vioinput.sys` plus a child served by `viohidkmdf.sys`, both from one INF | [src] | same INF |
| Probe order Mouse, Joystick, Tablet, Keyboard, Consumer; ABS_X/Y with mouse buttons become an absolute HID mouse; REL_WHEEL its wheel | [src] | `vioinput/sys/Hid.c` `VIOInputBuildReportDescriptor`; `HidMouse.c`; `vioinput.h:34-36` |
| HID logical min/max = ABS_INFO min/max unchanged, 16-bit fields; no Physical items at exactly 0..32767 | [src] | `HidMouse.c` |
| One persistent HID report: absolute fields keep the last ABS_X/Y; EV_SYN clears only relative fields | [src] | `HidMouse.c` `HIDMouseEventToReport` |
| A report is completed on EV_SYN; select/subsel written one byte each | [src] | `vioinput/sys/Hid.c:240`, `:384-387` |
| ID_NAME, ID_SERIAL, ID_DEVIDS, PROP_BITS are not read; HID VID/PID fixed 1AF4/1052 | [src] | no use in `vioinput/sys/*.c`; `vioinput.h:51-52` |
| `vioinput` is BSD-3-Clause | [src] | `vioinput/LICENSE`, `vioinput/sys/LICENSE` |
| Windows maps a single absolute mouse to the primary display; one display here | [hyp] | |
| `vioinput` works with natemu's MSI-X and PCI layout | [hyp] | the same transport serves other virtio devices; not shown for this driver |

Sources: virtio 1.2 cs01, §4.1.2 (PCI IDs), §4.1.4 (capabilities), §5.8.1-§5.8.6, §7.3.11;
github.com/virtio-win/kvm-guest-drivers-windows `vioinput/`; torvalds/linux `drivers/virtio/virtio_input.c`; systemd
`src/udev/udev-builtin-input_id.c`; QEMU `hw/input/virtio-input-hid.c` (`virtio_tablet_config`, layout reference only);
crosvm `devices/src/virtio/input/defaults.rs` (BSD-3, compared; it has no tablet preset).

## 6. Prove first, then harden

**Riskiest unknowns first:** does `vioinput` bind and make an absolute mouse on natemu, and does KDE's pointer follow.
Both need the same small prototype: the PCI config-write hook, `input.rs` with the table above, `deliver_all`,
`pointer_position` with the pending-position thread, `machine.tablet`, placement. No viewer work yet: drive it from a
short script over the socket.

1. **Linux, automated (the decisive evidence).** A new case `control-tablet` in the devices-control suite
   (`tests/devices/run_control.py`, `family.toml`): `virtio_input` joins `MODULES` (`prepare` fails if the kernel
   package lacks it); launch `machine = { tablet = true }`; the init finds the device by Name `natemu Virtio Tablet`
   in `/proc/bus/input/devices` and prints its events like the others. The runner sends `pointer_position` (0,0),
   (0.5,0.25), (1,1), each after the guest reported the one before, then a left click and scroll dy 3. Expected on the
   tablet: ABS_X/ABS_Y 0/0, 16384/8192, 32767/32767, BTN_LEFT 1 then 0, REL_WHEEL -3, each report ended by SYN_REPORT,
   no SYN_DROPPED. Before the driver binds `query_status` says `tablet: false`; after, `true`.
2. **Linux desktop, by eye (an experiment).** The framework-built KDE guest (`desktop-inputs`, `tools/bench/desktop`)
   with `machine.tablet = true` and the prototype viewer in absolute mode: the KDE pointer sits under the Mac pointer at
   the four corners and the centre, at `--scale 1` and `0.5`, with the window stretched (letterbox), and after
   `kscreen-doctor` changes the mode. **Stall experiment** (settles the viewer's retry interval): a stopped compositor
   does not stall the tablet (Linux's driver keeps draining into evdev [src]), and no stock guest action makes it
   stop, so the experiment runs the prototype viewer against a stand-in socket (a few lines of Python in the
   experiment, not kept) that answers `{}` to positions and -32003 to buttons for 3 s, then 30 s, then recovers;
   observe how many 5-second stalls a user clicking meets, that keys still go through, and that the viewer returns
   to absolute mode on its own. The hand-over itself becomes a viewer unit test. The framework has no interactive mode: the builder adds a "hold until quit"
   option to the desktop runner, or starts natemu on the framework-built image through `tools/vmlock.py shared`,
   labelled as an experiment.
3. **Windows (an experiment on a copy-on-write view of the owner's disk).** Ruling (orchestrator, from the owner's
   words): such runs are allowed as experiments, never while the owner's VM runs, and any number from them is labelled
   an experiment. The owner's VM folder (`natemu-run/vms/windows/`) is read-only: nothing is written there. Everything
   lives in a folder of its own, `natemu-run/vms/tablet-proof/`:
   - `cp <natemu-run>/vms/windows/nvram.bin <natemu-run>/vms/tablet-proof/tablet-proof.nvram` (reads the owner's file).
   - Optionally `cp -c -R <natemu-run>/vms/windows/cache.raw <natemu-run>/vms/tablet-proof/cache` (an APFS clone, a
     read of the owner's folder) for a warm first boot; if natemu refuses the copy, use an empty cache [hyp].
   - `tablet-proof.toml` in that folder, every path outside it absolute (written here as `<natemu-run>`, `<resources>`
     and `<virtio-win ISO>`; the real paths are the ones `vm.toml` resolves to, never committed):

   ```toml
   # Tablet proof over the owner's Windows disk: disk.raw is opened read-only and never written.
   [machine]
   ram = "8G"
   vcpus = 8
   tablet = true

   [engine]
   compile_cache = "cache"                # this folder's own (a clone of the owner's, or empty)
   compile_cache_mb = 2048

   [serial]
   stdin = true

   [boot.uefi]
   image = "<resources>/OVMF.fd"
   nvram = "tablet-proof.nvram"           # the copy made above

   [[disk]]
   id = "virtio"
   path = "<virtio-win ISO>"              # virtio-win-0.1.302.iso, as in vm.toml
   media = "cdrom"
   readonly = true

   [[disk]]
   id = "root"
   bus = "sata"
   path = "tablet-proof.qcow2"            # created at the first launch: a qcow2 v3 overlay
   backing = "<natemu-run>/vms/windows/disk.raw"   # the base, read-only, shared lock

   [[nic]]
   id = "net0"

   [[rng]]
   id = "rng0"

   [display]
   device = "bochs"
   width = 1024
   height = 768

   [control]
   socket = "tablet.sock"                 # this folder's own socket
   ```

   - Start: `python3 tools/vmlock.py shared target/release/natemu --config <natemu-run>/vms/tablet-proof/tablet-proof.toml`
     from the checkout, so it queues on the machine's scheduler like any framework run.
   - Rules: the owner's VM must not run at the same time (it holds `disk.raw` writable, so the overlay's shared open
     fails anyway). natemu checks the base by device and inode, not content, so if the owner's VM writes `disk.raw`
     while the overlay exists, the overlay is stale: do the proof in one sitting and delete the `tablet-proof` folder
     before the owner's VM next runs.
   - Steps: note `query_status`'s `tablet` during OVMF and before `vioinput` loads; log in with the captured PS/2 mouse;
     in an admin prompt `pnputil /add-driver D:\vioinput\w10\amd64\vioinput.inf /install` (whatever letter the ISO
     gets). Expected: Device Manager shows "VirtIO Input Driver" under Human Interface Devices and an extra
     "HID-compliant mouse"; `tablet_changed` `live: true` arrives; scripted positions put the Windows pointer at the
     corners and the centre (checked by `snapshot`); a click after `pointer_motion` lands where the PS/2 pointer is,
     not at the tablet's last position; the wheel scrolls Notepad.

**Then harden once.**
- Unit tests: the config table and select/subsel writes on the PCI rig; MMIO still refuses config writes;
  `deliver_all` all-or-nothing; **the stall on the model rig** (a driver that posts no eventq buffers: positions keep
  replacing the pending one and complete; a click's report waits once the 64-message backlog is full, fails -32003 at
  the deadline, and `deliver_all` took nothing of it; a short stall as in `ps2.rs`'s tests); routing per client (a
  `pointer_motion` then a click goes to PS/2, a `pointer_position` then a click to the tablet); wire parsing and range
  errors; the viewer's inverse `fit`; placement unchanged without the tablet, and existing lines unchanged with it.
- VM cases in devices-control, at 1 and 2 vCPUs on PCI:
  - `control-tablet` as in step 1, extended: with the tablet live, the client sends `pointer_motion` then a left click;
    the click must arrive on the PS/2 mouse's event device (BTN_LEFT there) and nothing on the tablet's. Then
    `pointer_position` and a click: BTN_LEFT on the tablet only.
  - `control-tablet-unbind`: the guest unbinds `virtio_input` (sysfs `unbind`); `tablet_changed` `live: false` arrives,
    `query_status` says `tablet: false`, `pointer_position` answers -32001; the guest rebinds; `live: true` arrives and
    the next position reaches the new event device.
  - `control-tablet-absent`: no `machine.tablet`: `pointer_position` -32001, `query_status` has no `tablet`.
  Each judge gets negative controls in `self_check`.
- Windows has no regression case: its image is not framework-built, so its proof stays an experiment recorded in the
  work's findings. Then the gate.

## 7. Risks and unknowns

| Risk | Cheap way to retire it |
| --- | --- |
| `vioinput` does not bind, or binds as a Digitizer, on natemu | Prototype step 3; Device Manager and `pnputil /enum-devices /class HIDClass` show what it made |
| Debian builds `virtio_input` differently than assumed | `prepare` with the module in `MODULES` fails loudly |
| The PCI config-write path misbehaves | Unit tests on the PCI rig before any VM; Linux's probe in step 1 reads every select |
| KDE/libinput treats the device oddly (acceleration, wrong screen scaling) | Step 2 by eye; `libinput debug-events` in the guest shows absolute events |
| Pixel rounding off by one at some sizes | The VM judge checks device values exactly; pixel checks allow ±1 |
| Two pointers in the guest (PS/2 mouse and tablet) confuse a desktop | None seen with QEMU, which has both [inf]; the routing case and steps 2-3 watch it |
| OVMF starts the tablet in firmware, so `live` is true before Windows' driver | Harmless with per-client routing; step 3 records it |
| Double cursor or lag (Mac cursor hidden, guest cursor drawn a frame late) | Step 2 by eye; a host-drawn cursor belongs to the virtio-gpu design |
| A slot or IRQ line moves for an existing launch | Placement unit tests with and without the tablet |
| A cloned compile cache is refused or unsafe to copy | Fall back to an empty cache (slower first boot only) |

Left to the builder: the code layout inside `input.rs`, how `Held` tracks the second sent mask, the exact `size` of each
bitmap answer, error `data` wording, whether the tablet watcher shares a thread with the display watcher, and whether
the desktop runner gets a hold-until-quit option for step 2.
