# Native rear camera streams and photo quality

## Boot 47 evidence

On the S24 Ultra, the camera provider enumerated the following routes. The maximum
is the largest YUV output within the current 4096×3072 still lane. An open can negotiate
less if the HAL rejects that size alongside preview. The stock Camera attempts in
`before-camera.log` reached only role 2 on the helper. The 4000×3000 acknowledgement
is the expected maximum for that front sensor.

| Guest role | Android camera ID | Open through | 35 mm equivalent, rounded | Maximum still | Minimum focus distance, diopters |
| --- | --- | --- | --- | --- | --- |
| 1 wide | 0 | directly | 22 mm | 4080×3060 | 10 |
| 2 front | 1 | directly | 25 mm | 4000×3000 | 5 |
| 3 ultrawide | 2 | directly | 14 mm | 4000×3000 | 20 |
| 4 tele3 | 6 | parent 0 | 61 mm | 4000×3000 | 2.5 |
| 5 tele5 | 7 | parent 0 | 113 mm | 4080×3060 | 1.25 |

## Lens inventory

Use `bin/camctl --backend auto inventory` in the staged runtime directory while
iOS is stopped. This chooses Camera2 NDK with the Android framework running,
otherwise the provider HAL. On devices where Camera2 reports only the logical
group, `bin/camctl --backend hal inventory` requests AIDL characteristics directly.
This command skips the capture core, sensor service stand-in, provider callback
registration and camera open. During an iOS session read the matching rows from
the current helper's initial enumeration. The helper adds the `oneios-camera: `
log prefix. Never join rows from unrelated sessions or back ends.

The command emits one ASCII line per assigned role. Its first word is
`oneios-camera-v1`. Each remaining word is a `key=value` pair separated by
whitespace. Missing values are `-`. Exit status 1 indicates an error or no
assigned roles. On development hosts, only explicit `--backend test` returns
synthetic records.

| Field | Meaning |
| --- | --- |
| `role` | `wide` (1), `front` (2), `ultrawide` (3), `tele3` (4), `tele5` (5) |
| `id_hex`, `parent_hex` | Lowercase hex of the UTF-8 camera IDs. An absent parent means the camera is listed directly. |
| `facing`, `logical` | `front` or `back`, and 1 for a declared logical multi-camera, otherwise 0 |
| `orientation` | Sensor mount in clockwise degrees, including an explicitly reported 0 |
| `still_w`, `still_h` | Largest even YUV output within the shared still lane, before trying simultaneous preview |
| `min_focus_d` | Closest focus in diopters. A known fixed-focus lens reports 0. |
| `equiv35_mm` | First advertised focal length times 43.27 mm divided by the sensor diagonal |
| `pixel_um` | Physical width in micrometres divided by the full pixel-array width. Binned outputs may have a different effective pitch. |
| `focal_mm`, `aperture` | First advertised focal length in millimetres and smallest advertised positive f-number |

Host tests check framing, an escaped physical ID and parent, missing values,
fixed focus, zero-degree orientation, aperture selection, full-array versus
cropped pitch, the still-lane ceiling, and rejection of implicit test data.
Confirm the staged records against actual hardware before claiming a new device.

### Native firmware profile selection

`oneios_fwprep::camera_inventory::parse_inventory` consumes one complete
`camctl inventory` stdout stream. It requires usable wide and front rows. It
includes the ultrawide and a shared V54 telephoto port when present. With both
telephotos, the 3× supplies the port's base optics. A 5×-only phone supplies its
own measurements there. Sensor switching stays in the runtime. Duplicate IDs
or roles, contradictory parents and facing, partial records and unusable still
geometry reject the whole input. An unlisted logical parent is allowed because
the helper emits only assigned roles. No Android IDs enter the plist.

The parser copies the default-mode pixel pitch unchanged. A sensor whose
default array is already binned thus retains its effective pitch. Neither a
smaller output size nor the RAW Bayer grouping proves further YUV binning.
It uses the physical focal length in millimetres. A reported positive focus
range maps to the movable-lens profile and a rounded `1000 / diopters` mm
minimum. Zero identifies fixed focus and missing optics stay absent. Actual
AF modes and manual controls remain subject to the camera's request keys.

The parser has host coverage for five roles, a smaller Samsung lens set,
fixed focus, absent values and malformed or duplicate rows. Run
`cargo test --locked -p oneios-fwprep camera_inventory::` in
`tools/oneios-tool/`. The parser does not choose a fallback device profile.

## Fixes

A host fixture exposed two fallback errors. After the primary denied access, a
subsequent telephoto start reused primary ID 3 instead of secondary ID 6 behind
parent 0. In another test a secondary listing only wide and front incorrectly
acknowledged a 5× open. The bridge now selects a matching role and facing before
negotiating the active camera's sizes, frame rate and orientation. A failed
alternate open does not take over later starts. When a requested lens is absent
from the alternate inventory, the original open error survives. This concerns
Camera2 versus provider fallback. The iOS bridge's explicit choice of an available
role on a phone with fewer lenses still reports the chosen role.

The native socket regression originally sent a 4000×3000 still limit on a live lens
change after the first lens acknowledged that size. With a lens advertising 4080×3060,
1920×1080 and 1440×1080, the same-aspect selection then chose 1440×1080. Every
`SelectRole` now requests the full lane, just as the first start does. The helper picks
the sensor size independently and reports the negotiated mode. The parallel packer
still honors the dimensions already sent to the iOS client.

An ordinary shutter request used the preview intent (1). The Android HAL now fetches
the provider's still template once for a configured photo stream and uses still intent
(2) on each shot, even without flash or bracketing. The helper preserves vendor defaults
and applies exposure, zoom and focus for the active lens. A missing or malformed photo
template falls back to preview defaults with photo intent. An explicit restore prevents
the next preview request from inheriting one-shot settings. The NDK path is unchanged.

## One private Camera capture

With a live native iPhone session, first open Camera, set Photo mode and select
the lens. Confirm the shutter location and a non-sensitive scene. For a single
authorized test shot, run the following from the repository root. Replace X and Y
with the shutter center in screen percentages across and down.

```sh
tools/oneios-tool/target/debug/oneios-tool phone camera-photo out/rear-wide --tap X Y
```

The command checks the current takeover and lit display, sends a single touch
and lift, and allows one 12-second Photos save window. It compares the names
in the numbered camera folders before and after the tap. It requires one new
HEIC or JPEG with a current timestamp and checks the live engine PID throughout.
An interrupted session, stale file, ambiguous result, link or malformed container
prevents saving. Choose a fresh base in an existing directory without links.
The command writes a new local `out/rear-wide.HEIC` or `out/rear-wide.JPG` with
mode `0600` and leaves the original in iOS Photos. The copy includes original
metadata, potentially including location. Keep it private. There is no retry.
If a copy fails, check Camera and Photos before considering another shot.

The host fixture delivered byte-identical JPEG and HEIC files and one tap each.
The tests cover older files, multiple additions, links, changed PID, output
collisions and container truncation. Device capture remains to be verified.

## Verification

Run these commands from `runtime/`.

```sh
cargo test --locked -p onecamera
cargo test --locked -p xnuhost --lib camera_link::
cargo clippy --locked -p onecamera --all-targets -- -D warnings
```

Host-tested and Android arm64 cross-built. Phone verification is pending. Stage matching
`bin/xnuhost`, `bin/oneios-camera` and the guest ISP provider. For each lens compare
`hal: opening cam` and the physical ID with `role N started` and `role N streaming`.
Check for a logical retry separately. A logical zoom fallback cannot establish that
the requested telephoto sensor supplied the image. Verify the dimensions of the
dedicated `hal: still` and the saved photo, focus on near and far subjects, then check
preview recovery and color. The guest may encode a different size from the HAL output.
The host fixes do not explain a guest camera graph failure before the rear open.
