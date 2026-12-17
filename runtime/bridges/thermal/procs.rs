// SPDX-License-Identifier: MIT
//! Which host processes the heat comes from (2026-12-12): the "thermal: N s processes:" line beside the host CPU
//! line. The host line said only xnuhost's own share (its /proc/self/stat), so the rest looked like One UI's: zm133's
//! camera preview had the host at 529-547% of 800 with "xnuhost 63-73%", and the camera's extra 150-180% could not be
//! named. iOS's own processes are not in xnuhost's share: each iOS task is a host process of its own, a child of the
//! task factory (`xnuhost-tasks`, task.rs). This line sums every process's ticks between two readings and splits them
//! into xnuhost, iOS's task processes (the busiest by pid: `oneios-tool phone profile --name` names one), our other
//! helpers (xnuhost's other descendants and the `oneios-*` programs), kernel threads (a kworker by the workqueue its
//! name carries, `kworker/u17:3-kgsl_worker` -> `kworker kgsl_worker`), and the rest of the host by program, the
//! busiest first.
//!
//! And for each process outside iOS that took a quarter of a core or more (zm135: `audiohalservice.qti 97-99%`,
//! `android.hardware.sensors-service.multihal 90-99%` all session long), the "thermal: N s busy threads:" line: its
//! busiest thread by name, its share, state, context switches a second, and the system call and kernel function it was
//! in at the reading (`/proc/PID/task/TID/syscall`, `wchan`): a thread that spins in user space, one that polls with
//! no timeout and one that blocks and wakes each look different.
//!
//! A process is the same between two readings when its pid and start time are (a kworker's name changes with the
//! workqueue it runs: comparing names counted a kworker's whole life as one interval's, zm135's "kworker 78-132%").
//! It reads the folder `/proc` and each `/proc/PID/stat` once a period (30 s), the command line of the few it names,
//! and the threads of the few busy ones; the line says how long that took.

use std::collections::HashMap;

/// The task factory's name (task.rs `factory_main`); its children, the iOS tasks, keep it.
pub const TASKS_COMM: &str = "xnuhost-tasks";
/// How many of each group the line names.
const NAMED: usize = 3;
const NAMED_REST: usize = 8;
/// A process outside iOS at this share of one core or more has its threads read (the busy threads line).
pub const HOT_PCT: u64 = 25;
/// At most this many such processes.
pub const HOT_MAX: usize = 4;

/// One process or thread in a reading.
#[derive(Clone, Debug, Default, PartialEq, Eq)]
pub struct Proc {
    pub ppid: i32,
    pub comm: String,
    /// stat's state letter (R, S, D, ...)
    pub state: char,
    /// utime + stime
    pub ticks: u64,
    /// start time (clock ticks after boot): with the pid, what makes it the same process
    pub start: u64,
}

/// One thread of a busy process: its stat and its context switches (voluntary + not).
#[derive(Clone, Debug, Default, PartialEq, Eq)]
pub struct Thread {
    pub pid: i32,
    pub stat: Proc,
    pub switches: u64,
}

/// One reading of every process.
#[derive(Clone, Debug, Default)]
pub struct Procs {
    pub procs: HashMap<i32, Proc>,
    /// The threads of the watched processes, by tid.
    pub threads: HashMap<i32, Thread>,
    /// xnuhost (root/proc/self/stat's pid; 0 when unknown)
    pub me: i32,
    /// The reading's own cost.
    pub read_us: u64,
}

/// pid and [`Proc`] of a /proc/PID/stat text (a comm may hold spaces and parentheses).
pub fn parse_stat(text: &str) -> Option<(i32, Proc)> {
    let open = text.find('(')?;
    let close = text.rfind(')')?;
    let pid = text[..open].trim().parse().ok()?;
    let comm = text.get(open + 1..close)?.to_owned();
    // after the comm: state ppid pgrp session tty tpgid flags minflt cminflt majflt cmajflt utime stime cutime cstime
    // priority nice num_threads itrealvalue starttime
    let f: Vec<&str> = text[close + 1..].split_whitespace().take(20).collect();
    let state = f.first()?.chars().next()?;
    let ppid = f.get(1)?.parse().ok()?;
    let utime: u64 = f.get(11)?.parse().ok()?;
    let stime: u64 = f.get(12)?.parse().ok()?;
    let start = f.get(19).and_then(|s| s.parse().ok()).unwrap_or(0);
    Some((pid, Proc { ppid, comm, state, ticks: utime + stime, start }))
}

/// voluntary_ctxt_switches + nonvoluntary_ctxt_switches of a /proc/PID/status text.
pub fn parse_switches(text: &str) -> u64 {
    text.lines()
        .filter(|l| l.starts_with("voluntary_ctxt_switches:") || l.starts_with("nonvoluntary_ctxt_switches:"))
        .filter_map(|l| l.split(':').nth(1)?.trim().parse::<u64>().ok())
        .sum()
}

fn read_text(root: &str, rel: &str) -> Option<String> {
    let b = xh_core::fs::read_bytes(format!("{root}{rel}"), 2047).ok()?;
    Some(String::from_utf8_lossy(&b).into_owned())
}

impl Procs {
    /// Every process, and the threads of `watch`.
    pub fn read(root: &str, watch: &[i32]) -> Procs {
        let t0 = std::time::Instant::now();
        let mut out = Procs::default();
        if let Some((pid, _)) = read_text(root, "/proc/self/stat").as_deref().and_then(parse_stat) {
            out.me = pid;
        }
        if let Ok(dir) = std::fs::read_dir(format!("{root}/proc")) {
            for e in dir.flatten() {
                let Ok(pid) = e.file_name().to_string_lossy().parse::<i32>() else { continue };
                if let Some((_, p)) = read_text(root, &format!("/proc/{pid}/stat")).as_deref().and_then(parse_stat) {
                    out.procs.insert(pid, p);
                }
            }
        }
        out.read_threads(root, watch);
        out.read_us = t0.elapsed().as_micros() as u64;
        out
    }

    /// Adds the threads of `pids` (each one's /proc/PID/task/TID/stat and status).
    pub fn read_threads(&mut self, root: &str, pids: &[i32]) {
        for &pid in pids {
            let Ok(dir) = std::fs::read_dir(format!("{root}/proc/{pid}/task")) else { continue };
            for e in dir.flatten() {
                let Ok(tid) = e.file_name().to_string_lossy().parse::<i32>() else { continue };
                let base = format!("/proc/{pid}/task/{tid}");
                let Some((_, stat)) = read_text(root, &format!("{base}/stat")).as_deref().and_then(parse_stat) else {
                    continue;
                };
                let switches = read_text(root, &format!("{base}/status")).as_deref().map_or(0, parse_switches);
                self.threads.insert(tid, Thread { pid, stat, switches });
            }
        }
    }
}

/// Ticks of `p` (`pid` in `now`) since `was`: all of them when it is new (another start time).
fn delta(was: &HashMap<i32, Proc>, pid: i32, p: &Proc) -> u64 {
    match was.get(&pid) {
        Some(q) if q.start == p.start => p.ticks.saturating_sub(q.ticks),
        _ => p.ticks,
    }
}

/// What a process is to the line.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub enum Kind {
    Xnuhost,
    Task,
    Ours,
    Kernel,
    Host,
}

/// The kind of `pid` in `now`: xnuhost itself; an iOS task (a child of a `xnuhost-tasks` child of xnuhost, or that
/// factory); our helper (another descendant of xnuhost, or a program named `oneios*`); a kernel thread (kthreadd, 2,
/// and its children); the rest of the host.
pub fn kind(now: &Procs, pid: i32) -> Kind {
    let Some(p) = now.procs.get(&pid) else { return Kind::Host };
    if now.me != 0 && pid == now.me {
        return Kind::Xnuhost;
    }
    if pid == 2 || p.ppid == 2 {
        return Kind::Kernel;
    }
    let parent = now.procs.get(&p.ppid);
    if p.comm == TASKS_COMM && (p.ppid == now.me || parent.is_some_and(|q| q.comm == TASKS_COMM && q.ppid == now.me)) {
        return Kind::Task;
    }
    if p.comm.starts_with("oneios") {
        return Kind::Ours;
    }
    // another descendant of xnuhost (a few levels: a helper's own child)
    let mut at = p.ppid;
    for _ in 0..6 {
        if at <= 1 {
            break;
        }
        if now.me != 0 && at == now.me {
            return Kind::Ours;
        }
        at = now.procs.get(&at).map_or(0, |q| q.ppid);
    }
    Kind::Host
}

/// A kernel thread's group: the name before its '/' and what follows a '-' or '+' after it (a kworker's workqueue, an
/// irq thread's device): `kworker/u17:3-kgsl_worker` -> `kworker kgsl_worker`, `irq/245-kgsl_3d0` -> `irq kgsl_3d0`,
/// `kworker/3:1H` -> `kworker`, `ksoftirqd/3` -> `ksoftirqd`.
pub fn kernel_group(comm: &str) -> String {
    let Some((head, tail)) = comm.split_once('/') else { return comm.to_owned() };
    match tail.find(['-', '+']) {
        Some(i) if i + 1 < tail.len() => format!("{head} {}", &tail[i + 1..]),
        _ => head.to_owned(),
    }
}

/// The name a process is grouped under (`name` may give a better one for the rest of the host: the command line's
/// program, as the comm is cut at 15 bytes).
fn group_name(k: Kind, p: &Proc) -> String {
    match k {
        Kind::Kernel => kernel_group(&p.comm),
        _ => p.comm.clone(),
    }
}

/// The program of a command line: argv[0]'s base name, or "" when it is empty.
pub fn program(cmdline: &[u8]) -> String {
    let mut args = cmdline.split(|&b| b == 0).map(String::from_utf8_lossy);
    let arg0 = args.next().unwrap_or_default();
    let base = arg0.rsplit('/').next().unwrap_or("").trim().to_owned();
    // app_process runs a class (`app_process /system/bin OneiOSDisplay --lib ...`, our display helper, zm137's
    // "app_process 24%"): named by it
    if base.starts_with("app_process") {
        if let Some(class) = args.find(|a| !a.is_empty() && !a.starts_with('/') && !a.starts_with('-')) {
            return format!("{base} {class}");
        }
    }
    base
}

/// The line after "thermal: " between two readings: `dt` is the host's total ticks of every CPU in the interval and
/// `ncpu` the CPUs (shares are of one CPU, as top shows them, like the host CPU line). `name` gives the program of a
/// pid for the busiest of One UI (None: its comm). None when there is no interval.
///   "30 s processes: xnuhost 63%; iOS's task processes 128% in 342 (pid 1234 45%, pid 2345 30%, pid 3456 12%);
///    ours 21% (oneios-camera 15%, oneios-display 6%); kernel threads 40% (kworker kgsl_worker 12%, ...); the rest of
///    the host 270% (camera.provider 120%, surfaceflinger 41%, ...); read in 9 ms"
pub fn line(
    was: &Procs,
    now: &Procs,
    dt: u64,
    ncpu: u64,
    seconds: u64,
    name: &dyn Fn(i32) -> Option<String>,
) -> Option<String> {
    if dt == 0 || now.procs.is_empty() {
        return None;
    }
    let share = |d: u64| (d * 100 * ncpu + dt / 2) / dt;
    let mut me = 0u64;
    let mut tasks: Vec<(i32, u64)> = Vec::new();
    let mut ntasks = 0usize;
    let mut groups: [HashMap<String, u64>; 3] = Default::default(); // ours, kernel, host
    for (&pid, p) in &now.procs {
        let d = delta(&was.procs, pid, p);
        let k = kind(now, pid);
        if k == Kind::Task {
            ntasks += 1;
        }
        if d == 0 {
            continue;
        }
        match k {
            Kind::Xnuhost => me += d,
            Kind::Task => tasks.push((pid, d)),
            Kind::Ours | Kind::Kernel | Kind::Host => {
                let i = match k {
                    Kind::Ours => 0,
                    Kind::Kernel => 1,
                    _ => 2,
                };
                let n = if k == Kind::Host { name(pid).filter(|n| !n.is_empty()) } else { None };
                // our display helper runs as app_process (no descendant of xnuhost): ours by the class it runs
                let i = if n.as_deref().is_some_and(|n| n.contains("OneiOS")) { 0 } else { i };
                *groups[i].entry(n.unwrap_or_else(|| group_name(k, p))).or_default() += d;
            }
        }
    }
    tasks.sort_by(|a, b| b.1.cmp(&a.1).then(a.0.cmp(&b.0)));
    let list = |v: Vec<String>| if v.is_empty() { String::new() } else { format!(" ({})", v.join(", ")) };
    let task_sum: u64 = tasks.iter().map(|t| t.1).sum();
    let mut out = format!("{seconds} s processes: xnuhost {}%", share(me));
    out += &format!(
        "; iOS's task processes {}% in {ntasks}{}",
        share(task_sum),
        list(tasks.iter().take(NAMED).map(|&(pid, d)| format!("pid {pid} {}%", share(d))).collect())
    );
    let titles = ["ours", "kernel threads", "the rest of the host"];
    for (i, g) in groups.iter().enumerate() {
        let mut v: Vec<(&String, &u64)> = g.iter().collect();
        v.sort_by(|a, b| b.1.cmp(a.1).then(a.0.cmp(b.0)));
        let sum: u64 = v.iter().map(|e| *e.1).sum();
        let keep = if i == 2 { NAMED_REST } else { NAMED + 1 };
        let named: Vec<String> =
            v.iter().filter(|e| share(*e.1) > 0).take(keep).map(|(n, d)| format!("{n} {}%", share(**d))).collect();
        out += &format!("; {} {}%{}", titles[i], share(sum), list(named));
    }
    out += &format!("; read in {} ms", now.read_us.div_ceil(1000));
    Some(out)
}

/// The busiest processes of the rest of the host between two readings, to name them by their command line.
pub fn busiest_host(was: &Procs, now: &Procs, n: usize) -> Vec<i32> {
    let mut v: Vec<(i32, u64)> = now
        .procs
        .iter()
        .filter(|(&pid, _)| kind(now, pid) == Kind::Host)
        .map(|(&pid, p)| (pid, delta(&was.procs, pid, p)))
        .filter(|e| e.1 > 0)
        .collect();
    v.sort_by(|a, b| b.1.cmp(&a.1).then(a.0.cmp(&b.0)));
    v.into_iter().take(n).map(|e| e.0).collect()
}

/// The processes outside iOS and xnuhost (ours and the rest of the host; not kernel threads) that took [`HOT_PCT`]
/// of one core or more between two readings, the busiest first, at most [`HOT_MAX`]: their threads are watched.
pub fn hot(was: &Procs, now: &Procs, dt: u64, ncpu: u64) -> Vec<i32> {
    if dt == 0 {
        return Vec::new();
    }
    let mut v: Vec<(i32, u64)> = now
        .procs
        .iter()
        .filter(|(&pid, _)| matches!(kind(now, pid), Kind::Host | Kind::Ours))
        .map(|(&pid, p)| (pid, delta(&was.procs, pid, p)))
        .filter(|&(_, d)| d * 100 * ncpu >= HOT_PCT * dt)
        .collect();
    v.sort_by(|a, b| b.1.cmp(&a.1).then(a.0.cmp(&b.0)));
    v.into_iter().take(HOT_MAX).map(|e| e.0).collect()
}

/// A system call's name by its arm64 number (the few a busy HAL thread is found in), else the number.
pub fn syscall_name(nr: &str) -> String {
    let name = match nr {
        "17" => "getcwd",
        "22" => "epoll_pwait",
        "29" => "ioctl",
        "56" => "openat",
        "57" => "close",
        "62" => "lseek",
        "63" => "read",
        "64" => "write",
        "65" => "readv",
        "66" => "writev",
        "72" => "pselect6",
        "73" => "ppoll",
        "98" => "futex",
        "101" => "nanosleep",
        "113" => "clock_gettime",
        "115" => "clock_nanosleep",
        "124" => "sched_yield",
        "129" => "kill",
        "131" => "tgkill",
        "203" => "connect",
        "206" => "sendto",
        "207" => "recvfrom",
        "211" => "sendmsg",
        "212" => "recvmsg",
        "222" => "mmap",
        "226" => "mprotect",
        "-1" => "none (in the kernel, not a system call)",
        "running" => "running (user space)",
        _ => return format!("syscall {nr}"),
    };
    name.to_owned()
}

/// What a thread was doing at the reading, from root/proc/PID/task/TID/{syscall,wchan}: "in ppoll, wchan
/// do_sys_poll", "running (user space)".
pub fn read_doing(root: &str, pid: i32, tid: i32) -> String {
    let base = format!("/proc/{pid}/task/{tid}");
    let sys = read_text(root, &format!("{base}/syscall"))
        .and_then(|t| t.split_whitespace().next().map(str::to_owned))
        .map_or_else(|| "-".to_owned(), |nr| syscall_name(&nr));
    let wchan = read_text(root, &format!("{base}/wchan")).map(|t| t.trim().to_owned()).unwrap_or_default();
    if wchan.is_empty() || wchan == "0" {
        format!("in {sys}")
    } else {
        format!("in {sys}, wchan {wchan}")
    }
}

/// The busy threads line after "thermal: " for the processes both readings watched (`now`'s threads of a pid that
/// `was` had threads of too): each one's busiest thread. `name` names the process, `doing` reads what a thread does now.
///   "30 s busy threads: audiohalservice.qti[1234] 99%: thread 'pal_loop' 98% R, 12 switches/s, in running (user
///    space); android.hardware.sensors-service.multihal[1500] 99%: thread 'HwBinder:1500_1' 97% S, 41000 switches/s,
///    in futex, wchan futex_wait_queue"
pub fn threads_line(
    was: &Procs,
    now: &Procs,
    dt: u64,
    ncpu: u64,
    seconds: u64,
    name: &dyn Fn(i32) -> String,
    doing: &dyn Fn(i32, i32) -> String,
) -> Option<String> {
    if dt == 0 || seconds == 0 {
        return None;
    }
    let share = |d: u64| (d * 100 * ncpu + dt / 2) / dt;
    let mut pids: Vec<i32> = now.threads.values().map(|t| t.pid).collect();
    pids.sort_unstable();
    pids.dedup();
    let mut parts: Vec<(u64, String)> = Vec::new();
    for pid in pids {
        if !was.threads.values().any(|t| t.pid == pid) {
            continue;
        }
        let Some(p) = now.procs.get(&pid) else { continue };
        let pd = delta(&was.procs, pid, p);
        let busiest = now
            .threads
            .iter()
            .filter(|(_, t)| t.pid == pid)
            .map(|(&tid, t)| {
                let before = was.threads.get(&tid).filter(|w| w.stat.start == t.stat.start);
                let d = t.stat.ticks.saturating_sub(before.map_or(0, |w| w.stat.ticks));
                let sw = t.switches.saturating_sub(before.map_or(0, |w| w.switches));
                (tid, t, d, sw)
            })
            .max_by(|a, b| a.2.cmp(&b.2).then(b.0.cmp(&a.0)));
        let Some((tid, t, d, sw)) = busiest else { continue };
        // all its threads by name, digits and the separators around them taken out (CamX-Thread-12 -> CamX-Thread),
        // the busiest groups: a process whose time is spread over many threads (zm137's camera provider: 64%, its
        // busiest thread 7%) shows where it goes
        let mut groups: HashMap<String, (u64, u32)> = HashMap::new();
        let mut nthreads = 0u32;
        for (tid2, t2) in now.threads.iter().filter(|(_, t2)| t2.pid == pid) {
            nthreads += 1;
            let before = was.threads.get(tid2).filter(|w| w.stat.start == t2.stat.start);
            let d2 = t2.stat.ticks.saturating_sub(before.map_or(0, |w| w.stat.ticks));
            let g = groups.entry(thread_group(&t2.stat.comm)).or_default();
            g.0 += d2;
            g.1 += 1;
        }
        let mut gv: Vec<(String, (u64, u32))> = groups.into_iter().filter(|g| share(g.1 .0) > 0).collect();
        gv.sort_by(|a, b| b.1 .0.cmp(&a.1 .0).then(a.0.cmp(&b.0)));
        let gtext: Vec<String> =
            gv.iter().take(GROUPS).map(|(n, (d, c))| format!("'{n}' {}% in {c}", share(*d))).collect();
        parts.push((
            pd,
            format!(
                "{}[{pid}] {}%: thread '{}' {}% {}, {} switches/s, {}; {nthreads} threads{}",
                name(pid),
                share(pd),
                t.stat.comm,
                share(d),
                t.stat.state,
                sw / seconds,
                doing(pid, tid),
                if gtext.is_empty() { String::new() } else { format!(", by name {}", gtext.join(", ")) }
            ),
        ));
    }
    if parts.is_empty() {
        return None;
    }
    parts.sort_by_key(|a| std::cmp::Reverse(a.0));
    Some(format!("{seconds} s busy threads: {}", parts.into_iter().map(|p| p.1).collect::<Vec<_>>().join("; ")))
}

/// How many thread-name groups the busy threads line names for each process.
const GROUPS: usize = 4;

/// A thread's group name: its comm with digits and the separators next to them taken out ("CamX-Thread-12" ->
/// "CamX-Thread", "HwBinder:1500_2" -> "HwBinder", "binder:1500_3" -> "binder"); a name of digits only stays.
pub fn thread_group(comm: &str) -> String {
    let cut = comm.trim_end_matches(|c: char| c.is_ascii_digit() || matches!(c, '_' | ':' | '-' | '.' | '#' | ' '));
    let cut = match cut.find(':') {
        Some(i) if comm[i + 1..].starts_with(|c: char| c.is_ascii_digit()) => &cut[..i],
        _ => cut,
    };
    if cut.is_empty() {
        comm.to_owned()
    } else {
        cut.to_owned()
    }
}

/// The program of `pid` from root/proc/PID/cmdline (None when it cannot be read or is empty: a kernel thread).
pub fn read_program(root: &str, pid: i32) -> Option<String> {
    let b = xh_core::fs::read_bytes(format!("{root}/proc/{pid}/cmdline"), 511).ok()?;
    Some(program(&b)).filter(|s| !s.is_empty())
}
