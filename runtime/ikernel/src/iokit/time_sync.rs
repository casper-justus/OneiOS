// SPDX-License-Identifier: GPL-3.0-or-later
//! Local TimeSync clock services for iPhone. Both nanosecond timelines are
//! derived from the same Mach counter. No network oscillator is implied.

use super::{
    chain, conforms, kIOReturnBadArgument, kIOReturnUnsupported, kvs, make_num, vstr, Node, Reader, ReplySpec, T,
};
use crate::commpage::{kTimebaseDenom as DENOM, kTimebaseNumer as NUMER};

pub(super) const CLIENT_TYPE: u32 = 42;
const MANAGER: &[u8] = b"IOTimeSyncClockManager";
const CLOCK: &[u8] = b"IOTimeSyncService";
const LOCAL: &[u8] = b"OneiOSMachClock";
const TRANSLATION: &[u8] = b"OneiOSMachTranslationClock";
const LOCAL_MANAGER: &[u8] = b"OneiOSMachClockManager";
const MAX_BATCH: usize = 12;

pub(super) fn local(node: &Node) -> bool {
    matches!((node.cls.as_slice(), node.name.as_slice()), (MANAGER, LOCAL_MANAGER) | (CLOCK, LOCAL | TRANSLATION))
}

pub(super) fn publish(nodes: &mut Vec<Node>) {
    if nodes.iter().any(|n| conforms(n, MANAGER) || conforms(n, CLOCK)) {
        return;
    }
    let Some(parent) = nodes.iter().position(|n| n.cls == b"IOResources") else { return };
    let top = nodes.iter().map(|n| n.id).max().unwrap_or_default();
    // 24B156 TSDClockManager gets the base clock ID from selector 0 and
    // matches the translation service at base + 1. Reserve both together.
    if top >= u64::MAX - 3 {
        return;
    }
    let manager = nodes.len();
    for (index, (cls, name, provider, parent)) in [
        (MANAGER, LOCAL_MANAGER, b"IOResources".as_slice(), parent),
        (CLOCK, LOCAL, MANAGER, manager),
        (CLOCK, TRANSLATION, MANAGER, manager),
    ]
    .into_iter()
    .enumerate()
    {
        let id = top + index as u64 + 1;
        let mut n = Node {
            name: name.to_vec(),
            cls: cls.to_vec(),
            id,
            planes: 1,
            parent: parent as i32,
            chain: chain(&[cls, b"IOService", b"IORegistryEntry", b"OSObject"]),
            ..Node::default()
        };
        n.props.t = T::kDict;
        n.props.dict = kvs(vec![
            (b"IOClass", vstr(cls)),
            (b"IOProviderClass", vstr(provider)),
            (b"ClockIdentifier", make_num(if index == 0 { id + 1 } else { id }, 64)),
        ]);
        if index > 0 {
            n.props.dict.push((b"ClockName".to_vec(), vstr(name)));
        }
        let at = nodes.len() as i32;
        nodes[parent].children.push(at);
        nodes.push(n);
    }
}

// Use an integer transform over the whole uptime. Periodic re-anchoring or a
// cached floating-point ratio would let one domain drift relative to the other.
fn scale(value: u64, to_ns: bool) -> Result<u64, i32> {
    if value == u64::MAX {
        return Err(kIOReturnBadArgument);
    }
    let (num, den) = if to_ns { (NUMER, DENOM) } else { (DENOM, NUMER) };
    // Match Mach's truncation on reads. Nearest tick in the inverse recovers
    // the source even when its exact wall duration has fractional nanoseconds.
    let rounding = if to_ns { 0 } else { den / 2 };
    let result = (u128::from(value) * u128::from(num) + u128::from(rounding)) / u128::from(den);
    if result >= u128::from(u64::MAX) {
        return Err(kIOReturnBadArgument);
    }
    Ok(result as u64)
}

fn method(node: &Node, selector: u32, input: &[u64], output: &mut [u64]) -> Result<(), i32> {
    if node.cls == MANAGER {
        return match (selector, input, output) {
            (0, [], [id]) => {
                *id = node.props.get(b"ClockIdentifier").ok_or(kIOReturnBadArgument)?.num;
                Ok(())
            }
            // TimeSyncTime here is mach_absolute_time, including its epoch and rate.
            (15, [], [mach]) => {
                *mach = 1;
                Ok(())
            }
            (0 | 15, _, _) => Err(kIOReturnBadArgument),
            // In particular, Add/Remove gPTP (5/6) need a real PTP backend.
            // The stock sender can negotiate NTP separately from this service.
            _ => Err(kIOReturnUnsupported),
        };
    }
    match (selector, input, output) {
        // The simple mach conversion uses two words. The extra word is zero
        // in both directions on 24B156. Reject any other form.
        (0 | 1, [t, 0], [converted, extra]) => {
            *converted = scale(*t, selector == 0)?;
            *extra = 0;
        }
        (2, [], [state]) => *state = 0, // no external lock
        (3, [], [num, den]) => {
            *num = NUMER;
            *den = DENOM;
        }
        (4 | 5 | 13 | 14, values, result) if !values.is_empty() && values.len() == result.len() => {
            for (src, dst) in values.iter().zip(result) {
                *dst = scale(*src, matches!(selector, 4 | 13))?;
            }
        }
        (8 | 15, [], [num, den, source, domain]) => {
            *num = NUMER;
            *den = DENOM;
            // Both local clocks start at the kernel's shared BOOT_COUNTER.
            *source = 0;
            *domain = 0;
        }
        (9..=12 | 16 | 17, [v], [result]) => *result = scale(*v, matches!(selector, 9 | 11 | 16))?,
        (0..=5 | 8..=17, _, _) => return Err(kIOReturnBadArgument),
        _ => return Err(kIOReturnUnsupported),
    }
    Ok(())
}

/// TimeSync's local clock ABI is scalar-only. Validate counts before reading
/// scalars, never consume an OOL pointer or register a dummy async callback.
pub(super) fn call(node: &Node, rd: &mut Reader, out: &mut ReplySpec) -> Result<(), i32> {
    const HEADER: usize = 5 * 4 + 4 * 8;
    if rd.left() < HEADER {
        return Err(kIOReturnBadArgument);
    }
    let selector = rd.u32();
    let n = rd.u32() as usize;
    if n > MAX_BATCH || rd.left() != HEADER - 8 + n * 8 {
        return Err(kIOReturnBadArgument);
    }
    let mut input = [0u64; MAX_BATCH];
    for value in &mut input[..n] {
        *value = rd.u64();
    }
    if rd.u32() != 0 || rd.u64() != 0 || rd.u64() != 0 || rd.u32() != 0 {
        return Err(kIOReturnBadArgument);
    }
    let nout = rd.u32() as usize;
    if nout > MAX_BATCH || rd.u64() != 0 || rd.u64() != 0 {
        return Err(kIOReturnBadArgument);
    }
    let mut output = [0u64; MAX_BATCH];
    method(node, selector, &input[..n], &mut output[..nout])?;
    out.inband(&[]);
    out.u32(nout as u32);
    for value in &output[..nout] {
        out.u64(*value);
    }
    out.u64(0);
    Ok(())
}

#[cfg(test)]
mod tests {
    use super::*;

    fn local_services() -> Vec<Node> {
        let mut nodes = vec![Node { cls: b"IOResources".to_vec(), id: 0x1_0000_0100, ..Default::default() }];
        publish(&mut nodes);
        publish(&mut nodes);
        assert_eq!(nodes.len(), 4);
        nodes
    }

    #[test]
    fn local_domain_and_translation_follow_real_guest_ticks() {
        let nodes = local_services();
        let mut id = [0];
        method(&nodes[1], 0, &[], &mut id).unwrap();
        for (i, n) in nodes[2..].iter().enumerate() {
            assert_eq!(n.props.get(b"ClockIdentifier").unwrap().num, id[0] + i as u64);
            let mut rate = [0; 4];
            method(n, 8, &[], &mut rate).unwrap();
            assert_eq!(rate, [125, 3, 0, 0]);
            let values =
                [0, 1, 2, 3, 23_999_999, 24_000_000, crate::commpage::absolute_time(), 24_000_000 * 86400 * 30];
            let mut ns = [0; 8];
            let mut ticks = [0; 8];
            method(n, 4, &values, &mut ns).unwrap();
            assert_eq!(ns[5], 1_000_000_000);
            assert_eq!(ns[7], 30 * 86400 * 1_000_000_000);
            method(n, 5, &ns, &mut ticks).unwrap();
            assert_eq!(ticks, values);
            for (raw, t) in values.into_iter().zip(ns) {
                let mut pair = [0; 2];
                method(n, 0, &[raw, 0], &mut pair).unwrap();
                assert_eq!(pair, [t, 0]);
                method(n, 1, &[t, 0], &mut pair).unwrap();
                assert_eq!(pair, [raw, 0]);
            }
        }
    }

    #[test]
    fn scalar_request_uses_mach_timebase_and_rejects_malformed_messages() {
        let nodes = local_services();
        let mut request = ReplySpec::default();
        request.u32(9);
        request.u32(1);
        request.u64(24_000_001);
        request.inband(&[]);
        request.u64(0);
        request.u64(0);
        request.u32(0);
        request.u32(1);
        request.u64(0);
        request.u64(0);
        let convert = |bytes: &[u8]| {
            let rq = crate::mig::Request { data: bytes.as_ptr(), data_size: bytes.len() as u32, ..Default::default() };
            let mut out = ReplySpec::default();
            call(&nodes[2], &mut Reader::new(&rq), &mut out)?;
            Ok(out.payload)
        };
        let payload = &mut request.payload;
        let result = convert(payload).unwrap();
        assert_eq!(result.len(), 24);
        assert_eq!(u64::from_le_bytes(result[8..16].try_into().unwrap()), 1_000_000_041);
        for n in 0..payload.len() {
            assert_eq!(convert(&payload[..n]), Err(kIOReturnBadArgument));
        }
        payload[20] = 1;
        assert_eq!(convert(payload), Err(kIOReturnBadArgument));
        payload[20] = 0;
        payload[4] = 255;
        assert_eq!(convert(payload), Err(kIOReturnBadArgument));
    }

    #[test]
    fn no_external_sync_without_a_clock_source() {
        let nodes = local_services();
        assert_eq!(method(&nodes[1], 5, &[], &mut []), Err(kIOReturnUnsupported));
        assert_eq!(method(&nodes[1], 6, &[], &mut []), Err(kIOReturnUnsupported));
        assert_eq!(method(&nodes[2], 0, &[u64::MAX, 0], &mut [0; 2]), Err(kIOReturnBadArgument));
        assert_eq!(method(&nodes[2], 9, &[u64::MAX - 1], &mut [0]), Err(kIOReturnBadArgument));
        assert_eq!(method(&nodes[2], 11, &[1], &mut []), Err(kIOReturnBadArgument));
        let mut state = [99];
        method(&nodes[2], 2, &[], &mut state).unwrap();
        assert_eq!(state, [0]);
    }
}
