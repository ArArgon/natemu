# The viewer

`natemu-viewer` opens a window on the Mac that shows a running natemu's screen and passes your keyboard and mouse to
the guest. It is a separate program: it connects to natemu's control socket ([control-api.md](control-api.md)), so
natemu itself has no window code, and you can start and close the viewer while the VM keeps running.

## Using it

Build it once:

```sh
cargo build --release -p natemu-viewer
```

Start natemu with a display and a control socket, then point the viewer at the socket:

```sh
target/release/natemu ... --set display.device=bochs --set control.socket=vm.sock
target/release/natemu-viewer vm.sock
```

The window opens at the size of the guest's screen and follows it when the guest changes resolution; resizing the
window scales the picture, keeping its shape. Until the guest's display driver loads, the window is black.
`--scale FACTOR` (0.25 to 4, default 1) sizes the window per guest pixel in the Mac's points: `--scale 0.5` shows a
1920 x 1080 guest in a 960 x 540 window, which on a Retina screen is one guest pixel per screen pixel, sharp and
cheaper to draw. `natemu-viewer --help` lists the options.

- **Keyboard:** while the window has focus, keys go to the guest, named by their place on a US keyboard (the Command
  keys are the guest's Windows/Meta keys). The guest's keyboard layout decides what a key types. Command-Q still quits
  the viewer. Caps Lock does not reach the guest yet: macOS reports it only as a lock state, which winit does not pass on.
- **Pointer with a tablet** (built and unit-tested; its first interactive check against a guest is still pending, so
  treat what follows as the intended behaviour): when natemu runs with `machine.tablet = true` and the guest's tablet
  driver runs (Linux loads `virtio_input` by itself; Windows needs `vioinput` from the virtio-win drivers), the window
  is meant to be in absolute mode: the Mac pointer moves in and out of the window freely, the guest's pointer follows it to the same place on the
  picture, and clicks and the wheel go to the guest where the pointer is. Over the picture the Mac pointer hides (the
  guest draws its own); over the black bars beside a scaled picture and over the title bar it shows, and nothing is
  sent there: a click that starts on a bar does nothing, while a drag that started on the picture follows the pointer
  out to the picture's edge. The title says "absolute pointer". When the driver
  stops (not loaded yet, the firmware, a reboot) the window goes back to "click to capture"; when it comes back, the
  window releases a capture and returns to absolute mode.
- **Mouse:** without a tablet, or until its driver runs, click in the window to capture the mouse: the Mac pointer disappears and its movement, buttons and wheel go
  to the guest. **Control-Option**, pressed together and let go with no other key, lets it go (as in QEMU's and UTM's
  windows); Control-Alt-F2 or Control-Alt-Delete with the mouse captured still go to the guest. Switching to another
  window also lets go of the mouse and of every key the viewer held down, so nothing stays stuck in the guest. If the
  guest has no mouse driver (Debian's `psmouse` module not loaded), the mouse movement it never reads would hold up the
  keyboard behind it: the viewer notices after natemu's 5-second limit, lets the mouse go and says so. Likewise, a
  click the guest's tablet driver does not take within 5 seconds sends the window to "click to capture" for 10
  seconds, after which it tries positions again.
- **Closing the window** closes the viewer only; the VM keeps running. When the VM stops, the viewer closes and says
  why. It exits with status 0 then and when you close it, and 1 when it cannot go on (no such socket, a VM without a
  display, a lost connection).

## How it works

The viewer opens two connections to the socket. On the first it asks for `framebuffer`, which hands it the
framebuffer's shared memory and maps it read-only. The Bochs display does not say when or where the guest drew, so the
viewer looks about 60 times a second, compares the picture with the one it last showed, and draws only when something
changed (or the window's size or the mode did). After a second with no change and no input it looks 20 times a second
instead, and goes back to 60 at the next change or key. Comparing costs little; drawing does, because the whole window's image
goes to Core Animation even when only the cursor blinked, so a guest that changes its picture often (scrolling text, a
blinking cursor) costs some CPU, less at a smaller `--scale`. It follows
`display_changed` for the mode and closes on `stopped`. On the second connection it sends `send_input`, one request at
a time; input that arrives meanwhile waits in the viewer, where consecutive mouse movements merge into one. Both
connections are read all the time, since natemu disconnects a client that leaves its notifications unread. When a
request fails partway (the guest stopped reading input), natemu has dropped its remaining events, so the viewer sends
that request's key and button releases again: a key let go meanwhile never stays down in the guest.

The guest's PS/2 mouse reports movement, not positions, so without a tablet the Mac pointer cannot simply be placed
over the guest's: the viewer captures it instead and sends relative motion. How far the guest's pointer moves then
depends on the guest's mouse acceleration. With a tablet the viewer asks `query_status` at connect and follows
`tablet_changed`; in absolute mode it turns each pointer movement into a `pointer_position`, the inverse of how it
scales the picture into the window (a fraction of the picture, clamped to its edges), and consecutive positions waiting
to be sent merge into the latest. A position refused because the driver stopped (-32001) also ends absolute mode.

It is built on [winit](https://github.com/rust-windowing/winit) (the window and its events) and
[softbuffer](https://github.com/rust-windowing/softbuffer) (putting pixels in it), both MIT or Apache-2.0.

## Not yet

- Caps Lock (see above).
- Clipboard, audio, a menu (snapshot, reset, quit the VM).
- virtio-gpu: with its 2D path the guest says what it changed and when, so the viewer neither looks nor redraws more
  than that; with 3D the picture is a
  GPU surface shared through Metal, which the viewer would add beside today's shared-memory path.
