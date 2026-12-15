//! One read-only snapshot. Filter process names, thread waits and I/O on the phone.
//! PR_SET_NAME in ikernel's exec_image sets the guest basename, truncated to 15 bytes.
//! Several WebKit processes therefore have the same name and are deliberately omitted.

use crate::adb::{Adb, STAGE};
use anyhow::{anyhow, bail, ensure, Result};
use std::collections::BTreeMap;
use std::fmt::Write;

const DAEMONS: [&str; 3] = ["mediaplaybackd", "mediaparserd", "airplayd"];
const IO: [&str; 7] = ["rchar", "wchar", "syscr", "syscw", "read_bytes", "write_bytes", "cancelled_write_bytes"];
const WAITS: [&str; 10] =
    ["running", "futex", "epoll", "sigsuspend", "poll", "timer", "socket", "disk", "unknown", "other"];

// The only process enumeration is ps. Check both sides of the sample, including
// the session marker and the real Linux parent of each named guest process.
// Do not export command lines, symlink targets, raw wait channels or thread IDs.
const SCRIPT: &str = r#"
exec 2>/dev/null
export LC_ALL=C
set -f
cd /proc || exit 1
stage=@STAGE@
marker=$stage/session/xnuhost.pid
host_pid() {
    [ ! -L "$stage" ] && [ ! -L "$stage/session" ] && [ ! -L "$marker" ] && [ -f "$marker" ] || return 1
    p=$(cat "$marker") || return 1
    case "$p" in ""|0|*[!0-9]*) return 1 ;; esac
    echo "$p"
}
# A fixed comm without spaces, its executable and its parent must all agree.
# Field 22 is the start time in host clock ticks, not a guest PID or wall time.
identity() {
    pid=$1 expected=$2 parent=$3
    IFS= read -r name < "$pid/comm" && IFS= read -r statline < "$pid/stat" &&
        image=$(readlink "$pid/exe") || {
        if [ -d "$pid" ]; then echo inaccessible; else echo exited; fi
        return
    }
    set -- $statline
    if [ "$name" != "$expected" ] || [ "$1" != "$pid" ] || [ "$2" != "($expected)" ] ||
       { [ -n "$parent" ] && [ "$4" != "$parent" ]; }; then echo reused; return; fi
    case "$3" in Z|X|x) echo exited; return ;; esac
    case "$expected:$image" in
        xnuhost:*/xnuhost) ;;
        launchd:*/ikernel) [ "$image" = "$kernel" ] || { echo reused; return; } ;;
        xnuhost:*|launchd:*) echo reused; return ;;
        *) [ "$image" = "$kernel" ] || { echo reused; return; } ;;
    esac
    case "${22}" in ""|*[!0-9]*) echo inaccessible ;; *) echo "${22}" ;; esac
}
host=$(host_pid) || exit 1
hs=$(identity "$host" xnuhost "")
case "$hs" in ""|*[!0-9]*) exit 1 ;; esac
tree=$(ps -A -o PID=,PPID=) || exit 1
children() {
    printf '%s\n' "$tree" | awk -v parent="$1" '$1 ~ /^[1-9][0-9]*$/ && $2 == parent {print $1}'
}
launch=
for p in $(children "$host"); do
    IFS= read -r name < "$p/comm" && [ "$name" = launchd ] || continue
    [ -z "$launch" ] || exit 1
    launch=$p
done
[ -n "$launch" ] || exit 1
kernel=$(readlink "$launch/exe") || exit 1
launch_start=$(identity "$launch" launchd "$host")
case "$launch_start" in ""|*[!0-9]*) exit 1 ;; esac
boot=$(awk '$1=="btime"{print $2}' stat) || exit 1
echo "session $boot $host $hs $launch $launch_start"
ids=
records=
for p in $(children "$launch"); do
    if ! IFS= read -r name < "$p/comm"; then
        [ ! -d "$p" ] || echo incomplete
        continue
    fi
    case "$name" in mediaplaybackd|mediaparserd|airplayd) ;; *) continue ;; esac
    start=$(identity "$p" "$name" "$launch")
    case "$start" in
        ""|*[!0-9]*) echo "skip $name $p $start"; continue ;;
    esac
    ids="$ids $p"
    records="$records $name:$p:$start"
done
if [ -n "$ids" ]; then
    ps -A -T -w -o PID=,TID=,S=,WCHAN= | awk -v ids="$ids" '
        BEGIN {n=split(ids,a," "); for(i=1;i<=n;i++) keep[a[i]]=1}
        ($1 in keep) && $2 ~ /^[0-9]+$/ {
            if ($3=="R") w="running"
            else if ($4 ~ /futex/) w="futex"
            else if ($4 ~ /epoll|ep_poll/) w="epoll"
            else if ($4 ~ /sigsuspend/) w="sigsuspend"
            else if ($4 ~ /poll|select/) w="poll"
            else if ($4 ~ /nanosleep|hrtimer/) w="timer"
            else if ($4 ~ /sock|unix_|tcp_|udp_/) w="socket"
            else if ($4 ~ /io_schedule|folio_|wait_on_page/) w="disk"
            else if ($4=="" || $4=="-" || $4=="0" || $4=="?") w="unknown"
            else w="other"
            count[$1 " " w]++
        }
        END {for(k in count) print "wait", k, count[k]}'
fi
for entry in $records; do
    name=${entry%%:*}
    pair=${entry#*:}
    p=${pair%:*}
    start=${pair#*:}
    io=$(awk '$1 ~ /^(rchar|wchar|syscr|syscw|read_bytes|write_bytes|cancelled_write_bytes):$/ && $2 ~ /^-?[0-9]+$/ {
        sub(/:$/, "", $1); print "io", $1, $2
    }' "$p/io") || io=
    after=$(identity "$p" "$name" "$launch")
    if [ "$after" != "$start" ]; then
        case "$after" in exited|inaccessible) ;; *) after=reused ;; esac
        echo "skip $name $p $after"
    else
        echo "live $name $p $start"
        [ -z "$io" ] || printf '%s\n' "$io"
    fi
done
[ "$(identity "$launch" launchd "$host")" = "$launch_start" ] &&
    [ "$(identity "$host" xnuhost "")" = "$hs" ] && [ "$(host_pid)" = "$host" ] || exit 1
echo done
"#;

#[derive(Default)]
struct Sample<'a> {
    waits: BTreeMap<&'a str, u32>,
    io: BTreeMap<&'a str, i128>,
}

fn report(data: &str) -> Result<String> {
    let mut lines = data.lines();
    let bad = || anyhow!("incomplete or invalid native media snapshot");
    let head: Vec<_> = lines.next().ok_or_else(bad)?.split_ascii_whitespace().collect();
    ensure!(head.len() == 6 && head[0] == "session", "missing native media session");
    let id = head[1..].iter().map(|s| s.parse::<u64>()).collect::<Result<Vec<_>, _>>().map_err(|_| bad())?;
    ensure!(id[0] != 0 && id[1] != 0 && id[3] != 0 && id[1] != id[3] && id[4] >= id[2], "invalid native session");
    let mut out = format!(
        "media-waits boot_s={} host_pid={} host_start_ticks={} launchd_pid={} launchd_start_ticks={}\n",
        id[0], id[1], id[2], id[3], id[4]
    );
    let mut samples = BTreeMap::<u32, Sample>::new();
    let mut rows = BTreeMap::new();
    let mut unreadable = false;
    let mut current = None;
    let mut done = false;
    for line in lines {
        ensure!(!done, "unexpected data after media snapshot");
        let fields: Vec<_> = line.split_ascii_whitespace().collect();
        match fields.as_slice() {
            ["incomplete"] => unreadable = true,
            ["wait", p, group, count] if WAITS.contains(group) => {
                let pid = p.parse().map_err(|_| bad())?;
                let n = count.parse().map_err(|_| bad())?;
                ensure!(
                    n > 0 && samples.entry(pid).or_default().waits.insert(group, n).is_none(),
                    "invalid wait count"
                );
            }
            [kind @ ("skip" | "live"), name, p, value] if DAEMONS.contains(name) => {
                let pid = p.parse::<u32>().map_err(|_| bad())?;
                let status = if *kind == "live" {
                    let tick = value.parse::<u64>().map_err(|_| bad())?;
                    ensure!(tick >= id[4], "media process predates launchd");
                    current = Some(pid);
                    format!("start_ticks={tick}")
                } else {
                    ensure!(matches!(*value, "reused" | "exited" | "inaccessible"), "invalid media process state");
                    current = None;
                    format!("status={value}")
                };
                ensure!(pid != 0 && rows.insert(pid, (*name, status)).is_none(), "duplicate or invalid media PID");
            }
            ["io", key, value] if IO.contains(key) => {
                let io = &mut samples.entry(current.ok_or_else(bad)?).or_default().io;
                let n = value.parse::<i128>().map_err(|_| bad())?;
                ensure!(
                    io.insert(key, n).is_none() && (n >= 0 || *key == "cancelled_write_bytes"),
                    "invalid I/O count"
                );
            }
            ["done"] => done = true,
            _ => return Err(bad()),
        }
    }
    ensure!(done && samples.keys().all(|p| rows.contains_key(p)), "incomplete media snapshot");
    for daemon in DAEMONS {
        let mut found = false;
        for (&pid, (_, state)) in rows.iter().filter(|(_, (name, _))| *name == daemon) {
            found = true;
            write!(out, "{daemon} pid={pid} {state}")?;
            if state.starts_with("start_ticks=") {
                let sample = samples.entry(pid).or_default();
                if sample.waits.is_empty() {
                    out += " threads=inaccessible";
                } else {
                    write!(out, " threads={}", sample.waits.values().copied().map(u64::from).sum::<u64>())?;
                    for (wait, n) in &sample.waits {
                        write!(out, " {wait}={n}")?;
                    }
                }
                if sample.io.len() != IO.len() {
                    out += " io=inaccessible";
                } else {
                    for key in IO {
                        write!(out, " {key}={}", sample.io[key])?;
                    }
                }
            }
            out.push('\n');
        }
        if !found {
            writeln!(out, "{daemon} status={}", if unreadable { "inaccessible" } else { "missing" })?;
        }
    }
    Ok(out)
}

pub fn run(serial: Option<&str>) -> Result<()> {
    let adb = Adb::connect(serial).map_err(|_| anyhow!("select one ready adb device with --serial"))?;
    adb.need_root().map_err(|_| anyhow!("media-waits requires root"))?;
    let snapshot = adb.root(&SCRIPT.replace("@STAGE@", STAGE)).map_err(|_| anyhow!("media snapshot failed"))?;
    if !snapshot.ok() {
        bail!("media-waits requires a stable, live native takeover with readable process identities");
    }
    print!("{}", report(&snapshot.out)?);
    Ok(())
}

#[cfg(test)]
mod tests {
    use super::*;

    const SESSION: &str = "session 123456 10 900 20 1200\n";

    #[test]
    fn refuses_incomplete_or_unrecognized_data_without_repeating_it() {
        for body in [
            "live airplayd 30 1400\n",
            "live airplayd 30 1000\ndone\n",
            "wait 30 private 1\nlive airplayd 30 1400\ndone\n",
            "wait 31 futex 1\nlive airplayd 30 1400\ndone\n",
            "live airplayd 30 1400\nlive airplayd 30 1500\ndone\n",
            "live airplayd 30 1400\nio rchar private\ndone\n",
            "live private 30 1400\ndone\n",
            "done\nprivate\n",
        ] {
            assert!(!report(&format!("{SESSION}{body}")).unwrap_err().to_string().contains("private"));
        }
    }

    #[test]
    fn partial_data_is_not_a_zero_or_a_missing_process() {
        let output = report(&format!("{SESSION}incomplete\nlive mediaparserd 34 1300\nio syscr 5\ndone\n")).unwrap();
        assert!(output.contains("mediaparserd pid=34 start_ticks=1300 threads=inaccessible io=inaccessible"));
        assert!(output.contains("airplayd status=inaccessible"));
        assert!(!output.contains("missing") && !output.contains("syscr="));
    }

    #[cfg(unix)]
    #[test]
    fn phone_script_checks_the_live_tree_and_discards_reused_processes() {
        use std::fs;
        use std::os::unix::fs::symlink;
        use std::process::Command;
        let root = std::env::temp_dir().join(format!("oneios-media-waits-{}", std::process::id()));
        fs::create_dir(&root).unwrap();
        fs::create_dir_all(root.join("stage/session")).unwrap();
        fs::write(root.join("stage/session/xnuhost.pid"), "10\n").unwrap();
        fs::write(root.join("stat"), "btime 123456\n").unwrap();
        let fixture = |pid: u32, name: &str, parent: u32, start: u64, exe: &str| {
            let dir = root.join(pid.to_string());
            fs::create_dir(&dir).unwrap();
            fs::write(dir.join("comm"), format!("{name}\n")).unwrap();
            let rest = "0 ".repeat(17);
            fs::write(dir.join("stat"), format!("{pid} ({name}) S {parent} {rest}{start} 0 0\n")).unwrap();
            symlink(format!("/private/{exe}"), dir.join("exe")).unwrap();
        };
        fixture(10, "xnuhost", 1, 900, "xnuhost");
        fixture(20, "launchd", 10, 1200, "ikernel");
        fixture(30, "mediaplaybackd", 20, 1400, "ikernel");
        fixture(31, "airplayd", 20, 1500, "ikernel");
        fixture(32, "mediaparserd", 1, 1300, "ikernel");
        fixture(33, "com.apple.WebKi", 20, 1450, "ikernel");
        fs::write(
            root.join("30/io"),
            "rchar: 12345\nwchar: 0\nsyscr: 10\nsyscw: 1\nread_bytes: 0\nwrite_bytes: 99\ncancelled_write_bytes: -3\nprivate: 123\n",
        )
        .unwrap();
        let run = |during: &str| {
            let ps = format!(
                r#"
ps() {{
    case "$*" in
      '-A -o PID=,PPID=') printf '%s\n' '10 1' '20 10' '30 20' '31 20' '32 1' '33 20' ;;
      '-A -T -w -o PID=,TID=,S=,WCHAN=')
        {during}
        printf '%s\n' '30 30 S futex_wait_queue' '30 44 S do_futex' '30 45 S do_epoll_wait' \
            '30 46 S __arm64_sys_rt_sigsuspend' '30 47 D io_schedule' '30 48 R 0' \
            '30 49 S 0xffffeeee' '30 50 S -' '31 31 S private' '32 32 R 0' '33 33 D wait_on_page'
        ;;
      *) exit 1 ;;
    esac
}}
"#
            );
            let script = SCRIPT.replace("@STAGE@", "stage").replace("cd /proc", "cd .");
            Command::new("sh").current_dir(&root).args(["-c", &format!("{ps}{script}")]).output().unwrap()
        };
        let snapshot = run(":");
        assert!(snapshot.status.success());
        let data = String::from_utf8(snapshot.stdout).unwrap();
        assert!(data.starts_with(SESSION));
        assert!(!data.contains("private") && !data.contains("ffff") && !data.contains("WebKi"));
        let result = report(&data).unwrap();
        assert!(result.contains("mediaplaybackd pid=30 start_ticks=1400 threads=8 disk=1 epoll=1 futex=2"));
        assert!(result.contains("other=1 running=1 sigsuspend=1 unknown=1"));
        assert!(result
            .contains("rchar=12345 wchar=0 syscr=10 syscw=1 read_bytes=0 write_bytes=99 cancelled_write_bytes=-3"));
        assert!(result.contains("airplayd pid=31 start_ticks=1500 threads=1 other=1 io=inaccessible"));
        assert!(result.contains("mediaparserd status=missing"));

        let changed = run("sed 's/1400/1501/' 30/stat > 30/stat.new && mv 30/stat.new 30/stat; mv 31/comm 31/comm.old");
        let output = report(&String::from_utf8(changed.stdout).unwrap()).unwrap();
        assert!(output.contains("mediaplaybackd pid=30 status=reused"));
        assert!(output.contains("airplayd pid=31 status=inaccessible"));
        assert!(!output.contains("futex") && !output.contains("rchar"));
        assert!(!run("echo 99 > stage/session/xnuhost.pid").status.success());
        fs::write(root.join("stage/session/xnuhost.pid"), "10\n").unwrap();
        fs::remove_file(root.join("20/exe")).unwrap();
        symlink("/private/other", root.join("20/exe")).unwrap();
        assert!(!run(":").status.success());
        fs::remove_dir_all(root).unwrap();
    }
}
