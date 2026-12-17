// SPDX-License-Identifier: MIT
//! A persistent pool that splits a frame's rows into strips and runs one job on all of them at once (the owner's
//! rule: never single-threaded per-frame pixel work). The workers are made once, sleep on a condvar between frames,
//! and the caller runs the first strip itself, so a frame costs one wake per worker and no thread creation.

use std::ops::Range;
use std::sync::{Arc, Condvar, Mutex};

/// A job over a range of rows. Called from several threads at once, each with a disjoint range.
pub type Job<'a> = dyn Fn(Range<usize>) + Sync + 'a;

struct State {
    gen: u64,
    /// The job of the current generation, its lifetime erased: valid until `remaining` is 0 (run() blocks until then).
    job: Option<(*const Job<'static>, usize, usize)>,
    remaining: usize,
}

// SAFETY: the job pointer is only dereferenced while run() keeps the job alive and blocks.
unsafe impl Send for State {}

struct Shared {
    mu: Mutex<State>,
    start: Condvar,
    done: Condvar,
}

/// The pool: `workers` threads plus the caller.
pub struct Strips {
    shared: Arc<Shared>,
    workers: usize,
    call: Mutex<()>,
}

/// Row ranges: `rows` split into `parts` near-equal strips (the first ones one row longer), empty strips left out.
pub fn split(rows: usize, parts: usize) -> Vec<Range<usize>> {
    let parts = parts.max(1).min(rows.max(1));
    let (base, extra) = (rows / parts, rows % parts);
    let mut out = Vec::with_capacity(parts);
    let mut y = 0;
    for i in 0..parts {
        let n = base + usize::from(i < extra);
        if n > 0 {
            out.push(y..y + n);
        }
        y += n;
    }
    out
}

fn worker(shared: Arc<Shared>, idx: usize) {
    let mut seen = 0u64;
    loop {
        let (job, rows, parts) = {
            let mut st = shared.mu.lock().unwrap_or_else(|e| e.into_inner());
            while st.gen == seen {
                st = shared.start.wait(st).unwrap_or_else(|e| e.into_inner());
            }
            seen = st.gen;
            match st.job {
                Some(j) => j,
                None => continue,
            }
        };
        // Strip idx + 1: the caller runs strip 0.
        if let Some(r) = split(rows, parts).get(idx + 1).cloned() {
            // SAFETY: run() keeps the job alive until `remaining` is 0, which this worker's decrement below precedes.
            let f = unsafe { &*job };
            f(r);
        }
        let mut st = shared.mu.lock().unwrap_or_else(|e| e.into_inner());
        st.remaining -= 1;
        if st.remaining == 0 {
            shared.done.notify_all();
        }
    }
}

impl Strips {
    /// A pool of `workers` threads named `name-N` (0: the caller does every row alone).
    pub fn new(name: &str, workers: usize) -> Strips {
        let shared = Arc::new(Shared {
            mu: Mutex::new(State { gen: 0, job: None, remaining: 0 }),
            start: Condvar::new(),
            done: Condvar::new(),
        });
        let mut made = 0;
        for i in 0..workers {
            let s = shared.clone();
            if std::thread::Builder::new().name(format!("{name}-{}", i + 1)).spawn(move || worker(s, i)).is_err() {
                break;
            }
            made += 1;
        }
        Strips { shared, workers: made, call: Mutex::new(()) }
    }

    /// The workers for this phone: one per CPU less the caller, at most 3 (a 1440x3120 frame is four strips of 4.5 MB).
    pub fn for_cpus(name: &str, cpus: usize) -> Strips {
        Strips::new(name, cpus.saturating_sub(1).min(3))
    }

    pub fn threads(&self) -> usize {
        self.workers + 1
    }

    /// Runs `job` over `0..rows` in strips on every thread and returns when all are done.
    pub fn run(&self, rows: usize, job: &Job<'_>) {
        let _one = self.call.lock().unwrap_or_else(|e| e.into_inner());
        let parts = self.threads().min(rows.max(1));
        if parts <= 1 || self.workers == 0 {
            job(0..rows);
            return;
        }
        // SAFETY: the lifetime is erased only for the workers, and this call waits for every worker below.
        let erased: *const Job<'static> = unsafe { std::mem::transmute::<*const Job<'_>, *const Job<'static>>(job) };
        {
            let mut st = self.shared.mu.lock().unwrap_or_else(|e| e.into_inner());
            st.gen += 1;
            st.job = Some((erased, rows, parts));
            st.remaining = self.workers;
            self.shared.start.notify_all();
        }
        if let Some(r) = split(rows, parts).first().cloned() {
            job(r);
        }
        let mut st = self.shared.mu.lock().unwrap_or_else(|e| e.into_inner());
        while st.remaining > 0 {
            st = self.shared.done.wait(st).unwrap_or_else(|e| e.into_inner());
        }
        st.job = None;
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use std::sync::atomic::{AtomicUsize, Ordering};

    #[test]
    fn strips_cover_every_row_once() {
        assert_eq!(split(10, 4), [0..3, 3..6, 6..8, 8..10]);
        assert_eq!(split(2, 4), [0..1, 1..2]);
        assert_eq!(split(0, 4), Vec::<Range<usize>>::new());
        assert_eq!(split(5, 1), vec![0..5]);
    }

    #[test]
    fn every_row_runs_once_on_several_threads() {
        let pool = Strips::new("t-strip", 3);
        assert_eq!(pool.threads(), 4);
        for rows in [0usize, 1, 3, 4, 3120] {
            let hits: Vec<AtomicUsize> = (0..rows).map(|_| AtomicUsize::new(0)).collect();
            let threads = Mutex::new(std::collections::HashSet::new());
            pool.run(rows, &|r: Range<usize>| {
                threads.lock().unwrap().insert(std::thread::current().id());
                for y in r {
                    hits[y].fetch_add(1, Ordering::Relaxed);
                }
            });
            assert!(hits.iter().all(|h| h.load(Ordering::Relaxed) == 1), "rows {rows}");
            if rows >= 4 {
                assert_eq!(threads.lock().unwrap().len(), 4, "four strips on four threads");
            }
        }
    }
}
