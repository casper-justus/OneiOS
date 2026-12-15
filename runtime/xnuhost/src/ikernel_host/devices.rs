// SPDX-License-Identifier: MIT
//! The battery and torch links (Unix stream sockets ikernel serves in its scratch folder, unixlink.rs), the speaker
//! (the audio link, TCP panel port + 1) and its volume (the volume link, `volume.sock` beside the root), on OneiOS's
//! own bridges:
//!
//! - battery: onebridges::battery (the power_supply nodes or the health HAL; it wakes on a change, no timer of ours)
//!   to 'IDBT'. The first report goes as soon as the link is up: ikernel waits up to 2 s for it before launchd.
//! - torch: ikernel sends 'IDTR' (on with a level, off, release); xnuhost drives the rear LED through OneiOS's camera
//!   helper (`bin/oneios-camera`, started at the first request) and answers 'IDTS' (available, on, has flash, on/off
//!   only). Off at the end.
//! - audio: 'IDAU' (rate, channels, bits) then interleaved PCM; 16-bit PCM goes to OneiOS's AAudio helper
//!   (`bin/oneios-audio`, One UI's audioserver), scaled by the volume link's last 'IDVL' (0..1). Other sample sizes
//!   are read and dropped with one line.

use std::io::{Read, Write};
use std::net::{SocketAddr, TcpStream};
use std::os::unix::net::UnixStream;
use std::sync::atomic::{AtomicU32, Ordering};
use std::sync::{Arc, Mutex};

use onebridges::audio::{proto::AU_MAX_FRAMES, AudioBackend, AudioHelper};
use onebridges::battery::{self as bat, Sample};
use onecamera::link::Camera;
use xh_core::{loge, logi};

use super::control_link::{BridgeState, ControlReporter};
use super::wire::{self, AudioFormat, BatteryReport, TorchRequest, TorchStatus};

// ---- battery ---------------------------------------------------------------------------------------------------------

/// A battery bridge sample as the link carries it.
pub fn battery_report(s: &Sample) -> BatteryReport {
    let status = if !s.present {
        wire::BATTERY_STATUS_UNKNOWN
    } else if s.full {
        wire::BATTERY_STATUS_FULL
    } else if s.charging {
        wire::BATTERY_STATUS_CHARGING
    } else if s.plugged {
        wire::BATTERY_STATUS_NOT_CHARGING
    } else {
        wire::BATTERY_STATUS_DISCHARGING
    };
    let known = |v: i32, lo: i32, hi: i32, none: i32| if v == bat::UNKNOWN { none } else { v.clamp(lo, hi) };
    BatteryReport {
        percent: s.percent.min(100) as i32,
        status,
        plugged: if s.plugged { wire::BATTERY_PLUGGED_USB } else { 0 },
        present: i32::from(s.present),
        temperature: known(s.temp_deci_c, -2731, 2000, 250),
        millivolts: s.voltage_mv.min(100_000) as i32,
        milliamps: known(s.current_ma, -100_000, 100_000, 0),
        charge: if s.full_mah > 0 { (s.full_mah as u64 * u64::from(s.percent.min(100)) / 100) as i32 } else { -1 },
        cycles: if s.cycles > 0 { s.cycles as i32 } else { -1 },
    }
}

/// The battery bridge, feeding the link once it is connected.
pub struct Battery {
    bridge: Option<bat::Battery>,
    link: Arc<Mutex<Option<UnixStream>>>,
}

fn send_battery(link: &Mutex<Option<UnixStream>>, s: &Sample) {
    let r = battery_report(s);
    if !r.valid() {
        return;
    }
    let mut l = link.lock().unwrap_or_else(|e| e.into_inner());
    if let Some(sock) = l.as_mut() {
        if let Err(e) = sock.write_all(&r.encode()) {
            logi!("ikernel: battery link: a write failed ({}): closed", e);
            *l = None;
        }
    }
}

impl Battery {
    pub fn open() -> Battery {
        let bridge = bat::Battery::open(&bat::Options::from_env());
        if bridge.is_none() {
            loge!("ikernel: battery: the bridge did not open: iOS gets no battery readings");
        }
        Battery { bridge, link: Arc::new(Mutex::new(None)) }
    }

    /// The link is up: the current reading now, then each change.
    pub fn connected(&self, sock: UnixStream) {
        let _ = sock.set_write_timeout(Some(std::time::Duration::from_millis(100)));
        *self.link.lock().unwrap_or_else(|e| e.into_inner()) = Some(sock);
        let Some(b) = &self.bridge else { return };
        let s = match b.query() {
            Ok(s) | Err(s) => s,
        };
        send_battery(&self.link, &s);
        logi!("ikernel: battery link: connected, {}%{}", s.percent, if s.charging { " charging" } else { "" });
        let link = self.link.clone();
        b.listen(Some(Arc::new(move |s: &Sample| send_battery(&link, s))));
    }

    pub fn close(&mut self) {
        if let Some(b) = self.bridge.take() {
            b.listen(None);
            b.close();
        }
        self.link.lock().unwrap_or_else(|e| e.into_inner()).take();
    }
}

// ---- torch -----------------------------------------------------------------------------------------------------------

/// The 'IDTS' for a torch that is on or off (the camera helper's LED is on/off: max strength 1).
pub fn torch_status(available: bool, on: bool) -> TorchStatus {
    let mut flags = wire::TORCH_BRIDGE_ENABLED;
    if available {
        flags |= wire::TORCH_AVAILABLE | wire::TORCH_HAS_FLASH | wire::TORCH_CAPABILITY;
    }
    if on {
        flags |= wire::TORCH_ON;
    }
    TorchStatus { flags, max_strength: u32::from(available), level: if on { 1.0 } else { 0.0 } }
}

/// What a request makes of the LED: Some(level in milli-units, 0 off).
pub fn torch_level(r: TorchRequest) -> u32 {
    match r {
        TorchRequest::On(l) if l > 0.0 => ((l * 1000.0).round() as u32).clamp(1, 1000),
        _ => 0,
    }
}

/// Serves the torch link on its own thread until it ends; the LED off at the end.
pub fn torch_main(mut sock: UnixStream, helper_path: String) {
    let mut camera: Option<Camera> = None;
    let mut on = false;
    let mut available = std::path::Path::new(&helper_path).is_file();
    let _ = sock.write_all(&torch_status(available, false).encode());
    logi!("ikernel: torch link: connected (helper {})", if available { "present" } else { "missing" });
    loop {
        let mut b = [0u8; 12];
        if sock.read_exact(&mut b).is_err() {
            break;
        }
        let req = match TorchRequest::decode(&b) {
            Ok(r) => r,
            Err(e) => {
                loge!("ikernel: torch link: {}: closed", e);
                break;
            }
        };
        let milli = torch_level(req);
        if available && camera.is_none() && milli > 0 {
            camera = Camera::helper(&helper_path, None);
            available = camera.is_some();
        }
        if let Some(c) = &camera {
            match c.set_torch(0, milli) {
                Ok(()) => on = milli > 0,
                Err(e) => loge!("ikernel: torch: the LED did not change (errno {})", e),
            }
        }
        logi!("ikernel: torch {:?}: {}", req, if on { "on" } else { "off" });
        if sock.write_all(&torch_status(available, on).encode()).is_err() {
            break;
        }
    }
    if let Some(c) = camera {
        if on {
            let _ = c.set_torch(0, 0);
        }
        c.close();
    }
    logi!("ikernel: torch link ended");
}

// ---- audio and volume ------------------------------------------------------------------------------------------------

/// The speaker's volume from the volume link, as f32 bits (1.0 until iOS says).
pub struct Volume(AtomicU32);

impl Default for Volume {
    fn default() -> Self {
        Volume(AtomicU32::new(1.0f32.to_bits()))
    }
}

impl Volume {
    pub fn get(&self) -> f32 {
        f32::from_bits(self.0.load(Ordering::Relaxed))
    }
    pub fn set(&self, v: f32) {
        self.0.store(v.to_bits(), Ordering::Relaxed);
    }
}

/// Reads the volume link at `path` until it ends.
pub fn volume_main(path: String, volume: Arc<Volume>) {
    let mut s = match UnixStream::connect(&path) {
        Ok(s) => s,
        Err(e) => {
            loge!("ikernel: volume link: cannot connect to {}: {}", path, e);
            return;
        }
    };
    logi!("ikernel: volume link: connected to {}", path);
    let mut b = [0u8; 8];
    while s.read_exact(&mut b).is_ok() {
        match wire::decode_volume(&b) {
            Ok(v) => {
                volume.set(v);
                logi!("ikernel: volume {:.2}", v);
            }
            Err(e) => {
                loge!("ikernel: volume link: {}: closed", e);
                break;
            }
        }
    }
}

/// 16-bit little-endian PCM scaled by `gain` into `out` (cleared first).
pub fn scale_pcm(bytes: &[u8], gain: f32, out: &mut Vec<i16>) {
    out.clear();
    let g = gain.clamp(0.0, 1.0);
    out.extend(bytes.as_chunks::<2>().0.iter().map(|b| {
        let s = i16::from_le_bytes(*b);
        if g >= 1.0 {
            s
        } else {
            (f32::from(s) * g) as i16
        }
    }));
}

/// Streams 16-bit PCM from `reader` (keeping incomplete frame bytes across reads so TCP splits never misalign samples
/// or swap stereo channels), scales by `volume`, doubles mono to stereo, and calls `sink` with interleaved stereo i16.
fn pump_pcm(mut reader: impl Read, f: AudioFormat, playable: bool, volume: &Volume, mut sink: impl FnMut(&[i16])) {
    let frame_bytes = f.frame_bytes().max(1);
    // A normal CoreAudio write is 512 frames. A 10 ms read split each one into 480 + 32,
    // doubling packet traffic and presenting tiny "periods" to the audio clock. This is a
    // maximum, not a read_exact: forward even a short packet immediately.
    let chunk = AU_MAX_FRAMES as usize * frame_bytes;
    let mut buf = vec![0u8; chunk];
    let mut pcm: Vec<i16> = Vec::with_capacity(chunk / 2);
    let mut stereo: Vec<i16> = Vec::with_capacity(chunk);
    let mut carry = 0usize;
    loop {
        let n = match reader.read(&mut buf[carry..]) {
            Err(e) if e.kind() == std::io::ErrorKind::Interrupted => continue,
            Ok(0) | Err(_) => break,
            Ok(n) => n,
        };
        if !playable {
            continue;
        }
        let total = carry + n;
        let usable = total - (total % frame_bytes);
        if usable > 0 {
            scale_pcm(&buf[..usable], volume.get(), &mut pcm);
            let out: &[i16] = if f.channels == 1 {
                stereo.clear();
                stereo.extend(pcm.iter().flat_map(|&v| [v, v]));
                &stereo
            } else {
                &pcm
            };
            sink(out);
        }
        let rem = total - usable;
        if rem > 0 {
            buf.copy_within(usable..total, 0);
        }
        carry = rem;
    }
}

/// Spawn the helper at format negotiation, but open AAudio only on the first complete PCM frame.
/// IDAU can sit idle for minutes after its header. Opening on the header made the MMAP
/// watchdog demote the stream before a single sample arrived on Boot 36.
pub fn audio_main(
    addr: SocketAddr,
    helper_path: String,
    volume: Arc<Volume>,
    helper: Arc<Mutex<Option<AudioHelper>>>,
    control: Option<ControlReporter>,
) {
    let mut s = match TcpStream::connect(addr) {
        Ok(s) => s,
        Err(e) => {
            loge!("ikernel: audio link: cannot connect to {}: {}", addr, e);
            return;
        }
    };
    let mut h = [0u8; 16];
    if s.read_exact(&mut h).is_err() {
        return;
    }
    let f = match AudioFormat::decode(&h) {
        Ok(f) => f,
        Err(e) => {
            loge!("ikernel: audio link: {}: closed", e);
            return;
        }
    };
    logi!("ikernel: audio link: {} Hz, {} channels, {} bits", f.rate, f.channels, f.bits);
    let playable = f.bits == 16 && (1..=2).contains(&f.channels);
    if playable {
        let mut hp = helper.lock().unwrap_or_else(|e| e.into_inner());
        if hp.is_none() {
            *hp = AudioHelper::spawn(&helper_path);
        }
    } else {
        loge!(
            "ikernel: audio link: {} bits x {} channels is not played (16-bit mono or stereo only)",
            f.bits,
            f.channels
        );
    }
    let passthrough = f.rate == 48_000 && f.channels == 2 && f.bits == 16;
    let mut started = false;
    let mut failed_frames = 0u64;
    let mut queued_frames = 0u64;
    pump_pcm(s, f, playable, &volume, |out| {
        let hp = helper.lock().unwrap_or_else(|e| e.into_inner());
        let Some(a) = hp.as_ref() else { return };
        let result = if started {
            Ok(())
        } else if passthrough {
            a.start_native_stereo()
        } else {
            a.start(true, f.rate, 2)
        };
        let result = result.and_then(|()| {
            started = true;
            a.write_native_packet(out)
        });
        drop(hp);
        let frames = (out.len() / 2) as u64;
        match result {
            Ok(()) => {
                if queued_frames == 0 {
                    logi!("ikernel: audio: first PCM, {} frames, passthrough={}", frames, passthrough);
                    if let Some(c) = &control {
                        c.report(|r| r.bridges.audio = BridgeState::Ready);
                    }
                }
                queued_frames += frames;
            }
            Err(e) => {
                if failed_frames == 0 {
                    loge!("ikernel: audio: speaker packet rejected (errno {})", e);
                }
                failed_frames += frames;
            }
        }
    });
    if started {
        if let Some(a) = helper.lock().unwrap_or_else(|e| e.into_inner()).as_ref() {
            let _ = a.stop(true);
        }
    }
    if let Some(c) = &control {
        c.report(|r| r.bridges.audio = BridgeState::Idle);
    }
    logi!("ikernel: audio link ended: {} frames queued, {} rejected", queued_frames, failed_frames);
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn battery_readings_become_valid_reports() {
        let s = Sample {
            percent: 80,
            present: true,
            plugged: true,
            charging: true,
            temp_deci_c: 312,
            voltage_mv: 4100,
            current_ma: 1500,
            full_mah: 5000,
            cycles: 0,
            ..Sample::default()
        };
        let r = battery_report(&s);
        assert!(r.valid());
        assert_eq!(
            (r.percent, r.status, r.plugged, r.charge, r.cycles),
            (80, wire::BATTERY_STATUS_CHARGING, 2, 4000, -1)
        );
        let unknown = Sample { temp_deci_c: bat::UNKNOWN, current_ma: bat::UNKNOWN, ..Sample::default() };
        let r = battery_report(&unknown);
        assert!(r.valid(), "{r:?}");
        assert_eq!(r.status, wire::BATTERY_STATUS_UNKNOWN);
        let full = Sample { present: true, plugged: true, full: true, percent: 100, ..Sample::default() };
        assert_eq!(battery_report(&full).status, wire::BATTERY_STATUS_FULL);
        let draining = Sample { present: true, percent: 30, ..Sample::default() };
        assert_eq!(battery_report(&draining).status, wire::BATTERY_STATUS_DISCHARGING);
    }

    #[test]
    fn torch_requests_and_status() {
        assert_eq!(torch_level(TorchRequest::On(0.5)), 500);
        assert_eq!(torch_level(TorchRequest::On(0.0001)), 1);
        assert_eq!(torch_level(TorchRequest::Off), 0);
        assert_eq!(torch_level(TorchRequest::Release), 0);
        let s = torch_status(true, true);
        assert_eq!(s.flags & wire::TORCH_ON, wire::TORCH_ON);
        assert_eq!(s.max_strength, 1);
        assert_eq!(torch_status(false, false).flags, wire::TORCH_BRIDGE_ENABLED);
    }

    #[test]
    fn volume_scales_pcm() {
        let bytes: Vec<u8> = [1000i16, -2000, 32767].iter().flat_map(|s| s.to_le_bytes()).collect();
        let mut out = Vec::new();
        scale_pcm(&bytes, 1.0, &mut out);
        assert_eq!(out, [1000, -2000, 32767]);
        scale_pcm(&bytes, 0.5, &mut out);
        assert_eq!(out, [500, -1000, 16383]);
        scale_pcm(&bytes, 0.0, &mut out);
        assert_eq!(out, [0, 0, 0]);
        let v = Volume::default();
        assert_eq!(v.get(), 1.0);
        v.set(0.25);
        assert_eq!(v.get(), 0.25);
    }

    #[test]
    fn native_pcm_preserves_stereo_periods_and_every_s16_value_through_interrupts() {
        struct InterruptedPeriod<'a>(&'a [u8], bool);
        impl Read for InterruptedPeriod<'_> {
            fn read(&mut self, out: &mut [u8]) -> std::io::Result<usize> {
                self.1 = !self.1;
                if self.1 {
                    return Err(std::io::ErrorKind::Interrupted.into());
                }
                let cap = out.len().min(512 * 4);
                self.0.read(&mut out[..cap])
            }
        }
        let format = AudioFormat { rate: 48_000, channels: 2, bits: 16 };
        let raw: Vec<u8> = (i16::MIN..=i16::MAX).flat_map(i16::to_le_bytes).collect();
        let mut emitted = Vec::new();
        pump_pcm(InterruptedPeriod(&raw, false), format, true, &Volume::default(), |out| {
            assert_eq!(out.len(), 512 * 2);
            emitted.extend(out.iter().flat_map(|sample| sample.to_le_bytes()));
        });
        assert_eq!(emitted, raw);
        pump_pcm(&raw[..3], format, true, &Volume::default(), |_| panic!("incomplete frame must not start AAudio"));
    }

    #[test]
    fn pcm_carry_preserves_alignment_across_odd_splits() {
        struct Chunked<'a> {
            chunks: &'a [&'a [u8]],
            idx: usize,
        }
        impl Read for Chunked<'_> {
            fn read(&mut self, out: &mut [u8]) -> std::io::Result<usize> {
                let Some(&c) = self.chunks.get(self.idx) else { return Ok(0) };
                self.idx += 1;
                let n = c.len().min(out.len());
                out[..n].copy_from_slice(&c[..n]);
                Ok(n)
            }
        }
        let samples: [i16; 4] = [100, -200, 300, -400];
        let raw: Vec<u8> = samples.iter().flat_map(|s| s.to_le_bytes()).collect();
        // Split across 1, 2, 2, 3 byte chunks: odd boundaries must not shift samples or swap L/R.
        let chunks: [&[u8]; 4] = [&raw[0..1], &raw[1..3], &raw[3..5], &raw[5..8]];
        let v = Volume::default();
        v.set(0.5);
        let mut got = Vec::new();
        pump_pcm(
            Chunked { chunks: &chunks, idx: 0 },
            AudioFormat { rate: 48_000, channels: 2, bits: 16 },
            true,
            &v,
            |o| {
                assert_eq!(o.len() % 2, 0, "whole stereo frames only");
                got.extend_from_slice(o);
            },
        );
        assert_eq!(got, [50, -100, 150, -200]);

        // Mono input doubled to stereo across odd splits.
        let mono_raw: Vec<u8> = [400i16, -600].iter().flat_map(|s| s.to_le_bytes()).collect();
        let mono_chunks: [&[u8]; 3] = [&mono_raw[0..1], &mono_raw[1..3], &mono_raw[3..4]];
        let mut mono_got = Vec::new();
        pump_pcm(
            Chunked { chunks: &mono_chunks, idx: 0 },
            AudioFormat { rate: 48_000, channels: 1, bits: 16 },
            true,
            &v,
            |o| mono_got.extend_from_slice(o),
        );
        assert_eq!(mono_got, [200, 200, -300, -300]);
    }

    #[test]
    fn volume_and_torch_links_roundtrip_over_unix_sockets() {
        use std::os::unix::net::UnixListener;

        let dir = std::env::temp_dir().join(format!("xnuhost-devices-{}", std::process::id()));
        let _ = std::fs::remove_dir_all(&dir);
        std::fs::create_dir_all(&dir).unwrap();
        let vpath = dir.join("volume.sock");
        let vl = UnixListener::bind(&vpath).unwrap();
        let vol = Arc::new(Volume::default());
        let vol2 = vol.clone();
        let vp = vpath.to_str().unwrap().to_owned();
        let vt = std::thread::spawn(move || volume_main(vp, vol2));
        let (mut vs, _) = vl.accept().unwrap();
        vs.write_all(&wire::encode_volume(0.4)).unwrap();
        vs.write_all(&wire::encode_volume(0.75)).unwrap();
        drop(vs);
        vt.join().unwrap();
        assert!((vol.get() - 0.75).abs() < 1e-6);

        let (mut server, client) = UnixStream::pair().unwrap();
        let tt = std::thread::spawn(move || torch_main(client, "/nonexistent/oneios-camera".into()));
        let mut status = [0u8; 16];
        server.read_exact(&mut status).unwrap();
        assert_eq!(&status[..4], b"IDTS");
        assert_eq!(u32::from_le_bytes(status[4..8].try_into().unwrap()), wire::TORCH_BRIDGE_ENABLED);
        server.write_all(&TorchRequest::Off.encode()).unwrap();
        server.read_exact(&mut status).unwrap();
        assert_eq!(&status[..4], b"IDTS");
        drop(server);
        tt.join().unwrap();

        let _ = std::fs::remove_dir_all(&dir);
    }
}
