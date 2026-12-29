//! Converts s6 service directories and s6-rc source definitions.
//!
//! Both are directories with a `run` script, like runit's. s6-rc adds a
//! `type` file: `longrun` (that same `run`), `oneshot` (an execline command
//! line in `up`) or `bundle` (a named group of other services).

use crate::common::{absolute, closure, executable, persistent_dir, sorted_entries, Import, Restart, Unit};
use anyhow::{bail, Result};
use std::collections::BTreeMap;
use std::fs;
use std::path::{Path, PathBuf};

pub fn convert(src: &Path, only: &[String], include_down: bool) -> Result<Import> {
    let mut import = Import::default();
    let mut dirs: BTreeMap<String, PathBuf> = BTreeMap::new();
    for entry in sorted_entries(&persistent_dir(src)?)? {
        let path = entry.path();
        match entry.file_name().into_string() {
            Ok(n) if n.starts_with('.') => {} // s6-svscan's own state
            Ok(n) if path.is_dir() => {
                dirs.insert(n, path);
            }
            Ok(_) => {}
            Err(n) => import.skip(n.to_string_lossy(), "non-UTF-8 directory name"),
        }
    }

    for name in only {
        if !dirs.contains_key(name) {
            bail!("no service or bundle '{name}' in {}", src.display());
        }
    }
    let wanted = closure(only, |n| {
        dirs.get(n).map_or(Vec::new(), |d| {
            [list(d, "contents"), list(d, "dependencies")].concat()
        })
    });

    for (name, dir) in &dirs {
        if !only.is_empty() && !wanted.contains(name) {
            continue;
        }
        let kind = fs::read_to_string(dir.join("type")).ok();
        if kind.as_deref().map(str::trim) == Some("bundle") {
            import.aliases.insert(name.clone(), list(dir, "contents"));
            continue;
        }
        let result = convert_one(name, dir, kind.as_deref().map(str::trim), include_down);
        import.add(name, result);
    }
    Ok(import)
}

fn convert_one(
    name: &str,
    dir: &Path,
    kind: Option<&str>,
    include_down: bool,
) -> Result<Unit, String> {
    let mut unit = Unit {
        name: name.into(),
        origin: format!("the s6 service {}", dir.display()),
        after: list(dir, "dependencies"),
        ..Unit::default()
    };
    match kind {
        None | Some("longrun") => {
            if dir.join("consumer-for").exists() {
                return Err(
                    "is a logger reading another service's output; apollo already logs each \
                     unit to its own file"
                        .into(),
                );
            }
            // In an s6-rc oneshot `down` is a script; only in a plain
            // service directory does it mean "don't start".
            if kind.is_none() && dir.join("down").exists() {
                if !include_down {
                    return Err("has a 'down' file (starts disabled; see --include-down)".into());
                }
                unit.notes
                    .push("had a 'down' file, but WILL auto-start under apollo".into());
            }
            unit.exec = vec![executable(&dir.join("run"))?];
            unit.working_dir = Some(absolute(dir)?);
            unit.restart = Restart::Always;
            if dir.join("notification-fd").exists() {
                unit.notes.push(
                    "uses s6 readiness notification: apollo doesn't open that descriptor, so \
                     units after this one don't wait for it to be ready, and a daemon told to \
                     write to it may fail"
                        .into(),
                );
            }
            if dir.join("log").is_dir() || dir.join("producer-for").exists() {
                unit.notes
                    .push("its logger isn't migrated; output goes to apollo's log file".into());
            }
            if dir.join("finish").exists() {
                unit.notes
                    .push("had a 'finish' script; apollo has no equivalent".into());
            }
        }
        Some("oneshot") => {
            unit.oneshot = true;
            let up = dir.join("up");
            let text = fs::read_to_string(&up).map_err(|e| format!("reading 'up': {e}"))?;
            if text.lines().all(|l| l.trim().is_empty() || l.trim().starts_with('#')) {
                return Err("its 'up' script does nothing".into());
            }
            unit.exec = vec!["execlineb".into(), "-P".into(), absolute(&up)?];
            if dir.join("down").exists() {
                unit.notes
                    .push("had a 'down' script; apollo has no equivalent".into());
            }
        }
        Some(other) => return Err(format!("unknown s6-rc type '{other}'")),
    }
    Ok(unit)
}

/// Reads a list kept either as one name per line in `<what>`, or as one
/// empty file per name in `<what>.d/`.
fn list(dir: &Path, what: &str) -> Vec<String> {
    let mut names: Vec<String> = fs::read_to_string(dir.join(what))
        .unwrap_or_default()
        .lines()
        .map(str::trim)
        .filter(|l| !l.is_empty() && !l.starts_with('#'))
        .map(String::from)
        .collect();
    if let Ok(entries) = fs::read_dir(dir.join(format!("{what}.d"))) {
        names.extend(
            entries
                .flatten()
                .filter_map(|e| e.file_name().into_string().ok())
                .filter(|n| !n.starts_with('.')),
        );
    }
    names.sort();
    names
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::common::testing::*;

    #[test]
    fn s6_rc_definitions() {
        let t = TempDir::new();
        t.file("default/type", "bundle\n");
        t.file("default/contents.d/sshd", "");
        t.file("sshd/type", "longrun\n");
        t.file("sshd/run", "#!/bin/execlineb -P\nsshd -D\n");
        t.file("sshd/dependencies", "# comment\nhostkeys\n");
        t.file("sshd/producer-for", "sshd-log\n");
        t.file("sshd-log/type", "longrun\n");
        t.file("sshd-log/run", "#!/bin/sh\n");
        t.file("sshd-log/consumer-for", "sshd\n");
        t.file("hostkeys/type", "oneshot\n");
        t.file("hostkeys/up", "ssh-keygen -A\n");
        t.file("unused/type", "longrun\n");
        t.file("unused/run", "#!/bin/sh\n");

        let i = convert(t.path(), &["default".into()], false).unwrap();
        let names: Vec<_> = i.units.iter().map(|u| u.name.as_str()).collect();
        assert_eq!(names, ["hostkeys", "sshd"]);
        assert_eq!(unit(&i, "sshd").after, ["hostkeys"]);
        assert_eq!(unit(&i, "sshd").restart, Restart::Always);
        assert_eq!(unit(&i, "hostkeys").exec[..2], ["execlineb", "-P"]);
        assert_eq!(i.aliases["default"], ["sshd"]);

        let i = convert(t.path(), &[], false).unwrap();
        assert!(skip_reason(&i, "sshd-log").contains("logger"));
        assert!(convert(t.path(), &["typo".into()], false).is_err());
    }

    #[test]
    fn plain_service_directories() {
        let t = TempDir::new();
        t.file("a/run", "#!/bin/sh\n");
        t.file("b/run", "#!/bin/sh\n");
        t.file("b/down", "");
        t.file(".s6-svscan/finish", "");
        let i = convert(t.path(), &[], false).unwrap();
        assert_eq!(i.units.len(), 1);
        assert!(skip_reason(&i, "b").contains("down"));
        assert_eq!(convert(t.path(), &[], true).unwrap().units.len(), 2);
    }
}
