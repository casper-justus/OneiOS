//! Execute the phone scripts on a stand-in tree. No real input devices or adb.
use super::*;
use std::fs::{self, File};
use std::os::unix::fs::{symlink, DirBuilderExt};
use std::path::PathBuf;
use std::process::{Command, Output};

const NATIVE: Session = Session { pid: 42, native: true };
const HOSTED: Session = Session { pid: 42, native: false };
const LOG: &str = "session/xnuhost.log";
const ABI: &str = "[1] xnuhost I xnuhost: session ABI 1, mode takeover, pid 42\n";
const POWER: &str = "[2] xnuhost I ikernel: panel power on, refresh 120 Hz\n";
const READY: &str = "[3] xnuhost I guest ready: first frame (it has content)\n";
const DIR: &str = "ikernel-root/private/var/mobile/Media/DCIM";

struct Phone(PathBuf);

impl Drop for Phone {
    fn drop(&mut self) {
        let _ = fs::remove_dir_all(&self.0);
    }
}

impl Phone {
    fn new(label: &str) -> Self {
        let root = std::env::temp_dir().join(format!("oneios-chord-{label}-{}", std::process::id()));
        fs::DirBuilder::new().mode(0o700).create(&root).unwrap();
        let phone = Self(root.canonicalize().unwrap());
        for dir in ["session", "proc/42", DIR] {
            fs::create_dir_all(phone.0.join(dir)).unwrap();
        }
        let mut marker = File::create(phone.0.join("session/xnuhost.pid")).unwrap();
        marker.write_all(b"42\n").unwrap();
        marker.set_modified(UNIX_EPOCH + Duration::from_secs(500)).unwrap();
        phone.set_mode("ikernel");
        phone
    }

    fn set_mode(&self, mode: &str) {
        fs::write(self.0.join("proc/42/cmdline"), format!("/data/runtime/bin/xnuhost\0--mode\0{mode}\0")).unwrap();
    }

    fn run(&self, script: &str) -> Output {
        let snippet = script.replace(STAGE, "$TEST_ROOT").replace("/proc/$p/cmdline", "$s/proc/$p/cmdline");
        Command::new("sh").args(["-c", &snippet]).env("TEST_ROOT", &self.0).output().unwrap()
    }

    fn ready(&self, session: Session, log: &str) -> bool {
        fs::write(self.0.join(LOG), log).unwrap();
        let script = guest_chord_script(session);
        // Exercise only through the guest readiness gate, before any actual input or thermal paths.
        let (gate, _) = script.split_once("awk '($1>=150").unwrap();
        assert!(!gate.contains("sendevent"));
        self.run(gate).status.success()
    }
}

#[test]
fn current_session_requires_a_matching_engine_pid_and_lit_panel() {
    let phone = Phone::new("readiness");
    let valid = format!("{ABI}{POWER}{READY}");
    assert!(phone.ready(NATIVE, &valid));
    assert!(!phone.ready(NATIVE, &format!("{ABI}{POWER}")));
    assert!(!phone.ready(NATIVE, &valid.replace("pid 42", "pid 41")));
    assert!(!phone.ready(NATIVE, &format!("{valid}ikernel: panel power aod (dimmed), refresh 1 Hz\n")));
    assert!(!phone.ready(NATIVE, &format!("{valid}ikernel: panel power off, refresh 0 Hz\n")));
    assert!(!phone.ready(HOSTED, &valid));
    phone.set_mode("takeover");
    let hosted = format!("{ABI}session: Android takeover\nbrightness: iOS's display on (XNU)\n{READY}");
    assert!(phone.ready(HOSTED, &hosted));
    assert!(!phone.ready(HOSTED, &hosted.replace("Android takeover", "hosted")));
    assert!(!phone.ready(NATIVE, &valid));
    phone.set_mode("ikernel");
    fs::write(phone.0.join("session/return.request"), "return").unwrap();
    assert!(!phone.ready(NATIVE, &valid));
}

#[test]
fn chord_checks_temperature_and_releases_both_keys_on_an_input_error() {
    let phone = Phone::new("chord");
    fs::write(phone.0.join(LOG), format!("{ABI}{POWER}{READY}")).unwrap();
    for (event, key) in [("event0", "gpio-keys"), ("event1", "pmic_pwrkey")] {
        let dir = phone.0.join("input").join(event).join("device");
        fs::create_dir_all(&dir).unwrap();
        fs::write(dir.join("name"), key).unwrap();
    }
    let mock = r#"
getevent() { case "$2" in */event0) echo KEY_VOLUMEUP ;; */event1) echo KEY_POWER ;; esac; }
sendevent() { echo "${1##*/} $2 $3 $4"; [ "$FAIL:$3:$4" != "yes:115:1" ]; }
usleep() { :; }
"#;
    let chord = guest_chord_script(NATIVE)
        .replace("/sys/class/power_supply/battery/lrp", "$s/lrp")
        .replace("/sys/class/input", "$s/input")
        .replace("/dev/input", "$s/input");
    assert!(!chord.contains("/dev/input") && !chord.contains("/sys/"));
    fs::write(phone.0.join("lrp"), "410\n").unwrap();
    let hot = phone.run(&format!("{mock}{chord}"));
    assert!(!hot.status.success());
    assert!(hot.stdout.is_empty());
    fs::write(phone.0.join("lrp"), "345\n").unwrap();
    for fail in ["no", "yes"] {
        let result = phone.run(&format!("{mock}FAIL={fail}\n{chord}"));
        assert_eq!(result.status.success(), fail == "no");
        let events = String::from_utf8(result.stdout).unwrap();
        assert!(events.starts_with("event1 1 116 1\nevent1 0 0 0\nevent0 1 115 1\n"));
        assert!(events.ends_with("event0 1 115 0\nevent0 0 0 0\nevent1 1 116 0\nevent1 0 0 0\n"));
        assert!(!events.contains("1 114 "));
    }
}

#[test]
fn native_transfer_rejects_links_old_files_and_a_change_of_session() {
    let phone = Phone::new("transfer");
    let dcim = phone.0.join(DIR);
    let list = format!("{}{NATIVE_DCIM}{NATIVE_LIST}", NATIVE.guard());
    assert!(phone.run(&list).stdout.is_empty());
    fs::create_dir(dcim.join("100APPLE")).unwrap();
    let old = dcim.join("100APPLE/IMG_0001.PNG");
    fs::write(&old, b"old").unwrap();
    File::options().write(true).open(&old).unwrap().set_modified(UNIX_EPOCH + Duration::from_secs(100)).unwrap();
    fs::write(dcim.join("100APPLE/IMG_0002.HEIC"), b"camera").unwrap();
    let before = phone.run(&list);
    assert!(before.status.success());
    assert_eq!(before.stdout, b"100APPLE/IMG_0001.PNG\n");
    let old_stream = native_stream(NATIVE, "100APPLE/IMG_0001.PNG").unwrap();
    assert!(phone.run(&old_stream).stdout.is_empty());
    let name = "100APPLE/IMG_0003.PNG";
    let shot = dcim.join(name);
    let stream = native_stream(NATIVE, name).unwrap();
    assert!(!stream.contains(['\'', '\0']) && !stream.contains("data.img"));
    assert!(native_stream(HOSTED, name).is_err());
    assert!(native_stream(NATIVE, "100APPLE/../IMG_0003.PNG").is_err());
    fs::write(&shot, b"new").unwrap();
    assert_eq!(phone.run(&list).stdout, b"100APPLE/IMG_0001.PNG\n100APPLE/IMG_0003.PNG\n");
    let result = phone.run(&stream);
    assert!(result.status.success());
    assert_eq!(result.stdout, b"newDONE\n");
    let ended = phone.run(&stream.replace("cat <&3", "cat <&3 && echo 99 > \"$s/session/xnuhost.pid\""));
    assert!(!ended.status.success());
    assert_eq!(ended.stdout, b"new");
    assert!(phone.run(&stream).stdout.is_empty());
    fs::write(phone.0.join("session/xnuhost.pid"), "42\n").unwrap();
    fs::remove_file(&shot).unwrap();
    symlink(&old, &shot).unwrap();
    assert!(!phone.run(&list).status.success());
    assert!(phone.run(&stream).stdout.is_empty());
    fs::remove_file(&shot).unwrap();
    fs::hard_link(&old, &shot).unwrap();
    File::options().write(true).open(&old).unwrap().set_modified(SystemTime::now() + Duration::from_secs(10)).unwrap();
    assert!(phone.run(&stream).stdout.is_empty());
    symlink(dcim.join("100APPLE"), dcim.join("101APPLE")).unwrap();
    assert!(!phone.run(&list).status.success());
}
