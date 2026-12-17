//! Prepare the two read-only mounts used by one native iPhone session.
//! The image set, the live launchd cache and its original backup are inputs only.
use super::{kit, MESCAL_DYLIB, SAPD_ASSETS_DIR, SAPD_DAEMON};
use anyhow::{ensure, Context, Result};
use oneios_common::{json, sha256_hex};
use oneios_ios::addon;
use oneios_tweaks::{
    macho,
    plist::{self, P},
};
use std::collections::BTreeMap;
use std::fs;
use std::io::Write;
use std::os::unix::fs::PermissionsExt;
use std::path::Path;

const LABEL: &str = "org.oneios.sapd";
const JOB: &str = "/System/Library/LaunchDaemons/org.oneios.sapd.plist";
const MARKER: &str = "oneios/enabled/sapd";
const CONF: &str = "oneios/services.d/sapd.conf";
const OVERLAY: &str = "overlay/userland/sapd";
const CACHE: &str = "System/Library/xpc/launchd.plist";
const TRUST: &str = "overlay/userland/owner-trust.json";
const BIN_LIMIT: u64 = 16 << 20;

fn read(path: &Path, limit: u64) -> Result<Vec<u8>> {
    let meta = path.symlink_metadata().with_context(|| path.display().to_string())?;
    ensure!(meta.is_file() && meta.len() <= limit, "invalid input {}", path.display());
    Ok(fs::read(path)?)
}

fn document(path: &Path) -> Result<P> {
    plist::loads(&read(path, 32 << 20)?).map_err(anyhow::Error::msg)
}

fn session_cache(root: &Path) -> Result<Option<Vec<u8>>> {
    let version = document(&root.join("System/Library/CoreServices/SystemVersion.plist"))?;
    if version.get("ProductName").and_then(P::as_str) != Some("iPhone OS") {
        return Ok(None);
    }
    let disabled = root.join("private/var/db/com.apple.xpc.launchd/disabled.plist");
    if disabled.try_exists()? && document(&disabled)?.get(LABEL).is_some_and(P::truthy) {
        return Ok(None);
    }
    let mut cache = document(&root.join(CACHE))?;
    let jobs = cache.get_mut("LaunchDaemons").filter(|p| p.is_dict()).context("missing LaunchDaemons")?;
    if jobs.contains(JOB) || jobs.items().iter().any(|(_, job)| job.get("Label").and_then(P::as_str) == Some(LABEL)) {
        return Ok(None);
    }
    // launchd supplies the bootstrap port needed by DNS. Throttle failed launches, including a busy port.
    let mut job = P::dict();
    job.set("Label", P::Str(LABEL.into()));
    job.set("ProgramArguments", P::Array(vec![P::Str("/private/var/oneios/native-sapd/sapd-ios".into())]));
    job.set("UserName", P::Str("mobile".into()));
    job.set("ProcessType", P::Str("Background".into()));
    job.set("RunAtLoad", P::Bool(true));
    job.set("KeepAlive", P::Bool(true));
    job.set("ThrottleInterval", P::Int(30));
    job.set("StandardErrorPath", P::Str("/private/var/tmp/oneios-sapd.log".into()));
    let mut env = P::dict();
    env.set("SAPD_HOME", P::Str("/private/var/oneios/native-sapd/sapd-home".into()));
    job.set("EnvironmentVariables", env);
    jobs.set(JOB, job);
    Ok(Some(plist::dumps_binary(&cache).map_err(anyhow::Error::msg)?))
}

fn listed(manifest: &json::Value, path: &str, data: &[u8]) -> Result<()> {
    let entry = manifest
        .get("files")
        .and_then(json::Value::as_list)
        .and_then(|rows| rows.iter().find(|row| row.get("path").and_then(json::Value::as_str) == Some(path)))
        .with_context(|| format!("{path} absent from manifest"))?;
    ensure!(entry.get("sha256").and_then(json::Value::as_str) == Some(&sha256_hex(data)), "{path} digest mismatch");
    Ok(())
}

// Only fixed names reach disk. Do not expand Metal, camera, auth or other service records.
fn prepare(image: &Path, root: &Path, out: &Path, assets: &[kit::Asset]) -> Result<&'static str> {
    let mut wanted = BTreeMap::from([(SAPD_DAEMON.to_owned(), BIN_LIMIT), (MESCAL_DYLIB.to_owned(), BIN_LIMIT)]);
    for asset in assets {
        wanted.insert(format!("{SAPD_ASSETS_DIR}/{}", asset.name), asset.size);
    }
    let mut files = BTreeMap::new();
    let addon_path = image.join("kernel.kc.gpuaddon");
    if addon_path.try_exists()? {
        let blob = read(&addon_path, addon::ADDON_MAX as u64)?;
        for (name, _, data) in addon::read_selected(&blob, |name, size| {
            let limit = match name {
                CONF | MARKER => 4096,
                _ => match name.strip_prefix("oneios/sapd/").and_then(|key| wanted.get(key)) {
                    Some(limit) => *limit,
                    None => return Ok(false),
                },
            };
            ensure!(size <= limit, "{name} too large");
            Ok(true)
        })? {
            files.insert(name, data);
        }
    }
    let sidecar = !files.is_empty();
    let overlay = image.join(OVERLAY);
    if (sidecar && !files.contains_key(MARKER)) || (!sidecar && !overlay.join(MARKER).try_exists()?) {
        return Ok("off (no enabled service)");
    }
    let Some(cache) = session_cache(root)? else { return Ok("off (unsupported root or existing job policy)") };
    let manifest = json::load(image.join("manifest.json"))?;
    let trust = if sidecar {
        let data = read(&image.join(TRUST), 8 << 20)?;
        listed(&manifest, TRUST, &data)?;
        Some(json::parse(std::str::from_utf8(&data)?).map_err(anyhow::Error::msg)?)
    } else {
        for (name, limit) in [(MARKER, 0), (CONF, 4096)] {
            let data = read(&overlay.join(name), limit)?;
            listed(&manifest, &format!("{OVERLAY}/{name}"), &data)?;
            files.insert(name.into(), data);
        }
        None
    };
    ensure!(files.get(CONF).is_some_and(|data| !data.is_empty()), "missing sapd.conf");
    let mut payload = BTreeMap::new();
    for (rel, limit) in wanted {
        let name = format!("oneios/sapd/{rel}");
        let data = if sidecar {
            files.remove(&name).with_context(|| format!("missing {name}"))?
        } else {
            let data = read(&overlay.join(&name), limit)?;
            listed(&manifest, &format!("{OVERLAY}/{name}"), &data)?;
            data
        };
        if let Some(asset) = assets.iter().find(|a| rel == format!("{SAPD_ASSETS_DIR}/{}", a.name)) {
            kit::check_asset(asset, data.len() as u64, &sha256_hex(&data))?;
        } else {
            let kind: u32 = if rel == SAPD_DAEMON { 2 } else { 6 };
            let slices = macho::describe(&data).map_err(anyhow::Error::msg)?;
            ensure!(data.get(12..16) == Some(&kind.to_le_bytes()) && slices.len() == 1, "wrong Mach-O type for {rel}");
            let slice = &slices[0];
            ensure!(
                matches!(slice.arch.as_str(), "arm64" | "arm64e") && slice.platform.as_deref() == Some("ios"),
                "wrong platform for {rel}"
            );
            if let Some(trust) = &trust {
                let hashes = trust.get("cdhashes").and_then(json::Value::as_list).context("missing owner trust")?;
                ensure!(
                    hashes.iter().filter_map(json::Value::as_str).any(|h| h.eq_ignore_ascii_case(&slice.cdhash)),
                    "untrusted {rel}"
                );
            }
        }
        payload.insert(rel, data);
    }
    // The caller mounts only after a successful ready response. Never activate a previous session on error.
    for (rel, data) in payload {
        let mode = if rel == SAPD_DAEMON || rel == MESCAL_DYLIB { 0o755 } else { 0o644 };
        install(out, &format!("payload/{rel}"), &data, mode)?;
    }
    install(out, "launchd.plist", &cache, 0o644)?;
    Ok(if sidecar { "ready (image add-on)" } else { "ready (image overlay)" })
}

fn install(out: &Path, rel: &str, data: &[u8], mode: u32) -> Result<()> {
    let mut dir = out.to_path_buf();
    fs::create_dir_all(out)?;
    ensure!(dir.symlink_metadata()?.is_dir(), "invalid output directory");
    for part in Path::new(rel).parent().unwrap().components() {
        dir.push(part);
        if !dir.try_exists()? {
            fs::create_dir(&dir)?;
        }
        ensure!(dir.symlink_metadata()?.is_dir(), "invalid output subdirectory");
        // The switch uses umask 077. Only the payload is mounted into the guest.
        fs::set_permissions(&dir, fs::Permissions::from_mode(0o755))?;
    }
    let path = out.join(rel);
    if let Ok(meta) = path.symlink_metadata() {
        ensure!(meta.is_file(), "invalid destination {rel}");
        if meta.len() == data.len() as u64 && meta.permissions().mode() & 0o7777 == mode && fs::read(&path)? == data {
            return Ok(());
        }
    }
    let tmp = dir.join(format!(".native-{}", std::process::id()));
    let mut file = fs::File::create_new(&tmp)?;
    file.write_all(data)?;
    file.set_permissions(fs::Permissions::from_mode(mode))?;
    fs::rename(tmp, path)?;
    Ok(())
}

pub fn main(args: &[String]) -> i32 {
    let [a, image, b, root, c, out] = args else { return usage() };
    if a != "--image" || b != "--root" || c != "--out" {
        return usage();
    }
    match prepare(Path::new(image), Path::new(root), Path::new(out), &kit::ASSETS) {
        Ok(state) => {
            println!("sapd-native: {state}");
            0
        }
        Err(e) => {
            eprintln!("sapd-native: {e:#}");
            1
        }
    }
}

fn usage() -> i32 {
    eprintln!("usage: oneios-tool sapd native --image IMAGE --root IKERNEL_ROOT --out SCRATCH_DIR");
    2
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::tests::signed_manager;
    use std::os::unix::fs::{symlink, MetadataExt};
    use std::path::PathBuf;

    const ASSET: kit::Asset = kit::Asset {
        name: "sample",
        path: "",
        size: 3,
        sha256: "ba7816bf8f01cfea414140de5dae2223b00361a396177a9cb410ff61f20015ad",
    };

    fn fixture(case: &str) -> (PathBuf, Vec<addon::AddonFile>) {
        let dir = std::env::temp_dir().join(format!("sapd-native-{case}-{}", std::process::id()));
        let _ = fs::remove_dir_all(&dir);
        fs::create_dir_all(dir.join("System/Library/CoreServices")).unwrap();
        fs::create_dir_all(dir.join("System/Library/xpc")).unwrap();
        fs::create_dir_all(dir.join("overlay/userland")).unwrap();
        fs::write(
            dir.join("System/Library/CoreServices/SystemVersion.plist"),
            b"<plist><dict><key>ProductName</key><string>iPhone OS</string></dict></plist>",
        )
        .unwrap();
        fs::write(
            dir.join(CACHE),
            b"<plist><dict><key>LaunchDaemons</key><dict><key>stock</key><true/></dict></dict></plist>",
        )
        .unwrap();
        let mut lib = signed_manager();
        lib[12..16].copy_from_slice(&6u32.to_le_bytes());
        let mut files = vec![
            (MARKER.into(), 0o644, Vec::new()),
            (CONF.into(), 0o644, b"keepalive=1".to_vec()),
            (format!("oneios/sapd/{SAPD_DAEMON}"), 0o755, signed_manager()),
            (format!("oneios/sapd/{MESCAL_DYLIB}"), 0o755, lib),
            (format!("oneios/sapd/{SAPD_ASSETS_DIR}/sample"), 0o644, b"abc".to_vec()),
            ("oneios/sapd/lib/liboneios-activation.dylib".into(), 0o755, b"unrelated".to_vec()),
        ];
        let hash = &macho::describe(&files[2].2).unwrap()[0].cdhash;
        files.push((TRUST.into(), 0o644, format!(r#"{{"cdhashes":["{hash}"]}}"#).into_bytes()));
        let mut entries = vec![];
        for (key, _, data) in &files {
            let rel = if key == TRUST { TRUST.to_owned() } else { format!("{OVERLAY}/{key}") };
            fs::create_dir_all(dir.join(&rel).parent().unwrap()).unwrap();
            fs::write(dir.join(&rel), data).unwrap();
            entries.push(format!(r#"{{"path":"{rel}","sha256":"{}"}}"#, sha256_hex(data)));
        }
        fs::write(dir.join("manifest.json"), format!(r#"{{"files":[{}]}}"#, entries.join(","))).unwrap();
        files.pop();
        (dir, files)
    }

    #[test]
    fn sidecar_and_overlay_stage_only_the_service_and_preserve_the_stock_cache() {
        let (dir, files) = fixture("enabled");
        let orig = fs::read(dir.join(CACHE)).unwrap();
        let out = dir.join("out");
        assert_eq!(prepare(&dir, &dir, &out, &[ASSET]).unwrap(), "ready (image overlay)");
        let bin = out.join("payload/sapd-ios");
        let ino = bin.metadata().unwrap().ino();
        fs::write(dir.join("kernel.kc.gpuaddon"), addon::pack(&files).unwrap()).unwrap();
        fs::set_permissions(out.join("payload"), fs::Permissions::from_mode(0o700)).unwrap();
        assert_eq!(prepare(&dir, &dir, &out, &[ASSET]).unwrap(), "ready (image add-on)");
        assert_eq!(bin.metadata().unwrap().ino(), ino);
        assert_eq!(out.join("payload").metadata().unwrap().mode() & 0o777, 0o755);
        assert!(!out.join("payload/lib/liboneios-activation.dylib").exists());
        let cache = document(&out.join("launchd.plist")).unwrap();
        let jobs = cache.get("LaunchDaemons").unwrap();
        assert!(jobs.get("stock").unwrap().truthy());
        assert_eq!(jobs.items().len(), 2);
        let job = jobs.get(JOB).unwrap();
        assert_eq!(job.get("Label").unwrap().as_str(), Some(LABEL));
        assert!(job.get("RunAtLoad").unwrap().truthy());
        assert!(job.get("KeepAlive").unwrap().truthy());
        assert_eq!(fs::read(dir.join(CACHE)).unwrap(), orig);
        fs::remove_dir_all(dir).unwrap();
    }

    #[test]
    fn disabled_or_broken_sidecar_never_falls_back_to_an_enabled_overlay() {
        let (dir, mut files) = fixture("disabled");
        let out = dir.join("out");
        let sidecar = dir.join("kernel.kc.gpuaddon");
        fs::write(&sidecar, addon::pack(&files[1..]).unwrap()).unwrap();
        assert!(prepare(&dir, &dir, &out, &[ASSET]).unwrap().starts_with("off"));
        files[4].2[0] = b'd';
        fs::write(&sidecar, addon::pack(&files).unwrap()).unwrap();
        assert!(prepare(&dir, &dir, &out, &[ASSET]).unwrap_err().to_string().contains("SHA-256"));
        files[4].2[0] = b'a';
        fs::write(&sidecar, addon::pack(&files).unwrap()).unwrap();
        fs::write(dir.join(TRUST), b"{}").unwrap();
        assert!(prepare(&dir, &dir, &out, &[ASSET]).unwrap_err().to_string().contains("digest mismatch"));
        assert!(!out.exists());
        fs::remove_dir_all(dir).unwrap();
    }

    #[test]
    fn honors_disabled_jobs_and_excludes_watch_and_output_links() {
        let (dir, _) = fixture("policy");
        let db = dir.join("private/var/db/com.apple.xpc.launchd");
        fs::create_dir_all(&db).unwrap();
        let disabled = db.join("disabled.plist");
        fs::write(&disabled, b"<plist><dict><key>org.oneios.sapd</key><true/></dict></plist>").unwrap();
        let out = dir.join("out");
        assert!(prepare(&dir, &dir, &out, &[ASSET]).unwrap().starts_with("off"));
        fs::remove_file(disabled).unwrap();
        fs::create_dir(&out).unwrap();
        symlink(&dir, out.join("payload")).unwrap();
        assert!(prepare(&dir, &dir, &out, &[ASSET]).is_err());
        assert!(!dir.join(SAPD_DAEMON).exists());
        fs::write(
            dir.join("System/Library/CoreServices/SystemVersion.plist"),
            b"<plist><dict><key>ProductName</key><string>Watch OS</string></dict></plist>",
        )
        .unwrap();
        assert!(prepare(&dir, &dir, &out, &[ASSET]).unwrap().starts_with("off"));
        fs::remove_dir_all(dir).unwrap();
    }
}
