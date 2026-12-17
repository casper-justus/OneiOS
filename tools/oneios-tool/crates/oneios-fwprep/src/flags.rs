// SPDX-License-Identifier: GPL-3.0-or-later

//! Go's `flag` package, as fwprep's subcommands use it (`flag.NewFlagSet(name, flag.ExitOnError)`): `-name value`,
//! `-name=value`, `--name`, bool flags without a value, parsing stops at the first argument that is not a flag (or
//! after `--`). An unknown flag or a missing value prints the error and the defaults on stderr and exits 2; `-h`
//! and `-help` print the defaults and exit 0.

use crate::util::{quote, Error, Result};

#[derive(Clone, Debug)]
enum Value {
    Bool(bool),
    Str(String),
}

#[derive(Clone, Debug)]
struct Flag {
    name: &'static str,
    usage: &'static str,
    default: Value,
    value: Value,
}

/// A set of flags, parsed once.
#[derive(Debug)]
pub struct FlagSet {
    name: &'static str,
    flags: Vec<Flag>,
    args: Vec<String>,
}

impl FlagSet {
    pub fn new(name: &'static str) -> FlagSet {
        FlagSet { name, flags: Vec::new(), args: Vec::new() }
    }

    /// `fl.String(name, default, usage)`.
    pub fn string(&mut self, name: &'static str, default: &str, usage: &'static str) {
        let v = Value::Str(default.to_string());
        self.flags.push(Flag { name, usage, default: v.clone(), value: v });
    }

    /// `fl.Bool(name, default, usage)` (and `fl.BoolVar`).
    pub fn bool(&mut self, name: &'static str, default: bool, usage: &'static str) {
        self.flags.push(Flag { name, usage, default: Value::Bool(default), value: Value::Bool(default) });
    }

    pub fn get_str(&self, name: &str) -> String {
        match self.flags.iter().find(|f| f.name == name).map(|f| &f.value) {
            Some(Value::Str(s)) => s.clone(),
            _ => panic!("flag -{name} is not a string flag"),
        }
    }

    pub fn get_bool(&self, name: &str) -> bool {
        match self.flags.iter().find(|f| f.name == name).map(|f| &f.value) {
            Some(Value::Bool(b)) => *b,
            _ => panic!("flag -{name} is not a bool flag"),
        }
    }

    /// `fl.Args()`.
    pub fn args(&self) -> &[String] {
        &self.args
    }

    /// `fl.NArg()`.
    pub fn narg(&self) -> usize {
        self.args.len()
    }

    /// `fl.Arg(i)`: "" past the end.
    pub fn arg(&self, i: usize) -> String {
        self.args.get(i).cloned().unwrap_or_default()
    }

    /// `fl.Parse(args)` with `ExitOnError`.
    pub fn parse(&mut self, args: &[String]) -> Result<()> {
        match self.parse_inner(args) {
            Ok(()) => Ok(()),
            Err(None) => {
                // -h, -help: the defaults, exit 0
                eprint!("{}", self.usage_text());
                Err(Error::Exit(0))
            }
            Err(Some(msg)) => {
                eprintln!("{msg}");
                eprint!("{}", self.usage_text());
                Err(Error::Exit(2))
            }
        }
    }

    fn parse_inner(&mut self, args: &[String]) -> std::result::Result<(), Option<String>> {
        let mut i = 0;
        while i < args.len() {
            let s = &args[i];
            if s.len() < 2 || !s.starts_with('-') {
                break;
            }
            let mut minuses = 1;
            if s.as_bytes()[1] == b'-' {
                minuses += 1;
                if s.len() == 2 {
                    i += 1;
                    break;
                }
            }
            let name = &s[minuses..];
            if name.is_empty() || name.starts_with('-') || name.starts_with('=') {
                return Err(Some(format!("bad flag syntax: {s}")));
            }
            i += 1;
            let (name, value) = match name.split_once('=') {
                Some((n, v)) => (n, Some(v.to_string())),
                None => (name, None),
            };
            let Some(flag) = self.flags.iter_mut().find(|f| f.name == name) else {
                if name == "help" || name == "h" {
                    return Err(None);
                }
                return Err(Some(format!("flag provided but not defined: -{name}")));
            };
            match &mut flag.value {
                Value::Bool(b) => match value {
                    Some(v) => match parse_bool(&v) {
                        Some(x) => *b = x,
                        None => {
                            return Err(Some(format!("invalid boolean value {} for -{name}: parse error", quote(&v))))
                        }
                    },
                    None => *b = true,
                },
                Value::Str(cur) => match value {
                    Some(v) => *cur = v,
                    None => {
                        if i < args.len() {
                            *cur = args[i].clone();
                            i += 1;
                        } else {
                            return Err(Some(format!("flag needs an argument: -{name}")));
                        }
                    }
                },
            }
        }
        self.args = args[i..].to_vec();
        Ok(())
    }

    /// "Usage of NAME:" and `PrintDefaults`.
    pub fn usage_text(&self) -> String {
        let mut out = format!("Usage of {}:\n", self.name);
        let mut flags: Vec<&Flag> = self.flags.iter().collect();
        flags.sort_by_key(|f| f.name);
        for f in flags {
            let mut line = format!("  -{}", f.name);
            if let Value::Str(_) = f.default {
                line.push_str(" string");
            }
            if line.len() <= 4 {
                line.push('\t');
            } else {
                line.push_str("\n    \t");
            }
            line.push_str(&f.usage.replace('\n', "\n    \t"));
            match &f.default {
                Value::Str(s) if !s.is_empty() => line.push_str(&format!(" (default {})", quote(s))),
                Value::Bool(true) => line.push_str(" (default true)"),
                _ => {}
            }
            out.push_str(&line);
            out.push('\n');
        }
        out
    }
}

/// `strconv.ParseBool`.
fn parse_bool(s: &str) -> Option<bool> {
    match s {
        "1" | "t" | "T" | "TRUE" | "true" | "True" => Some(true),
        "0" | "f" | "F" | "FALSE" | "false" | "False" => Some(false),
        _ => None,
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    fn v(a: &[&str]) -> Vec<String> {
        a.iter().map(|s| s.to_string()).collect()
    }

    #[test]
    fn parses_as_go_does() {
        let mut fl = FlagSet::new("t");
        fl.string("root", "", "the root");
        fl.bool("keep", false, "keep");
        fl.string("device", "iPhone14,7", "the device");
        fl.parse(&v(&["-root", "/r", "--keep", "-device=Watch7,1", "a", "-x"])).unwrap();
        assert_eq!(fl.get_str("root"), "/r");
        assert!(fl.get_bool("keep"));
        assert_eq!(fl.get_str("device"), "Watch7,1");
        assert_eq!(fl.args(), &v(&["a", "-x"])[..]);

        let mut fl = FlagSet::new("t");
        fl.bool("keep", true, "keep");
        fl.parse(&v(&["-keep=false", "--", "-root"])).unwrap();
        assert!(!fl.get_bool("keep"));
        assert_eq!(fl.args(), &v(&["-root"])[..]);
        assert!(fl.usage_text().contains("  -keep\n    \tkeep (default true)\n"));

        let mut fl = FlagSet::new("t");
        fl.string("root", "", "the root");
        assert!(matches!(fl.parse(&v(&["-nope"])), Err(Error::Exit(2))));
        let mut fl = FlagSet::new("t");
        fl.string("root", "", "the root");
        assert!(matches!(fl.parse(&v(&["-root"])), Err(Error::Exit(2))));
        let mut fl = FlagSet::new("t");
        assert!(matches!(fl.parse(&v(&["-h"])), Err(Error::Exit(0))));
    }
}
