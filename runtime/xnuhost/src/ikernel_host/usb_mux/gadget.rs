// SPDX-License-Identifier: MIT
//! Add just one FunctionFS function to Android's existing composite gadget.
//! Keep the adb link, adbd, serial, and persistent USB properties intact.
use std::ffi::CString;
use std::fs::{self, File, OpenOptions};
use std::io::{self, Write};
use std::os::unix::ffi::OsStrExt;
use std::os::unix::fs::symlink;
use std::path::{Path, PathBuf};
use xh_core::{loge, logi};

const FUNCTION: &str = "functions/ffs.oneios";
const LINK: &str = "configs/b.1/oneios_mux";

fn descriptors() -> Vec<u8> {
    // FunctionFS v2, full/high/super speed. Endpoint numbers are virtual, assigned
    // to free hardware endpoints by the composite gadget's autoconfiguration.
    let mut bytes: Vec<_> = [3u32, 0, 7, 3, 3, 5].into_iter().flat_map(u32::to_le_bytes).collect();
    for size in [64u16, 512, 1024] {
        bytes.extend([9, 4, 0, 0, 2, 0xff, 0xfe, 2, 1]);
        for addr in [1, 0x82] {
            bytes.extend([7, 5, addr, 2]);
            bytes.extend(size.to_le_bytes());
            bytes.push(0);
            if size == 1024 {
                bytes.extend([6, 48, 0, 0, 0, 0]);
            }
        }
    }
    let len = bytes.len() as u32;
    bytes[4..8].copy_from_slice(&len.to_le_bytes());
    bytes
}

fn strings() -> Vec<u8> {
    let label = b"\x09\x04OneiOS USB Mux\0";
    let mut bytes: Vec<_> = [2u32, 16 + label.len() as u32, 1, 1].into_iter().flat_map(u32::to_le_bytes).collect();
    bytes.extend(label);
    bytes
}

fn read(path: &Path) -> io::Result<String> {
    Ok(fs::read_to_string(path)?.trim().to_owned())
}

fn check_links(g: &Path) -> io::Result<()> {
    let mut adb = false;
    for link in fs::read_dir(g.join("configs/b.1"))? {
        let link = link?;
        if !link.file_type()?.is_symlink() {
            continue;
        }
        let target = fs::read_link(link.path())?;
        let name = target.file_name().and_then(|s| s.to_str()).unwrap_or("");
        if name == "ffs.adb" {
            adb = true;
        }
        if name == "accessory" || name.starts_with("accessory.") || name == "ffs.oneios" {
            return Err(io::Error::other("conflicting USB function"));
        }
    }
    if !adb {
        return Err(io::Error::other("no ffs.adb link"));
    }
    Ok(())
}

pub(super) struct Gadget {
    g: PathBuf,
    dir: PathBuf,
    controller: String,
    vid: String,
    pid: String,
    mounted: bool,
    changed: bool,
    created: bool,
}

impl Gadget {
    pub fn new(g: &Path, dir: &Path, base: &str) -> io::Result<Self> {
        let field = |key: &str| base.lines().find_map(|l| l.strip_prefix(key)).unwrap_or("");
        let controller = field("controller=");
        let vid = field("mux_vid=");
        let pid = field("mux_pid=");
        let valid_id = |s: &str| s.len() == 6 && s.starts_with("0x") && s[2..].bytes().all(|b| b.is_ascii_hexdigit());
        if field("adb=") != "1"
            || field("repair=") != "1"
            || field("configfs=") != "1"
            || !crate::usb::controller_ok(controller)
            || controller == "none"
            || !valid_id(vid)
            || !valid_id(pid)
            || read(&g.join("idVendor"))? != vid
            || read(&g.join("idProduct"))? != pid
        {
            return Err(io::Error::other("ineligible USB baseline or changed device IDs"));
        }
        check_links(g)?;
        Ok(Self {
            g: g.into(),
            dir: dir.into(),
            controller: controller.into(),
            vid: vid.into(),
            pid: pid.into(),
            mounted: false,
            changed: false,
            created: false,
        })
    }

    pub fn open(&mut self) -> io::Result<(File, File, File)> {
        let path = self.dir.join("ffs");
        fs::create_dir(&path)?;
        fs::create_dir(self.g.join(FUNCTION))?;
        self.created = true;
        let mount = CString::new(path.as_os_str().as_bytes())?;
        // SAFETY: private session mount namespace, constant filesystem and NUL-terminated paths.
        if unsafe {
            libc::mount(
                c"oneios".as_ptr(),
                mount.as_ptr(),
                c"functionfs".as_ptr(),
                libc::MS_NOSUID | libc::MS_NODEV | libc::MS_NOEXEC,
                std::ptr::null(),
            )
        } != 0
        {
            return Err(io::Error::last_os_error());
        }
        self.mounted = true;
        let mut control = OpenOptions::new().read(true).write(true).open(path.join("ep0"))?;
        control.write_all(&descriptors())?;
        control.write_all(&strings())?;
        let input = File::open(path.join("ep1"))?;
        let output = OpenOptions::new().write(true).open(path.join("ep2"))?;
        self.attach()?;
        Ok((control, input, output))
    }

    fn attach(&mut self) -> io::Result<()> {
        let udc = self.g.join("UDC");
        let bound = read(&udc)?;
        if !matches!(bound.as_str(), "" | "none") && bound != self.controller {
            return Err(io::Error::other("UDC changed"));
        }
        check_links(&self.g)?;
        if bound == self.controller {
            fs::write(self.dir.join("was-bound"), b"1")?;
        }
        fs::write(self.dir.join("changed"), b"1")?;
        self.changed = true;
        if bound == self.controller {
            fs::write(&udc, b"\n")?;
        }
        symlink(self.g.join(FUNCTION), self.g.join(LINK))?;
        fs::write(self.g.join("idVendor"), b"0x05ac\n")?;
        fs::write(self.g.join("idProduct"), b"0x12a8\n")?;
        if bound == self.controller {
            fs::write(&udc, format!("{bound}\n"))?;
        }
        logi!("usb-mux: linked composite adb + mux, UDC bound={}", bound == self.controller);
        Ok(())
    }

    pub fn restore(&mut self) -> io::Result<()> {
        if !self.changed {
            return Ok(());
        }
        let udc = self.g.join("UDC");
        let bound = read(&udc)?;
        if bound == self.controller {
            fs::write(&udc, b"\n")?;
        } else if !matches!(bound.as_str(), "" | "none") {
            return Err(io::Error::other("foreign UDC"));
        }
        let link = self.g.join(LINK);
        if fs::read_link(&link).is_ok_and(|p| p.ends_with(FUNCTION)) {
            fs::remove_file(link)?;
        }
        let vid = fs::write(self.g.join("idVendor"), format!("{}\n", self.vid));
        let pid = fs::write(self.g.join("idProduct"), format!("{}\n", self.pid));
        if bound == self.controller || read(&self.dir.join("was-bound")).is_ok() {
            fs::write(&udc, format!("{}\n", self.controller))?;
        }
        vid?;
        pid?;
        fs::remove_file(self.dir.join("changed"))?;
        self.changed = false;
        logi!("usb-mux: Android gadget restored");
        Ok(())
    }
}
impl Drop for Gadget {
    fn drop(&mut self) {
        if let Err(e) = self.restore() {
            loge!("usb-mux: restore: {e}, return will retry");
        }
        if self.mounted {
            let path = self.dir.join("ffs");
            if let Ok(c) = CString::new(path.as_os_str().as_bytes()) {
                // SAFETY: only the private FunctionFS mount we created.
                if unsafe { libc::umount2(c.as_ptr(), libc::MNT_DETACH) } != 0 {
                    loge!("usb-mux: unmount: {}", io::Error::last_os_error());
                }
            }
            let _ = fs::remove_dir(path);
        }
        if self.created {
            if let Err(e) = fs::remove_dir(self.g.join(FUNCTION)) {
                loge!("usb-mux: remove function: {e}");
            }
        }
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    #[test]
    fn descriptors_cover_all_speeds() {
        let d = descriptors();
        assert_eq!(d.len(), 24 + 23 * 3 + 12);
        assert_eq!(u32::from_le_bytes(d[4..8].try_into().unwrap()) as usize, d.len());
        for (i, offset) in [24, 47, 70].into_iter().enumerate() {
            assert_eq!(&d[offset + 4..offset + 9], &[2, 255, 254, 2, 1]);
            assert_eq!(&d[offset + 9..offset + 13], &[7, 5, 1, 2]);
            let ep2 = offset + if i == 2 { 22 } else { 16 };
            assert_eq!(&d[ep2..ep2 + 4], &[7, 5, 0x82, 2]);
        }
        let s = strings();
        assert_eq!(u32::from_le_bytes(s[4..8].try_into().unwrap()) as usize, s.len());
        assert_eq!(s.last(), Some(&0));
    }

    #[test]
    fn adb_required_accessory_excluded_and_rollback_is_idempotent() {
        let g = std::env::temp_dir().join(format!("usb-gadget-{}", std::process::id()));
        fs::create_dir_all(g.join("configs/b.1")).unwrap();
        fs::create_dir_all(g.join(FUNCTION)).unwrap();
        fs::write(g.join("idVendor"), "0x04e8").unwrap();
        fs::write(g.join("idProduct"), "0x6860").unwrap();
        fs::write(g.join("UDC"), "controller").unwrap();
        let base = "adb=1\nrepair=1\ncontroller=controller\nconfigfs=1\nmux_vid=0x04e8\nmux_pid=0x6860\n";
        assert!(Gadget::new(&g, &g, base).is_err());
        let adb = g.join("configs/b.1/f1");
        symlink("../../functions/ffs.adb", &adb).unwrap();
        assert!(Gadget::new(&g, &g, &base.replace("repair=1", "repair=0")).is_err());
        assert!(Gadget::new(&g, &g, &base.replace("adb=1", "adb=0")).is_err());
        let aoa = g.join("configs/b.1/f2");
        symlink("../../functions/accessory.gs2", &aoa).unwrap();
        assert!(Gadget::new(&g, &g, base).is_err());
        fs::remove_file(&aoa).unwrap();
        let mut gadget = Gadget::new(&g, &g, base).unwrap();
        gadget.attach().unwrap();
        assert!(adb.is_symlink() && g.join(LINK).is_symlink());
        assert_eq!(read(&g.join("idVendor")).unwrap(), "0x05ac");
        assert_eq!(read(&g.join("idProduct")).unwrap(), "0x12a8");
        gadget.restore().unwrap();
        gadget.restore().unwrap();
        assert!(adb.is_symlink() && !g.join(LINK).is_symlink());
        assert_eq!(read(&g.join("UDC")).unwrap(), "controller");
        assert_eq!(read(&g.join("idVendor")).unwrap(), "0x04e8");
        assert_eq!(read(&g.join("idProduct")).unwrap(), "0x6860");
        // Simulate an attach failure between unbind and relink.
        fs::write(g.join(LINK), "owned elsewhere").unwrap();
        assert!(gadget.attach().is_err());
        drop(gadget);
        assert_eq!(read(&g.join("UDC")).unwrap(), "controller");
        assert_eq!(read(&g.join(LINK)).unwrap(), "owned elsewhere");
        fs::remove_dir_all(g).unwrap();
    }
}
