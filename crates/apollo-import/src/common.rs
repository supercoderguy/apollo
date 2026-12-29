//! Shared by apollo-import's source-specific converters: the intermediate
//! [`Unit`] each one produces, and [`write_units`], the only place that
//! turns those into files. Converters never touch the destination
//! themselves, so escaping, name checks and safe file creation can't be
//! forgotten by one of them.

use anyhow::{bail, Context, Result};
use std::collections::{BTreeMap, BTreeSet, HashMap};
use std::fs::{self, DirEntry, OpenOptions};
use std::io::Write;
use std::os::unix::fs::{OpenOptionsExt, PermissionsExt};
use std::path::{Path, PathBuf};

#[derive(Debug, Clone, Copy, Default, PartialEq, Eq)]
pub enum Restart {
    #[default]
    No,
    OnFailure,
    Always,
}

impl Restart {
    fn as_str(self) -> &'static str {
        match self {
            Restart::No => "no",
            Restart::OnFailure => "on-failure",
            Restart::Always => "always",
        }
    }
}

/// One converted service, before it's written out as TOML.
#[derive(Debug, Default)]
pub struct Unit {
    pub name: String,
    /// What this came from, e.g. "the runit service at /etc/sv/foo".
    pub origin: String,
    pub exec: Vec<String>,
    pub restart: Restart,
    /// Runs once; units after it wait for it to finish.
    pub oneshot: bool,
    pub working_dir: Option<String>,
    pub user: Option<String>,
    pub group: Option<String>,
    pub after: Vec<String>,
    /// Units that must start after this one. apollo only has `after`, so
    /// [`write_units`] turns these around.
    pub before: Vec<String>,
    pub env: BTreeMap<String, String>,
    /// Things on the source side with no apollo equivalent, worth the
    /// user's attention.
    pub notes: Vec<String>,
}

/// Everything a converter found.
#[derive(Debug, Default)]
pub struct Import {
    pub units: Vec<Unit>,
    /// (name, reason) for services that couldn't be converted.
    pub skipped: Vec<(String, String)>,
    /// Names that aren't units themselves but stand for others: s6-rc
    /// bundles, dinit `internal` services, OpenRC `provide`.
    pub aliases: HashMap<String, Vec<String>>,
}

impl Import {
    pub fn skip(&mut self, name: impl Into<String>, reason: impl Into<String>) {
        self.skipped.push((name.into(), reason.into()));
    }

    /// Records one conversion's outcome; `Err` is the reason it was skipped.
    pub fn add(&mut self, name: &str, result: Result<Unit, String>) {
        match result {
            Ok(unit) => self.units.push(unit),
            Err(reason) => self.skip(name, reason),
        }
    }
}

#[derive(Debug, Default)]
pub struct Summary {
    pub imported: Vec<String>,
    pub skipped: Vec<(String, String)>,
    pub notes: Vec<(String, String)>,
    /// Pre-existing `*.toml` files removed from `dest` because of `clean`.
    pub cleaned: Vec<String>,
}

/// Writes every unit in `import` to `dest` as `<name>.toml`.
///
/// `clean` removes every existing `*.toml` there first, so a service
/// dropped from a re-import doesn't leave its old unit behind, still
/// auto-starting. It's refused if nothing was converted: that's far more
/// likely a mistyped source than a wish for a machine with no services.
pub fn write_units(mut import: Import, dest: &Path, force: bool, clean: bool) -> Result<Summary> {
    let mut summary = Summary::default();

    let mut seen = BTreeSet::new();
    let mut units = Vec::new();
    for unit in import.units {
        if !valid_name(&unit.name) {
            import
                .skipped
                .push((unit.name, "not usable as an apollo unit name".into()));
        } else if !seen.insert(unit.name.clone()) {
            import
                .skipped
                .push((unit.name, "another service has the same name".into()));
        } else {
            units.push(unit);
        }
    }
    units.sort_by(|a, b| a.name.cmp(&b.name));
    resolve_order(&mut units, &import.aliases);
    summary.skipped = import.skipped;

    fs::create_dir_all(dest)
        .with_context(|| format!("creating destination directory {}", dest.display()))?;
    if clean {
        if units.is_empty() {
            bail!(
                "nothing to import, so --clean was not applied and {} is unchanged",
                dest.display()
            );
        }
        clean_dest(dest, &mut summary)?;
    }

    for unit in units {
        let path = dest.join(format!("{}.toml", unit.name));
        if !write_file(&path, &render(&unit), force)? {
            summary.skipped.push((
                unit.name,
                format!("{} already exists (use --force to overwrite)", path.display()),
            ));
            continue;
        }
        for n in unit.notes {
            summary.notes.push((unit.name.clone(), n));
        }
        summary.imported.push(unit.name);
    }
    Ok(summary)
}

fn clean_dest(dest: &Path, summary: &mut Summary) -> Result<()> {
    for entry in sorted_entries(dest)? {
        let path = entry.path();
        if path.extension().and_then(|e| e.to_str()) == Some("toml") {
            fs::remove_file(&path).with_context(|| format!("removing {}", path.display()))?;
            summary.cleaned.push(path.display().to_string());
        }
    }
    Ok(())
}

/// Creates `path`, or replaces it if `force`. Returns false if it exists
/// and `force` isn't set.
///
/// Never writes through a symlink sitting at `path`: this normally runs as
/// root, and following one would overwrite whatever it points at. Files
/// are owner-only since `[env]` can carry secrets.
fn write_file(path: &Path, contents: &str, force: bool) -> Result<bool> {
    let create = |p: &Path| {
        OpenOptions::new()
            .write(true)
            .create_new(true)
            .mode(0o600)
            .open(p)
    };
    let ctx = || format!("writing {}", path.display());
    if !force {
        return match create(path) {
            Ok(mut f) => {
                f.write_all(contents.as_bytes()).with_context(ctx)?;
                Ok(true)
            }
            Err(e) if e.kind() == std::io::ErrorKind::AlreadyExists => Ok(false),
            Err(e) => Err(e).with_context(ctx),
        };
    }
    let tmp = path.with_extension("toml.tmp");
    match fs::remove_file(&tmp) {
        Err(e) if e.kind() != std::io::ErrorKind::NotFound => return Err(e).with_context(ctx),
        _ => {}
    }
    create(&tmp)
        .and_then(|mut f| f.write_all(contents.as_bytes()))
        .and_then(|()| fs::rename(&tmp, path))
        .with_context(ctx)?;
    Ok(true)
}

/// Makes every `after` refer to real units: expands aliases, turns
/// `before` around, and drops edges that would form a cycle. apollod
/// refuses to boot at all on a cycle, while most other inits just ignore
/// one, so a source config can well contain them.
fn resolve_order(units: &mut [Unit], aliases: &HashMap<String, Vec<String>>) {
    let index: HashMap<String, usize> = units
        .iter()
        .enumerate()
        .map(|(i, u)| (u.name.clone(), i))
        .collect();

    fn expand(
        name: &str,
        index: &HashMap<String, usize>,
        aliases: &HashMap<String, Vec<String>>,
        seen: &mut BTreeSet<String>,
        out: &mut BTreeSet<String>,
    ) {
        if !seen.insert(name.to_string()) {
            return;
        }
        match aliases.get(name) {
            Some(targets) if !index.contains_key(name) => {
                for t in targets {
                    expand(t, index, aliases, seen, out);
                }
            }
            _ => {
                out.insert(name.to_string());
            }
        }
    }
    let expand_all = |names: &[String]| {
        let mut out = BTreeSet::new();
        for n in names {
            expand(n, &index, aliases, &mut BTreeSet::new(), &mut out);
        }
        out
    };

    let mut after: Vec<BTreeSet<String>> = units.iter().map(|u| expand_all(&u.after)).collect();
    for u in units.iter() {
        for b in expand_all(&u.before) {
            if let Some(&i) = index.get(&b) {
                after[i].insert(u.name.clone());
            }
        }
    }

    // Depth-first; an edge back to a unit still on the stack closes a cycle.
    #[derive(Clone, Copy, PartialEq)]
    enum Mark {
        New,
        Active,
        Done,
    }
    fn visit(
        i: usize,
        after: &mut [BTreeSet<String>],
        index: &HashMap<String, usize>,
        marks: &mut [Mark],
        dropped: &mut Vec<(usize, String)>,
    ) {
        marks[i] = Mark::Active;
        for dep in after[i].clone() {
            let Some(&j) = index.get(&dep) else { continue };
            match marks[j] {
                Mark::New => visit(j, after, index, marks, dropped),
                Mark::Active => {
                    after[i].remove(&dep);
                    if i != j {
                        dropped.push((i, dep));
                    }
                }
                Mark::Done => {}
            }
        }
        marks[i] = Mark::Done;
    }
    let mut marks = vec![Mark::New; units.len()];
    let mut dropped = Vec::new();
    for i in 0..units.len() {
        if marks[i] == Mark::New {
            visit(i, &mut after, &index, &mut marks, &mut dropped);
        }
    }

    for (u, a) in units.iter_mut().zip(after) {
        u.after = a.into_iter().collect();
    }
    for (i, dep) in dropped {
        units[i].notes.push(format!(
            "ordering after '{dep}' was dropped: it's part of a dependency cycle, which \
             apollod refuses to boot with"
        ));
    }
}

fn render(u: &Unit) -> String {
    let list = |items: &[String]| {
        let quoted: Vec<String> = items.iter().map(|s| toml_string(s)).collect();
        format!("[{}]", quoted.join(", "))
    };
    let mut t = format!("# Imported from {}.\n", printable(&u.origin));
    for n in &u.notes {
        t.push_str(&format!("# NOTE: {}\n", printable(n)));
    }
    t.push_str(&format!("name = {}\n", toml_string(&u.name)));
    t.push_str(&format!("exec = {}\n", list(&u.exec)));
    t.push_str(&format!("restart = \"{}\"\n", u.restart.as_str()));
    if u.oneshot {
        t.push_str("oneshot = true\n");
    }
    for (key, value) in [
        ("user", &u.user),
        ("group", &u.group),
        ("working-dir", &u.working_dir),
    ] {
        if let Some(v) = value {
            t.push_str(&format!("{key} = {}\n", toml_string(v)));
        }
    }
    if !u.after.is_empty() {
        t.push_str(&format!("after = {}\n", list(&u.after)));
    }
    if !u.env.is_empty() {
        t.push_str("\n[env]\n");
        for (k, v) in &u.env {
            t.push_str(&format!("{} = {}\n", toml_string(k), toml_string(v)));
        }
    }
    t
}

/// Same rule as apollod's own `config.rs`: the name becomes a file name.
fn valid_name(name: &str) -> bool {
    !name.is_empty() && !name.contains('/') && !name.chars().any(char::is_control)
}

/// Replaces control characters. Names and values come from files this tool
/// doesn't control: a newline would end a `#` comment and turn the rest
/// into live TOML, and an escape sequence would reach the terminal.
pub fn printable(s: &str) -> String {
    s.chars()
        .map(|c| if c.is_control() { '\u{fffd}' } else { c })
        .collect()
}

fn toml_string(s: &str) -> String {
    let mut out = String::with_capacity(s.len() + 2);
    out.push('"');
    for c in s.chars() {
        match c {
            '\\' => out.push_str("\\\\"),
            '"' => out.push_str("\\\""),
            c if c.is_control() => out.push_str(&format!("\\u{:04X}", c as u32)),
            _ => out.push(c),
        }
    }
    out.push('"');
    out
}

/// Directory entries sorted by name, for reproducible output.
pub fn sorted_entries(dir: &Path) -> Result<Vec<DirEntry>> {
    let mut entries: Vec<_> = fs::read_dir(dir)
        .and_then(|d| d.collect::<std::io::Result<_>>())
        .with_context(|| format!("reading directory {}", dir.display()))?;
    entries.sort_by_key(|e| e.file_name());
    Ok(entries)
}

/// Checks that `path` is a file that can be exec'd, returning its absolute
/// path as a string, or the reason it can't be used.
pub fn executable(path: &Path) -> Result<String, String> {
    let shown = path.file_name().unwrap_or_default().to_string_lossy();
    match fs::metadata(path) {
        Ok(m) if !m.is_file() => return Err(format!("'{shown}' isn't a regular file")),
        Ok(m) if m.permissions().mode() & 0o111 == 0 => {
            return Err(format!("'{shown}' file isn't executable"))
        }
        Ok(_) => {}
        Err(e) if e.kind() == std::io::ErrorKind::NotFound => {
            return Err(format!("no '{shown}' file"))
        }
        Err(e) => return Err(format!("reading '{shown}': {e}")),
    }
    absolute(path)
}

/// Resolves a directory that generated units will point into, refusing one
/// that won't exist at the next boot.
///
/// Void's `/var/service`, for one, leads through a symlink in `/run`. That
/// is a tmpfs only runit's own boot scripts fill in, so under apollo a unit
/// using that path finds nothing there.
pub fn persistent_dir(src: &Path) -> Result<PathBuf> {
    let real =
        fs::canonicalize(src).with_context(|| format!("reading directory {}", src.display()))?;
    if real.starts_with("/run") || real.starts_with("/dev") {
        bail!(
            "{} is in {}, which is emptied at every boot; use the directory its contents \
             are copied from",
            src.display(),
            real.display()
        );
    }
    Ok(real)
}

pub fn absolute(path: &Path) -> Result<String, String> {
    let abs = std::path::absolute(path).map_err(|e| format!("{}: {e}", path.display()))?;
    abs.into_os_string()
        .into_string()
        .map_err(|_| "path isn't valid UTF-8".into())
}

/// Splits `user[:group]`, as OpenRC and dinit both write it.
pub fn split_user(spec: &str) -> (Option<String>, Option<String>) {
    let some = |s: &str| (!s.is_empty()).then(|| s.to_string());
    match spec.split_once(':') {
        Some((u, g)) => (some(u), some(g)),
        None => (some(spec), None),
    }
}

/// Follows `deps` from each of `roots`, returning everything reached.
pub fn closure(roots: &[String], deps: impl Fn(&str) -> Vec<String>) -> BTreeSet<String> {
    let mut seen = BTreeSet::new();
    let mut todo = roots.to_vec();
    while let Some(n) = todo.pop() {
        if seen.insert(n.clone()) {
            todo.extend(deps(&n));
        }
    }
    seen
}

#[cfg(test)]
pub mod testing {
    use std::fs;
    use std::os::unix::fs::PermissionsExt;
    use std::path::{Path, PathBuf};
    use std::sync::atomic::{AtomicU32, Ordering};

    /// A scratch directory, removed on drop.
    pub struct TempDir(pub PathBuf);

    impl TempDir {
        pub fn new() -> Self {
            static N: AtomicU32 = AtomicU32::new(0);
            let n = N.fetch_add(1, Ordering::Relaxed);
            let p = std::env::temp_dir().join(format!("apollo-import-{}-{n}", std::process::id()));
            fs::create_dir(&p).unwrap();
            Self(p)
        }

        /// Writes an executable file, creating its parents.
        pub fn file(&self, rel: &str, text: &str) -> PathBuf {
            let p = self.0.join(rel);
            fs::create_dir_all(p.parent().unwrap()).unwrap();
            fs::write(&p, text).unwrap();
            fs::set_permissions(&p, fs::Permissions::from_mode(0o755)).unwrap();
            p
        }

        pub fn path(&self) -> &Path {
            &self.0
        }
    }

    impl Drop for TempDir {
        fn drop(&mut self) {
            let _ = fs::remove_dir_all(&self.0);
        }
    }

    pub fn unit<'a>(import: &'a super::Import, name: &str) -> &'a super::Unit {
        import
            .units
            .iter()
            .find(|u| u.name == name)
            .unwrap_or_else(|| panic!("no unit {name}; skipped: {:?}", import.skipped))
    }

    pub fn skip_reason<'a>(import: &'a super::Import, name: &str) -> &'a str {
        let found = import.skipped.iter().find(|(n, _)| n == name);
        &found.unwrap_or_else(|| panic!("{name} wasn't skipped")).1
    }
}

#[cfg(test)]
mod tests {
    use super::testing::TempDir;
    use super::*;

    fn unit(name: &str, after: &[&str]) -> Unit {
        Unit {
            name: name.into(),
            exec: vec!["/bin/true".into()],
            after: after.iter().map(|s| s.to_string()).collect(),
            ..Unit::default()
        }
    }

    fn import(units: Vec<Unit>) -> Import {
        Import {
            units,
            ..Import::default()
        }
    }

    #[test]
    fn control_characters_cannot_inject_toml() {
        let mut u = unit("x", &[]);
        u.origin = "a\nexec = [\"/bin/evil\"]".into();
        u.notes = vec!["b\nuser = \"root\"".into()];
        u.exec = vec!["/bin/echo".into(), "one\ntwo\"\u{7f}".into()];
        let text = render(&u);
        let parsed: toml::Table = text.parse().unwrap();
        assert_eq!(parsed["exec"][1].as_str(), Some("one\ntwo\"\u{7f}"));
        assert!(!parsed.contains_key("user"));
    }

    #[test]
    fn never_writes_through_a_symlink() {
        let t = TempDir::new();
        let victim = t.file("victim", "precious");
        let dest = t.path().join("dest");
        fs::create_dir(&dest).unwrap();
        let link = dest.join("x.toml");
        std::os::unix::fs::symlink(&victim, &link).unwrap();

        let s = write_units(import(vec![unit("x", &[])]), &dest, false, false).unwrap();
        assert_eq!(s.skipped.len(), 1);
        let s = write_units(import(vec![unit("x", &[])]), &dest, true, false).unwrap();
        assert_eq!(s.imported, ["x"]);
        assert_eq!(fs::read_to_string(&victim).unwrap(), "precious");
        let meta = fs::symlink_metadata(&link).unwrap();
        assert!(meta.is_file());
        assert_eq!(meta.permissions().mode() & 0o777, 0o600);
    }

    #[test]
    fn bad_names_are_skipped_and_empty_clean_is_refused() {
        let t = TempDir::new();
        let old = t.file("old.toml", "");
        assert!(write_units(import(vec![unit("../evil", &[])]), t.path(), true, true).is_err());
        assert!(old.exists());
    }

    #[test]
    fn ordering_expands_aliases_and_breaks_cycles() {
        let mut units = vec![unit("a", &["net", "a"]), unit("b", &["a"]), unit("c", &["b"])];
        units[0].before = vec!["c".into()];
        // net -> c -> b -> a is a cycle through the alias.
        let aliases = HashMap::from([("net".to_string(), vec!["c".to_string()])]);
        resolve_order(&mut units, &aliases);

        let mut started: Vec<&str> = Vec::new();
        while started.len() < units.len() {
            let ready = units.iter().find(|u| {
                !started.contains(&u.name.as_str())
                    && u.after.iter().all(|d| started.contains(&d.as_str()))
            });
            started.push(&ready.expect("still has a cycle").name);
        }
        assert!(units.iter().any(|u| !u.notes.is_empty()));
    }
}
