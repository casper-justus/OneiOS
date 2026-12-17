// SPDX-License-Identifier: MIT
//! `oneios-gunyah`: opt-in Gunyah / `crosvm` hardware-virtualization VM runner (Session ABI 1).

use onebridges::hw::gunyah;
use oneios_gunyah::config::{parse_cli, usage, Command};
use oneios_gunyah::{crosvm, imageset, session, EXIT_ERROR, EXIT_OK, EXIT_REFUSED};
use std::fs::File;
use std::io::Read;
use std::path::Path;

fn runtime_version(runtime: &str) -> Option<String> {
    if runtime.is_empty() {
        return None;
    }
    const MAX_MANIFEST: u64 = 4 << 20;
    let mut bytes = Vec::new();
    File::open(Path::new(runtime).join("runtime.json")).ok()?.take(MAX_MANIFEST + 1).read_to_end(&mut bytes).ok()?;
    if bytes.len() as u64 > MAX_MANIFEST {
        return None;
    }
    let manifest: serde_json::Value = serde_json::from_slice(&bytes).ok()?;
    let version = manifest.get("version")?.as_str()?;
    (!version.is_empty()
        && version.len() <= 64
        && version.bytes().all(|c| c.is_ascii_alphanumeric() || b".-".contains(&c)))
    .then(|| version.to_owned())
}

fn main() {
    // SAFETY: set SIGPIPE default before any thread starts so piping output ends quietly.
    unsafe { libc::signal(libc::SIGPIPE, libc::SIG_DFL) };
    let argv: Vec<String> = std::env::args().collect();
    let code = run_cli(&argv);
    std::process::exit(code);
}

fn run_cli(argv: &[String]) -> i32 {
    let cmd = match parse_cli(argv, |k| std::env::var(k).ok()) {
        Ok(c) => c,
        Err(e) => {
            eprintln!("oneios-gunyah: {}", e.message);
            if e.usage {
                eprint!("{}", usage());
            }
            return EXIT_REFUSED;
        }
    };
    match cmd {
        Command::Help => {
            print!("{}", usage());
            EXIT_OK
        }
        Command::Probe { json, opts } => match gunyah::probe(&opts) {
            Ok(report) => {
                if json {
                    println!("{}", report.format_json());
                } else {
                    print!("{}", report.format_report());
                }
                EXIT_OK
            }
            Err(why) => {
                eprintln!("oneios-gunyah: probe failed: {why}");
                EXIT_ERROR
            }
        },
        Command::Check(cfg) => {
            let probe = match gunyah::probe(&cfg.probe_options()) {
                Ok(p) => p,
                Err(why) => {
                    eprintln!("oneios-gunyah: probe failed: {why}");
                    return EXIT_ERROR;
                }
            };
            let img = match imageset::validate(&cfg.image, &cfg.data, cfg.kernel.as_deref()) {
                Ok(i) => i,
                Err(why) => {
                    eprintln!("oneios-gunyah: image check failed: {why}");
                    return EXIT_REFUSED;
                }
            };
            match crosvm::build_plan(&cfg, &probe, &img) {
                Ok(plan) => {
                    print!("{}", probe.format_report());
                    print!("{}", plan.format_plan());
                    EXIT_OK
                }
                Err(e) => {
                    eprintln!("oneios-gunyah: {}", e.reason);
                    e.code
                }
            }
        }
        Command::Run(cfg) => {
            let probe = match gunyah::probe(&cfg.probe_options()) {
                Ok(p) => p,
                Err(why) => {
                    eprintln!("oneios-gunyah: probe failed: {why}");
                    return EXIT_ERROR;
                }
            };
            let img = match imageset::validate(&cfg.image, &cfg.data, cfg.kernel.as_deref()) {
                Ok(i) => i,
                Err(why) => {
                    eprintln!("oneios-gunyah: image check failed: {why}");
                    return EXIT_REFUSED;
                }
            };
            let plan = match crosvm::build_plan(&cfg, &probe, &img) {
                Ok(p) => p,
                Err(e) => {
                    eprintln!("oneios-gunyah: {}", e.reason);
                    return e.code;
                }
            };
            let versions = (!cfg.dry_run).then(|| {
                xh_core::log::open(None, xh_core::log::Level::Info);
                xh_core::logi!(
                    "oneios-gunyah: session ABI {}, mode {}, pid {}",
                    cfg.session_abi,
                    cfg.mode.as_str(),
                    std::process::id()
                );
                let version = runtime_version(&cfg.runtime).unwrap_or_else(|| "unknown".into());
                let versions = format!("versions: runtime {version} (git unknown), engine {}", plan.hypervisor.name());
                xh_core::logi!("{versions}");
                versions
            });
            let outcome = session::run_session(&plan, &cfg.session, cfg.dry_run);
            if let Some(versions) = versions {
                xh_core::logi!("{versions}");
            }
            match outcome {
                Ok(outcome) => outcome.exit_code,
                Err(why) => {
                    eprintln!("oneios-gunyah: session error: {why}");
                    EXIT_ERROR
                }
            }
        }
    }
}
