//! `apollod --check`: finds problems with unit files before a boot does.

use crate::config::{self, UnitConfig};
use crate::mounts::DEFAULT_PATH;
use crate::supervisor::Identity;
use std::collections::VecDeque;
use std::ffi::OsString;
use std::os::unix::fs::PermissionsExt;
use std::path::{Component, Path, PathBuf};

/// Prints one `problem: <unit>: <why>` line per unit that wouldn't start.
/// Returns the exit code described on `Args::check`.
pub fn run(config_dir: &Path) -> i32 {
    let units = match config::load_units(config_dir)
        .and_then(|u| config::resolve_start_order(&u).map(|_| u))
    {
        Ok(u) => u,
        Err(e) => {
            println!("error: apollod can't boot with these units: {e:#}");
            return 1;
        }
    };
    let mut bad = 0;
    for u in &units {
        if let Err(why) = check_unit(u) {
            println!("problem: {}: {why}", u.name);
            bad += 1;
        }
    }
    println!("{} unit(s) checked, {bad} with problems", units.len());
    if bad == 0 {
        0
    } else {
        2
    }
}

fn check_unit(u: &UnitConfig) -> Result<(), String> {
    Identity::resolve(u).map_err(|e| format!("{e:#}"))?;
    if let Some(dir) = &u.working_dir {
        if !dir.is_dir() {
            return Err(format!("working directory {} doesn't exist", dir.display()));
        }
        check_survives_boot(dir)?;
    }
    let prog = u.exec.first().ok_or("`exec` is empty")?;
    if prog.contains('/') {
        let path = u.working_dir.as_deref().unwrap_or(Path::new("/")).join(prog);
        if !is_executable(&path) {
            return Err(format!("{prog} doesn't exist or isn't executable"));
        }
        check_survives_boot(&path)
    } else {
        let search = u.env.get("PATH").map_or(DEFAULT_PATH, String::as_str);
        if search.split(':').any(|d| is_executable(&Path::new(d).join(prog))) {
            Ok(())
        } else {
            Err(format!("no program called {prog} in {search}"))
        }
    }
}

fn is_executable(path: &Path) -> bool {
    std::fs::metadata(path).is_ok_and(|m| m.is_file() && m.permissions().mode() & 0o111 != 0)
}

/// `/run` starts out empty on every boot, so something reached through it,
/// even by a symlink along the way, exists now but won't then.
fn check_survives_boot(path: &Path) -> Result<(), String> {
    let split = |p: &Path| -> VecDeque<OsString> {
        p.components()
            .filter(|c| !matches!(c, Component::RootDir | Component::CurDir))
            .map(|c| c.as_os_str().to_owned())
            .collect()
    };
    let mut todo = split(path);
    let mut at = PathBuf::from("/");
    let mut links = 0;
    while let Some(part) = todo.pop_front() {
        if part == ".." {
            at.pop();
            continue;
        }
        at.push(&part);
        if at == Path::new("/run") {
            return Err(format!(
                "{} goes through /run, which is emptied at every boot",
                path.display()
            ));
        }
        if let Ok(target) = std::fs::read_link(&at) {
            links += 1;
            if links > 40 {
                break; // a loop; opening it fails anyway
            }
            at.pop();
            if target.is_absolute() {
                at = PathBuf::from("/");
            }
            let mut rest = split(&target);
            rest.append(&mut todo);
            todo = rest;
        }
    }
    Ok(())
}

#[cfg(test)]
mod tests {
    use super::*;

    fn check(toml: &str) -> Result<(), String> {
        check_unit(&toml::from_str(&format!("name = 'x'\n{toml}")).unwrap())
    }

    #[test]
    fn finds_units_that_would_not_start() {
        assert_eq!(check("exec = ['/bin/sh']"), Ok(()));
        assert_eq!(check("exec = ['sh']\nuser = 'root'"), Ok(()));
        for bad in [
            "exec = []",
            "exec = ['/nonexistent']",
            "exec = ['nonexistent']",
            "exec = ['/etc/passwd']",
            "exec = ['/bin/sh']\nuser = 'no-such-user'",
            "exec = ['/bin/sh']\nworking-dir = '/nonexistent'",
        ] {
            assert!(check(bad).is_err(), "{bad}");
        }
    }

    #[test]
    fn follows_symlinks_into_run() {
        let link = std::env::temp_dir().join(format!("apollod-check-{}", std::process::id()));
        std::os::unix::fs::symlink("/run/runit", &link).unwrap();
        let through = check_survives_boot(&link.join("sshd/run"));
        std::fs::remove_file(&link).unwrap();
        assert!(through.unwrap_err().contains("/run"));
        assert_eq!(check_survives_boot(Path::new("/bin/../bin/sh")), Ok(()));
    }
}
