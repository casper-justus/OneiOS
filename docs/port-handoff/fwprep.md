# Firmware preparation port

## A. AEA and small modules

Slice A is complete.
The macOS watermark uses the image crate with JPEG support.
Done:
- `flags.rs` (`FlagSet`), `plistx.rs` (binary/XML plist helpers), `util.rs` (`Error`, `Result`, `TICK_INTERVAL`, file/atomic helpers), `readat.rs` (`ReadAt`, `Section`, `ReadAtStream`).
- `localfd.rs` (`receive_firmware_fd`: SCM_RIGHTS single-fd handoff over private Unix socket, rejecting invalid messages and closing extra descriptors).
- `localipsw.rs` (`open_local_ipsw`, `parse_local_ipsw`, `IpswMember`, `LocalIpsw::section`, `LocalIpsw::tree`, ZIP64 and CRC verification).
- `aea/` (`Metadata`, `read_metadata`, `info`, `fetch_fcs_key`, `FcsDial`, `DEFAULT_DIAL`, `decrypt`/`decrypt_file`, `Reader`, `Compression`; LZFSE/LZVN/LZBITMAP/LZMA/ZLIB codecs, SHA-256/Murmur64 checksums, multi-threaded cluster decrypt + padding verification, concurrent LRU single-flight `ReadAt` reader).
- `identity.rs` (`IDENTITY_FILE`, `PHONE_MODEL`, `panel_for_model`, `write_identity` using `registry::DtNode::prop`).
- `lib.rs` (`USAGE`, `dispatch`, `run`, `main_args` matching `main.go` subcommand dispatch and exit codes 0/1/2).

Checks: `cd tools/oneios-tool && cargo test -p oneios-fwprep --offline` passes (58/58 tests, 0 warnings); `rustfmt --edition 2021 --check` passes on all slice A files. Not booted on phone (host-tested only).

## B. Cache and registry

The ordered OSSerializeBinary values, DeviceTree and registry node types, and shared service helpers are available to the macOS port. The remaining registry, migration, and cache logic is in progress. The workspace check reached fwprep but was blocked by unfinished data, launchd, and macOS modules.

## C. macOS

## D. Launchd, image, install, data, and camera
