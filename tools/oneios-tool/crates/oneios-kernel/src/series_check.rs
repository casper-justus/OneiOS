//! `oneios-tool kernel series-check [--repo CHECKOUT]` (was kernel/tests/series-check.py, retired 2026-11-13):
//! checks of the kernel's series and profile that need no sources: every entry of the board series is a path into
//! a pinned external repository or a patch of this directory that exists; no patch is listed twice; our own
//! patches are all listed; the OS profile and the board parse and name the iPhone18,2 identity; the defconfig has
//! no unknown shape. Each failed check is a line `series-check: ...` on stderr; exit 1 when there is one.
//! Run by kernel/tests/host.sh.

use std::collections::BTreeSet;
use std::path::Path;

use anyhow::{anyhow, Context, Result};
use regex::Regex;
use toml::{Table, Value};

fn table(path: &Path) -> Result<Table> {
    std::fs::read_to_string(path)
        .with_context(|| path.display().to_string())?
        .parse()
        .with_context(|| path.display().to_string())
}

/// `table[a][b]...`: a missing key ends the check, as Python's KeyError did.
fn at<'a>(table: &'a Table, keys: &[&str]) -> Result<&'a Value> {
    let mut value = table.get(keys[0]);
    for key in &keys[1..] {
        value = value.and_then(|v| v.get(key));
    }
    value.ok_or_else(|| anyhow!("series-check: no [{}] in a profile", keys.join("][")))
}

fn text<'a>(table: &'a Table, keys: &[&str]) -> Result<&'a str> {
    at(table, keys)?.as_str().ok_or_else(|| anyhow!("series-check: [{}] is not a string", keys.join("][")))
}

/// Python's `repr()` of a value of a profile (a string or a number).
fn repr(value: &Value) -> String {
    match value {
        Value::String(s) => oneios_common::pyrepr::repr_str(s),
        Value::Boolean(b) => if *b { "True" } else { "False" }.to_string(),
        Value::Integer(i) => i.to_string(),
        other => format!("{other:?}"),
    }
}

/// The board series: its entries exist, none twice, and every patch of the folder is listed.
fn series(root: &Path, errors: &mut Vec<String>) -> Result<()> {
    let series = root.join("kernel/device/patches/xnu-12377/series");
    let folder = series.parent().unwrap();
    let external = Regex::new(
        r"^\.\./\.\./\.\./\.\./external/(UniXNU-droidvm|xnu-linux-toolchain|Droid-VM-UniXNU)/[A-Za-z0-9_./-]+\.patch$",
    )
    .unwrap();
    let content = std::fs::read_to_string(&series).with_context(|| series.display().to_string())?;
    let entries: Vec<&str> = content.lines().map(str::trim).filter(|l| !l.is_empty() && !l.starts_with('#')).collect();
    if entries.len() != entries.iter().collect::<BTreeSet<_>>().len() {
        errors.push("a patch is listed twice in the board series".to_string());
    }
    let mut own = BTreeSet::new();
    for entry in &entries {
        let path = folder.join(entry);
        if entry.starts_with("../") {
            if !external.is_match(entry) {
                errors.push(format!("series: {entry} is not a patch of a pinned external repository"));
            } else if root.join("external").is_dir() && path.parent().is_some_and(Path::is_dir) && !path.is_file() {
                // (only where the reference is checked out: CI has no external/)
                errors.push(format!("series: {entry} does not exist at the pin"));
            }
        } else {
            own.insert(entry.to_string());
            if !path.is_file() {
                errors.push(format!("series: {entry} missing"));
            }
        }
    }
    let mut patches: Vec<String> = std::fs::read_dir(folder)?
        .filter_map(|e| e.ok())
        .map(|e| e.file_name().to_string_lossy().into_owned())
        .collect();
    patches.sort();
    for name in patches.iter().filter(|n| n.ends_with(".patch") && !own.contains(*n)) {
        errors.push(format!("{name} is not in the series"));
    }
    Ok(())
}

/// The OS profile against the image profile, the pins and the board.
fn profiles(root: &Path, errors: &mut Vec<String>) -> Result<()> {
    let profile = table(&root.join("kernel/unixnu/profiles/os/ios-27.0.1-24A446/profile.toml"))?;
    if text(&profile, &["os", "arch"])? != "arm64e" || text(&profile, &["os", "xnu_version"])? != "12377.121.6" {
        errors.push("OS profile: not arm64e on xnu-12377.121.6".to_string());
    }
    if at(&profile, &["adt", "root", "string", "model"])?.as_str() != Some("iPhone18,2")
        || at(&profile, &["ipsw", "product"])?.as_str() != Some("iPhone18,2")
    {
        errors.push("OS profile: the identity is not iPhone18,2".to_string());
    }
    let image_path = root.join("profiles/ios-27.0.1-iPhone18,2.toml");
    if image_path.is_file() {
        let image = table(&image_path)?;
        for (ours, theirs) in [
            ("url", ["ipsw", "url"]),
            ("build", ["os", "build"]),
            ("device_class", ["os", "board"]),
            ("chip_id", ["os", "chip_id"]),
            ("board_id", ["os", "board_id"]),
        ] {
            let (mine, other) = (at(&profile, &["ipsw", ours])?, at(&image, &theirs)?);
            if mine != other {
                errors.push(format!(
                    "OS profile [ipsw] {ours} = {}, the image profile says {}",
                    repr(mine),
                    repr(other)
                ));
            }
        }
    }
    let pins = std::fs::read_to_string(root.join("kernel/pins.sh")).context("kernel/pins.sh")?;
    if !pins.contains(&format!("XNU_COMMIT={}", text(&profile, &["os", "xnu_revision"])?)) {
        errors.push("pins.sh XNU_COMMIT differs from the OS profile".to_string());
    }
    let board = table(&root.join("kernel/device/board.toml"))?;
    if text(&board, &["board", "os_profile"])? != text(&profile, &["os", "name"])? {
        errors.push("board.toml os_profile is not the OS profile".to_string());
    }
    let config = root.join("kernel/device/configs").join(text(&board, &["kernel", "defconfig"])?);
    let shape = Regex::new(r#"^CONFIG_XNU_[A-Z0-9_]+=(y|n|"[^"]*")$"#).unwrap();
    for line in std::fs::read_to_string(&config).with_context(|| config.display().to_string())?.lines() {
        if !line.trim().is_empty() && !line.starts_with('#') && !shape.is_match(line) {
            errors.push(format!("defconfig: bad line {}", repr(&Value::String(line.to_string()))));
        }
    }
    Ok(())
}

/// The hunk headers of a unified diff that disagree with their bodies: `(line, header, old, new)` for each, where
/// `old` and `new` are the lines the body has (context and `-`, context and `+`). git apply calls such a patch corrupt
/// (2026-12-13: 0151 as written claimed 66, 170 and 22 lines where its hunks had 82, 174 and 21, and only the Mac's
/// kernel build found it). A blank line inside a hunk is an empty context line.
pub fn hunk_errors(text: &str) -> Vec<(usize, String, u64, u64)> {
    let head = Regex::new(r"^@@ -\d+(?:,(\d+))? \+\d+(?:,(\d+))? @@").expect("the hunk regex");
    let mut out = Vec::new();
    let mut lines = text.lines().enumerate().peekable();
    while let Some((at, line)) = lines.next() {
        let Some(c) = head.captures(line) else { continue };
        let count = |i: usize| c.get(i).map_or(1, |m| m.as_str().parse::<u64>().unwrap_or(u64::MAX));
        let (want_old, want_new) = (count(1), count(2));
        let (mut old, mut new) = (0u64, 0u64);
        while let Some(&(_, next)) = lines.peek() {
            if old >= want_old && new >= want_new {
                break;
            }
            match next.as_bytes().first() {
                None | Some(b' ') => (old, new) = (old + 1, new + 1),
                Some(b'-') if !next.starts_with("--- ") || old < want_old => old += 1,
                Some(b'+') if !next.starts_with("+++ ") || new < want_new => new += 1,
                Some(b'\\') => {}
                _ => break,
            }
            lines.next();
        }
        // lines that still look like the hunk's after its counts ran out: a header that claims too few
        while let Some(&(_, next)) = lines.peek() {
            match next.as_bytes().first() {
                Some(b' ') => (old, new) = (old + 1, new + 1),
                Some(b'-') if !next.starts_with("--- ") => old += 1,
                Some(b'+') if !next.starts_with("+++ ") => new += 1,
                Some(b'\\') => {}
                _ => break,
            }
            lines.next();
        }
        if (old, new) != (want_old, want_new) {
            out.push((at + 1, line.to_string(), old, new));
        }
    }
    out
}

/// Every `.patch` under kernel/patches: its hunk headers agree with its bodies ([`hunk_errors`]).
fn hunks(root: &Path, errors: &mut Vec<String>) -> Result<()> {
    let mut dirs = vec![root.join("kernel/patches")];
    while let Some(dir) = dirs.pop() {
        let Ok(entries) = std::fs::read_dir(&dir) else { continue };
        for entry in entries {
            let path = entry?.path();
            if path.is_dir() {
                dirs.push(path);
            } else if path.extension().is_some_and(|e| e == "patch") {
                let text = std::fs::read_to_string(&path).with_context(|| path.display().to_string())?;
                for (line, header, old, new) in hunk_errors(&text) {
                    errors.push(format!(
                        "{}:{line}: hunk header {header:?} does not match its body ({old} old, {new} new lines)",
                        path.strip_prefix(root).unwrap_or(&path).display()
                    ));
                }
            }
        }
    }
    Ok(())
}

pub fn check(root: &Path) -> Result<Vec<String>> {
    let mut errors = Vec::new();
    series(root, &mut errors)?;
    profiles(root, &mut errors)?;
    hunks(root, &mut errors)?;
    Ok(errors)
}

pub fn main(repo: Option<&Path>) -> Result<i32> {
    let errors = check(repo.unwrap_or(Path::new(".")))?;
    for error in &errors {
        eprintln!("series-check: {error}");
    }
    Ok(if errors.is_empty() { 0 } else { 1 })
}

#[cfg(test)]
mod tests {
    use super::hunk_errors;

    #[test]
    fn a_hunk_header_that_disagrees_with_its_body_is_found() {
        let good = "--- a/x\n+++ b/x\n@@ -1,3 +1,4 @@\n a\n-b\n+c\n+d\n e\n@@ -10 +11 @@\n-f\n+g\n";
        assert!(hunk_errors(good).is_empty(), "{:?}", hunk_errors(good));
        let short = "--- a/x\n+++ b/x\n@@ -1,3 +1,3 @@\n a\n-b\n+c\n+d\n e\n";
        let found = hunk_errors(short);
        assert_eq!(found.len(), 1);
        assert_eq!((found[0].0, found[0].2, found[0].3), (3, 3, 4));
        let long = "--- /dev/null\n+++ b/n\n@@ -0,0 +1,3 @@\n+1\n+2\ndiff --git a/y b/y\n";
        assert_eq!(hunk_errors(long)[0].3, 2);
        // a removed line that starts with "--" is still the hunk's
        assert!(hunk_errors("@@ -1,2 +1,1 @@\n--- a comment\n x\n").is_empty());
    }
}
