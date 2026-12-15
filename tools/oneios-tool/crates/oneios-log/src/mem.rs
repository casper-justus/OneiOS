//! `log mem`: the guest's RAM over time, from the guest's own lasting report lines in xnuhost.log (2026-12-11, the
//! owner: "iOS runs very well even on 3GB of RAM", so a 5.6-5.9 GiB guest that starves is ours to explain):
//!
//! - `oneios-mem: free F MiB (...), active A, inactive I, speculative S, throttled T, wired W, compressor C MiB holding
//!   H MiB` and `oneios-mem: purgeable P, file-backed B, anonymous N, secluded 0 MiB; memorystatus available V MiB;
//!   RAM R MiB` (hosted 0058/0076, every 30 s): one row of the memory table.
//! - `oneios-wired: W MiB: kernelcache K, boot ..., zones Z of ...; compressor C apart; GPU blobs: own O, imported I`
//!   and `oneios-wired: owners (MiB): IOKIT ..., kext com.apple.iokit.IOSurface ..., MLOCK ..., PTE ..., ...` (hosted
//!   0097, every 60 s): one row of the wired table. The owners add up to W; the compressor's RAM is apart from it.
//! - `oneios-gpu-clients: NAME own+imported MiB, ...` (the guest's virtio-gpu, every change) and each Metal process's
//!   `NAME[pid] GM p N/PM u UM e N/EM d N/DM`, `GM cv N/CM t T ...`, `GH heap N/HM used UM top ...` and `GH tex XM pbuf
//!   BM sbuf SM` (userland/metal CommandPoolRow.inc, every 60 s): one row per process of the GPU table, `GH tex`
//!   closing it. The clients line names a process by its first 15 characters.
//! - each Metal process's `GK rt N/M tx N/M ob N/M hp N/M yc N` and `GK vw N big N/M co N sh N/M hd M sp M` (its
//!   textures by kind, every 60 s) with the `GH top a|p n N r RM` before them where its biggest heap is 32 MiB or
//!   more: one row of the kinds table, `GK vw` closing it.
//! - `GO CAUSE fF WxH uU` (a texture over a surface or a buffer that is a copy and not in place, each kind once a
//!   process): one row of the copies table. `GP ev N mk M ck C/R` (the pool's events and its block-maker's passes,
//!   every 10 s where there were any): one row of the pool table.
//!
//! The notes name the sample with the least memory available (memorystatus available: free, file-backed and purgeable
//! pages, what iOS can still take without a kill or the compressor) and what held the RAM then.

use crate::parse::{Log, Rec, Scan, Src};
use crate::table::{Cell, Table};
use std::collections::BTreeMap;

fn guest<'a>(r: &'a Rec, tag: &str) -> Option<&'a str> {
    (r.src == Src::Guest).then(|| r.text.strip_prefix(tag)).flatten()
}

fn head(r: &Rec) -> Vec<Cell> {
    vec![Cell::float(r.time, 3), Cell::Int(r.line as i64)]
}

/// `NAME N` parts separated by `, ` (the name may hold spaces): (name, N).
fn named_numbers(text: &str) -> Vec<(String, i64)> {
    text.split(", ")
        .filter_map(|part| {
            let (name, n) = part.trim().rsplit_once(' ')?;
            Some((name.to_string(), n.trim_end_matches(|c: char| !c.is_ascii_digit()).parse().ok()?))
        })
        .collect()
}

/// One Metal process's GM/GH rows, gathered until its `GH tex` row.
#[derive(Default, Clone)]
struct GpuRows {
    pool: Option<f64>,
    used: Option<f64>,
    empty: Option<f64>,
    dedicated: Option<f64>,
    cv_n: Option<f64>,
    cv: Option<f64>,
    heaps: Option<f64>,
    heap_used: Option<f64>,
}

/// One Metal process's `GH top` and `GK rt` rows, gathered until its `GK vw` row.
#[derive(Default, Clone)]
struct KindRows {
    /// rt, tx, ob and hp as count and MiB each, then yc.
    first: [Option<f64>; 9],
    /// `a` (automatic) or `p` (placement), the biggest heap's live resources and its reach in MiB.
    top: Option<String>,
    top_n: Option<f64>,
    top_reach: Option<f64>,
}

/// The numbers after each label in turn; a label of `/` takes the MiB after a count.
fn numbers<const N: usize>(text: &str, labels: [&str; N]) -> [Option<f64>; N] {
    let mut s = Scan::new(text);
    labels.map(|label| s.num(label))
}

/// A process's sample at the least available point (for the notes).
struct Held {
    name: String,
    own: i64,
    imported: i64,
}

pub fn mem(log: &Log) -> (Vec<Table>, Vec<String>) {
    let mut memory = Table::new(
        "guest memory (oneios-mem, every 30 s; MiB)",
        &[
            "time",
            "line",
            "ram",
            "free",
            "active",
            "inactive",
            "speculative",
            "wired",
            "compressor",
            "comp_holds",
            "file",
            "anonymous",
            "purgeable",
            "available",
        ],
    );
    let mut wired = Table::new(
        "guest wired memory (oneios-wired, every 60 s; MiB; the owners add up to wired, the compressor is apart)",
        &[
            "time",
            "line",
            "wired",
            "gpu_own",
            "gpu_imported",
            "IOKIT",
            "IOSurface",
            "MLOCK",
            "PTE",
            "ZONE",
            "kernel",
            "other",
            "compressor",
        ],
    );
    let mut gpu = Table::new(
        "guest GPU memory by process (oneios-gpu-clients own+imported; the Metal runtime's GM/GH rows; MiB)",
        &[
            "time",
            "line",
            "process",
            "own",
            "imported",
            "pool",
            "used",
            "empty",
            "dedicated",
            "converted",
            "converted_n",
            "heaps",
            "heap_used",
            "textures",
            "shared_buf",
        ],
    );
    let mut kinds = Table::new(
        "guest GPU textures by kind and process (the Metal runtime's GK rows, with GH top; counts and MiB)",
        &[
            "time",
            "line",
            "process",
            "targets",
            "targets_mib",
            "plain",
            "plain_mib",
            "over",
            "over_mib",
            "in_heaps",
            "in_heaps_mib",
            "two_plane",
            "views",
            "big",
            "big_mib",
            "copies",
            "shadows",
            "shadows_mib",
            "blocks_held_mib",
            "blocks_sparse_mib",
            "top_heap",
            "top_live",
            "top_reach_mib",
        ],
    );
    let mut copies = Table::new(
        "textures over a surface or a buffer that are copies, by cause (the GO rows, each kind once a process)",
        &["time", "line", "process", "cause", "format", "width", "height", "usage"],
    );
    let mut pool = Table::new(
        "the Metal runtime's pool (the GP rows, a 10 s: its events, its block-maker's passes, the clock's readings)",
        &["time", "line", "process", "events", "passes", "clock_calls", "clock_reads"],
    );
    let mut pending_kinds: BTreeMap<String, KindRows> = BTreeMap::new();
    // for the notes: a process's last kinds row (over, over MiB, copies), its GO rows by cause, its busiest GP row
    // (events, passes, time), and its biggest heap's size with the last GH top row
    let mut last_over: BTreeMap<String, [i64; 3]> = BTreeMap::new();
    let mut causes: BTreeMap<String, BTreeMap<String, usize>> = BTreeMap::new();
    let mut busiest: BTreeMap<String, (i64, i64, Option<f64>)> = BTreeMap::new();
    let mut top_size: BTreeMap<String, f64> = BTreeMap::new();
    let mut last_top: BTreeMap<String, (String, i64, i64, f64)> = BTreeMap::new();
    // the most render targets of its own memory a process held (GK rt): their number, MiB and time
    let mut most_targets: BTreeMap<String, (i64, i64, Option<f64>)> = BTreeMap::new();
    // the command buffers that ended without their work (GF rf): their sum, the first row's time and reason
    let mut refused: BTreeMap<String, (i64, Option<f64>, String)> = BTreeMap::new();
    // the latest clients line: name (15 characters at most) -> (own, imported)
    let mut clients: BTreeMap<String, (i64, i64)> = BTreeMap::new();
    let mut pending: BTreeMap<String, GpuRows> = BTreeMap::new();
    let mut pending_mem: Option<Vec<Cell>> = None;
    let mut pending_wired: Option<(Vec<Cell>, [Option<f64>; 4])> = None;
    // the least available sample: (available, time, its row's cells), with the clients and the wired row then
    let mut least: Option<(i64, Option<f64>, usize, Vec<Cell>)> = None;
    let mut least_clients: Vec<Held> = Vec::new();
    let mut last_wired: Option<Vec<Cell>> = None;
    let mut least_wired: Option<Vec<Cell>> = None;
    let mut converted: BTreeMap<String, f64> = BTreeMap::new();
    let mut least_converted: f64 = 0.0;
    let mut most_wired: Option<(i64, Option<f64>)> = None;
    let mut most_gpu: Option<(i64, Option<f64>)> = None;

    for r in &log.recs {
        if let Some(text) = guest(r, "oneios-mem: ") {
            if text.starts_with("free ") && text.as_bytes().get(5).is_some_and(u8::is_ascii_digit) {
                let mut s = Scan::new(text);
                let mut row = head(r);
                row.push(Cell::None); // ram: from the next line
                for label in ["free ", "active ", "inactive ", "speculative ", "wired ", "compressor ", "holding "] {
                    row.push(Cell::int(s.num(label)));
                }
                pending_mem = Some(row);
            } else if text.starts_with("purgeable ") {
                let Some(mut row) = pending_mem.take() else { continue };
                let mut s = Scan::new(text);
                let purgeable = s.num("purgeable ");
                let file = s.num("file-backed ");
                let anon = s.num("anonymous ");
                let available = s.num("available ");
                let ram = s.num("RAM ");
                row[2] = Cell::int(ram);
                row.extend([Cell::int(file), Cell::int(anon), Cell::int(purgeable), Cell::int(available)]);
                if let Cell::Int(available) = row[13] {
                    if least.as_ref().is_none_or(|l| available < l.0) {
                        least = Some((available, r.time, r.line, row.clone()));
                        least_clients = clients
                            .iter()
                            .map(|(name, &(own, imported))| Held { name: name.clone(), own, imported })
                            .collect();
                        least_clients.sort_by_key(|h| std::cmp::Reverse(h.own + h.imported));
                        least_wired = last_wired.clone();
                        least_converted = converted.values().sum();
                    }
                }
                memory.push(row);
            }
        } else if let Some(text) = guest(r, "oneios-wired: ") {
            if let Some(list) = text.strip_prefix("owners (MiB): ") {
                let Some((mut row, [total, own, imported, compressor])) = pending_wired.take() else { continue };
                let owners = named_numbers(list);
                let get = |name: &str| owners.iter().find(|(n, _)| n == name).map(|(_, v)| *v);
                let named = ["IOKIT", "kext com.apple.iokit.IOSurface", "MLOCK", "PTE", "ZONE"];
                let kernel: i64 = ["RESERVED", "SECURITY", "STOLEN"].iter().filter_map(|n| get(n)).sum();
                row.push(Cell::int(total));
                row.push(Cell::int(own));
                row.push(Cell::int(imported));
                let mut accounted = 0;
                for name in named {
                    let v = get(name);
                    accounted += v.unwrap_or(0);
                    row.push(v.map_or(Cell::None, Cell::Int));
                }
                // the kernel's fixed part: the reserved, security and stolen pages
                row.push(Cell::Int(kernel));
                let all: i64 = owners.iter().map(|(_, v)| v).sum();
                row.push(Cell::Int(all - accounted - kernel));
                row.push(Cell::int(compressor));
                if let Some(t) = total {
                    if most_wired.is_none_or(|m| t as i64 > m.0) {
                        most_wired = Some((t as i64, r.time));
                    }
                }
                if let Some(o) = own {
                    if most_gpu.is_none_or(|m| o as i64 > m.0) {
                        most_gpu = Some((o as i64, r.time));
                    }
                }
                last_wired = Some(row.clone());
                wired.push(row);
            } else if text.as_bytes().first().is_some_and(u8::is_ascii_digit) && text.contains(" MiB: ") {
                let mut s = Scan::new(text);
                let total = s.num("");
                let compressor = s.num("compressor ");
                let own = s.num("own ");
                let imported = s.num("imported ");
                let row = head(r);
                pending_wired = Some((row, [total, own, imported, compressor]));
            }
        } else if let Some(text) = guest(r, "oneios-gpu-clients: ") {
            for part in text.split(", ") {
                // `NAME OWN+IMPORTED MiB` (the name may hold spaces)
                let part = part.trim().trim_end_matches(" MiB");
                let Some((name, sizes)) = part.rsplit_once(' ') else { continue };
                let Some((own, imported)) = sizes.split_once('+') else { continue };
                if let (Ok(own), Ok(imported)) = (own.parse(), imported.parse()) {
                    clients.insert(name.to_string(), (own, imported));
                }
            }
        } else if let Some(text) = guest(r, "oneios-gpu-text: ") {
            let Some((name, rest)) = text.split_once(' ') else { continue };
            let Some(process) = name.split('[').next().filter(|p| !p.is_empty() && name.contains('[')) else {
                continue;
            };
            let key = name.to_string();
            let mut s = Scan::new(rest);
            if rest.starts_with("GM ") {
                let e = pending.entry(key.clone()).or_default();
                if rest.contains(" p ") {
                    e.pool = s.num("p ").and_then(|_| s.num("/"));
                    e.used = s.num("u ");
                    e.empty = s.num("e ").and_then(|_| s.num("/"));
                    e.dedicated = s.num("d ").and_then(|_| s.num("/"));
                }
                if rest.contains("cv ") {
                    let mut s = Scan::new(rest);
                    e.cv_n = s.num("cv ");
                    e.cv = s.num("/");
                    if let Some(cv) = e.cv {
                        converted.insert(key.clone(), cv);
                    }
                }
            } else if rest.starts_with("GH heap ") {
                let e = pending.entry(key.clone()).or_default();
                e.heaps = s.num("heap ").and_then(|_| s.num("/"));
                e.heap_used = s.num("used ");
                if let Some(size) = s.num("top ") {
                    top_size.insert(key.clone(), size);
                }
            } else if rest.starts_with("GH tex ") {
                let e = pending.remove(&key).unwrap_or_default();
                let textures = s.num("tex ");
                let shared = s.num("sbuf ");
                // the clients line cuts a name at 15 characters
                let short: String = process.chars().take(15).collect();
                let (own, imported) =
                    clients.get(&short).map_or((Cell::None, Cell::None), |&(o, i)| (Cell::Int(o), Cell::Int(i)));
                let mut row = head(r);
                row.extend([Cell::text(process), own, imported]);
                for v in [e.pool, e.used, e.empty, e.dedicated, e.cv, e.cv_n, e.heaps, e.heap_used, textures, shared] {
                    row.push(Cell::int(v));
                }
                gpu.push(row);
            } else if rest.starts_with("GH top ") {
                let e = pending_kinds.entry(key).or_default();
                e.top = rest.split(' ').nth(2).map(str::to_string);
                [e.top_n, e.top_reach] = numbers(rest, [" n ", " r "]);
            } else if rest.starts_with("GK rt ") {
                let labels = ["rt ", "/", "tx ", "/", "ob ", "/", "hp ", "/", "yc "];
                pending_kinds.entry(key).or_default().first = numbers(rest, labels);
            } else if rest.starts_with("GK vw ") {
                let e = pending_kinds.remove(&key).unwrap_or_default();
                let second = numbers(rest, ["vw ", "big ", "/", "co ", "sh ", "/", "hd ", "sp "]);
                let mut row = head(r);
                row.push(Cell::text(process));
                row.extend(e.first.iter().chain(&second).map(|v| Cell::int(*v)));
                row.extend([e.top.clone().map_or(Cell::None, Cell::text), Cell::int(e.top_n), Cell::int(e.top_reach)]);
                kinds.push(row);
                let int = |v: Option<f64>| v.unwrap_or(0.0) as i64;
                last_over.insert(process.to_string(), [int(e.first[4]), int(e.first[5]), int(second[3])]);
                let most = most_targets.entry(process.to_string()).or_insert((-1, 0, None));
                if int(e.first[0]) > most.0 {
                    *most = (int(e.first[0]), int(e.first[1]), r.time);
                }
                if let (Some(top), Some(reach)) = (e.top, e.top_reach) {
                    let size = top_size.get(name).copied().unwrap_or(0.0);
                    // the row where it reached furthest (a heap made anew for each capture starts at 0 again)
                    let kept = last_top.get(process).map_or(-1, |k| k.2);
                    if reach as i64 >= kept {
                        last_top.insert(process.to_string(), (top, int(e.top_n), reach as i64, size));
                    }
                }
            } else if let Some(over) = rest.strip_prefix("GO ") {
                // `CAUSE fF WxH uU`
                let mut words = over.split(' ');
                let cause = words.next().unwrap_or("");
                let format = words.next().and_then(|w| w.strip_prefix('f')?.parse::<f64>().ok());
                let size = words.next().and_then(|w| w.split_once('x'));
                let usage = words.next().and_then(|w| w.strip_prefix('u')?.parse::<f64>().ok());
                let side = |v: Option<&str>| Cell::int(v.and_then(|v| v.parse::<f64>().ok()));
                let mut row = head(r);
                row.extend([Cell::text(process), Cell::text(cause), Cell::int(format)]);
                row.extend([side(size.map(|s| s.0)), side(size.map(|s| s.1)), Cell::int(usage)]);
                copies.push(row);
                *causes.entry(process.to_string()).or_default().entry(cause.to_string()).or_default() += 1;
            } else if let Some(row) = rest.strip_prefix("GF rf ") {
                // `N REASON`
                let (n, why) = row.split_once(' ').unwrap_or((row, "-"));
                let e = refused.entry(process.to_string()).or_insert((0, r.time, why.to_string()));
                e.0 += n.parse::<i64>().unwrap_or(0);
            } else if rest.starts_with("GP ") {
                let [events, passes, calls, reads] = numbers(rest, ["ev ", "mk ", "ck ", "/"]);
                let mut row = head(r);
                row.push(Cell::text(process));
                row.extend([events, passes, calls, reads].map(Cell::int));
                pool.push(row);
                if let (Some(events), Some(passes)) = (events, passes) {
                    let e = busiest.entry(process.to_string()).or_insert((-1, 0, None));
                    if events as i64 > e.0 {
                        *e = (events as i64, passes as i64, r.time);
                    }
                }
            }
        }
    }

    let mut notes = Vec::new();
    if let Some((available, time, line, row)) = &least {
        let cell = |i: usize| match row.get(i) {
            Some(Cell::Int(v)) => v.to_string(),
            _ => "-".to_string(),
        };
        notes.push(format!(
            "least available: {available} MiB at {} (line {line}) of {} MiB: free {}, wired {}, compressor {} (holding {}), file-backed {} \
             (speculative {}), anonymous {}",
            time.map_or("-".to_string(), |t| format!("{t:.3}")),
            cell(2),
            cell(3),
            cell(7),
            cell(8),
            cell(9),
            cell(10),
            cell(6),
            cell(11)
        ));
        if let Some(w) = &least_wired {
            let c = |i: usize| match w.get(i) {
                Some(Cell::Int(v)) => v.to_string(),
                _ => "-".to_string(),
            };
            notes.push(format!(
                "  wired then (the last oneios-wired before it): GPU own {}, imported {} (in their owners), IOSurface {}, \
                 MLOCK {}, PTE {}, ZONE {}, the kernel's fixed {}, other {}",
                c(3),
                c(4),
                c(6),
                c(7),
                c(8),
                c(9),
                c(10),
                c(11)
            ));
        }
        if !least_clients.is_empty() {
            let top: Vec<String> =
                least_clients.iter().take(8).map(|h| format!("{} {}+{}", h.name, h.own, h.imported)).collect();
            notes.push(format!("  GPU by process then (own+imported MiB): {}", top.join(", ")));
        }
        if least_converted > 0.0 {
            notes.push(format!(
                "  the Metal runtime's converted images then (GM cv, the last row of each process): {least_converted:.0} MiB"
            ));
        }
    }
    if let Some((w, t)) = most_wired {
        notes.push(format!("most wired: {w} MiB at {}", t.map_or("-".to_string(), |t| format!("{t:.3}"))));
    }
    if let Some((g, t)) = most_gpu {
        notes.push(format!("most GPU own: {g} MiB at {}", t.map_or("-".to_string(), |t| format!("{t:.3}"))));
    }
    // the textures over surfaces at each process's last kinds row, the most MiB first
    let mut over: Vec<(&String, &[i64; 3])> = last_over.iter().filter(|(_, v)| v[0] > 0).collect();
    over.sort_by_key(|(_, v)| -v[1]);
    if !over.is_empty() {
        let each: Vec<String> = (over.iter().take(6))
            .map(|(name, v)| {
                let why: Vec<String> = (causes.get(*name).into_iter().flatten())
                    .filter(|(cause, _)| cause.as_str() != "host")
                    .map(|(cause, n)| format!("{cause} {n}"))
                    .collect();
                let why = if why.is_empty() { String::new() } else { format!(", kinds by cause: {}", why.join(", ")) };
                format!("{name} {} copies of {} ({} MiB{why})", v[2], v[0], v[1])
            })
            .collect();
        notes.push(format!(
            "textures over surfaces and buffers at each process's last GK row (a copy holds its bytes a second time): {}",
            each.join("; ")
        ));
    }
    for (name, (events, passes, time)) in &busiest {
        if *events >= 1000 {
            notes.push(format!(
                "the pool's busiest 10 s in {name}: {events} events, {passes} passes of its block-maker thread at {} ({})",
                time.map_or("-".to_string(), |t| format!("{t:.3}")),
                if passes * 4 > *events { "a pass for nearly each event: wakes" } else { "passes well under the events" }
            ));
        }
    }
    for (name, (targets, mib, time)) in &most_targets {
        if *targets >= 1000 {
            notes.push(format!(
                "{name} held {targets} render targets of its own memory ({mib} MiB) at {}: textures the process made and \
                 did not release (tens are usual; zm126: its frames did not reach the GPU, see the GF rows)",
                time.map_or("-".to_string(), |t| format!("{t:.3}"))
            ));
        }
    }
    for (name, (sum, time, why)) in &refused {
        notes.push(format!(
            "{name}: {sum} command buffers ended without their work done (GF rf), the first row at {}: {why}",
            time.map_or("-".to_string(), |t| format!("{t:.3}"))
        ));
    }
    for (name, (top, live, reach, size)) in &last_top {
        notes.push(format!(
            "the biggest heap of {name}, at the row where it reached furthest: {} MiB, {}, {live} resources live, reached \
             {reach} MiB of it",
            *size as i64,
            if top == "p" { "placement (the program names each offset)" } else { "automatic" }
        ));
    }
    (vec![memory, wired, gpu, kinds, copies, pool], notes)
}
