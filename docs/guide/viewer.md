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
natemu-run VM --no-viewer --set display.device=bochs --set control.socket=vm.sock
target/release/natemu-viewer vm.sock
```

The window opens at the size of the guest's screen and follows it when the guest changes resolution; resizing the
window scales the picture, keeping its shape. Until the guest's display driver loads, the window is black.
`natemu-viewer --help` lists the options.

### Zoom

The zoom is how many of the Mac's screen pixels show 100 guest pixels: at **100%** one guest pixel is one screen
pixel, the sharpest picture; at 200% each guest pixel is 2 x 2 screen pixels. The viewer starts at the screen's own
scale (200% on a Retina screen, where a guest pixel takes one of the Mac's points, 100% on other screens), or at
`--zoom PERCENT` (25 to 400). While it runs, the **View** menu in the menu bar changes it: Actual Size (⌘0) is 100%,
Zoom In (⌘=) and Zoom Out (⌘-) step through 50, 75, 100, 150, 200, 300 and 400%, and the levels below them pick one
directly, the current one checked. The title shows the zoom beside the guest's size.

With the Bochs display the guest keeps its resolution and the window takes the picture's size at the new zoom. With
virtio-gpu (once its driver runs) the window keeps its size and the guest is asked for the resolution that fills it at
the new zoom, as macOS's "Larger Text" and "More Space" do: zooming in makes everything larger at a lower resolution.
At 100% on a Retina screen a Windows guest gets twice the resolution and draws small; set its own display scale to 200%
(Settings > Display > Scale) for sharp text at the usual size.

The shortcuts hold Command, which is also the guest's Windows key: the viewer sends a Command press only when another
key or a click follows it, or as a tap when it is let go alone (Windows opens Start), never when it was a shortcut's.

With `[display] device = "virtio-gpu"` ([A display](configuration.md#a-display)) it goes the other way once the guest's
driver runs. Until then the window follows the size of the firmware's and the boot screen's picture, unless you resize it; from the
driver's first picture on it keeps the size you give it, and about 150 ms after you
stop resizing it asks the guest to take the window's size at the [zoom](#zoom) (its screen pixels divided by the zoom),
so a Linux desktop or Windows with viogpudo fills the window. If the guest uses a hardware mouse
pointer (Linux always; Windows with the driver's `HWCursor` set to 1), the Mac pointer takes its image over the picture
in absolute mode—scaled in points to match the picture's rendered size across Retina displays and zoom levels—so it
never lags behind the guest, while restoring the default Mac arrow over letterbox bars or whenever input is disengaged
or unfocused; with the mouse captured, Metal draws it as a premultiplied alpha-blended quad over the picture.

- **Keyboard:** keys go to the guest only while the window has focus and input is engaged (absolute pointer mode, or
  mouse captured; never while unfocused or disengaged in "click to capture" mode), named by their place on a US
  keyboard (the Command keys are the guest's Windows/Meta keys). Releasing capture with Control-Option or losing focus
  releases every key held in the guest so nothing stays stuck. The guest's keyboard layout decides what a key types.
  Command-Q still quits the viewer. Caps Lock does not reach the guest yet: macOS reports it only as a lock state,
  which winit does not pass on.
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
- **Sound:** with a sound card in the VM (`[audio] device = "hda"`, [Sound](configuration.md#sound)) the viewer plays
  the guest's sound through the Mac's default output, about 40 ms behind the guest. When the VM stops it says how
  many times the sound ran dry while the guest played (an underrun is a short gap you hear). Without a sound card it
  stays silent.
- **Closing the window** closes the viewer only; the VM keeps running. When the VM stops, the viewer closes and says
  why. It exits with status 0 then and when you close it, and 1 when it cannot go on (no such socket, a VM without a
  display, a lost connection).

## How it works

The viewer opens three connections to the socket (the third for sound, below). On the first it asks for `framebuffer`, which hands it the
framebuffer's shared memory and maps it read-only. Rendering uses Metal (`CAMetalLayer`) with a persistent
guest-resolution texture, so only changed pixels are uploaded (`replaceRegion`) and scaling runs on the GPU. The Bochs
display does not say when or where the guest drew, so the viewer looks about 60 times a second, compares the picture
with the one it last showed, and uploads only the dirty row span before presenting when something changed (or re-presents
the existing texture if only the window size or scale changed). After a second with no change and no input it looks 20
times a second instead, and goes back to 60 at the next change or key. With virtio-gpu the framebuffer is natemu's
present object, whose header says when the guest last flushed and which rectangle changed
([control API](control-api.md#framebuffer)): the viewer requests `framebuffer` with `{"wake": true}` and sleeps in
event-driven mode with no periodic polling timer (`ControlFlow::Wait`), waking immediately whenever the guest flushes
or moves the cursor (coalesced so at most one wake is queued at a time, and falling back to 60/20 Hz polling only
against older hosts that lack `wake` or if the wake stream closes). Each wake skips both texture upload and Metal presentation on cursor-only
updates (`flush_seq` unchanged while not captured), and otherwise uploads only the damaged rectangle directly from
shared memory before presenting via triple-buffered `CAMetalLayer`. It follows
`display_changed` for the mode and closes on `stopped`. On the second connection it sends `send_input`, one request at
a time; input that arrives meanwhile waits in the viewer, where consecutive mouse movements merge into one. Both
connections are read all the time, since natemu disconnects a client that leaves its notifications unread. When a
request fails partway (the guest stopped reading input), natemu has dropped its remaining events, so the viewer sends
that request's key and button releases again: a key let go meanwhile never stays down in the guest.

A third connection asks for `audio` once and maps the ring of the guest's last frames read-only
([control API](control-api.md#audio)); Core Audio's default output unit calls the viewer for frames, and the viewer
copies them from the ring, keeping its own place 40 ms behind natemu's (or two of the output's requests, if the Mac's
output asks for more than 20 ms at a time). natemu plays by the Mac's clock and the output by the sound hardware's, so
the viewer speeds up or slows down by at most 0.2 % (interpolating between frames) to stay there. If the ring has fewer
frames than asked, it plays what is there and then silence, counted as an underrun while the guest's stream runs, and
starts again 40 ms behind once frames come. More than 250 ms behind (the Mac was busy), it jumps ahead. When the guest
starts its stream again, the viewer keeps its place, so nothing it played is played twice, and stays silent until
40 ms of the new sound are there; none of this is counted as an underrun. The calls into Core Audio are a
dozen written in the viewer itself, with no added crate.

The guest's PS/2 mouse reports movement, not positions, so without a tablet the Mac pointer cannot simply be placed
over the guest's: the viewer captures it instead and sends relative motion. How far the guest's pointer moves then
depends on the guest's mouse acceleration. With a tablet the viewer asks `query_status` at connect and follows
`tablet_changed`; in absolute mode it turns each pointer movement into a `pointer_position`, the inverse of how it
scales the picture into the window (a fraction of the picture, clamped to its edges), and consecutive positions waiting
to be sent merge into the latest. A position refused because the driver stopped (-32001) also ends absolute mode.

It is built on [winit](https://github.com/rust-windowing/winit) (the window and its events) and Metal / AppKit
(`objc2-metal`, `objc2-app-kit`, `objc2-quartz-core`, for GPU presentation, the View menu, and scaled native cursors),
all MIT or Apache-2.0.

## Not yet

- Caps Lock (see above).
- Clipboard, a menu (snapshot, reset, quit the VM).
- virtio-gpu: with its 2D path the guest says what it changed and when, so the viewer neither looks nor redraws more
  than that; with 3D the picture is a
  GPU surface shared through Metal, which the viewer would add beside today's shared-memory path.
