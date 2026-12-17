//! The Unicorn C API (uc_*) and a small engine wrapper, mirroring ipatool
//! v2.7.0 `internal/sap/unicorn` (MIT). Where the reference loads the library
//! at run time (purego + dlsym), this crate links Unicorn at build time
//! (build.rs): the verified host dylib or the iOS static `libunicorn.a`, from
//! pinned Unicorn 2.1.4 with ipatool's iOS patch where applicable. The guest
//! build prepares it; the exported C API is the same as the reference's.

use anyhow::bail;
use std::os::raw::{c_char, c_int, c_void};
use std::sync::{Arc, Condvar, Mutex, OnceLock};
use std::time::{Duration, Instant};

// Unicorn API version we require (2.1).
const UC_API_MAJOR: u32 = 2;
const UC_API_MINOR: u32 = 1;

// Architecture / mode (unicorn/unicorn.h).
const UC_ARCH_X86: c_int = 4;
const UC_MODE_64: c_int = 8;
const UC_PROT_ALL: u32 = 7;
const UC_QUERY_TIMEOUT: c_int = 4;

// The hook type: UC_HOOK_CODE = 1 << 2.
const UC_HOOK_CODE: c_int = 1 << 2;

// x86-64 registers we use (unicorn/x86.h).
pub const REG_RAX: c_int = 35;
pub const REG_RCX: c_int = 38;
pub const REG_RDI: c_int = 39;
pub const REG_RDX: c_int = 40;
pub const REG_RIP: c_int = 41;
pub const REG_RSI: c_int = 43;
pub const REG_RSP: c_int = 44;
pub const REG_R8: c_int = 106;
pub const REG_R9: c_int = 107;

extern "C" {
    fn uc_version(major: *mut u32, minor: *mut u32) -> u32;
    fn uc_open(arch: c_int, mode: c_int, uc: *mut *mut c_void) -> c_int;
    fn uc_close(uc: *mut c_void) -> c_int;
    fn uc_query(uc: *mut c_void, query: c_int, result: *mut u64) -> c_int;
    fn uc_strerror(code: c_int) -> *const c_char;
    fn uc_mem_map(uc: *mut c_void, address: u64, size: u64, perms: u32) -> c_int;
    fn uc_mem_read(uc: *mut c_void, address: u64, bytes: *mut u8, size: u64) -> c_int;
    fn uc_mem_write(uc: *mut c_void, address: u64, bytes: *const u8, size: u64) -> c_int;
    fn uc_reg_read(uc: *mut c_void, regid: c_int, value: *mut u64) -> c_int;
    fn uc_reg_write(uc: *mut c_void, regid: c_int, value: *const u64) -> c_int;
    fn uc_emu_start(uc: *mut c_void, begin: u64, until: u64, timeout: u64, count: u64) -> c_int;
    fn uc_emu_stop(uc: *mut c_void) -> c_int;
    fn uc_hook_add(
        uc: *mut c_void,
        hh: *mut u64,
        hook_type: c_int,
        callback: *mut c_void,
        user_data: *mut c_void,
        begin: u64,
        end: u64,
        ...
    ) -> c_int;
    fn uc_hook_del(uc: *mut c_void, hh: u64) -> c_int;
}

/// The C ABI a code hook callback must have (uc_cb_hookcode_t).
pub type CodeHookFn = unsafe extern "C" fn(uc: *mut c_void, address: u64, size: u32, user_data: *mut c_void);

pub struct Engine {
    handle: *mut c_void,
    hook_ids: Vec<u64>,
    /// The run time limit's thread, made at the first bounded run.
    watch: OnceLock<Watchdog>,
}

fn err_string(code: c_int) -> String {
    let ptr = unsafe { uc_strerror(code) };
    if ptr.is_null() {
        return "unknown error".to_string();
    }
    unsafe {
        let bytes = std::ffi::CStr::from_ptr(ptr).to_bytes();
        String::from_utf8_lossy(bytes).into_owned()
    }
}

fn check(code: c_int, what: &str) -> crate::Result<()> {
    if code == 0 {
        return Ok(());
    }
    Err(anyhow::anyhow!("unicorn {what}: {code}: {}", err_string(code)))
}

impl Engine {
    /// Create an x86-64 engine (the reference's `unicorn.New`).
    pub fn new() -> crate::Result<Engine> {
        let mut major = 0u32;
        let mut minor = 0u32;
        unsafe { uc_version(&mut major, &mut minor) };
        if major != UC_API_MAJOR || minor != UC_API_MINOR {
            bail!("unsupported Unicorn API version {major}.{minor}, need {}.{}", UC_API_MAJOR, UC_API_MINOR);
        }
        let mut handle = std::ptr::null_mut();
        check(unsafe { uc_open(UC_ARCH_X86, UC_MODE_64, &mut handle) }, "open")?;
        Ok(Engine { handle, hook_ids: Vec::new(), watch: OnceLock::new() })
    }

    pub fn mem_map(&mut self, address: u64, size: u64) -> crate::Result<()> {
        check(unsafe { uc_mem_map(self.handle, address, size, UC_PROT_ALL) }, &format!("mem_map {address:#x}"))
    }

    pub fn mem_read_into(&self, address: u64, dst: &mut [u8]) -> crate::Result<()> {
        if dst.is_empty() {
            return Ok(());
        }
        check(unsafe { uc_mem_read(self.handle, address, dst.as_mut_ptr(), dst.len() as u64) }, "mem_read")
    }

    pub fn mem_read(&self, address: u64, size: u64) -> crate::Result<Vec<u8>> {
        let mut data = vec![0u8; size as usize];
        self.mem_read_into(address, &mut data)?;
        Ok(data)
    }

    pub fn mem_write(&self, address: u64, data: &[u8]) -> crate::Result<()> {
        if data.is_empty() {
            return Ok(());
        }
        check(unsafe { uc_mem_write(self.handle, address, data.as_ptr(), data.len() as u64) }, "mem_write")?;
        Ok(())
    }

    /// Write `size` zero bytes starting at `address` in 64 KiB chunks without heap allocation.
    pub fn mem_zero(&self, address: u64, size: u64) -> crate::Result<()> {
        static ZEROS: [u8; 65536] = [0u8; 65536];
        let mut remaining = size;
        let mut cursor = address;
        while remaining > 0 {
            let chunk = remaining.min(ZEROS.len() as u64) as usize;
            self.mem_write(cursor, &ZEROS[..chunk])?;
            cursor += chunk as u64;
            remaining -= chunk as u64;
        }
        Ok(())
    }

    pub fn reg_read(&self, register: c_int) -> crate::Result<u64> {
        let mut value = 0u64;
        check(unsafe { uc_reg_read(self.handle, register, &mut value) }, "reg_read")?;
        Ok(value)
    }

    pub fn reg_write(&self, register: c_int, value: u64) -> crate::Result<()> {
        check(unsafe { uc_reg_write(self.handle, register, &value) }, "reg_write")?;
        Ok(())
    }

    /// Run until `end` (or the timeout in microseconds); then report a timeout.
    /// The limit is kept by the engine's watchdog thread (no polling); only if
    /// that thread could not be made is Unicorn's own polling timer used.
    pub fn start_bounded(&self, begin: u64, end: u64, timeout_us: u64) -> crate::Result<()> {
        let timeout = timeout_us.max(1);
        let watch = self.watch.get_or_init(|| Watchdog::start(StopHandle(self.handle as usize), stop_engine));
        if watch.running() {
            watch.arm(Duration::from_micros(timeout));
            let started = unsafe { uc_emu_start(self.handle, begin, end, 0, 0) };
            let fired = watch.disarm();
            check(started, "emu_start")?;
            if fired {
                bail!("unicorn emulation timed out after {timeout} us");
            }
            return Ok(());
        }
        check(unsafe { uc_emu_start(self.handle, begin, end, timeout, 0) }, "emu_start")?;
        let mut timed_out = 0u64;
        check(unsafe { uc_query(self.handle, UC_QUERY_TIMEOUT, &mut timed_out) }, "query")?;
        if timed_out != 0 {
            bail!("unicorn emulation timed out after {timeout} us");
        }
        Ok(())
    }

    pub fn stop(&self) -> crate::Result<()> {
        check(unsafe { uc_emu_stop(self.handle) }, "emu_stop")?;
        Ok(())
    }

    /// Register a code hook over [begin, end] with a fixed C ABI callback and
    /// opaque user data (the shim dispatcher). The callback runs on each
    /// instruction start in the range.
    pub fn add_code_hook(
        &mut self,
        begin: u64,
        end: u64,
        callback: CodeHookFn,
        user_data: *mut c_void,
    ) -> crate::Result<()> {
        let mut hook_handle = 0u64;
        let code = unsafe {
            uc_hook_add(self.handle, &mut hook_handle, UC_HOOK_CODE, callback as *mut c_void, user_data, begin, end)
        };
        if code != 0 {
            return Err(anyhow::anyhow!("unicorn hook_add: {code}: {}", err_string(code)));
        }
        self.hook_ids.push(hook_handle);
        Ok(())
    }

    /// Remove all hooks registered on this engine.
    pub fn clear_hooks(&mut self) {
        for hook in self.hook_ids.drain(..) {
            unsafe {
                uc_hook_del(self.handle, hook);
            }
        }
    }
}

impl Drop for Engine {
    fn drop(&mut self) {
        if let Some(watch) = self.watch.get() {
            watch.quit();
        }
        self.clear_hooks();
        if !self.handle.is_null() {
            unsafe {
                uc_close(self.handle);
            }
            self.handle = std::ptr::null_mut();
        }
    }
}

// The engine is used from a single thread at a time (the signer's lock); the
// handle is an opaque C pointer that Unicorn itself guards. `Send` lets the
// warm-up build the signer on a background thread before the request thread
// takes the lock.
unsafe impl Send for Engine {}

/// A run's time limit without Unicorn's own timer. `uc_emu_start` with a
/// timeout starts a thread that sleeps 2 us at a time (`usleep(TIMEOUT_STEP)`
/// in uc.c's `_timeout_fn`) until the run ends: on the phone sapd-ios made
/// 27,608 `__semwait_signal` calls in one 30 s period that way. Here one thread
/// per engine waits on a condition variable until the run's deadline, or until
/// the run ends and wakes it; only a deadline that passes while the run is
/// still armed stops the engine (`uc_emu_stop`, as Unicorn's timer does).
struct Watchdog {
    shared: Arc<(Mutex<WatchState>, Condvar)>,
    thread: Mutex<Option<std::thread::JoinHandle<()>>>,
}

#[derive(Default)]
struct WatchState {
    /// The armed run's deadline; None while no run is armed.
    deadline: Option<Instant>,
    /// The armed run passed its deadline and was stopped.
    fired: bool,
    quit: bool,
}

/// The engine handle for the watchdog thread (`uc_emu_stop` is the one call it
/// makes, the call Unicorn's own timer thread makes).
#[derive(Clone, Copy)]
struct StopHandle(usize);
unsafe impl Send for StopHandle {}

impl Watchdog {
    fn start(handle: StopHandle, stop: fn(StopHandle)) -> Watchdog {
        let shared = Arc::new((Mutex::new(WatchState::default()), Condvar::new()));
        let theirs = Arc::clone(&shared);
        let thread = std::thread::Builder::new()
            .name("sapd-uc-watchdog".into())
            .spawn(move || {
                let (lock, cv) = &*theirs;
                let mut g = lock.lock().unwrap_or_else(|e| e.into_inner());
                loop {
                    if g.quit {
                        return;
                    }
                    match g.deadline {
                        None => g = cv.wait(g).unwrap_or_else(|e| e.into_inner()),
                        Some(deadline) => {
                            let now = Instant::now();
                            if now >= deadline {
                                g.deadline = None;
                                g.fired = true;
                                stop(handle);
                            } else {
                                g = cv.wait_timeout(g, deadline - now).unwrap_or_else(|e| e.into_inner()).0;
                            }
                        }
                    }
                }
            })
            .ok();
        Watchdog { shared, thread: Mutex::new(thread) }
    }

    fn arm(&self, limit: Duration) {
        let (lock, cv) = &*self.shared;
        let mut g = lock.lock().unwrap_or_else(|e| e.into_inner());
        g.deadline = Some(Instant::now() + limit);
        g.fired = false;
        cv.notify_one();
    }

    /// Disarm after the run; whether the deadline stopped it.
    fn disarm(&self) -> bool {
        let (lock, cv) = &*self.shared;
        let mut g = lock.lock().unwrap_or_else(|e| e.into_inner());
        g.deadline = None;
        cv.notify_one();
        std::mem::take(&mut g.fired)
    }

    fn running(&self) -> bool {
        self.thread.lock().map(|t| t.is_some()).unwrap_or(false)
    }

    fn quit(&self) {
        {
            let (lock, cv) = &*self.shared;
            let mut g = lock.lock().unwrap_or_else(|e| e.into_inner());
            g.quit = true;
            g.deadline = None;
            cv.notify_one();
        }
        if let Some(thread) = self.thread.lock().ok().and_then(|mut t| t.take()) {
            let _ = thread.join();
        }
    }
}

fn stop_engine(handle: StopHandle) {
    unsafe {
        uc_emu_stop(handle.0 as *mut c_void);
    }
}
#[cfg(test)]
mod tests {
    use super::*;

    use std::sync::atomic::{AtomicUsize, Ordering};

    static STOPS: AtomicUsize = AtomicUsize::new(0);
    static STOPPED: (Mutex<usize>, Condvar) = (Mutex::new(0), Condvar::new());

    fn count_stop(_: StopHandle) {
        STOPS.fetch_add(1, Ordering::SeqCst);
        let mut n = STOPPED.0.lock().unwrap();
        *n += 1;
        STOPPED.1.notify_all();
    }

    #[test]
    fn the_watchdog_stops_a_run_past_its_deadline_and_only_then() {
        let watch = Watchdog::start(StopHandle(0), count_stop);
        assert!(watch.running());
        // a run that ends in time: disarmed before the deadline, never stopped
        watch.arm(Duration::from_secs(30));
        assert!(!watch.disarm());
        assert_eq!(STOPS.load(Ordering::SeqCst), 0);
        // a run past its deadline: stopped once, reported at the disarm
        watch.arm(Duration::from_millis(5));
        let n = STOPPED.1.wait_while(STOPPED.0.lock().unwrap(), |n| *n == 0).unwrap();
        assert_eq!(*n, 1);
        drop(n);
        assert!(watch.disarm());
        assert!(!watch.disarm());
        // the next run starts clean
        watch.arm(Duration::from_secs(30));
        assert!(!watch.disarm());
        watch.quit();
        assert!(!watch.running());
        assert_eq!(STOPS.load(Ordering::SeqCst), 1);
    }

    #[test]
    fn a_bounded_run_ends_at_its_end_address() {
        // mov eax, 1; nop -- run to the nop, well inside the limit, through the watchdog
        let mut engine = Engine::new().expect("engine");
        engine.mem_map(0x10000, 0x1000).unwrap();
        engine.mem_write(0x10000, &[0xb8, 1, 0, 0, 0, 0x90]).unwrap();
        engine.start_bounded(0x10000, 0x10005, 5_000_000).unwrap();
        assert_eq!(engine.reg_read(REG_RAX).unwrap() & 0xffff_ffff, 1);
        assert!(engine.watch.get().is_some_and(|w| w.running()));
        // an endless loop (jmp to itself) is stopped by the deadline
        engine.mem_write(0x10010, &[0xeb, 0xfe]).unwrap();
        let err = engine.start_bounded(0x10010, 0x10fff, 20_000).unwrap_err();
        assert!(err.to_string().contains("timed out"), "{err}");
        drop(engine);
    }

    #[test]
    fn version_is_linked() {
        // Linking alone proves the uc_* symbols resolve; opening needs the lib.
        let mut major = 0u32;
        let mut minor = 0u32;
        unsafe { uc_version(&mut major, &mut minor) };
        assert_eq!(major, UC_API_MAJOR);
        assert_eq!(minor, UC_API_MINOR);
    }
}
