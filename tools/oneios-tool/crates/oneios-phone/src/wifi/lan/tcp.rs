//! TCP_INFO on the sending socket only. Unsupported fields are absent, never
//! reported as zero. These samples contain no peer or interface identifiers.
use std::net::TcpStream;

#[derive(Default)]
pub(super) struct Samples {
    initial: Option<Info>,
    queued: Option<Info>,
    max_rto_us: u32,
}

impl Samples {
    pub(super) fn start(stream: &TcpStream) -> Self {
        Self { initial: capture(stream), ..Self::default() }
    }

    // One snapshot at a completed blocking write. No timers, background
    // samplers or polling for ACKs. Retain only the last enqueue and peak RTO.
    pub(super) fn wrote(&mut self, stream: &TcpStream) {
        if self.initial.is_some() {
            self.queued = capture(stream);
            if let Some(s) = &self.queued {
                self.max_rto_us = self.max_rto_us.max(s.rto_us);
            }
        }
    }

    pub(super) fn after_receipt(&self, stream: &TcpStream) -> Option<String> {
        self.report(capture(stream)?)
    }

    fn report(&self, end: Info) -> Option<String> {
        let start = self.initial.as_ref()?;
        let mut fields = vec![format!(
            "LAN TCP retrans={} rtt_us={} cwnd_segs={} rto_us={} max_sample_rto_us={}",
            end.retrans,
            end.rtt_us,
            end.cwnd,
            end.rto_us,
            self.max_rto_us.max(end.rto_us)
        )];
        let mut add = |key: &str, value: Option<u64>| {
            if let Some(value) = value {
                fields.push(format!("{key}={value}"));
            }
        };
        add("min_rtt_us", end.min_rtt_us);
        add("reord_seen", end.reord_seen);
        add("rehash", end.rehash);
        add("timeouts", end.timeouts);
        add("rto_recovery_ms", end.rto_recovery_ms);
        add("app_limited", end.app_limited);
        let delta = |a: Option<u64>, b: Option<u64>| b?.checked_sub(a?);
        add("busy_us", delta(start.busy, end.busy));
        add("rwnd_limited_us", delta(start.rwnd, end.rwnd));
        add("sndbuf_limited_us", delta(start.sndbuf, end.sndbuf));
        if let Some(q) = &self.queued {
            // Count only kernel TCP busy time after enqueue. The wall-clock
            // tail also includes the receiver's EOF handling and ADB return.
            add("drain_busy_us", delta(q.busy, end.busy));
            add("queued_notsent_bytes", q.notsent);
            add("queued_unacked_segs", Some(q.unacked.into()));
        }
        add("final_notsent_bytes", end.notsent);
        add("final_unacked_segs", Some(end.unacked.into()));
        Some(fields.join(" "))
    }
}

#[derive(Default)]
struct Info {
    rto_us: u32,
    retrans: u32,
    rtt_us: u32,
    cwnd: u32,
    unacked: u32,
    min_rtt_us: Option<u64>,
    reord_seen: Option<u64>,
    rehash: Option<u64>,
    timeouts: Option<u64>,
    rto_recovery_ms: Option<u64>,
    app_limited: Option<u64>,
    busy: Option<u64>,
    rwnd: Option<u64>,
    sndbuf: Option<u64>,
    notsent: Option<u64>,
}

#[cfg(not(all(target_os = "linux", any(target_env = "gnu", target_env = "musl"))))]
fn capture(_: &TcpStream) -> Option<Info> {
    None
}

#[cfg(all(target_os = "linux", any(target_env = "gnu", target_env = "musl")))]
fn capture(stream: &TcpStream) -> Option<Info> {
    use std::os::fd::AsRawFd;
    let mut raw = [0u8; std::mem::size_of::<libc::tcp_info>()];
    let mut n = raw.len() as libc::socklen_t;
    // SAFETY: stream stays live and n describes exactly the writable buffer.
    let rc = unsafe {
        libc::getsockopt(stream.as_raw_fd(), libc::IPPROTO_TCP, libc::TCP_INFO, raw.as_mut_ptr().cast(), &mut n)
    };
    if rc != 0 {
        return None;
    }
    decode(raw.get(..n as usize)?)
}

#[cfg(all(target_os = "linux", any(target_env = "gnu", target_env = "musl")))]
fn decode(raw: &[u8]) -> Option<Info> {
    use libc::tcp_info;
    use std::mem::{offset_of, size_of};
    // The Linux ABI is append-only. Read complete native-endian fields at
    // libc's offsets so older kernels and shorter musl layouts stay valid.
    macro_rules! read {
        ($field:ident, $ty:ty) => {{
            let offset = offset_of!(tcp_info, $field);
            raw.get(offset..offset + size_of::<$ty>()).map(|b| <$ty>::from_ne_bytes(b.try_into().unwrap()))
        }};
    }
    // Linux packs delivery_rate_app_limited into the first bit of the
    // octet before tcpi_rto. glibc represents that byte as padding.
    let app_limited = read!(tcpi_delivery_rate, u64).map(|_| {
        let mask = if cfg!(target_endian = "little") { 1 } else { 0x80 };
        u64::from(raw[offset_of!(tcp_info, tcpi_rto) - 1] & mask != 0)
    });
    Some(Info {
        rto_us: read!(tcpi_rto, u32)?,
        retrans: read!(tcpi_total_retrans, u32)?,
        rtt_us: read!(tcpi_rtt, u32)?,
        cwnd: read!(tcpi_snd_cwnd, u32)?,
        unacked: read!(tcpi_unacked, u32)?,
        min_rtt_us: read!(tcpi_min_rtt, u32).filter(|&v| v != u32::MAX).map(u64::from),
        reord_seen: read!(tcpi_reord_seen, u32).map(u64::from),
        #[cfg(target_env = "gnu")]
        rehash: read!(tcpi_rehash, u32).map(u64::from),
        #[cfg(target_env = "gnu")]
        timeouts: read!(tcpi_total_rto, u16).map(u64::from),
        #[cfg(target_env = "gnu")]
        rto_recovery_ms: read!(tcpi_total_rto_time, u32).map(u64::from),
        app_limited,
        busy: read!(tcpi_busy_time, u64),
        rwnd: read!(tcpi_rwnd_limited, u64),
        sndbuf: read!(tcpi_sndbuf_limited, u64),
        notsent: read!(tcpi_notsent_bytes, u32).map(u64::from),
        #[cfg(target_env = "musl")]
        rehash: None,
        #[cfg(target_env = "musl")]
        timeouts: None,
        #[cfg(target_env = "musl")]
        rto_recovery_ms: None,
    })
}

#[cfg(test)]
mod tests {
    use super::*;

    #[cfg(all(target_os = "linux", any(target_env = "gnu", target_env = "musl")))]
    #[test]
    fn linux_tcp_info_stops_at_the_returned_length() {
        // Linux UAPI offsets independent of the libc offsets used to decode.
        let mut raw = [0u8; 248];
        raw[7] = if cfg!(target_endian = "little") { 1 } else { 0x80 };
        raw[8..12].copy_from_slice(&640_000u32.to_ne_bytes());
        raw[68..72].copy_from_slice(&31_000u32.to_ne_bytes());
        raw[100..104].copy_from_slice(&71u32.to_ne_bytes());
        raw[148..152].copy_from_slice(&215u32.to_ne_bytes());
        raw[168..176].copy_from_slice(&987_654u64.to_ne_bytes());
        raw[220..224].copy_from_slice(&5u32.to_ne_bytes());
        raw[236..240].copy_from_slice(&12u32.to_ne_bytes());
        raw[240..242].copy_from_slice(&3u16.to_ne_bytes());
        raw[244..248].copy_from_slice(&305u32.to_ne_bytes());
        assert!(decode(&raw[..103]).is_none());
        let old = decode(&raw[..104]).unwrap();
        assert_eq!((old.retrans, old.rtt_us, old.rto_us), (71, 31_000, 640_000));
        assert!(old.min_rtt_us.is_none() && old.app_limited.is_none());
        assert!(decode(&raw[..151]).unwrap().min_rtt_us.is_none());
        assert!(decode(&raw[..175]).unwrap().busy.is_none());
        assert!(decode(&raw[..223]).unwrap().reord_seen.is_none());
        let new = decode(&raw).unwrap();
        assert_eq!(
            (new.min_rtt_us, new.app_limited, new.busy, new.reord_seen),
            (Some(215), Some(1), Some(987_654), Some(5))
        );
        #[cfg(target_env = "gnu")]
        assert_eq!((new.rehash, new.timeouts, new.rto_recovery_ms), (Some(12), Some(3), Some(305)));
    }

    #[test]
    fn distinguishes_enqueued_from_delivered_and_discounts_preexisting_limits() {
        let samples = Samples {
            initial: Some(Info { busy: Some(500), rwnd: Some(5), sndbuf: Some(50), ..Info::default() }),
            queued: Some(Info { retrans: 1, notsent: Some(4096), unacked: 2, busy: Some(780), ..Info::default() }),
            max_rto_us: 2_560_000,
        };
        let line = samples
            .report(Info {
                retrans: 8,
                notsent: Some(0),
                busy: Some(900),
                rwnd: Some(300),
                sndbuf: Some(48),
                rto_us: 200_000,
                ..Info::default()
            })
            .unwrap();
        assert!(line.contains(" retrans=8 ") && line.contains(" max_sample_rto_us=2560000 "));
        assert!(line.contains(" queued_notsent_bytes=4096 ") && line.contains(" final_notsent_bytes=0 "));
        assert!(line.contains(" busy_us=400 rwnd_limited_us=295 "));
        assert!(line.contains(" drain_busy_us=120 "));
        assert!(!line.contains("sndbuf_limited_us") && !line.contains("app_limited"));
        assert!(Samples::default().report(Info::default()).is_none());
    }
}
