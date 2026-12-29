//! Converts dinit service description files (`/etc/dinit.d`): one
//! `key = value` file per service, named after it.

use crate::common::{closure, sorted_entries, split_user, Import, Restart, Unit};
use anyhow::{bail, Result};
use std::collections::{BTreeMap, BTreeSet};
use std::fs;
use std::path::Path;

/// Settings that are fine to leave out: they don't change what runs, as
/// whom, or what it can reach. Anything unrecognized gets a note.
const IGNORED: &[&str] = &[
    "type", "command", "working-dir", "run-as", "restart", "depends-on", "depends-ms",
    "waits-for", "depends-on.d", "depends-ms.d", "waits-for.d", "after", "before",
    "stop-command", "stop-timeout", "start-timeout", "restart-delay", "restart-limit-interval",
    "restart-limit-count", "smooth-recovery", "pid-file", "logfile", "log-type",
    "log-buffer-size", "term-signal", "termsignal", "options", "load-options", "inittab-id",
    "inittab-line", "chain-to", "description",
];

struct Service {
    /// In file order; a key can repeat.
    settings: Vec<(String, String)>,
    /// Set if the file can't be fully understood.
    problem: Option<String>,
    /// The part after `@` in `name@arg`.
    arg: Option<String>,
}

impl Service {
    fn all<'a>(&'a self, key: &'a str) -> impl Iterator<Item = &'a str> {
        self.settings
            .iter()
            .filter(move |(k, _)| k == key)
            .map(|(_, v)| v.as_str())
    }

    fn get<'a>(&'a self, key: &'a str) -> Option<&'a str> {
        self.all(key).last()
    }

    fn deps(&self, dir: &Path) -> Vec<String> {
        let mut out = Vec::new();
        for key in ["depends-on", "depends-ms", "waits-for"] {
            out.extend(self.all(key).filter_map(|v| self.substitute(v).ok()));
            // The .d form names a directory with one entry per dependency.
            for sub in self.all(&format!("{key}.d")) {
                let entries = fs::read_dir(dir.join(sub)).into_iter().flatten().flatten();
                out.extend(
                    entries
                        .filter_map(|e| e.file_name().into_string().ok())
                        .filter(|n| !n.starts_with('.')),
                );
            }
        }
        out
    }

    /// Fills in `$1`, the service argument. dinit takes other variables
    /// from its own environment, which isn't known here.
    fn substitute(&self, s: &str) -> Result<String, String> {
        let mut out = String::new();
        let mut rest = s;
        while let Some(i) = rest.find('$') {
            out.push_str(&rest[..i]);
            rest = &rest[i + 1..];
            if let Some(r) = rest.strip_prefix('$') {
                out.push('$');
                rest = r;
            } else if let Some(r) = rest.strip_prefix("{1}").or_else(|| rest.strip_prefix('1')) {
                out.push_str(self.arg.as_deref().ok_or("needs a service argument (name@arg)")?);
                rest = r;
            } else {
                return Err(format!("'{s}' uses an environment variable"));
            }
        }
        out.push_str(rest);
        Ok(out)
    }
}

pub fn convert(src: &Path, only: &[String]) -> Result<Import> {
    let mut import = Import::default();
    let mut services: BTreeMap<String, Service> = BTreeMap::new();
    for entry in sorted_entries(src)? {
        let path = entry.path();
        if !path.is_file() {
            continue; // e.g. boot.d
        }
        let Ok(name) = entry.file_name().into_string() else {
            import.skip(path.display().to_string(), "non-UTF-8 file name");
            continue;
        };
        if name.starts_with('.') || name.ends_with('~') {
            continue;
        }
        match fs::read_to_string(&path) {
            Ok(text) => {
                services.insert(name, parse(&text, None));
            }
            Err(e) => import.skip(name, format!("reading it: {e}")),
        }
    }
    for name in only {
        if !services.contains_key(name) {
            bail!("no service '{name}' in {}", src.display());
        }
    }

    // `getty@tty1` is the file `getty` with an argument, and only ever
    // appears as a dependency, so load those as they're found.
    let mut todo: Vec<String> = services.keys().cloned().collect();
    let mut looked_at = BTreeSet::new();
    while let Some(name) = todo.pop() {
        if !looked_at.insert(name.clone()) {
            continue;
        }
        if !services.contains_key(&name) {
            let Some((base, arg)) = name.split_once('@') else { continue };
            if base.contains('/') {
                continue;
            }
            let Ok(text) = fs::read_to_string(src.join(base)) else { continue };
            services.insert(name.clone(), parse(&text, Some(arg.into())));
        }
        todo.extend(services[&name].deps(src));
    }

    let wanted = closure(only, |n| {
        services.get(n).map_or(Vec::new(), |s| s.deps(src))
    });
    for (name, s) in &services {
        if !only.is_empty() && !wanted.contains(name) {
            continue;
        }
        if s.problem.is_none() && matches!(s.get("type"), Some("internal" | "triggered")) {
            // Nothing to run: it only groups its dependencies.
            import.aliases.insert(name.clone(), s.deps(src));
            continue;
        }
        import.add(name, convert_one(name, s, src));
    }
    Ok(import)
}

fn convert_one(name: &str, s: &Service, src: &Path) -> Result<Unit, String> {
    if let Some(p) = &s.problem {
        return Err(p.clone());
    }
    let mut unit = Unit {
        name: name.into(),
        origin: format!("the dinit service {}", src.join(name).display()),
        ..Unit::default()
    };
    let command = s.get("command").ok_or("has no command")?;
    for word in split_command(command)? {
        unit.exec.push(s.substitute(&word)?);
    }
    if unit.exec.is_empty() {
        return Err("has an empty command".into());
    }

    unit.restart = match s.get("type") {
        Some("process") => match s.get("restart") {
            Some("yes" | "true") => Restart::Always,
            Some("no" | "false") => Restart::No,
            Some("on-failure") => Restart::OnFailure,
            Some(other) => return Err(format!("unknown restart setting '{other}'")),
            None => {
                unit.notes.push(
                    "doesn't set 'restart', and dinit's default depends on how it was \
                     built; imported as \"on-failure\""
                        .into(),
                );
                Restart::OnFailure
            }
        },
        Some("scripted") => {
            unit.oneshot = true;
            Restart::No
        }
        Some("bgprocess") => {
            unit.notes.push(
                "forks into the background, so apollo can't stop or restart the daemon; \
                 use the program's foreground option if it has one"
                    .into(),
            );
            Restart::No
        }
        other => return Err(format!("unsupported type '{}'", other.unwrap_or("(none)"))),
    };

    if let Some(spec) = s.get("run-as") {
        (unit.user, unit.group) = split_user(&s.substitute(spec)?);
        if unit.user.is_none() {
            return Err("its 'run-as' names no user".into());
        }
    }
    unit.working_dir = s.get("working-dir").map(|d| s.substitute(d)).transpose()?;
    unit.after = s.deps(src);
    unit.after.extend(s.all("after").map(String::from));
    unit.before = s.all("before").map(String::from).collect();

    let mut dropped: Vec<&str> = s
        .settings
        .iter()
        .map(|(k, _)| k.as_str())
        .filter(|k| !IGNORED.contains(k))
        .collect();
    dropped.sort();
    dropped.dedup();
    if !dropped.is_empty() {
        unit.notes
            .push(format!("settings not carried over: {}", dropped.join(", ")));
    }
    Ok(unit)
}

fn parse(text: &str, arg: Option<String>) -> Service {
    let mut s = Service {
        settings: Vec::new(),
        problem: None,
        arg,
    };
    let joined = text.replace("\\\n", " ");
    for line in joined.lines() {
        let line = line.trim();
        if line.is_empty() || line.starts_with('#') || line.starts_with("@meta") {
            continue;
        }
        if line.starts_with('@') {
            // Could set anything, including run-as.
            s.problem = Some(format!("uses '{line}', which apollo-import doesn't follow"));
            continue;
        }
        let Some(i) = line.find(['=', ':']) else {
            s.problem = Some(format!("has a line that isn't a setting: '{line}'"));
            continue;
        };
        let (key, value) = (line[..i].trim(), line[i + 1..].trim());
        if let Some(key) = key.strip_suffix('+') {
            let key = key.trim();
            if let Some((_, v)) = s.settings.iter_mut().rev().find(|(k, _)| k == key) {
                v.push(' ');
                v.push_str(value);
                continue;
            }
            s.settings.push((key.into(), value.into()));
            continue;
        }
        // Quoting matters in a command, so its comments wait until then.
        let value = if key == "command" {
            value
        } else {
            value.split(" #").next().unwrap_or("").trim()
        };
        s.settings.push((key.into(), value.into()));
    }
    s
}

/// dinit's word splitting: double quotes group, backslash escapes, and an
/// unquoted `#` at the start of a word begins a comment.
fn split_command(s: &str) -> Result<Vec<String>, String> {
    let mut words = Vec::new();
    let mut word: Option<String> = None;
    let mut quoted = false;
    let mut chars = s.chars();
    while let Some(c) = chars.next() {
        match c {
            '\\' => {
                let next = chars.next().ok_or("command ends in a backslash")?;
                word.get_or_insert_default().push(next);
            }
            '"' => {
                quoted = !quoted;
                word.get_or_insert_default();
            }
            '#' if !quoted && word.is_none() => break,
            c if c.is_whitespace() && !quoted => words.extend(word.take()),
            c => word.get_or_insert_default().push(c),
        }
    }
    if quoted {
        return Err("command has an unclosed quote".into());
    }
    words.extend(word);
    Ok(words)
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::common::testing::*;

    #[test]
    fn follows_boot_and_keeps_users() {
        let t = TempDir::new();
        t.file("boot", "type = internal\nwaits-for.d = boot.d\nwaits-for: getty@tty1\n");
        t.file("boot.d/web", "");
        t.file(
            "web",
            "# comment\ntype = process\ncommand = /bin/web --name \"a b\" \\\n  -x # why\n\
             run-as = www:data\nrestart = yes\ndepends-on = net\nafter: db\nrlimit-nofile = 5\n",
        );
        t.file("net", "type = scripted\ncommand = /bin/net up\nbefore = db\n");
        t.file("getty", "type = process\ncommand = /sbin/agetty $1\nrestart = true\n");
        t.file("extra", "type = process\ncommand = /bin/extra\n");

        let i = convert(t.path(), &["boot".into()]).unwrap();
        let names: Vec<_> = i.units.iter().map(|u| u.name.as_str()).collect();
        assert_eq!(names, ["getty@tty1", "net", "web"]);
        let web = unit(&i, "web");
        assert_eq!(web.exec, ["/bin/web", "--name", "a b", "-x"]);
        assert_eq!((web.user.as_deref(), web.group.as_deref()), (Some("www"), Some("data")));
        assert_eq!(web.after, ["net", "db"]);
        assert!(web.notes[0].contains("rlimit-nofile"));
        assert_eq!(unit(&i, "getty@tty1").exec, ["/sbin/agetty", "tty1"]);
        assert_eq!(unit(&i, "net").before, ["db"]);
    }

    #[test]
    fn unclear_services_are_skipped() {
        let t = TempDir::new();
        t.file("inc", "type = process\ncommand = /bin/a\n@include /etc/who\n");
        t.file("var", "type = process\ncommand = /bin/a\nrun-as = $WHO\n");
        t.file("getty", "type = process\ncommand = /sbin/agetty $1\n");
        let i = convert(t.path(), &[]).unwrap();
        assert!(i.units.is_empty());
        assert_eq!(i.skipped.len(), 3);
    }
}
