# The scanout link: GPU host frames to xnuhost's panel, with no copy

This is the whole protocol between `ikernel-gpuhost` (the GPU host, GPL-3.0-or-later) and `xnuhost --mode ikernel`
(the panel's owner, MIT). It is written so the receiving side can be implemented from this text alone: no code of
the GPU host is needed or should be copied into xnuhost.

## What it replaces

In iDroid the GPU host hands each presented frame to an Android app as an `AHardwareBuffer`, and the app puts it on
a SurfaceFlinger layer (the "display link"). In OneiOS there is no app and no SurfaceFlinger while iOS runs: xnuhost
owns the DRM device and flips the panel itself with atomic KMS. The scanout link gives xnuhost the same buffers as
dma-buf file descriptors, each with its layout and an acquire fence, so xnuhost imports each buffer once as a DRM
framebuffer and flips it with `IN_FENCE_FD`. Nothing reads, writes or copies a pixel on the CPU on either side.

## The buffers

The GPU library (reims-vgpu) presents into a direct Android native window or its `AImageReader` fallback. The GPU
host owns the gralloc buffers and reuses them as a ring of `IMAGES` buffers (4 by default,
`--scanout-images N`, 2 to 8), never one per frame. For each buffer the GPU host takes the dma-buf file descriptor
out of the buffer's native handle (its first fd) and sends it once.

| Field | Value on the S24 Ultra (1440x3120 @ 120 Hz) |
|---|---|
| width, height | the panel's mode as the GPU host was given it (`--mode 1440x3120`) |
| fourcc | `DRM_FORMAT_ABGR8888` (`"AB24"`) for gralloc RGBA8 or `DRM_FORMAT_XBGR8888` (`"XB24"`) for RGBX8, or `DRM_FORMAT_ABGR2101010` (`"AB30"`) for negotiated direct-window RGB10A2. The receiver prefers the opaque XB24 alias of AB24 on the primary plane. |
| stride | bytes per row (gralloc's stride in pixels x 4) |
| offset | byte offset of the first pixel in the dma-buf (0 for Qualcomm's gralloc) |
| modifier | Direct window uses `DRM_FORMAT_MOD_QCOM_COMPRESSED` (`0x0500000000000001`) only on a confirmed Qualcomm UBWC handle. The request bit and `--scanout-modifier HEX` cannot prove compression. |

For direct 8-bit RGBA slots without CPU access, a compression request adds
`GRALLOC_USAGE_PRIVATE_ALLOC_UBWC` (bit 28). Allocation refusal or an unknown
handle with this bit retries linear with CPU read access. A confirmed linear
handle uses the linear modifier. The receiver tests non-linear KMS imports.

Scanout uses the format and pitch reported by the allocated buffer. The negotiated direct window
can carry SDR and HDR in one AB30 ring. The renderer supplies the final RGB transfer per frame.
The window still rejects Android PQ, HLG and extended-range dataspaces. AImageReader stays SDR.
See [native HDR presentation](../../docs/hdr.md) for capability gates and validation.

## The socket

- `AF_UNIX`, `SOCK_SEQPACKET`. One message per packet. Every packet is exactly 64 bytes (below), carrying at most
  one file descriptor as `SCM_RIGHTS`.
- xnuhost listens; the GPU host connects. The address is given to the GPU host as `--scanout SOCKET`: a filesystem
  path, `@name` for the abstract namespace, or `fd:N` for a connected socket xnuhost made with `socketpair` and left
  open across the GPU host's `exec` (then xnuhost does not listen at all). The default abstract name is
  `oneios-scanout`.
- One GPU host connection at a time. A second connection while one is open is refused (closed at once).
- Either side may close the socket at any time. Everything one connection established (the buffers, the frames)
  ends with it: the receiver removes every framebuffer it made from this connection's buffers once they are off the
  screen and closes their dma-buf fds; the GPU host takes every frame it sent back as released.
- After the link ends the GPU host connects again at its next presented frame, at most once every 500 ms (no retry
  loop runs while no frame is presented). With `fd:N` there is no reconnection: the link is over for good.

## The packet

All fields little-endian, no padding beyond what is listed. 64 bytes.

| Offset | Size | Field | Meaning |
|---|---|---|---|
| 0 | 4 | `magic` | the message kind (below) |
| 4 | 4 | `version` | `1` |
| 8 | 8 | `buffer` | the buffer's id (gralloc's 64-bit buffer id), unique for the life of the GPU host |
| 16 | 4 | `seq` | the frame's sequence number (1, 2, 3, ... per GPU host; never 0) |
| 20 | 4 | `flags` | as the message kind says |
| 24 | 4 | `width` | pixels |
| 28 | 4 | `height` | pixels |
| 32 | 4 | `stride` | bytes per row |
| 36 | 4 | `offset` | bytes |
| 40 | 4 | `fourcc` | DRM format |
| 44 | 4 | `refresh_mhz` | the refresh the GPU host paces to, in millihertz (120000); 0 unknown |
| 48 | 8 | `modifier` | DRM format modifier |
| 56 | 8 | `time_ns` | `CLOCK_MONOTONIC` nanoseconds, as the message kind says; 0 unknown |

A field a message kind does not use is 0 and is ignored by the receiver. A packet of another size, an unknown
`magic`, a `version` other than 1, or a file descriptor where none is allowed (or none where one is required) is a
protocol error: the side that sees it closes the link (closing any descriptor it received).

## GPU host to xnuhost

### `HELLO`: `magic = 0x4c48534f` ("OSHL")

The first packet of a connection. `width`, `height`, `fourcc`, `refresh_mhz` are the mode the GPU host draws.
No descriptor.

### `BUFFER`: `magic = 0x4642534f` ("OSBF")

A buffer of the ring, sent once per connection before its first `FRAME`. `buffer`, `width`, `height`, `stride`,
`offset`, `fourcc`, `modifier` are set. Exactly one descriptor: the buffer's dma-buf, a duplicate the receiver owns.

With nonzero HDR bits in `READY`, the GPU host can send a disposable AB30 `BUFFER` with
`flags=2` and a nonzero id before registering any buffers. The receiver imports it, tests SDR
and candidate HDR states with atomic `TEST_ONLY`, destroys the framebuffer, and replies with a
`READY` echoing the id in `buffer` and only the passing HDR bits. The sender waits at most 250 ms
at startup. The test creates no ring entry and receives no `RELEASED`. A new socket requires a
new test. Ordinary `BUFFER` packets keep flags zero.

The receiver imports it once: `DRM_IOCTL_PRIME_FD_TO_HANDLE` on the dma-buf, then `DRM_IOCTL_MODE_ADDFB2` with
`handles[0]`, `pitches[0] = stride`, `offsets[0] = offset`, the fourcc, and (with `DRM_MODE_FB_MODIFIERS` and
`modifier[0] = modifier`) the modifier where it is not `DRM_FORMAT_MOD_LINEAR`. It keeps the framebuffer by `buffer`
for the connection's life. A buffer it cannot import is answered by `RELEASED` for each of its frames without a
flip, and the receiver logs why once.

### `FRAME`: `magic = 0x5246534f` ("OSFR")

A presented frame in buffer `buffer`, sequence `seq`. `time_ns` is when iOS's compositor gave the swap (its
SwapEnd), 0 unknown. `flags` bit 0 (`ACQUIRE_FENCE`): exactly one descriptor is attached, a sync_file that signals
when the GPU has finished drawing the frame; without it the frame is ready now. Bits 1 and 2 select mutually exclusive full-range BT.2020 RGB
PQ and HLG respectively. Both clear means SDR, including in AB30. Other bits are zero. HDR needs
a successful test for that transfer and an AB30 buffer. Unqualified frames are released without display.
The receiver changes connector color in the same atomic request as the frame. A failed HDR commit
other than `EBUSY` withdraws that transfer with another `READY`.

The receiver flips it: an atomic commit of the primary plane's `FB_ID` with the plane's `IN_FENCE_FD` set to the
acquire fence (or -1), and the CRTC's `OUT_FENCE_PTR`. It never waits for the acquire fence on the CPU: the display
engine waits. It closes the acquire fence after the commit.

Frames come no faster than the GPU host's ring allows (at most `IMAGES` frames are unreleased at once). When a newer
`FRAME` arrives before an older one has been committed, the receiver may skip the older one (mailbox): it then
releases the skipped frame at once, with the skipped frame's own acquire fence attached as the release fence when
it had one (so the GPU host does not draw into it before the GPU finished it), or with no fence.

### `FORGET`: `magic = 0x4746534f` ("OSFG")

`buffer` will not be presented again on this connection (the GPU host replaced its queue). No descriptor. The
receiver removes its framebuffer once no commit shows or queues it, and closes its dma-buf.

## xnuhost to GPU host

### `READY`: `magic = 0x4452534f` ("OSRD")

Sent at connection (after the receiver has read `HELLO`) and whenever it changes. `flags` bit 0 (`SHOWING`): xnuhost
owns the panel and flips the frames it is sent. With bit 0 clear (One UI is in front, the panel is off, a mode set
is in progress) the GPU host sends no `FRAME`: it hands each presented image back to its queue at once and counts it
as dropped. `refresh_mhz` is the panel's current refresh (120000 at 120 Hz). No descriptor.

Bits 1 (PQ) and 2 (HLG) advertise candidate transfers, refined by the disposable buffer test above.
Peers without this extension leave these bits clear and continue to exchange SDR buffers.
The GPU host sends no `FRAME` before the first `READY` with `SHOWING`.

### `RELEASED`: `magic = 0x4c52534f` ("OSRL")

The frame `seq` (and its `buffer`) is off the screen and may be drawn into again. Every `FRAME` gets exactly one
`RELEASED`, shown or skipped. `flags` bit 0 (`RELEASE_FENCE`): exactly one descriptor is attached, a sync_file that
signals when the display engine has stopped reading the buffer; the GPU host's next draw into the buffer waits for
it on the GPU. `time_ns` is the host's monotonic timestamp just after the frame's atomic KMS commit succeeded,
or zero for a skipped frame. This measures software commit timing. Optical latency and GPU completion require
separate measurements.

The GPU host logs compact batches of successful commits while the panel is showing. In
`the scanout: KMS us 1000000 +8333,8334` the first stamp is absolute in monotonic microseconds.
Adding the deltas gives 1008333 and 1016667. A single stamp has no suffix. Batches are disjoint,
so include the gap between consecutive batches. The link reader flushes after a second of commit
time, at 128 stamps, on a panel transition or when the link closes. Allow for the replacing frame
and one batch of continued activity after a measured transition. A partial final batch may still
be pending if the display stops updating. Group by the embedded times, since a log line arrives
after the individual commits.

When a frame is released: a frame on the screen is released by the commit that replaces it. The receiver sends its
`RELEASED` either with that replacing commit's `OUT_FENCE_PTR` fence attached, as soon as the replacing commit is
made, or with no fence once the replacing commit's flip has completed. Releasing earlier (as soon as a newer frame
is committed, with the newer commit's out fence) keeps the ring short at 120 Hz: with `IMAGES = 4`, one buffer is
on the glass, one is queued in KMS, one is drawn by the GPU and one is free.

## Order and ownership, in short

1. GPU host connects, sends `HELLO`. xnuhost answers `READY` (`SHOWING` set once it owns the panel).
2. For each presented image: `BUFFER` (first time on this connection, dma-buf attached), then `FRAME` (acquire
   fence attached when there is one).
3. xnuhost commits the frame, and sends `RELEASED` for the frame it replaced (release fence attached when there is
   one).
4. On switch-back to One UI: `READY` without `SHOWING`; xnuhost releases every frame it still holds. On return:
   `READY` with `SHOWING`; the next presented image is flipped.
5. On close: each side drops all state of the connection; the receiver removes its framebuffers once they are off
   the screen.

Every received descriptor is owned by the receiver of the packet and must be closed by it (after the import for a
dma-buf only when the framebuffer is removed, after the commit for an acquire fence, after the GPU queue took it for
a release fence).

## The GPU host's switches for it

```
ikernel-gpuhost [-v] --scanout SOCKET [--mode WxH] [--scanout-images N] [--scanout-modifier HEX] GPU-SOCKET
```

`--display RELAY` (iDroid's Android app link) stays available; `--scanout` and `--display` are exclusive. The
GPU host's log lines for the link start with `the scanout:`; once a second while frames flow:
`the scanout: N frames to the panel in T s (P presents asked, R released, D dropped, W waits for release, H held)`.
