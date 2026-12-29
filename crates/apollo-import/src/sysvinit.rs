//! Converts SysV init: `/etc/rcN.d` start links, and `respawn` entries in
//! `/etc/inittab` (which is where gettys live, so an import without them
//! boots to no login prompt).
//!
//! An init script is opaque shell that forks its daemon and returns, so
//! the generated unit just runs `<script> start` once. apollo supervises
//! that short-lived script and not the daemon.

use crate::common::{executable, sorted_entries, Import, Restart, Unit};
use anyhow::{bail, Context, Result};
use std::fs;
use std::path::Path;

/// Scripts that take the machine down or into single-user mode. Importing
/// one would do that on every boot.
const NEVER_IMPORT: &[&str] = &[
    "halt", "reboot", "single", "killprocs", "sendsigs", "umountfs", "umountnfs.sh", "umountroot",
];

pub fn convert(src: &Path, inittab: Option<&Path>) -> Result<Import> {
    let dir_name = src.file_name().and_then(|n| n.to_str()).unwrap_or("");
    if matches!(dir_name, "rc0.d" | "rc6.d") {
        bail!(
            "{} is a shutdown runlevel; import the one this machine boots into (rc2.d on \
             Debian, rc3.d or rc5.d elsewhere)",
            src.display()
        );
    }

    // (sequence number, script name, path)
    let mut links = Vec::new();
    let mut import = Import::default();
    for entry in sorted_entries(src)? {
        let file_name = entry.file_name();
        let Some(rest) = file_name.to_str().and_then(|n| n.strip_prefix('S')) else {
            continue; // K* links stop a service; anything else isn't one
        };
        let digits = rest.len() - rest.trim_start_matches(|c: char| c.is_ascii_digit()).len();
        let (seq, name) = rest.split_at(digits);
        let Ok(seq) = seq.parse::<u32>() else { continue };
        links.push((seq, name.to_string(), entry.path()));
    }
    links.sort();

    for (seq, name, path) in &links {
        let result = convert_script(name, path).map(|mut unit| {
            // init runs these strictly in number order, so follow the
            // closest earlier group; the rest is implied transitively.
            let previous = links.iter().map(|l| l.0).filter(|s| s < seq).max();
            unit.after = links
                .iter()
                .filter(|l| Some(l.0) == previous)
                .map(|l| l.1.clone())
                .collect();
            unit
        });
        if result.is_err() {
            // Keep the chain intact across a script that wasn't imported.
            let previous = links.iter().map(|l| l.0).filter(|s| s < seq).max();
            let earlier = links.iter().filter(|l| Some(l.0) == previous);
            import
                .aliases
                .insert(name.clone(), earlier.map(|l| l.1.clone()).collect());
        }
        import.add(name, result);
    }

    if let Some(path) = inittab {
        let level = dir_name
            .strip_prefix("rc")
            .and_then(|r| r.strip_suffix(".d"))
            .and_then(|l| l.chars().next());
        convert_inittab(path, level, &mut import)?;
    }
    Ok(import)
}

fn convert_script(name: &str, path: &Path) -> Result<Unit, String> {
    if NEVER_IMPORT.contains(&name) {
        return Err("shuts the machine down or drops to single-user mode".into());
    }
    // Scripts look at their own name, so run the real one, not the link.
    let real = fs::canonicalize(path).map_err(|e| format!("resolving link: {e}"))?;
    let exec = executable(&real)?;
    let head = fs::read(&real).map_err(|e| format!("reading script: {e}"))?;
    let shebang = head.split(|&b| b == b'\n').next().unwrap_or_default();
    if String::from_utf8_lossy(shebang).contains("openrc-run") {
        return Err("is an OpenRC script; use `apollo-import openrc`".into());
    }
    Ok(Unit {
        name: name.into(),
        origin: format!("the SysV init script {exec}"),
        exec: vec![exec, "start".into()],
        oneshot: true, // init waits for each one too
        notes: vec![
            "runs the init script's 'start' once: apollo doesn't track the daemon it \
             forks, so `apolloctl stop` won't stop it and it isn't restarted if it dies"
                .into(),
        ],
        ..Unit::default()
    })
}

/// Adds a unit for each `respawn` line of an inittab, in either sysvinit's
/// or busybox's flavor. `level` limits it to entries for that runlevel.
pub fn convert_inittab(path: &Path, level: Option<char>, import: &mut Import) -> Result<()> {
    let text = fs::read_to_string(path).with_context(|| format!("reading {}", path.display()))?;
    for (n, line) in text.lines().enumerate() {
        let line = line.trim();
        if line.is_empty() || line.starts_with('#') {
            continue;
        }
        let mut fields = line.splitn(4, ':');
        let (Some(id), Some(levels), Some(action), Some(command)) =
            (fields.next(), fields.next(), fields.next(), fields.next())
        else {
            continue;
        };
        if action != "respawn" || level.is_some_and(|l| !levels.is_empty() && !levels.contains(l)) {
            continue;
        }
        let name = if id.is_empty() {
            format!("inittab-line{}", n + 1)
        } else {
            format!("inittab-{}", id.replace('/', "-"))
        };
        // '+' skips utmp accounting in sysvinit, '-' asks busybox for a
        // login shell.
        let command = command.trim().trim_start_matches(['+', '-']);
        if command.is_empty() {
            import.skip(name, "has no command");
            continue;
        }
        // Both inits hand anything with shell syntax to a shell.
        let exec = if command.contains(|c: char| "~`!$^&*()=|\\{}[];\"'<>?".contains(c)) {
            vec!["/bin/sh".into(), "-c".into(), format!("exec {command}")]
        } else {
            command.split_whitespace().map(String::from).collect()
        };
        import.units.push(Unit {
            name,
            origin: format!("{} line {}", path.display(), n + 1),
            exec,
            restart: Restart::Always,
            ..Unit::default()
        });
    }
    Ok(())
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::common::testing::*;
    use std::os::unix::fs::symlink;

    #[test]
    fn start_links_become_ordered_units() {
        let t = TempDir::new();
        for s in ["dbus", "cron", "ssh", "halt"] {
            t.file(&format!("init.d/{s}"), "#!/bin/sh\n");
        }
        fs::create_dir(t.path().join("rc2.d")).unwrap();
        for (l, s) in [
            ("S01dbus", "dbus"),
            ("S02halt", "halt"),
            ("S03cron", "cron"),
            ("K01ssh", "ssh"),
        ] {
            symlink(format!("../init.d/{s}"), t.path().join("rc2.d").join(l)).unwrap();
        }
        let tab = t.file(
            "inittab",
            "id:2:initdefault:\n1:2345:respawn:/sbin/getty 38400 tty1\n\
             S0:5:respawn:/sbin/getty ttyS0\nx:2:respawn:/bin/a | /bin/b\n",
        );
        let i = convert(&t.path().join("rc2.d"), Some(&tab)).unwrap();
        let names: Vec<_> = i.units.iter().map(|u| u.name.as_str()).collect();
        assert_eq!(names, ["dbus", "cron", "inittab-1", "inittab-x"]);
        assert!(unit(&i, "cron").exec[0].ends_with("/init.d/cron"));
        assert_eq!(unit(&i, "cron").exec[1], "start");
        assert_eq!(unit(&i, "cron").after, ["halt"]);
        assert_eq!(i.aliases["halt"], ["dbus"]);
        assert_eq!(unit(&i, "inittab-1").exec, ["/sbin/getty", "38400", "tty1"]);
        assert_eq!(unit(&i, "inittab-x").exec[0], "/bin/sh");
    }

    #[test]
    fn shutdown_runlevels_are_refused() {
        let t = TempDir::new();
        fs::create_dir(t.path().join("rc6.d")).unwrap();
        assert!(convert(&t.path().join("rc6.d"), None).is_err());
    }
}
