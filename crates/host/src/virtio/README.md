# Copy-first virtio owner

Code map: `mod.rs` holds the MMIO transport (register offsets in `reg`, status
bits in `status`), the shared lifecycle state, the owner loop and virtio-rng;
`pci.rs` the virtio-PCI transport (configuration space, BAR0, MSI-X or INTx), whose
common-configuration fields go through the MMIO registers' locked path;
`queue.rs` the queue registers and the checked parse of owned metadata copies;
`block.rs` virtio-blk, its disk workers and the block owner loop; `net.rs` the
network frontend and `PacketPort`; `model.rs` the hosted-model engine (`Model`,
`ModelPort`) behind `console.rs`, `input.rs` (the virtio tablet, PCI only; on
PCI a device-configuration write goes to `Model::config_write`) and virtio-gpu
(`crates/host/src/display/virtio_gpu.rs`); `testing.rs` the
test driver's disk-call schedules. Entropy and network end a request through `Virtio::complete`; block
completes answered requests in batches. Either way a copy batch publishes whole
requests: payload and status, used elements, one used index, then a read of the
available ring's flags and index.

The first production consumer is modern MMIO virtio-rng: VERSION_1 only, one
8-entry direct split queue, one request in flight, at most 256 returned bytes.
Larger valid writable chains receive a legal short completion. Indirect and
EVENT_IDX are not negotiated. Resource discovery and registry placement share
`RNG_RESOURCE`. The registered MMIO adapter owns no guest pointers.

`Virtio::run` runs on a separate scoped thread. Boot must stop and join it before
IRQ detachment or VM destruction. Queue notification retains an IRQ busy guard
until the owner drains available work. Ordinary register access, ACK, physical
IRQ level and lifecycle state are serialized under one short state mutex.
That mutex is never held during a RAM window or entropy syscall. The state
records the incarnation of every request in flight. Deferred reset closes
admission, cancels the owner's pending `CopyPermit`, and waits until no request
of the old incarnation remains in flight and no window for it is open. Conflicting MMIO accesses queue by token, with
at most one outstanding access per vCPU. Queue disable preserves configuration;
full device reset clears it. Neither can reuse a live request's resources.

The owner copies the entire bounded descriptor table and available ring in one
window. Parsing occurs afterwards on that owned copy, with natemu's own checked
walk (`queue.rs`: every index in range, at most queue-size descriptors, only the
NEXT and WRITE flags, total length within u32); it never reads natemu guest RAM.
The complete chain is collected before any backend
effect. Only GPA range validation uses natemu's mapping metadata, without
reading, retaining, or dereferencing the returned pointer. Entropy goes into a
256-byte owned array. A second window writes payload extents in descriptor order,
then the used entry and used index, then reads the available ring's flags and
index (notification suppression, and for block whether more work was published).
Owner indices advance once after successful commit. Malformed requests fail the
device with NEEDS_RESET and a configuration interrupt, without completing a
valid prefix. A coordinator operational failure cancels the VM.

Inside a granted write window, the memory coordinator posts invalidations for
written physical pages through the existing resident code-page records. After
release each resident drains them before another acknowledgement or guest access.
A write into a guest page table drops no translation, as a CPU's store drops none:
the guest invalidates. The performance log's `io` line (`debug.run.perf_log`) counts granted
windows and write windows. HLT-sleeping residents may remain quiescent across multiple windows. The ordered
HLT promise permits admission without waking that CPU; AP-mailbox waits still
acknowledge each request. Unaffected compiled objects survive. Native backend calls still use owned buffers outside
the window; this change does not introduce zero-copy or relax exclusion.

Devices now copy through `Backing::copy_guest_windowless` (November 9 design
"Windowless copies with targeted invalidation" in `docs/restructure/io-plan.md`):
no vCPU pauses in the usual case. The batch is validated whole; the permit is granted before the first write (a
reset cancels before it or waits for the call, as for a granted window), the
written pages' code marks are cleared and posted to their holders, which are
rung; the body (payload, status, used elements, metadata reads) is copied, a
full barrier follows, and the marks are rechecked (a mark taken during the copy
is posted too). The used index is written only after every posted vCPU (and every vCPU that
still owes a drain of a written page from an earlier writer) has
drained its post, is halted in HLT (it drains on withdrawal, before guest
access) or has ended; after 50 ms the used index and the reads after it go
through a window instead (`drain_expiries`). Then a full barrier, the available
ring's flags and index, and any snapshot refresh. Fields of up to 16 bytes move
as whole aligned accesses; each read is followed by an acquire barrier, and the
snapshot reads the available index first, then its entries, then the descriptor
table. Windowless batches take no epoch lock. An error after the grant is fatal to the VM. The `io` perf line adds
`windowless`, `windowless_posted`, `recheck_holders`, `drain_waits`,
`drain_us`, `drain_max_us` and `drain_expiries`; `windows`
now counts only fallback windows and the test drivers' own windows.

## Dependency identity

The virtio code has no registry dependency of its own. It used rust-vmm's
`virtio-queue` and `vm-memory` (from the owner's fork) until November 12, only for
checked descriptor-chain traversal over an owned copy; that walk is now natemu's
(`queue.rs`), with the same or stricter checks, tested in `queue.rs`, and the fork is no longer a
dependency.

## Verification limits

Focused tests cover invalid full-width selectors/features/geometry, malformed
chain suffixes/cycles/indirect rejection, index wrap, deferred-reset cancellation
and access ordering, QueueReady readback and IRQ ACK state. They do not replace
live Linux tests or demonstrate disk/network backend shutdown. The entropy
syscall is synchronous on the independent owner and has no callback; disk and
packet lifetime and failure handling are described below. The native packet
backend still awaits its deployment choice and implementation.

## Raw disk and shutdown

`--disk FILE` opens an existing nonempty writable regular file with sector-aligned
capacity, locks it for cooperating natemu launches and holds its identity/capacity
for the device lifetime. Other writers or truncators must be excluded; the lock
cannot enforce that against unrelated software. Block uses the same modern
transport, with queue size 256, 4096-byte data segments, 126 segments and 504 KiB
per request. SIZE_MAX/SEG_MAX/VERSION_1 are required; BLK_SIZE/FLUSH/DISCARD/WRITE_ZEROES are
offered, and MQ with more than one request queue (PCI: one per vCPU, up to 8).
INDIRECT_DESC is offered too, so a request takes one ring slot: without it a 64 KiB
request took 18 of 256, Linux (which assumes two) kept the ring full, and with several
queues its retries left some requests waiting seconds. The indirect tables of one
admission pass are copied in one window and parsed from the owned copies, with the
spec's checks (no NEXT beside INDIRECT, none inside a table, a length a multiple of 16,
at most 256 descriptors through a table).
IN/OUT/FLUSH/GET_ID operate on complete logical byte streams, including split
headers and combined data/status descriptors. Used length covers only the
initialized writable prefix. A failed IN publishes no partial data and len=0.

Block keeps up to min(queue size, 32) requests and 4 MiB of owned buffers in
flight (IN buffers and the gathered header/OUT stream are reserved at admission;
admission pauses at either bound). The owner admits every published head the
bounds allow from one metadata snapshot (after a notification, a reused
snapshot's exhaustion triggers one fresh capture in the same round), advancing
the consumed index at admission, and gathers the new requests' headers and OUT payloads in as few
windows as MAX_BYTES (1 MiB) and MAX_SPANS allow. Their disk calls go to a fixed
pool of four worker threads sharing the file; each finished job rings the owner's
one wake source (the bell that guest notifications, resets, power drain and stop
also ring). The one exception: a lone request in flight whose call is a read or a
write without sync is called by the owner itself, outside the lock, saving two
thread hand-offs; kicks stay suppressed meanwhile and the completion re-reads the
ring. A reset, disable or power-off arriving then waits for that call as it would
for a worker's. Answered requests complete in
answering order: each window takes the next used slots, writes one used index and
reads the available ring's flags last; the last window also refreshes the
metadata snapshot when it fits. A malformed chain fails the device; requests
already admitted still complete visibly and nothing is admitted after.

The workers own only the file, their jobs' buffers and a result board. They run
pread/pwrite (`FileExt::read_at`/`write_at`) and syncs in any order; a FLUSH
covers every write completed before it (virtio 1.2 §5.2.6). A guest FLUSH (and
write-through) is a plain fsync(2), as QEMU's: it survives a natemu crash, not a
host power loss or macOS crash (owner decision, November 10). The power-off
drain's final sync is F_FULLFSYNC (`File::sync_all`, which retries on EINTR, as
the fsync call does). The
launch lock is `File::try_lock` (flock exclusive, nonblocking). Positive short calls advance their exact
suffix; zero/error (including EINTR) reports IOERR without replay. Negotiated
FLUSH permits writeback; otherwise each successful OUT includes an fsync.
A failed read or write does not affect later FLUSHes. A failed host sync is
sticky (`Sticky` in `block.rs`, as QEMU's file-posix): every later FLUSH,
write-through OUT and the power-off full sync then fail without a call, for the
rest of the launch; a device reset does not clear it. Syncs are serialised (as
QEMU's per-device flushes), so one racing a failing sync fails too; the refusal
is logged once. A guest reboot (reset register, or FEH to port 64H) ends the run
with `Power(2)` after the same drain and final sync as S5.
The stable ID derives from the opened file's device/inode and survives reset.

The power-triggering port instruction commits before the resident enters a
nonreturning wait that services copy windows. Quiesce closes new admission and
completes the requests already in flight, then performs a final full-sync on a
worker and joins the workers. Only successful retirement permits PowerOff.

A native disk call has a two-minute deadline from when it starts (an owner's
inline call is watched by a scoped watchdog thread, which cancels the VM);
shutdown has a poll deadline thirty seconds past that. A stalled native syscall is not
forcibly canceled: its owned file/buffers remain alive in detached workers (jobs
still queued never run), with no guest RAM, IRQ or Machine reference; the VM
fails and the normal CLI exits its per-VM process. An owner's inline call is
different: it cannot be detached. At the deadline the watchdog prints the
VM-fatal reason (call kind, file offset, elapsed time) and cancels the VM, but
the owner thread, and with it the run's teardown and the process, stays until
that syscall returns, however long that is. Library
embedders must treat this as worker-process fatal, terminate/restart the worker,
and not repeatedly create VMs in that failed process. An advisory file lock can
remain held until the syscall retires. No failed return promises rollback or
successful durable drain.

## Network frontend

`Virtio::network` constructs a modern RX/TX device and an owned-packet `PacketPort`.
Its caller must admit the actual backend before boot, service the port on an
independent backend owner, then stop/join native callbacks under its supervisor.
No backend launch or privilege acquisition occurs here. `PacketPort::on_ready`
gives the backend a doorbell, rung (under the device lock, so it must only signal)
when a TX packet is queued, when an RX request finishes, and at drain and stop.

## Network backend (`--net`)

`slirp.rs` is user-mode NAT on libslirp (owner, November 12; QEMU's `-netdev user`),
through hand-written bindings for libslirp 4.9 (config version 6, layout checked by a
unit test), linked from Homebrew by `crates/host/build.rs`. No root, entitlement or
host interface. The guest sees 10.0.2.0/24: gateway 10.0.2.2, DNS 10.0.2.3 (forwarded
to the host's resolvers), expected DHCP lease 10.0.2.15, MAC 52:54:00:12:34:56. IPv4
only. Host-loopback access is disabled by default; the guest can still reach host
services on the host's LAN address.

`--net-forward [tcp|udp:]HOST_PORT:GUEST_PORT` adds a static listener on
`127.0.0.1:HOST_PORT` targeting `10.0.2.15:GUEST_PORT`. Repeat it for several
listeners; omitted protocol means TCP. Both ports must be decimal 1–65535.
Duplicate protocol/host-port pairs are refused before any binding, while TCP and
UDP may share a numerical port. A bind failure refuses the launch and releases
every listener already installed. Different VMs need different host ports.
The guest service must listen on its NIC address or all interfaces, not just
guest localhost. TCP forwarding works with host-loopback access disabled.
UDP forwarding requires explicit `--net-host-loopback`: libslirp 4.9.7 otherwise
blocks replies to the localhost client. The launch rejects UDP rules without
that opt-in; it never enables broad loopback access automatically.

UDP host port 53 is refused because libslirp's gateway-DNS handling rewrites it.
Each UDP rule must also target a distinct guest port: libslirp selects the reply
socket using only the guest endpoint, so two host listeners cannot share it.
TCP rules may reuse a guest port, and TCP/UDP may share one. UDP clients using
source port 53, 67 or 69 are unsupported: replies hit libslirp's built-in DNS,
BOOTP or TFTP handling. This does not prohibit UDP host ports 67/69 or guest port
53. These are existing backend limits, not configurable filtering rules.

`--net-host-loopback` explicitly permits guest `10.0.2.2:PORT` to reach host
`127.0.0.1:PORT`. This grants broad access to localhost services, including those
that rely on local connections instead of authentication; it is not a per-port
permission or a host-isolation guarantee. Both new options require `--net`.
After preparation succeeds, the CLI prints the expected addresses, loopback
policy and installed mappings once to stderr with the `natemu-net:` prefix.
This reports configuration, not DHCP completion or guest-service readiness.
See [the play recipes](../../../../tools/play/README.md#hostguest-services) for
HTTP, SSH and file copies. Bind/guest addresses, subnet changes, live rule edits,
automatic ports and IPv6 are not supported.

`Slirp::new(port, &options)` validates all rules, starts the stack and installs
its forwards before boot (a failure refuses the launch). The stack owns its
listeners, including cleanup on partial construction failure. One thread
(`Slirp::run`, in `Prepared::run`'s scope, joined after the devices stop) owns it:
it feeds queued guest TX frames to `slirp_input`, hands slirp's output frames to the
guest in order through `PacketPort::receive` (up to 4096 waiting, then new ones drop;
a refused frame waits for the next doorbell or at most 100 ms), and `poll(2)`s slirp's
sockets plus the doorbell. It feeds at most 64 TX packets per pass. The queue is deep
on purpose: under a full guest upload the device takes one RX frame per TX packet, so
the upload's ACKs queue with any download's data (8 streams each way peaked at 718),
and slirp's TCP recovers from a dropped segment only by timeout. With `debug.run.perf_log` the
backend writes `net {"backend_dropped":N,"guest_lost":M}` at exit (frames dropped at
that cap, and frames the device dropped because the guest had no RX buffer). It ends when the device stops or drains, after giving any accepted TX packet
its result. Slirp's state survives device resets, as in QEMU.

Checked by the cases `net-linux` and `net-linux-pci` of `tests/io` (`run_net_linux.py`): stock Debian Linux at
2 vCPUs gets its lease, pings the gateway, downloads a host file byte-exact over
HTTP, runs iperf3 TCP both ways and UDP, survives a driver unbind/rebind under a
receive stream (three times), ends cleanly at guest reboot, powers off with the
driver never loaded, and exits promptly on SIGINT under traffic; the campaign case
`net-linux-internet` adds DNS and a CA-verified HTTPS download. `stress`, which no
case's `cases` names: 60 s of 8 streams each way, 100 parallel streams, 500 short
connections 64 at a time, UDP floods both ways, then the network still works.
Parser/default-policy tests and no-traffic
TCP/UDP bind, collision, rollback and drop tests cover the new configuration.
The November 15 usability checks pass on MMIO and PCI at two vCPUs on M2 Max,
macOS 26.6.2/libslirp 4.9.7: TCP forwarding with loopback off before/after reset,
default-off loopback denial with a live-host/TCP control, and opt-in loopback
HTTP plus TCP/UDP forwarding before/after reset. All six new-case runs were
independently replayed from separately built binaries. Basic NAT, reset under
traffic and cancellation with a TCP forward also pass primary regression runs;
listener release is checked after exit. Retained sources, failures and review:
[usability plan](../../../../docs/restructure/slirp-usability-plan.md).
Not yet covered:
IPv6/ICMPv6, a separate contained process, combined disk+network load.

Throughput (November 12, 2 vCPUs, iperf3 to the host, a one-off comparison run):
upload ~3.5 Gbit/s, download ~5.7 Gbit/s, 8 streams each way ~3.4/2.75 Gbit/s (checksum
offloads on: upload +10%, 8 streams each way +10%/+30%, download unchanged); QEMU 11.1
x86 TCG with the same libslirp: ~0.77/1.7/0.55/0.48 Gbit/s. Before the pipelined TX
queue, held RX frames, EVENT_IDX and interrupt holding: 0.81/1.37/0.46/0.44 (the
guest was idle 93% of an upload, waiting on one synchronous packet at a time).

Known gaps: with 32-100 parallel guest uploads slirp's TCP (Reno, no SACK) loses
segments internally (measured before the pipelining: 2-4% fast retransmits). Idle ping
to the gateway averages 1.1 ms at 1 s intervals, 2.1 ms at 0.2 s (1 vCPU; outliers to
5-20 ms), 0.19 ms with the guest busy; QEMU x86 TCG with libslirp on the same image
1.8/2.6 ms, a native VZ guest 0.5 ms (the platform's idle-wake floor). About half is
host: the kick, the owner thread, the backend thread and back are three thread wakes on
cold cores (~130 us each to wake, every step 2-3x slower than on a warm core; the
user-interactive QoS class for both threads made no difference); the other half is the
guest's own send/receive path. Fusing the owner and backend hops is the lever if idle
latency matters (November 13 ping runs). A UDP flood toward the guest beyond what it takes is
dropped at the backend's 4096-frame queue. Every RX frame and TX packet is still its
own request (one capture, copy and publication each).

Queues 0/1 have a maximum of 256 direct descriptors. VERSION_1 is required;
MAC, MTU, STATUS and EVENT_IDX are offered, with MTU1500, plus the offloads the backend
declares (`Offloads`), with the spec's dependencies enforced at FEATURES_OK:
- `tx_checksum` (CSUM): a TX frame may leave its TCP/UDP checksum partial (NEEDS_CSUM,
  csum_start/offset inside the frame, else the device fails).
- `rx_checksum` (GUEST_CSUM): each backend frame states its checksum (`RxMeta`): valid
  (DATA_VALID, the guest skips verifying) or partial (NEEDS_CSUM).
- `tx_segmentation` (HOST_TSO4/6, needs CSUM): TCP frames up to 64 KiB + 18 with gso_type,
  gso_size (nonzero) and NEEDS_CSUM; the backend gets each frame's `TxMeta` untouched.
  A backend without it gets finished frames (`PacketPort::transmit` completes the checksum).
- `rx_segmentation` (GUEST_TSO4/6 and MRG_RXBUF, needs GUEST_CSUM): backend frames up to
  64 KiB with their segmentation; with MRG_RXBUF one frame spreads over as many chains as it
  needs (num_buffers counts them, one used element each); too few posted holds it, like an
  empty ring. A large frame the guest did not accept is dropped (`lost`).
A received segmentation frame must carry a partial checksum (§5.1.6.4.1), and one larger than
every posted slot together is dropped rather than held. libslirp declares the checksum
offloads only; segmentation awaits a backend that takes large frames (vmnet's TSO and
virtio-header modes). Before one lands: it cannot yet learn which segmentation the guest
accepted (frames it may not take are dropped), guest gso_size and hdr_len are untrusted,
and ECN is not offered (no CWR frames). With segmentation, storage is bounded by 256 queued
TX and 64 held RX frames of up to 64 KiB (~21 MiB). Frames exclude
FCS and are at most 1518 bytes including one VLAN tag (64 KiB + 18 with segmentation). Up to
256 queued TX packets and 64 held RX frames bound storage; headers are the modern 12-byte form even without merged
buffers. Descriptor boundaries may split headers or payloads. RX writes one
chain with num_buffers=1 (more with MRG_RXBUF); TX used length is zero; TX num_buffers is ignored (Linux leaves it stale without MRG_RXBUF). Unknown TX flag bits and inactive
checksum/header hints are ignored; unnegotiated offload requests (NEEDS_CSUM without CSUM,
GSO without its HOST_TSO, NEEDS_CSUM or a nonzero gso_size, ECN or UDP GSO, DATA_VALID on TX) fail the device.

Queue-only disable cancels only the matching operation and preserves other-queue
indices, notifications and shared pending IRQs. Full reset invalidates both queue
identities. The single owner alternates eligible queues; RX arrival drives its
scan without needing a new guest kick. With 64 frames held or the RX queue inactive,
`PacketPort::receive` refuses (the backend keeps the frame). An RX request that finds
no buffer puts its frame back and holds every frame until the driver notifies RX:
with EVENT_IDX it writes avail_event to ask for that notification and reads the
available index again (Dekker with the driver's index store and avail_event read);
a notification that arrives during that request is remembered, so the hold cannot
outlive it. RX completions otherwise ask for no notification (avail_event half the index space
ahead): RX buffers alone are not work. TX asks for one at the next unconsumed buffer,
and the owner looks again when the available index it reads after each completion shows more.

Interrupts: with EVENT_IDX one is due when the used index passes the driver's
used_event (read after the used index, behind a full barrier). The owner holds a due
interrupt while it keeps working, raising it when it goes idle, after 32 due
completions or 100 µs, or when RX starves (the driver refills only after seeing its
completions). With faster RX delivery, 8/20 µs left the guest more interrupts per packet
and cost 8 streams each way ~8%; 32/100 µs recovered it.

The backend hands every queued frame it can over under one lock
(`PacketPort::receive_from`). Frames live in heap buffers
that move between the queues without copying and return to a shared pool
(`PacketPort::buffers`), so neither thread allocates per packet.
A separate endpoint-lifetime busy guard keeps an idle VM alive while the backend
can deliver future packets; it retires when that endpoint is dropped after shutdown.
A valid chain too short for an incoming frame also drops it without consuming
the head. All routes and directions are checked before any packet effect.

TX enqueue and reset admission share the short state lock. A TX packet completes to
the guest once queued for the backend, like a NIC that has fetched it: the device does
not wait for the send, and a reset does not recall queued packets (the backend sends
them in order, once). A full queue holds the device's TX until there is room (outside
the lock; 10 s of that is process-fatal). Transient loss is an ordinary backend
success; terminal loss fails the device and cancels the VM. PacketPort closure
is terminal until the device is stopped/drained. Backend failure and successful
drain publication share the state lock so S5 cannot hide an earlier failure.

## PCI transport

`--virtio-transport pci` attaches every virtio device as a PCI function instead of
a virtio-MMIO device; `mmio` (the default) keeps the ACPI tables and E820 map byte for
byte (pinned by digest). The same branch did change the default launch in three ways: the
disk's queue size (128 to 256) and seg_max (32 to 126) apply to both transports, and halt
polling (15 us) is on for every guest. A
per-device form, e.g. `disk=pci,net=mmio,rng=mmio`, is experimental. The device
code is the same either way: `pci.rs` is a second front end on the same state lock,
register path, deferral and owner (`crates/host/src/pci/` holds the bus).

What the guest sees (the full table, with each value's basis, is in
`docs/restructure/pci-plan.md`): configuration mechanism #1 on ports 0xCF8-0xCFF, an
i440FX host bridge at 00:00.0, disk at 00:01.0, network at 00:02.0, entropy at
00:03.0 (vendor 0x1AF4, device 0x1040 + virtio ID). BAR0 is 32 KiB of 32-bit memory
at 0xE000_0000 + 0x1_0000 x slot: common configuration 0x0000, ISR 0x1000, device
configuration 0x2000, notification 0x3000 (multiplier 4), MSI-X table 0x4000 and PBA
0x5000. Capabilities: MSI-X (one vector per queue plus one for configuration), then
the four virtio structures. The DSDT's `\_SB.PCI0` declares the window
0xE000_0000-0xEFFF_FFFF and routes each slot's INTA# to the device's MMIO-era GSI
through `_PRT`; the E820 map leaves the window out.

Interrupts: with MSI-X each queue's completion sends its vector straight to the
LAPICs, an edge with no exit on the guest's side. A guest that does not enable MSI-X
gets INTx: the GSI is asserted while the ISR is nonzero, at two exits per interrupt
(the ISR read and the level EOI). Lock order: virtio state, then the function's
configuration space, then MSI-X, then the chipset; no configuration access takes the
state lock, and Bus Master, BAR0's base and the ISR are published in atomics.

virtio-gpu (`display/virtio_gpu.rs`) is a composite function: its own BARs (the
Bochs framebuffer and registers) come first and the virtio structures sit in BAR4
(`Virtio::pci_composite`; MSI-X table and PBA in the same BAR), or in BAR3 beside a
memory window in BAR4-5 (`debug.display.memory_window_mib`). It is the one
stated exception to copy-first: a resource's backing is kept as guest-physical
addresses (numbers, checked to lie in RAM when attached, never pointers) from one
request to the next, and each `RESOURCE_FLUSH` reads them through
`Model::request_with`'s `GuestReader`, read-only windowless copies under the
request's incarnation (a reset overtaking a flush cancels the read, and the
model publishes nothing). It never writes guest RAM except its replies.
`ModelPort::config_changed` raises its configuration interrupt (a display
event) once the driver set DRIVER_OK.

Late replies (`model.rs`): a model that answers a request's last piece with `Reply::Later` gives the reply through
`ModelPort::complete(ticket, reply)`, with the ticket `GuestReader::ticket` gave it. `complete` only appends to a list
under its own lock and rings the owner, so it may be called from any thread, under the model's locks, and before
`Later` has returned. The owner matches the ticket against the unanswered requests (`State::late`), then copies and
publishes the reply as any other, in the order the replies came; a ticket that matches none (answered before, or its
incarnation reset, stopped or powered off) is ignored. The request's head is consumed when the model takes it and its
used slot when the reply is published. Unanswered requests are not in flight, so no reset waits for them, but they hold
the VM's busy guard. A driver that posts the head of an unanswered request again breaks the protocol (NEEDS_RESET),
which also bounds them by the queue's size.

Disk over PCI (branch `halt-poll`, November 14): one request queue per vCPU up to 8
(VIRTIO_BLK_F_MQ, a vector each), queue size 256, and the
interrupt hold: a completion whose MSI-X message names one vCPU that is running is
not interrupted for at once; the owner keeps the queue's kicks suppressed, reads the
ring itself and raises the interrupt at the vCPU's halt, 8 completions, 30 us without
a request or 200 us (`block.rs` `Hold`). MMIO has neither.
Measured on an M2 Max, PCI against MMIO on one binary (io-benchmarks.md, "PCI
transport with multiqueue..."): 4 KiB depth 16 at 1 vCPU 27-31k to 75-78k IOPS, at 4
vCPUs 64-72k to 86-97k; depth 1 at 4 vCPUs 13.7k to 23k; 128 KiB at 4 vCPUs 5-11%
behind; network level.

Stated leniencies and deviations:
(a) the whole PCI window is one claimed range: a read of a window address no BAR
decodes costs a host exit each time instead of mapping the shared all-ones page, and
the strict unassigned-access switch does not stop there; (b) unimplemented BAR0
offsets and widths read 0 and ignore writes (a hosted model's device configuration
takes 1, 2 and 4-byte writes inside it); (c) reads of the MSI-X table or PBA
region past their entries return all-ones; (d) under PCI a queue-layout write while
the queue is enabled is ignored, not refused; (e) under MSI-X the ISR bit stays set
(the driver never reads it), so disabling MSI-X without a reset asserts INTx at once,
and the `raised` profile counter is skewed; (f) with Bus Master clear the device still
processes requests and holds its interrupts pending until Bus Master is set (QEMU
blocks DMA instead); (g) MSI messages are always delivered edge-triggered, ExtINT as
fixed, the redirection hint as lowest priority; (h) the command register accepts
writes to reserved bits and I/O Space (upstream's behaviour); (i) a BAR moved outside
the window does not decode; (j) no ECAM/MCFG, no PCIe, no hotplug, 32-bit BAR only.

Evidence: acceptance of November 13 (network 15/15 at 1/2/4
vCPUs, block 6/6, I/O coverage over PCI passing apart from the host-full case, which
fails identically on MMIO). Exit counts of the November 13 smoke run, the
same boot-and-disk workload at 2 vCPUs: MMIO 409 EOI exits, 409 status reads, 409
acknowledges and 2,476 device exits; PCI 0, 0, 0 and 1,772.
