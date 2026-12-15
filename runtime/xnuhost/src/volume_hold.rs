// SPDX-License-Identifier: MIT
//! Read-only backup for the switch's independent volume event readers. The shell
//! retains ownership of session validation and the actual return request.
use std::fs;
use std::os::fd::AsRawFd;
use std::os::unix::fs::OpenOptionsExt;

const UP: usize = 115;
const DOWN: usize = 114;
const SESSION: &str = "/data/local/tmp/oneios/control/keys/session";

fn volume_bits(bits: &[u8; 16]) -> u8 {
    let set = |key: usize| u8::from(bits[key / 8] & (1 << (key % 8)) != 0);
    set(UP) | (set(DOWN) << 1)
}

fn sample(paths: &[String]) -> Option<bool> {
    let (mut supported, mut pressed) = (0, 0);
    for path in paths {
        // Reopen on each sample so a replaced evdev node cannot leave stale state.
        let file =
            fs::OpenOptions::new().read(true).custom_flags(libc::O_NONBLOCK | libc::O_NOFOLLOW).open(path).ok()?;
        let read = |number: u32| {
            let mut bits = [0u8; 16];
            // Linux _IOC(_IOC_READ, 'E', number, 16). Only the first 128 key bits
            // are needed. SAFETY: the kernel can write at most 16 bytes to bits.
            let rc = unsafe { libc::ioctl(file.as_raw_fd(), (0x8010_4500u32 | number) as _, bits.as_mut_ptr()) };
            (rc >= 15).then(|| volume_bits(&bits))
        };
        let keys = read(0x21)?; // EVIOCGBIT(EV_KEY)
        supported |= keys;
        pressed |= keys & read(0x18)?; // EVIOCGKEY
    }
    (supported == 3).then_some(pressed == 3)
}

#[derive(Default)]
struct Hold {
    samples: u8,
    missed: bool,
}

impl Hold {
    fn update(&mut self, both: bool) -> bool {
        if both {
            self.samples += 1;
        } else if self.missed {
            self.samples = 0;
        }
        self.missed = !both;
        self.samples >= 7
    }
}

fn parent_pid() -> libc::pid_t {
    // SAFETY: getppid takes no arguments.
    unsafe { libc::getppid() }
}

pub(crate) fn main(args: &[String]) -> i32 {
    let Some((token, paths)) = args.split_first() else { return 2 };
    if token.is_empty()
        || paths.is_empty()
        || !paths.iter().all(|path| {
            path.strip_prefix("/dev/input/event")
                .is_some_and(|n| !n.is_empty() && n.bytes().all(|c| c.is_ascii_digit()))
        })
    {
        return 2;
    }
    let parent = parent_pid();
    let mut hold = Hold::default();
    loop {
        if parent == 1 || parent_pid() != parent {
            return 2;
        }
        match fs::read_to_string(SESSION) {
            Ok(s) if s.trim_end() == token => (),
            _ => return 2,
        }
        let Some(both) = sample(paths) else { return 2 };
        if hold.update(both) {
            return 42;
        }
        // SAFETY: zero descriptors, no pointers dereferenced. Interruptions
        // fall back to the shell reader rather than shortening a hold.
        if unsafe { libc::poll(std::ptr::null_mut(), 0, 500) } != 0 {
            return 2;
        }
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn split_keys_and_unrelated_buttons() {
        let mut bits = [0; 16];
        bits[14] = 1 << 4; // power
        assert_eq!(volume_bits(&bits), 0);
        bits[14] |= 1 << 2;
        assert_eq!(volume_bits(&bits), 2);
        bits[14] |= 1 << 3;
        assert_eq!(volume_bits(&bits), 3);
        assert_eq!(main(&["token".into(), "/dev/input/event0/../event2".into()]), 2);
    }

    #[test]
    fn three_seconds_with_one_miss_but_never_two() {
        let mut h = Hold::default();
        for down in [true, true, true, true, true, true, false, false, true, true, false, true, true, true, true] {
            assert!(!h.update(down));
        }
        assert!(h.update(true));
    }
}
