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
//! Drop-in directories (`*.d/*.conf`), line continuations, specifiers
//! (`%i`, `%n`, ...), templated units (`foo@.service`), and
//! privilege-dropping (`User=`/`Group=`) aren't understood — rather than
//! silently dropping them, each shows up as a `# NOTE:` comment in the
//! generated unit and a line in [`Summary::notes`].

use crate::common::{clean_dest, toml_string, Summary};
use anyhow::{Context, Result};
use std::collections::HashMap;
use std::fs;
use std::path::Path;

/// `[section][(key, value), ...]`, entries kept in file order with
/// duplicate keys preserved (e.g. `Environment=`/`After=` can repeat).
type UnitFile = HashMap<String, Vec<(String, String)>>;

/// Converts every `*.service` file directly under `src` into a `*.toml`
/// unit file under `dest` (created if missing). `src` should be a
/// directory of the units actually meant to run on this machine — e.g.
/// `/etc/systemd/system/multi-user.target.wants` (its entries are
/// typically symlinks back into `/usr/lib/systemd/system`; those are
/// followed, nothing is copied) — rather than `/usr/lib/systemd/system`
/// itself, which holds every unit the installed packages ship whether
/// enabled here or not. Non-`.service` units (`.socket`, `.timer`,
/// `.target`, `.mount`, ...) aren't supported yet and are skipped
/// silently, the same as any other non-`.toml` file `config::load_units`
/// ignores.
pub fn convert(src: &Path, dest: &Path, force: bool, clean: bool) -> Result<Summary> {
    fs::create_dir_all(dest)
        .with_context(|| format!("creating destination directory {}", dest.display()))?;

    let mut summary = Summary::new();
    if clean {
        clean_dest(dest, &mut summary)?;
    }

    let mut entries: Vec<_> = fs::read_dir(src)
        .with_context(|| format!("reading systemd unit directory {}", src.display()))?
        .collect::<std::io::Result<_>>()
        .with_context(|| format!("reading entries of {}", src.display()))?;
    entries.sort_by_key(|e| e.file_name());

    for entry in entries {
        let path = entry.path();
        if path.extension().and_then(|e| e.to_str()) != Some("service") {
            continue;
        }
        let Some(name) = path.file_stem().and_then(|n| n.to_str()) else {
            summary
                .skipped
                .push((path.display().to_string(), "non-UTF-8 unit name".into()));
            continue;
        };
        let name = name.to_string();

        if let Some(reason) = convert_one(&path, &name, dest, force, &mut summary)? {
            summary.skipped.push((name, reason));
        } else {
            summary.imported.push(name);
        }
    }

    Ok(summary)
}

/// Returns `Ok(Some(reason))` if this unit was skipped, `Ok(None)` if it
/// was imported (having already pushed any notes onto `summary`).
fn convert_one(
    path: &Path,
    name: &str,
    dest: &Path,
    force: bool,
    summary: &mut Summary,
) -> Result<Option<String>> {
    let dest_file = dest.join(format!("{name}.toml"));
    if dest_file.exists() && !force {
        return Ok(Some(format!(
            "{} already exists (use --force to overwrite)",
            dest_file.display()
        )));
    }

    let text = fs::read_to_string(path).with_context(|| format!("reading {}", path.display()))?;
    let unit = parse(&text);

    let mut note_bits = Vec::new();

    let exec_lines = all(&unit, "Service", "ExecStart");
    let Some(exec_start_raw) = exec_lines.first() else {
        return Ok(Some("no ExecStart= in [Service]".into()));
    };
    if exec_lines.len() > 1 {
        note_bits.push(format!(
            "had {} ExecStart= lines — apollo units run a single command, only the \
             first was used, the rest were dropped",
            exec_lines.len()
        ));
    }

    let Some(exec) = strip_exec_prefix(*exec_start_raw) else {
        return Ok(Some(
            "ExecStart= is empty after its prefix characters (-@:+!)".into(),
        ));
    };
    if exec.contains('%') {
        note_bits.push(
            "ExecStart= contains a '%' specifier (e.g. %i, %n) — apollo-import doesn't \
             expand these, the literal text was kept as-is"
                .to_string(),
        );
    }
    let argv = split_words(exec);
    if argv.is_empty() {
        return Ok(Some("ExecStart= is empty after its prefix characters".into()));
    }

    let mut env = HashMap::new();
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

    if first(&unit, "Service", "User").is_some() || first(&unit, "Service", "Group").is_some() {
        note_bits.push(
            "had User=/Group= — apollo doesn't drop privileges itself; the imported unit \
             runs as whatever apollod runs as unless its own command drops privileges \
             (e.g. via setpriv/su)"
                .to_string(),
        );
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
        Some("always") => "always",
        None | Some("no") => "no",
        Some("on-failure" | "on-abnormal" | "on-watchdog" | "on-abort") => "on-failure",
        Some(other) => {
            note_bits.push(format!(
                "Restart={other} has no exact apollo equivalent — imported as \"no\" \
                 (the closest safe default)"
            ));
            "no"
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
    after.sort();
    after.dedup();

    for n in &note_bits {
        summary.notes.push((name.to_string(), n.clone()));
    }

    let mut toml = String::new();
    toml.push_str(&format!(
        "# Imported from the systemd unit {}.\n",
        path.display()
    ));
    for n in &note_bits {
        toml.push_str(&format!("# NOTE: {n}\n"));
    }
    toml.push_str(&format!("name = {}\n", toml_string(name)));
    let argv_str: Vec<String> = argv.iter().map(|a| toml_string(a)).collect();
    toml.push_str(&format!("exec = [{}]\n", argv_str.join(", ")));
    toml.push_str(&format!("restart = \"{restart}\"\n"));
    if let Some(dir) = &working_dir {
        toml.push_str(&format!("working-dir = {}\n", toml_string(dir)));
    }
    if !after.is_empty() {
        let items: Vec<String> = after.iter().map(|s| toml_string(s)).collect();
        toml.push_str(&format!("after = [{}]\n", items.join(", ")));
    }
    if !env.is_empty() {
        let mut keys: Vec<&String> = env.keys().collect();
        keys.sort();
        toml.push_str("\n[env]\n");
        for k in keys {
            toml.push_str(&format!("{} = {}\n", toml_string(k), toml_string(&env[k])));
        }
    }

    fs::write(&dest_file, toml).with_context(|| format!("writing {}", dest_file.display()))?;
    Ok(None)
}

/// Parses just enough of systemd's INI-style unit syntax: `[Section]`
/// headers, `Key=Value` lines (order and duplicates preserved), blank
/// lines, and `#`/`;` comments. Line continuations (a trailing `\`)
/// aren't handled — a continued line is parsed as two separate, mostly
/// meaningless entries rather than joined, so a unit relying on one needs
/// hand-editing after import.
fn parse(text: &str) -> UnitFile {
    let mut sections: UnitFile = HashMap::new();
    let mut current = String::new();
    for raw_line in text.lines() {
        let line = raw_line.trim();
        if line.is_empty() || line.starts_with('#') || line.starts_with(';') {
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

/// Strips systemd's `ExecStart=` prefix characters — `-` (ignore exit
/// code), `@` (override argv[0]), `:` (skip env var substitution),
/// `+`/`!`/`!!` (privilege-related) — from the front of the command; see
/// systemd.service(5). Returns `None` if nothing is left after stripping.
fn strip_exec_prefix(s: &str) -> Option<&str> {
    let stripped = s.trim_start_matches(['-', '@', ':', '+', '!']);
    if stripped.is_empty() {
        None
    } else {
        Some(stripped)
    }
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
