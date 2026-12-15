// SPDX-License-Identifier: MIT
//! One read-only NAS exchange on a private QMUX1 pipe at native power-on.
//! A missing subscription is a valid result. Never issue a registration request.
use super::*;
use std::time::{Duration, Instant};

fn reply<'a>(frame: &'a [u8], header: &[u8], indication: bool) -> Option<&'a [u8]> {
    if frame.first() != Some(&1)
        || usize::from(u16::from_le_bytes(frame.get(1..3)?.try_into().ok()?)) + 1 != frame.len()
    {
        return None;
    }
    let body = frame[3..].strip_prefix(header)?;
    let len = u16::from_le_bytes(body.get(..2)?.try_into().ok()?);
    let mut rest = &body[2..];
    if usize::from(len) != rest.len() {
        return None;
    }
    let mut result = None;
    let mut value = None;
    while !rest.is_empty() {
        let size = usize::from(u16::from_le_bytes(rest.get(1..3)?.try_into().ok()?));
        let (data, tail) = rest[3..].split_at_checked(size)?;
        match rest[0] {
            1 if value.replace(data).is_some() => return None,
            2 if result.replace(data).is_some() => return None,
            _ => {}
        }
        rest = tail;
    }
    if indication {
        result.is_none().then_some(value?)
    } else {
        (result? == [0; 4]).then_some(value?)
    }
}

pub(super) fn registration(frame: &[u8], cid: u8) -> Option<u8> {
    let ss = reply(frame, &[0x80, 3, cid, 2, 1, 0, 0x24, 0], false)?;
    serving_state(ss)
}

fn serving_state(ss: &[u8]) -> Option<u8> {
    let count = *ss.get(4)?;
    (ss.len() == 5 + usize::from(count) && ss[0] <= 4).then_some(ss[0])
}

// Only observe incoming, successful NAS Get Serving System replies and
// Serving System indications. The guest still receives the original bytes.
fn observation(frame: &[u8]) -> Option<u8> {
    let h = frame.get(3..11)?;
    if h[0] != 0x80 || h[1] != 3 || !(1..=254).contains(&h[2]) || h[6..8] != [0x24, 0] {
        return None;
    }
    let indication = match h[3] {
        2 => false,
        4 => true,
        _ => return None,
    };
    serving_state(reply(frame, h, indication)?)
}

impl Context {
    fn record(&self, value: u8) {
        let mut nas = self.shared.nas.lock().unwrap_or_else(|e| e.into_inner());
        if self.live() && nas.up() && (self.kind == PipeKind::Discovery || nas.guest[0]) {
            nas.registration = Some((self.generation, Instant::now(), value));
        }
    }

    pub(super) fn receive_startup(&self, bytes: &[u8]) {
        if !matches!(bytes.get(4), Some(0 | 3)) {
            return;
        }
        if let Some(tx) = self.startup.lock().unwrap_or_else(|e| e.into_inner()).as_ref() {
            if bytes.get(6) != Some(&4) && bytes.len() <= OB_MAX_PAYLOAD as usize {
                let _ = tx.try_send(bytes.to_vec());
            }
        }
    }

    pub(super) fn observe_serving(&self, bytes: &[u8]) {
        if let Some(value) = observation(bytes) {
            self.record(value);
        }
    }
}

impl Pipe {
    // No other request can enter this pipe before the worker returns. If the
    // release reply is lost, discard the entire pipe, including any late frames.
    pub(super) fn bootstrap(&self) -> Result<(), ()> {
        let (tx, rx) = mpsc::sync_channel(4);
        *self.context.startup.lock().unwrap_or_else(|e| e.into_inner()) = Some(tx);
        let deadline = Instant::now() + Duration::from_millis(300);
        let exchange = |frame: &[u8]| {
            self.push(0, frame);
            rx.recv_timeout(deadline.saturating_duration_since(Instant::now())).map_err(|_| ())
        };
        let alloc = exchange(&[1, 15, 0, 0, 0, 0, 0, 1, 0x22, 0, 4, 0, 1, 1, 0, 3])?;
        let Some(&[3, cid @ 1..=254]) = reply(&alloc, &[0x80, 0, 0, 1, 1, 0x22, 0], false) else { return Err(()) };
        let serving = exchange(&[1, 12, 0, 0, 3, cid, 0, 1, 0, 0x24, 0, 0, 0])?;
        let release = exchange(&[1, 16, 0, 0, 0, 0, 0, 2, 0x23, 0, 5, 0, 1, 2, 0, 3, cid])?;
        if reply(&release, &[0x80, 0, 0, 1, 2, 0x23, 0], false) != Some(&[3, cid][..]) {
            return Err(());
        }
        self.context.startup.lock().unwrap_or_else(|e| e.into_inner()).take();
        let value = registration(&serving, cid).ok_or(())?;
        self.context.record(value);
        xh_core::logi!("baseband: native QMUX1 startup NAS serving registration={value} (bridge client released)");
        Ok(())
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    #[test]
    fn validate_transaction_result_and_serving_length() {
        let f = [1, 28, 0, 0x80, 3, 7, 2, 1, 0, 0x24, 0, 16, 0, 2, 4, 0, 0, 0, 0, 0, 1, 6, 0, 2, 2, 2, 2, 1, 8];
        assert_eq!(registration(&f, 7), Some(2));
        for i in 0..f.len() {
            assert_eq!(registration(&f[..i], 7), None);
        }
        for i in [0, 1, 3, 4, 5, 6, 7, 9, 11, 14, 16, 21, 27] {
            let mut bad = f;
            bad[i] ^= 1;
            assert_eq!(registration(&bad, 7), None);
        }
    }
    #[test]
    fn unsolicited_report_is_distinct_from_a_startup_reply() {
        let mut f = [1, 21, 0, 0x80, 3, 7, 4, 0, 0, 0x24, 0, 9, 0, 1, 6, 0, 3, 2, 2, 2, 1, 8];
        assert_eq!(observation(&f), Some(3));
        assert_eq!(registration(&f, 7), None);
        f[6] = 2;
        assert_eq!(observation(&f), None);
        f[6] = 4;
        f[16] = 5;
        assert_eq!(observation(&f), None);
        f[16] = 1;
        f[4] = 2;
        assert_eq!(observation(&f), None);
    }
    #[test]
    fn native_discovery_consumes_private_replies_before_guest() {
        let (tx, rx) = mpsc::channel();
        let b = Backend::start_for_native_guest(
            true,
            Box::new(move |_, k, _| {
                let _ = tx.send(k);
            }),
        )
        .unwrap();
        assert!(b.try_set_native_power(true));
        assert_eq!(rx.recv_timeout(Duration::from_secs(3)).unwrap(), OB_BB_STATE);
        assert_eq!(b.registration(), Some(1));
        let iface = ObBbIf { iface: OB_BB_IF_QMUX1 }.to_bytes();
        assert!(b.try_push(OB_BB_OPEN, &iface));
        assert_eq!(rx.recv_timeout(Duration::from_secs(3)).unwrap(), OB_BB_STATE);
        assert!(b.try_push(OB_BB_DATA, &super::super::tests::qmux_ctl_get_cid(1, 3)));
        assert_eq!(rx.recv_timeout(Duration::from_secs(3)).unwrap(), OB_BB_DATA);
        b.reset();
        assert_eq!(b.registration(), None);
    }
}
