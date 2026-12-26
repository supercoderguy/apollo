//! Converts systemd service units into apollo unit files.
//!
//! A systemd unit is an INI-style `*.service` file (`[Unit]`, `[Service]`,
//! `[Install]` sections), not an executable script like runit's `run` —
//! the command to exec lives in `ExecStart=` under `[Service]`, already
//! split into a program and its arguments by systemd's own (shell-like,
//! but not a real shell) word-splitting, so that's what's parsed out here
//! rather than wrapping anything in `sh -c`.
//!
//! This only covers the common case: a single `ExecStart=`, plain
//! `Environment=`/`WorkingDirectory=`/`Restart=`/`After=`/`Requires=`.
//! Drop-in directories (`*.d/*.conf`), specifiers (`%i`, `%n`, ...) and
//! sandboxing aren't understood — rather than silently dropping them, each
//! shows up as a note on the generated unit.
//!
//! The exception is anything that decides which user the service runs as.
//! If that can't be carried over, the unit is skipped: importing it anyway
//! would quietly run an unprivileged service as root.

use crate::common::{sorted_entries, Import, Restart, Unit};
use anyhow::Result;
use std::collections::{BTreeMap, HashMap};
use std::fs;
use std::path::Path;

/// `[Service]` settings that confine a service. Matched as prefixes.
const SANDBOXING: &[&str] = &[
    "Protect", "Private", "Restrict", "SystemCall", "Capability", "Ambient", "NoNewPrivileges",
    "ReadOnly", "ReadWrite", "Inaccessible", "NoExecPaths", "ExecPaths", "TemporaryFileSystem",
    "MemoryDeny", "LockPersonality", "RemoveIPC", "UMask", "SecureBits", "SupplementaryGroups",
    "PAMName", "IPAddress", "Device", "AppArmorProfile", "SELinuxContext",
];

/// `[section][(key, value), ...]`, entries kept in file order with
/// duplicate keys preserved (e.g. `Environment=`/`After=` can repeat).
type UnitFile = HashMap<String, Vec<(String, String)>>;

/// Converts every `*.service` file directly under `src`, which should be a
/// directory of the units actually meant to run on this machine — e.g.
/// `/etc/systemd/system/multi-user.target.wants` (its entries are
/// typically symlinks back into `/usr/lib/systemd/system`; those are
/// followed, nothing is copied) — rather than `/usr/lib/systemd/system`
/// itself, which holds every unit the installed packages ship whether
/// enabled here or not. Non-`.service` units (`.socket`, `.timer`,
/// `.target`, `.mount`, ...) aren't supported yet and are skipped
/// silently, the same as any other non-`.toml` file `config::load_units`
/// ignores.
pub fn convert(src: &Path) -> Result<Import> {
    let mut import = Import::default();
    for entry in sorted_entries(src)? {
        let path = entry.path();
        if path.extension().and_then(|e| e.to_str()) != Some("service") {
            continue;
        }
        let Some(name) = path.file_stem().and_then(|n| n.to_str()) else {
            import.skip(path.display().to_string(), "non-UTF-8 unit name");
            continue;
        };
        import.add(name, convert_one(&path, name));
    }
    Ok(import)
}

/// Converts one unit, or returns the reason it was skipped.
fn convert_one(path: &Path, name: &str) -> Result<Unit, String> {
    let text = fs::read_to_string(path).map_err(|e| format!("reading it: {e}"))?;
    let unit = parse(&text);

    let mut note_bits = Vec::new();

    let exec_lines = all(&unit, "Service", "ExecStart");
    let Some(exec_start_raw) = exec_lines.first() else {
        return Err("no ExecStart= in [Service]".into());
    };
    if exec_lines.len() > 1 {
        note_bits.push(format!(
            "had {} ExecStart= lines — apollo units run a single command, only the \
             first was used, the rest were dropped",
            exec_lines.len()
        ));
    }

    let exec = exec_start_raw.trim_start_matches(['-', '@', ':', '+', '!']);
    let prefix = &exec_start_raw[..exec_start_raw.len() - exec.len()];
    if exec.contains('%') {
        note_bits.push(
            "ExecStart= contains a '%' specifier (e.g. %i, %n) — apollo-import doesn't \
             expand these, the literal text was kept as-is"
                .to_string(),
        );
    }
    let mut argv = split_words(exec);
    if argv.is_empty() {
        return Err("ExecStart= is empty after its prefix characters".into());
    }
    if prefix.contains('@') && argv.len() > 1 {
        argv.remove(1); // the name to run under, not an argument
    }

    let mut env = BTreeMap::new();
    for raw in all(&unit, "Service", "Environment") {
        for tok in split_words(raw) {
            if let Some((k, v)) = tok.split_once('=') {
                env.insert(k.to_string(), v.to_string());
            }
        }
    }
    if first(&unit, "Service", "EnvironmentFile").is_some() {
        note_bits.push(
            "had EnvironmentFile= — apollo units don't load env files at start, only \
             literal Environment= entries were converted"
                .to_string(),
        );
    }

    let working_dir = match first(&unit, "Service", "WorkingDirectory") {
        Some("~") => {
            note_bits.push(
                "WorkingDirectory=~ (the service user's home directory) isn't resolvable \
                 here — not converted"
                    .to_string(),
            );
            None
        }
        Some(dir) => Some(dir.to_string()),
        None => None,
    };

    let (mut user, mut group) = identity(&unit)?;
    if prefix.contains(['+', '!']) && (user.is_some() || group.is_some()) {
        // systemd itself starts these as root despite User=.
        note_bits.push(format!(
            "ExecStart= is prefixed with '{prefix}', so like under systemd it starts as root \
             and User=/Group= isn't applied"
        ));
        (user, group) = (None, None);
    }
    check_dropins(path, name, &mut note_bits)?;

    let mut sandboxing: Vec<&str> = unit
        .get("Service")
        .into_iter()
        .flatten()
        .map(|(k, _)| k.as_str())
        .filter(|k| SANDBOXING.iter().any(|s| k.starts_with(s)))
        .collect();
    sandboxing.sort();
    sandboxing.dedup();
    if !sandboxing.is_empty() {
        note_bits.push(format!(
            "runs with fewer restrictions than under systemd: apollo has no equivalent of {}",
            sandboxing.join(", ")
        ));
    }

    if let Some(ty) = first(&unit, "Service", "Type") {
        if ty != "simple" && ty != "exec" {
            note_bits.push(format!(
                "Type={ty} — apollo has no readiness/notify protocol (unlike systemd's \
                 Type=notify/dbus, or Type=forking's double-fork detection) and no \
                 one-shot concept (Type=oneshot); treated like Type=simple, so `after` \
                 only orders start, not \"actually ready\", and the unit is still \
                 restarted/supervised as a long-running process"
            ));
        }
    }

    let restart = match first(&unit, "Service", "Restart") {
        Some("always") => Restart::Always,
        None | Some("no") => Restart::No,
        Some("on-failure" | "on-abnormal" | "on-watchdog" | "on-abort") => Restart::OnFailure,
        Some(other) => {
            note_bits.push(format!(
                "Restart={other} has no exact apollo equivalent — imported as \"no\" \
                 (the closest safe default)"
            ));
            Restart::No
        }
    };

    let mut after: Vec<String> = Vec::new();
    for key in ["After", "Requires", "BindsTo"] {
        for raw in all(&unit, "Unit", key) {
            for dep in raw.split_whitespace() {
                after.push(dep.strip_suffix(".service").unwrap_or(dep).to_string());
            }
        }
    }

    Ok(Unit {
        name: name.into(),
        origin: format!("the systemd unit {}", path.display()),
        exec: argv,
        restart,
        working_dir,
        user,
        group,
        after,
        env,
        notes: note_bits,
        ..Unit::default()
    })
}

/// Works out `User=`/`Group=`, or why they can't be carried over.
fn identity(unit: &UnitFile) -> Result<(Option<String>, Option<String>), String> {
    let last = |key| all(unit, "Service", key).last().copied().unwrap_or("");
    if matches!(
        last("DynamicUser").to_ascii_lowercase().as_str(),
        "yes" | "true" | "on" | "1" | "y" | "t"
    ) {
        return Err(
            "uses DynamicUser=, which apollo doesn't support; importing it would run it as \
             root instead. Create a user for it and write a unit with `user` set"
                .into(),
        );
    }
    let mut found = [None, None];
    for (slot, key) in found.iter_mut().zip(["User", "Group"]) {
        let value = last(key);
        if value.contains('%') {
            return Err(format!(
                "{key}={value} needs a '%' specifier expanded, so who to run it as isn't known"
            ));
        }
        if !value.is_empty() {
            *slot = Some(value.to_string());
        }
    }
    let [user, group] = found;
    Ok((user, group))
}

/// Drop-ins aren't merged, so note any that exist, and skip the unit if one
/// changes the user it runs as.
fn check_dropins(path: &Path, name: &str, notes: &mut Vec<String>) -> Result<(), String> {
    let real = fs::canonicalize(path).unwrap_or_else(|_| path.to_path_buf());
    let mut names = vec![format!("{name}.service.d")];
    if let Some((base, _)) = name.split_once('@') {
        names.push(format!("{base}@.service.d"));
    }
    let mut dirs = Vec::new();
    for parent in [path.parent(), real.parent()].into_iter().flatten() {
        dirs.extend(names.iter().map(|n| parent.join(n)));
    }
    dirs.extend(names.iter().map(|n| Path::new("/etc/systemd/system").join(n)));
    dirs.sort();
    dirs.dedup();

    for dir in dirs {
        for entry in fs::read_dir(&dir).into_iter().flatten().flatten() {
            let file = entry.path();
            if file.extension().and_then(|e| e.to_str()) != Some("conf") {
                continue;
            }
            let text =
                fs::read_to_string(&file).map_err(|e| format!("reading {}: {e}", file.display()))?;
            let dropin = parse(&text);
            for key in ["User", "Group", "DynamicUser"] {
                if first(&dropin, "Service", key).is_some() {
                    return Err(format!(
                        "{} sets {key}=, and drop-ins aren't merged; write its unit by hand",
                        file.display()
                    ));
                }
            }
            notes.push(format!("drop-in {} wasn't merged", file.display()));
        }
    }
    Ok(())
}

/// Parses just enough of systemd's INI-style unit syntax: `[Section]`
/// headers, `Key=Value` lines (order and duplicates preserved), blank
/// lines, `#`/`;` comments, and `\` line continuations.
fn parse(text: &str) -> UnitFile {
    let mut sections: UnitFile = HashMap::new();
    let mut current = String::new();
    let mut continued = String::new();
    for raw_line in text.lines() {
        let line = raw_line.trim();
        if line.starts_with('#') || line.starts_with(';') {
            continue; // allowed even in the middle of a continued line
        }
        if let Some(start) = line.strip_suffix('\\') {
            continued.push_str(start);
            continued.push(' ');
            continue;
        }
        let line = std::mem::take(&mut continued) + line;
        let line = line.trim();
        if line.is_empty() {
            continue;
        }
        if line.starts_with('[') && line.ends_with(']') {
            current = line[1..line.len() - 1].to_string();
            continue;
        }
        if let Some((k, v)) = line.split_once('=') {
            sections
                .entry(current.clone())
                .or_default()
                .push((k.trim().to_string(), v.trim().to_string()));
        }
    }
    sections
}

fn first<'a>(unit: &'a UnitFile, section: &str, key: &str) -> Option<&'a str> {
    unit.get(section)?
        .iter()
        .find(|(k, _)| k == key)
        .map(|(_, v)| v.as_str())
}

fn all<'a>(unit: &'a UnitFile, section: &str, key: &str) -> Vec<&'a str> {
    unit.get(section)
        .map(|entries| {
            entries
                .iter()
                .filter(|(k, _)| k == key)
                .map(|(_, v)| v.as_str())
                .collect()
        })
        .unwrap_or_default()
}

/// Minimal whitespace/quote-aware word split for `ExecStart=`/
/// `Environment=` values — systemd's own splitting supports quoting but
/// not globbing or variable expansion, so this covers the common case:
/// bare words split on whitespace, `"..."`/`'...'` spans kept as one word
/// with the quotes stripped and `\"`/`\\` unescaped inside them.
fn split_words(s: &str) -> Vec<String> {
    let mut words = Vec::new();
    let mut current = String::new();
    let mut in_word = false;
    let mut chars = s.chars().peekable();
    while let Some(c) = chars.next() {
        match c {
            ' ' | '\t' => {
                if in_word {
                    words.push(std::mem::take(&mut current));
                    in_word = false;
                }
            }
            '"' | '\'' => {
                in_word = true;
                let quote = c;
                while let Some(c2) = chars.next() {
                    if c2 == quote {
                        break;
                    }
                    if c2 == '\\' && matches!(chars.peek(), Some(&n) if n == quote || n == '\\') {
                        current.push(chars.next().unwrap());
                        continue;
                    }
                    current.push(c2);
                }
            }
            _ => {
                in_word = true;
                current.push(c);
            }
        }
    }
    if in_word {
        words.push(current);
    }
    words
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::common::testing::*;

    fn one(text: &str) -> Result<Unit, String> {
        let t = TempDir::new();
        convert_one(&t.file("svc.service", text), "svc")
    }

    #[test]
    fn carries_over_the_user() {
        let u = one(
            "[Service]\nUser=web\nGroup=www\nExecStart=/bin/web \\\n# comment\n  --flag\n\
             NoNewPrivileges=yes\n",
        )
        .unwrap();
        assert_eq!((u.user.as_deref(), u.group.as_deref()), (Some("web"), Some("www")));
        assert_eq!(u.exec, ["/bin/web", "--flag"]);
        assert!(u.notes[0].contains("NoNewPrivileges"));
        // An empty assignment resets it.
        let u = one("[Service]\nUser=web\nUser=\nExecStart=/bin/web\n").unwrap();
        assert_eq!(u.user, None);
    }

    #[test]
    fn exec_prefixes() {
        let u = one("[Service]\nUser=x\nExecStart=!/bin/a b\n").unwrap();
        assert_eq!((u.user, u.notes.len()), (None, 1));
        let u = one("[Service]\nExecStart=@/bin/dbus @dbus --system\n").unwrap();
        assert_eq!(u.exec, ["/bin/dbus", "--system"]);
    }

    #[test]
    fn never_silently_becomes_root() {
        assert!(one("[Service]\nDynamicUser=yes\nExecStart=/bin/a\n").is_err());
        assert!(one("[Service]\nUser=%i\nExecStart=/bin/a\n").is_err());

        let t = TempDir::new();
        let path = t.file("svc.service", "[Service]\nExecStart=/bin/a\n");
        t.file("svc.service.d/x.conf", "[Service]\nUser=web\n");
        assert!(convert_one(&path, "svc").unwrap_err().contains("x.conf"));
    }
}
