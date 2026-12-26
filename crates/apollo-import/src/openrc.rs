//! Converts OpenRC service scripts (`#!/sbin/openrc-run`).
//!
//! These are shell, but most only set variables (`command`,
//! `command_args`, `command_user`, ...) and let OpenRC do the rest. That
//! subset is read here without running anything: plain assignments and
//! simple `$var` expansion. A script that goes beyond it in a way that
//! matters (its own `start()`, a command built with `$(...)`, ...) is
//! skipped with the reason, never guessed at.

use crate::common::{sorted_entries, split_user, Import, Restart, Unit};
use crate::sysvinit::convert_inittab;
use anyhow::Result;
use std::collections::HashMap;
use std::fs;
use std::path::Path;

/// Variable values; `Err` says why one can't be known.
type Vars = HashMap<String, Result<String, String>>;

#[derive(Default)]
struct Script {
    vars: Vars,
    functions: HashMap<String, String>,
    /// Set if the script pulls in another file.
    sources: Option<String>,
}

pub fn convert(src: &Path, conf_dir: &Path, inittab: Option<&Path>) -> Result<Import> {
    let mut import = Import::default();
    for entry in sorted_entries(src)? {
        let path = entry.path();
        if !path.is_file() {
            continue; // stacked runlevels are directories
        }
        let Ok(name) = entry.file_name().into_string() else {
            import.skip(path.display().to_string(), "non-UTF-8 file name");
            continue;
        };
        let result = convert_one(&name, &path, conf_dir, &mut import.aliases);
        import.add(&name, result);
    }
    if let Some(path) = inittab {
        // OpenRC's "default" runlevel is sysvinit's 3.
        convert_inittab(path, Some('3'), &mut import)?;
    }
    Ok(import)
}

fn convert_one(
    name: &str,
    path: &Path,
    conf_dir: &Path,
    aliases: &mut HashMap<String, Vec<String>>,
) -> Result<Unit, String> {
    let text = fs::read_to_string(path).map_err(|e| format!("reading script: {e}"))?;
    let shebang = text.lines().next().unwrap_or("");
    if !shebang.contains("openrc-run") && !shebang.contains("runscript") {
        return Err("isn't an openrc-run script".into());
    }

    let mut s = Script::default();
    for var in ["RC_SVCNAME", "SVCNAME"] {
        s.vars.insert(var.into(), Ok(name.into()));
    }
    // OpenRC reads conf.d first, so the script's own settings win.
    match fs::read_to_string(conf_dir.join(name)) {
        Ok(conf) => s.read(&conf),
        Err(e) if e.kind() == std::io::ErrorKind::NotFound => {}
        Err(e) => return Err(format!("reading its conf.d file: {e}")),
    }
    s.read(&text);

    let mut unit = Unit {
        name: name.into(),
        origin: format!("the OpenRC service {}", path.display()),
        ..Unit::default()
    };
    // Read these even if the service gets skipped: others may refer to
    // what it provides.
    let body = s.functions.get("depend").cloned().unwrap_or_default();
    for statement in body.split(['\n', ';']) {
        let mut words = statement.split_whitespace();
        let keyword = words.next().unwrap_or("");
        let names = words
            .take_while(|w| !w.starts_with('#'))
            .filter(|w| !w.starts_with(['-', '!', '$']) && !w.contains('*'))
            .map(String::from);
        match keyword {
            "need" | "use" | "want" | "after" => unit.after.extend(names),
            "before" => unit.before.extend(names),
            "provide" => {
                for n in names {
                    aliases.entry(n).or_default().push(name.into());
                }
            }
            _ => {}
        }
    }

    if let Some(what) = &s.sources {
        return Err(format!("reads another file ({what}), so its settings aren't known"));
    }
    if s.functions.contains_key("start") {
        return Err("has its own start() function; write a unit for it by hand".into());
    }
    if !s.get("chroot")?.is_empty() {
        return Err("runs in a chroot, which apollo doesn't support".into());
    }

    unit.exec = s.words("command")?;
    if unit.exec.is_empty() {
        return Err("sets no command".into());
    }
    unit.exec.extend(s.words("command_args")?);

    let supervisor = s.get("supervisor")?;
    let supervised = match supervisor.as_str() {
        "" | "start-stop-daemon" => false,
        "supervise-daemon" => true,
        other => return Err(format!("uses the '{other}' supervisor")),
    };
    let foreground = s.words("command_args_foreground")?;
    if supervised || !foreground.is_empty() {
        unit.exec.extend(foreground);
    } else {
        unit.exec.extend(s.words("command_args_background")?);
        let background = s.get("command_background")?.to_ascii_lowercase();
        if !matches!(background.as_str(), "yes" | "true" | "on" | "1") {
            unit.notes.push(
                "probably forks into the background, so apollo can't stop or restart the \
                 daemon; add the program's foreground option to exec if it has one"
                    .into(),
            );
        }
    }
    if supervised {
        unit.restart = Restart::Always;
    }

    (unit.user, unit.group) = split_user(&s.get("command_user")?);
    let directory = s.get("directory")?;
    unit.working_dir = (!directory.is_empty()).then_some(directory);
    let daemon_args = if supervised {
        "supervise_daemon_args"
    } else {
        "start_stop_daemon_args"
    };
    apply_daemon_args(&mut unit, s.words(daemon_args)?)?;

    for f in ["start_pre", "start_post", "stop_pre", "stop_post", "stop"] {
        if s.functions.contains_key(f) {
            unit.notes.push(format!(
                "had a {f}() function, which isn't run{}",
                if f == "start_pre" {
                    "; it often creates directories the service needs"
                } else {
                    ""
                }
            ));
        }
    }
    for v in ["capabilities", "secbits", "no_new_privs", "umask", "rc_ulimit"] {
        if s.vars.contains_key(v) {
            unit.notes.push(format!("its '{v}' setting isn't carried over"));
        }
    }
    Ok(unit)
}

/// Picks out the start-stop-daemon options that change who the service
/// runs as and where.
fn apply_daemon_args(unit: &mut Unit, args: Vec<String>) -> Result<(), String> {
    let mut args = args.into_iter();
    while let Some(arg) = args.next() {
        let (flag, inline) = match arg.split_once('=') {
            Some((f, v)) if f.starts_with("--") => (f.to_string(), Some(v.to_string())),
            _ => (arg, None),
        };
        let mut value = || {
            inline
                .clone()
                .or_else(|| args.next())
                .ok_or_else(|| format!("'{flag}' has no value"))
        };
        match flag.as_str() {
            "-u" | "--user" | "-c" | "--chuid" => {
                let (user, group) = split_user(&value()?);
                unit.user = user;
                unit.group = group.or(unit.group.take());
            }
            "-g" | "--group" => unit.group = Some(value()?),
            "-d" | "--chdir" => unit.working_dir = Some(value()?),
            "-e" | "--env" => {
                let pair = value()?;
                let (k, v) = pair.split_once('=').ok_or("has a malformed --env")?;
                unit.env.insert(k.into(), v.into());
            }
            // About tracking or logging the process, which apollo does.
            "-b" | "--background" | "-m" | "--make-pidfile" | "-q" | "--quiet" | "-v"
            | "--verbose" => {}
            "-p" | "--pidfile" | "-w" | "--wait" | "-1" | "--stdout" | "-2" | "--stderr"
            | "-R" | "--retry" | "-D" | "--respawn-delay" | "--respawn-max"
            | "--respawn-period" => {
                value()?;
            }
            // Could take a value or change privileges; don't guess.
            other => return Err(format!("passes '{other}' to its daemon launcher")),
        }
    }
    Ok(())
}

impl Script {
    /// A variable's value, "" if unset.
    fn get(&self, var: &str) -> Result<String, String> {
        match self.vars.get(var) {
            Some(Ok(v)) => Ok(v.clone()),
            Some(Err(why)) => Err(format!("can't work out '{var}': {why}")),
            None => Ok(String::new()),
        }
    }

    /// A variable that OpenRC passes through `eval`: split like a command.
    fn words(&self, var: &str) -> Result<Vec<String>, String> {
        let value = self.get(var)?;
        let (words, _) =
            lex(&value, &self.vars, true).map_err(|e| format!("can't work out '{var}': {e}"))?;
        Ok(words)
    }

    fn read(&mut self, text: &str) {
        let mut depth = 0usize; // inside if/case/for/while
        let mut rest = text;
        while !rest.is_empty() {
            let line_len = rest.find('\n').map_or(rest.len(), |i| i + 1);
            let line = rest[..line_len].trim();
            let next = &rest[line_len..];

            if let Some((name, after_brace)) = function_start(rest) {
                let (body, remaining) = function_body(after_brace);
                self.functions.insert(name.into(), body.into());
                rest = remaining;
                continue;
            }

            let first = line.split([' ', '\t', ';']).next().unwrap_or("");
            let last = line.rsplit([' ', '\t', ';']).find(|w| !w.is_empty());
            match first {
                "if" | "case" | "for" | "while" | "until" => {
                    self.taint(line);
                    if !matches!(last, Some("fi" | "esac" | "done")) {
                        depth += 1;
                    }
                    rest = next;
                    continue;
                }
                "fi" | "esac" | "done" => {
                    depth = depth.saturating_sub(1);
                    rest = next;
                    continue;
                }
                "." | "source" => self.sources = Some(line.into()),
                _ => {}
            }
            if depth > 0 {
                self.taint(line);
                rest = next;
                continue;
            }

            // `: ${VAR:=default}`
            if let Some(expr) = line.strip_prefix(": ") {
                let expr = expr.trim().trim_matches('"');
                let inner = expr.strip_prefix("${").and_then(|e| e.strip_suffix('}'));
                if let Some((var, default)) = inner.and_then(|i| i.split_once(":=")) {
                    if !matches!(self.vars.get(var), Some(v) if v.as_deref() != Ok("")) {
                        let value = lex(default, &self.vars, false).map(|(w, _)| w.concat());
                        self.vars.insert(var.into(), value);
                    }
                    rest = next;
                    continue;
                }
            }

            let indent = rest.len() - rest.trim_start_matches([' ', '\t']).len();
            let mut stmt = &rest[indent..];
            for prefix in ["export ", "readonly "] {
                stmt = stmt.strip_prefix(prefix).unwrap_or(stmt);
            }
            if let Some((var, append, value)) = assignment(stmt) {
                match lex(value, &self.vars, false) {
                    Ok((words, used)) => {
                        let tail = &value[used..];
                        let end = tail.find('\n').unwrap_or(tail.len());
                        let after = tail[..end].trim();
                        if after.is_empty() || after.starts_with(['#', ';']) {
                            let mut v = Ok(words.concat());
                            if append {
                                v = self.get(var).map(|old| old + &words.concat());
                            }
                            self.vars.insert(var.into(), v);
                            // More on the same line, e.g. `a=1; b=2`.
                            self.taint(after.trim_start_matches(|c| c != ';'));
                        } else {
                            // `VAR=x some-command` doesn't set VAR, but
                            // whatever else it does isn't known.
                            self.taint(line);
                        }
                        rest = tail.get(end + 1..).unwrap_or("");
                        continue;
                    }
                    Err(why) => {
                        self.vars.insert(var.into(), Err(why));
                    }
                }
            } else if !line.starts_with('#') {
                // e.g. `[ -n "$x" ] && command_user=y`
                self.taint(line);
            }
            rest = next;
        }
    }

    /// Marks every variable assigned somewhere in `code` as unknown.
    fn taint(&mut self, code: &str) {
        for (i, _) in code.match_indices('=') {
            let head = code[..i].trim_end_matches(['+', ':']);
            let start = head
                .rfind(|c: char| !c.is_ascii_alphanumeric() && c != '_')
                .map_or(0, |p| p + 1);
            let var = &head[start..];
            if is_identifier(var) {
                self.vars
                    .insert(var.into(), Err("it's set conditionally".into()));
            }
        }
    }
}

fn is_identifier(s: &str) -> bool {
    s.starts_with(|c: char| c.is_ascii_alphabetic() || c == '_')
        && s.chars().all(|c| c.is_ascii_alphanumeric() || c == '_')
}

/// Splits `VAR=...` or `VAR+=...` at the start of `s`.
fn assignment(s: &str) -> Option<(&str, bool, &str)> {
    let (var, value) = s.split_once('=')?;
    let (var, append) = match var.strip_suffix('+') {
        Some(v) => (v, true),
        None => (var, false),
    };
    is_identifier(var).then_some((var, append, value))
}

/// If `s` starts a function definition, returns its name and what follows
/// the opening brace.
fn function_start(s: &str) -> Option<(&str, &str)> {
    let s = s.trim_start_matches([' ', '\t']);
    let s = s.strip_prefix("function ").unwrap_or(s);
    let (name, after) = s.split_once("()")?;
    let name = name.trim_end_matches([' ', '\t']);
    let after = after.trim_start().strip_prefix('{')?;
    let valid = !name.is_empty() && !name.contains(|c: char| c.is_whitespace() || "=#\"'$".contains(c));
    valid.then_some((name, after))
}

/// Splits after a function's closing brace: on its own line, or at the end
/// of the first line for a one-liner.
fn function_body(s: &str) -> (&str, &str) {
    let first_end = s.find('\n').map_or(s.len(), |i| i + 1);
    if let Some(body) = s[..first_end].trim_end().strip_suffix('}') {
        return (body, &s[first_end..]);
    }
    let mut pos = first_end;
    for line in s[first_end..].split_inclusive('\n') {
        if line.starts_with('}') {
            return (&s[..pos], &s[pos + line.len()..]);
        }
        pos += line.len();
    }
    (s, "")
}

/// Expands shell words. With `split`, splits all of `s` the way `eval`
/// would and rejects syntax that needs a real shell; without, reads the one
/// word on the right of an assignment. Also returns how much was read.
fn lex(s: &str, vars: &Vars, split: bool) -> Result<(Vec<String>, usize), String> {
    let mut words = Vec::new();
    let mut word: Option<String> = None;
    let mut in_double = false;
    let mut i = 0;
    while let Some(c) = s[i..].chars().next() {
        let next = i + c.len_utf8();
        match c {
            '\'' if !in_double => {
                let len = s[next..].find('\'').ok_or("it has an unclosed quote")?;
                word.get_or_insert_default().push_str(&s[next..next + len]);
                i = next + len + 1;
                continue;
            }
            '"' => {
                in_double = !in_double;
                word.get_or_insert_default();
            }
            '\\' => {
                let Some(e) = s[next..].chars().next() else {
                    return Err("it ends in a backslash".into());
                };
                if e != '\n' {
                    let w = word.get_or_insert_default();
                    if in_double && !"$`\"\\".contains(e) {
                        w.push('\\');
                    }
                    w.push(e);
                }
                i = next + e.len_utf8();
                continue;
            }
            '`' => return Err("it runs a command".into()),
            '$' => {
                let (value, used) = expand(&s[next..], vars)?;
                if split && !in_double {
                    // Unquoted expansions are split again.
                    if value.contains(['*', '?', '[']) {
                        return Err("it uses a wildcard".into());
                    }
                    for (n, part) in value.split([' ', '\t', '\n']).enumerate() {
                        if n > 0 {
                            words.extend(word.take());
                        }
                        if !part.is_empty() {
                            word.get_or_insert_default().push_str(part);
                        }
                    }
                } else {
                    word.get_or_insert_default().push_str(&value);
                }
                i = next + used;
                continue;
            }
            c if in_double => word.get_or_insert_default().push(c),
            c if c.is_whitespace() => {
                if !split {
                    break;
                }
                words.extend(word.take());
            }
            ';' | '&' | '|' | '<' | '>' | '(' | ')' => {
                if !split && c == ';' {
                    break;
                }
                return Err("it uses shell syntax".into());
            }
            '#' if split && word.is_none() => return Err("it uses shell syntax".into()),
            '*' | '?' | '[' if split => return Err("it uses a wildcard".into()),
            '~' if word.is_none() => return Err("it uses a home directory shortcut".into()),
            c => word.get_or_insert_default().push(c),
        }
        i = next;
    }
    if in_double {
        return Err("it has an unclosed quote".into());
    }
    words.extend(word);
    Ok((words, i))
}

/// Expands the variable reference following a `$`, returning its value and
/// how much of `s` it took up.
fn expand(s: &str, vars: &Vars) -> Result<(String, usize), String> {
    let lookup = |var: &str| match vars.get(var) {
        Some(Ok(v)) => Ok(v.clone()),
        Some(Err(why)) => Err(format!("it uses ${var}, and {why}")),
        None => Ok(String::new()),
    };
    let ident_len = |s: &str| {
        s.find(|c: char| !c.is_ascii_alphanumeric() && c != '_')
            .unwrap_or(s.len())
    };
    let Some(inner) = s.strip_prefix('{') else {
        let len = ident_len(s);
        if !is_identifier(&s[..len]) {
            return Err("it runs a command or uses special shell syntax".into());
        }
        return Ok((lookup(&s[..len])?, len));
    };

    let len = ident_len(inner);
    let var = &inner[..len];
    let mut depth = 1;
    let close = inner
        .char_indices()
        .find(|&(_, c)| {
            depth += match c {
                '{' => 1,
                '}' => -1,
                _ => 0,
            };
            depth == 0
        })
        .ok_or("it has an unclosed ${")?
        .0;
    let op = &inner[len..close];
    let word = |w: &str| {
        // Quotes keep spaces in the default together.
        lex(&format!("\"{}\"", w.trim_matches('"')), vars, false).map(|(w, _)| w.concat())
    };
    let value = if !is_identifier(var) {
        return Err("it uses special shell syntax".into());
    } else if op.is_empty() {
        lookup(var)?
    } else if let Some(w) = op.strip_prefix(":-") {
        match lookup(var)? {
            v if v.is_empty() => word(w)?,
            v => v,
        }
    } else if let Some(w) = op.strip_prefix(":+") {
        match lookup(var)? {
            v if v.is_empty() => v,
            _ => word(w)?,
        }
    } else if let Some(w) = op.strip_prefix('-') {
        match vars.contains_key(var) {
            true => lookup(var)?,
            false => word(w)?,
        }
    } else {
        return Err("it uses special shell syntax".into());
    };
    Ok((value, close + 2))
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::common::testing::*;

    /// Converts one script, optionally with a conf.d file.
    fn one(script: &str, conf: &str) -> Result<Unit, String> {
        let t = TempDir::new();
        let path = t.file("init.d/svc", &format!("#!/sbin/openrc-run\n{script}"));
        t.file("conf.d/svc", conf);
        convert_one("svc", &path, &t.path().join("conf.d"), &mut HashMap::new())
    }

    #[test]
    fn typical_script() {
        let u = one(
            r#"
# Copyright
extra_started_commands="reload"
: ${SVC_DIR:=/var/lib/svc}
cfgfile=${SVC_CONF:-"/etc/svc/${RC_SVCNAME}.conf"}
command="/usr/bin/svc"
command_args="--config \"${cfgfile}\" \
	--dir $SVC_DIR ${SVC_OPTS}"
command_background=yes
command_user="svc:daemon"
directory="/var/lib/svc"
pidfile="/run/${RC_SVCNAME}.pid"

depend() {
	need net
	use dns logger # comment
	before nginx
	after firewall -foo
}

start_pre() {
	checkpath --directory --owner $command_user /run/svc
	command_user=root
}
"#,
            "SVC_OPTS=\"-v --name 'a b'\"\nSVC_CONF=\"/etc/my conf\"\n",
        )
        .unwrap();
        assert_eq!(
            u.exec,
            [
                "/usr/bin/svc", "--config", "/etc/my conf", "--dir", "/var/lib/svc", "-v",
                "--name", "a b"
            ]
        );
        assert_eq!((u.user.as_deref(), u.group.as_deref()), (Some("svc"), Some("daemon")));
        assert_eq!(u.working_dir.as_deref(), Some("/var/lib/svc"));
        assert_eq!(u.after, ["net", "dns", "logger", "firewall"]);
        assert_eq!(u.before, ["nginx"]);
        assert_eq!(u.restart, Restart::No);
        assert!(u.notes.iter().any(|n| n.contains("start_pre")));
    }

    #[test]
    fn supervised_and_launcher_options() {
        let u = one(
            "supervisor=supervise-daemon\ncommand=/bin/a\ncommand_args_foreground=\"-F\"\n\
             supervise_daemon_args=\"--user web:www -e K=V --chdir=/srv\"\n",
            "",
        )
        .unwrap();
        assert_eq!(u.exec, ["/bin/a", "-F"]);
        assert_eq!(u.restart, Restart::Always);
        assert_eq!((u.user.as_deref(), u.group.as_deref()), (Some("web"), Some("www")));
        assert_eq!(u.env["K"], "V");
        assert_eq!(u.working_dir.as_deref(), Some("/srv"));
    }

    /// Anything unclear has to be skipped. Above all, a service must never
    /// end up as root because its user couldn't be worked out.
    #[test]
    fn unclear_scripts_are_skipped() {
        let cmd = "command=/bin/a\n";
        for (script, expect) in [
            ("command=/bin/a\nstart() {\n\tfoo\n}\n", "start()"),
            ("name=x\n", "no command"),
            ("command=$(which a)\n", "command"),
            ("command=/bin/a\ncommand_args='a | b'\n", "shell syntax"),
            ("command=/bin/a\ncommand_user=`id -un`\n", "command_user"),
            ("command=/bin/a\nif foo; then\n\tcommand_user=x\nfi\n", "command_user"),
            ("command=/bin/a\nif foo; then command_user=x; fi\n", "command_user"),
            ("command=/bin/a\nfoo && command_user=x\n", "command_user"),
            ("command=/bin/a\nx=1; command_user=x\n", "command_user"),
            ("command=/bin/a\nchroot=/jail\n", "chroot"),
            ("command=/bin/a\n. /etc/other\n", "another file"),
            ("command=/bin/a\nstart_stop_daemon_args='--chroot /x'\n", "--chroot"),
        ] {
            let err = one(script, "").expect_err(script);
            assert!(err.contains(expect), "{script:?} gave {err:?}");
        }
        assert!(one(cmd, "command_user=${X##*/}\n").is_err());
        assert_eq!(one(cmd, "command_user=web\n").unwrap().user.as_deref(), Some("web"));
    }

    #[test]
    fn provided_names_become_aliases() {
        let t = TempDir::new();
        let sh = "#!/sbin/openrc-run\n";
        t.file("default/dhcpcd", &format!("{sh}command=/sbin/dhcpcd\ndepend() {{ provide net; }}\n"));
        t.file("default/local", "#!/bin/sh\n");
        let i = convert(&t.path().join("default"), t.path(), None).unwrap();
        assert_eq!(i.aliases["net"], ["dhcpcd"]);
        assert!(skip_reason(&i, "local").contains("openrc-run"));
    }
}
