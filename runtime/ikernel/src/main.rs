// SPDX-License-Identifier: GPL-3.0-or-later

//! kernel/main.cpp. ikernel: runs one iOS program from the firmware root with this process as its kernel.
//!
//!   ikernel --root DIR [--log trap,missing,load,vm,path] [-e KEY=VALUE]... /guest/path [args...]
//!   ikernel --root DIR --check-root
//!
//! Rust port of iDroid's kernel/ (tiann/iDroid 2340844). See PORTING.md. One module per kernel/ file.
//! Every module is ported and main() is built by default.

#![allow(dead_code, non_upper_case_globals, non_camel_case_types, non_snake_case)]
#![allow(clippy::missing_safety_doc)]
#![cfg_attr(not(test), no_main)]

#[macro_use]
mod log;
mod baseband;
mod battery;
mod brightness;
mod bsd;
mod bsd_aio;
mod bsd_fd;
mod bsd_fs;
mod bsd_if;
mod bsd_lock;
mod bsd_misc;
mod bsd_net;
mod bsd_proc;
mod bsd_sysctl;
mod bt;
mod carplay;
mod codec;
mod codesign;
mod commpage;
mod darwin;
mod gen;
mod global;
mod gnss;
mod gpu;
mod hostlink;
mod identity;
mod iokit;
mod iosurface;
mod ipc;
mod isa_compat;
mod jailbreak;
mod kevent;
mod loader;
mod lock;
mod mach;
mod macho;
mod memobj;
mod mig;
mod path;
mod proc;
mod shm;
mod signals;
mod sys;
mod threads;
mod torch;
mod trap;
mod usb_mux;
mod vm;
mod wifi;

/// namespace idroid { char g_exe_path[1024]; }
pub static g_exe_path: global::Global<[u8; 1024]> = global::Global::new([0; 1024]);

#[cfg(not(test))]
pub use main_cpp::main;

#[cfg(not(test))]
mod main_cpp {
    use core::ffi::{c_char, c_int, c_uint, c_void, CStr};
    use core::ptr::null;
    use core::sync::atomic::Ordering;

    use crate::global::Global;
    use crate::log::{g_log_mask, g_log_only, log_init, Log};
    use crate::signals::{install_seccomp, install_signal_handlers, poke_add, probe_add};
    use crate::{
        battery, darwin, gpu, hostlink, identity, iokit, iosurface, ipc, memobj, path, proc, shm, signals, torch, vm,
    };

    fn usage() -> ! {
        let msg = b"usage: ikernel --root DIR [--log trap,missing,load,vm,path] [-e KEY=VALUE]... \
[--phone-display WxH@SCALE] [--panel-port N] [--panel WxH[@PPI]] [--touch-rotate DEG] [--refresh HZ] [--gpu SOCKET | --gpu-record FILE] [--gpu-not PROGRAM]... \
[--scratch DIR] [--battery-socket PATH] [--torch-socket PATH] \
/guest/program [args...]\n       ikernel --root DIR --check-root\n";
        // SAFETY: plain system calls.
        unsafe {
            libc::write(2, msg.as_ptr().cast(), msg.len());
            libc::exit(2)
        }
    }

    fn parse_log(s: &CStr) -> u32 {
        let mut m = 0u32;
        let kNames: [(&[u8], Log); 8] = [
            (b"trap", Log::kTrap),
            (b"missing", Log::kMissing),
            (b"load", Log::kLoad),
            (b"vm", Log::kVm),
            (b"path", Log::kPath),
            (b"enter", Log::kEnter),
            (b"caller", Log::kCaller),
            (b"frames", Log::kFrames),
        ];
        // snprintf(buf, sizeof buf, "%s", s) into char buf[256], then strtok(buf, ","): empty tokens are skipped.
        let s = s.to_bytes();
        let s = &s[..s.len().min(255)];
        for tok in s.split(|&b| b == b',').filter(|t| !t.is_empty()) {
            for (n, l) in &kNames {
                if tok == *n {
                    m |= l.0;
                }
            }
        }
        m
    }

    /// Until the guest's handlers are in place: a system call the host's own seccomp filter rejects (an Android app's
    /// processes run under one) would end the process silently.
    extern "C" fn host_rejects_syscall(_: c_int, si: *mut libc::siginfo_t, _: *mut c_void) {
        let mut line = [0u8; 96];
        // SAFETY: a SIGSYS siginfo; snprintf into line; write and _exit are async-signal-safe.
        unsafe {
            let n = libc::snprintf(
                line.as_mut_ptr().cast(),
                line.len(),
                c"ikernel: the host's seccomp filter rejects system call %d\n".as_ptr(),
                crate::sys::si_syscall(si),
            );
            if libc::write(2, line.as_ptr().cast(), n as usize) < 0 {}
            libc::_exit(126);
        }
    }

    fn eq(a: *const c_char, b: &CStr) -> bool {
        // SAFETY: a is an argv string.
        unsafe { libc::strcmp(a, b.as_ptr()) == 0 }
    }

    fn atoi(s: *const c_char) -> c_int {
        // SAFETY: an argv string.
        unsafe { libc::atoi(s) }
    }

    fn cstr<'a>(s: *const c_char) -> &'a CStr {
        // SAFETY: an argv string, alive for the whole process.
        unsafe { CStr::from_ptr(s) }
    }

    /// `static char beat[40];` of the --refresh branch.
    static beat: Global<[u8; 40]> = Global::new([0; 40]);

    /// # Safety
    /// The C runtime supplies argc valid, NUL-terminated strings in argv for the life of the process.
    #[no_mangle]
    pub unsafe extern "C" fn main(argc: c_int, argv: *mut *mut c_char) -> c_int {
        // SAFETY: start-up, one thread: the C++ main's plain system calls and argv reads.
        unsafe {
            let arg = |k: c_int| -> *const c_char { *argv.add(k as usize) };
            // A separate invocation, before any session setup (including clearing .ikernel-shm).
            if argc == 4 && eq(arg(1), c"--root") && eq(arg(3), c"--check-root") {
                let root = cstr(arg(2));
                if let Err(error) = crate::loader::preflight::check_root(root) {
                    eprintln!(
                        "ikernel: unusable root {}: {error}. Prepare the iKernel root with matching firmware.",
                        root.to_string_lossy()
                    );
                    return 1;
                }
                return 0;
            }
            {
                let mut sa: libc::sigaction = core::mem::zeroed();
                sa.sa_sigaction = host_rejects_syscall as *const () as usize;
                sa.sa_flags = libc::SA_SIGINFO;
                libc::sigaction(libc::SIGSYS, &sa, core::ptr::null_mut());
            }
            let mut root: *const c_char = null();
            let mut display: *const c_char = null();
            let mut gpu_record: *const c_char = null();
            let mut gpu_host: *const c_char = null();
            let mut scratch: *const c_char = null();
            let mut battery_socket: *const c_char = null();
            let mut torch_socket: *const c_char = null();
            let mut carplay_socket: *const c_char = null();
            let mut avc_socket: *const c_char = null();
            let mut first_pid: c_int = -1;
            let mut envs: [*const c_char; 64] = [null(); 64];
            let mut nenv = 0usize;
            envs[nenv] = c"PATH=/usr/bin:/bin:/usr/sbin:/sbin".as_ptr();
            nenv += 1;
            envs[nenv] = c"HOME=/var/root".as_ptr();
            nenv += 1;
            envs[nenv] = c"TMPDIR=/tmp/".as_ptr();
            nenv += 1;
            let mut i: c_int = 1;
            while i < argc && *arg(i) == b'-' as c_char {
                let a = arg(i);
                let has = i + 1 < argc;
                if eq(a, c"--root") && has {
                    i += 1;
                    root = arg(i);
                } else if eq(a, c"--log") && has {
                    i += 1;
                    g_log_mask.fetch_or(parse_log(cstr(arg(i))), Ordering::Relaxed);
                } else if eq(a, c"-e") && has && nenv < 62 {
                    i += 1;
                    envs[nenv] = arg(i);
                    nenv += 1;
                } else if eq(a, c"--guest-env") && has && proc::g_nguest_env.load(Ordering::Relaxed) < 16 {
                    i += 1;
                    let n = proc::g_nguest_env.fetch_add(1, Ordering::Relaxed);
                    (*proc::g_guest_env.get())[n as usize] = arg(i);
                } else if eq(a, c"--probe-after") && has {
                    i += 1;
                    signals::g_probe_after.store(atoi(arg(i)) as u32, Ordering::Relaxed);
                } else if eq(a, c"--poke") && has {
                    i += 1;
                    let mut end: *mut c_char = core::ptr::null_mut();
                    let addr = libc::strtoull(arg(i), &mut end, 16);
                    if *end == b'=' as c_char {
                        poke_add(addr, libc::strtoul(end.add(1), core::ptr::null_mut(), 16) as u32);
                    }
                } else if eq(a, c"--probe") && has {
                    i += 1;
                    let mut end: *mut c_char = core::ptr::null_mut();
                    let addr = libc::strtoull(arg(i), &mut end, 16);
                    let mut hits: c_int = 1;
                    let mut reg: c_int = -1;
                    let mut off: i64 = 0;
                    let mut off2: i64 = i64::MIN;
                    if *end == b':' as c_char {
                        hits = libc::strtol(end.add(1), &mut end, 10) as c_int;
                    }
                    if *end == b':' as c_char {
                        reg = libc::strtol(end.add(1), &mut end, 10) as c_int;
                    }
                    if *end == b':' as c_char {
                        off = libc::strtoll(end.add(1), &mut end, 16);
                    }
                    if *end == b':' as c_char {
                        off2 = libc::strtoll(end.add(1), &mut end, 16);
                    }
                    probe_add(addr, hits, reg, off, off2);
                } else if eq(a, c"--pid") && has {
                    i += 1;
                    first_pid = atoi(arg(i));
                } else if eq(a, c"--phone-display") && has {
                    i += 1;
                    display = arg(i);
                } else if eq(a, c"--panel-port") && has {
                    i += 1;
                    hostlink::g_port.store(atoi(arg(i)), Ordering::Relaxed);
                } else if eq(a, c"--panel") && has {
                    i += 1;
                    let (mut pw, mut ph, mut ppi): (c_uint, c_uint, c_uint) = (0, 0, 0);
                    let n = libc::sscanf(
                        arg(i),
                        c"%ux%u@%u".as_ptr(),
                        &mut pw as *mut c_uint,
                        &mut ph as *mut c_uint,
                        &mut ppi as *mut c_uint,
                    );
                    if n >= 2 && (320..=4096).contains(&pw) && (320..=4096).contains(&ph) {
                        iokit::g_panel_width.store(pw, Ordering::Relaxed);
                        iokit::g_panel_height.store(ph, Ordering::Relaxed);
                        if n == 3 && (120..=1000).contains(&ppi) {
                            iokit::g_panel_ppi.store(ppi, Ordering::Relaxed);
                        }
                    }
                } else if eq(a, c"--battery-socket") && has {
                    i += 1;
                    battery_socket = arg(i);
                } else if eq(a, c"--touch-rotate") && has {
                    i += 1;
                    let deg = atoi(arg(i));
                    if deg == 0 || deg == 90 || deg == 180 || deg == 270 {
                        iokit::g_touch_rotate.store(deg, Ordering::Relaxed);
                    }
                } else if eq(a, c"--torch-socket") && has {
                    i += 1;
                    torch_socket = arg(i);
                } else if eq(a, c"--bt-socket") && has {
                    i += 1;
                    crate::bt::set_socket(cstr(arg(i)));
                } else if eq(a, c"--brightness-socket") && has {
                    i += 1;
                    crate::brightness::set_socket(cstr(arg(i)));
                } else if eq(a, c"--gnss-socket") && has {
                    i += 1;
                    crate::gnss::set_socket(cstr(arg(i)));
                } else if eq(a, c"--baseband-socket") && has {
                    i += 1;
                    crate::baseband::set_socket(cstr(arg(i)));
                } else if eq(a, c"--codec-socket") && has {
                    i += 1;
                    crate::codec::set_socket(cstr(arg(i)));
                } else if eq(a, c"--carplay-socket") && has {
                    i += 1;
                    carplay_socket = arg(i);
                } else if eq(a, c"--avc-socket") && has {
                    i += 1;
                    avc_socket = arg(i);
                } else if eq(a, c"--jailbreak") {
                    crate::jailbreak::set_jailbreak_enabled(true);
                } else if eq(a, c"--tweaks") {
                    crate::jailbreak::set_tweaks_enabled(true);
                } else if eq(a, c"--refresh") && has {
                    // The panel's refresh rate. The framebuffer here reports no timing, so Core Animation takes its
                    // display's beat from its default (60 a second) or from this variable of its render server's
                    // environment; its clients learn the rate from the server.
                    i += 1;
                    let hz = atoi(arg(i));
                    if (10..=240).contains(&hz) {
                        hostlink::g_refresh_hz.store(hz, Ordering::Relaxed);
                        let b = &mut *beat.get();
                        libc::snprintf(b.as_mut_ptr().cast(), b.len(), c"CA_HEARTBEAT_RATE=%d".as_ptr(), hz);
                        proc::g_panel_env.store(b.as_mut_ptr().cast(), Ordering::Relaxed);
                    }
                } else if eq(a, c"--gpu-record") && has {
                    i += 1;
                    gpu_record = arg(i);
                } else if eq(a, c"--gpu") && has {
                    i += 1;
                    gpu_host = arg(i);
                } else if eq(a, c"--gpu-not") && has {
                    i += 1;
                    gpu::keep_from(cstr(arg(i)));
                } else if eq(a, c"--scratch") && has {
                    i += 1;
                    scratch = arg(i);
                } else if eq(a, c"--only") && has {
                    i += 1;
                    let o = &mut *g_log_only.get();
                    libc::snprintf(o.as_mut_ptr().cast(), o.len(), c"%s".as_ptr(), arg(i));
                } else {
                    usage();
                }
                i += 1;
            }
            if root.is_null() || i >= argc {
                usage();
            }
            envs[nenv] = null();
            let program = arg(i);
            let exe = &mut *crate::g_exe_path.get();
            libc::snprintf(exe.as_mut_ptr().cast(), exe.len(), c"%s".as_ptr(), program);

            log_init();
            if !scratch.is_null() {
                path::set_shm_parent(cstr(scratch));
            }
            path::set_root(cstr(root));
            crate::carplay::init_from_env();
            if !carplay_socket.is_null() || !avc_socket.is_null() {
                crate::carplay::set_enabled(true);
                crate::carplay::set_sockets(
                    (!carplay_socket.is_null()).then(|| cstr(carplay_socket).to_str().unwrap_or("")),
                    (!avc_socket.is_null()).then(|| cstr(avc_socket).to_str().unwrap_or("")),
                );
            }
            let root_path = std::path::Path::new(cstr(root).to_str().unwrap_or(""));
            if crate::jailbreak::JailbreakGates::resolve_current(root_path).jailbreak_enabled {
                envs[0] =
                    c"PATH=/var/jb/usr/bin:/var/jb/bin:/var/jb/usr/sbin:/var/jb/sbin:/usr/bin:/bin:/usr/sbin:/sbin"
                        .as_ptr();
            }
            if !display.is_null() {
                if !identity::configure_display(cstr(display)) {
                    usage();
                }
                // Shares the display timing update with --panel, so a scaled display does not still report the
                // firmware's own size.
                let phone = identity::get();
                iokit::g_panel_width.store(phone.panel_width, Ordering::Relaxed);
                iokit::g_panel_height.store(phone.panel_height, Ordering::Relaxed);
                iokit::g_panel_ppi.store(phone.panel_ppi, Ordering::Relaxed);
            }
            // Determine System-volume seal policy once from the host-selected guest root and preserve it across all
            // guest fork/exec calls (never derived from guest Mach-O metadata).
            darwin::g_macos_ssv.store(identity::mac(), Ordering::Relaxed);
            {
                // The volume link's socket, beside the root (the app's files directory): a filesystem socket there
                // is this app's alone, its directory being 0700.
                let mut d = cstr(root).to_bytes().to_vec();
                if let Some(slash) = d.iter().rposition(|&b| b == b'/') {
                    d.truncate(slash);
                }
                d.extend_from_slice(b"/volume.sock\0");
                hostlink::g_volume_socket.store(libc::strdup(d.as_ptr().cast()), Ordering::Relaxed);
            }
            {
                // A boot starts with no POSIX shared memory objects.
                let cmd = path::shm_dir();
                let d = libc::opendir(cmd.as_ptr());
                if !d.is_null() {
                    loop {
                        let e = libc::readdir(d);
                        if e.is_null() {
                            break;
                        }
                        if (*e).d_name[0] == b'.' as c_char {
                            continue;
                        }
                        let mut f = [0u8; path::kMax + 300];
                        libc::snprintf(
                            f.as_mut_ptr().cast(),
                            f.len(),
                            c"%s/%s".as_ptr(),
                            cmd.as_ptr(),
                            (*e).d_name.as_ptr(),
                        );
                        libc::unlink(f.as_ptr().cast());
                    }
                    libc::closedir(d);
                }
            }
            // Set the boot epoch and session ID once, before any guest process is forked.
            crate::commpage::init_session();
            shm::init();
            iokit::init_panel_power();
            battery::init(); // before the first fork: every guest process reads the same report
            crate::baseband::init();
            crate::brightness::init();
            iokit::init();
            if !battery_socket.is_null() && hostlink::serve_battery(cstr(battery_socket)) && !battery::wait_for_report()
            {
                logf!("ikernel: battery link: no initial reading");
            }
            torch::init(); // before the first fork: shared torch state and requests
            if !torch_socket.is_null() {
                hostlink::serve_torch(cstr(torch_socket));
            }
            // launchd is pid 1; other first programs (tests) get an ordinary pid, since pid 1 makes dyld point
            // stdin/stdout/stderr at /dev/null.
            if first_pid < 0 {
                first_pid = if eq(program, c"/sbin/launchd") { 1 } else { 100 };
            }
            ipc::init(first_pid);
            proc::init_first(first_pid);
            memobj::init();
            iosurface::init();
            iokit::init_input();
            // A GPU device recorded on a host: the accelerator Metal finds answers for it.
            if if !gpu_host.is_null() {
                !gpu::use_host(cstr(gpu_host))
            } else {
                !gpu_record.is_null() && !gpu::use_record(cstr(gpu_record))
            } {
                libc::exit(2);
            }
            if !gpu_host.is_null() && identity::phone() && eq(program, c"/sbin/launchd") {
                gpu::seed_corevideo_alignment(path::root());
            }
            vm::reserve_all();
            install_signal_handlers();
            install_seccomp();
            let mut gargv: [*const c_char; 64] = [null(); 64];
            let mut gargc = 0usize;
            let mut k = i;
            while k < argc && gargc < 63 {
                gargv[gargc] = arg(k);
                gargc += 1;
                k += 1;
            }
            gargv[gargc] = null();
            proc::exec_image(cstr(program), gargv.as_ptr(), envs.as_ptr());
        }
    }
}
