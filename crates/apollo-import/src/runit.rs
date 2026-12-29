//! Converts runit service directories into apollo unit files.
//!
//! A runit service is a directory holding at least an executable `run`
//! script (the standard layout under e.g. Void Linux's `/etc/sv/`) —
//! `runsv` execs that script directly and restarts it whenever it exits.
//! Since the script already has its own shebang and already does whatever
//! privilege-dropping/env-loading/redirection it needs internally (via
//! `chpst`, `envdir`, `setuidgid`, ...), the generated unit just execs the
//! same script directly, the same way `runsv` does — nothing about that
//! internal logic needs to be understood or reimplemented here.

use crate::common::{absolute, executable, persistent_dir, sorted_entries, Import, Restart, Unit};
use anyhow::Result;
use std::path::Path;

/// Converts every service directory directly under `src`. `src` should be
/// the real, final location of the service directories — the generated units
/// point straight at each one's `run` script there; nothing is copied.
///
/// A service with a `down` file is skipped by default rather than
/// converted — see [`convert_one`] for why — unless `include_down` is set.
pub fn convert(src: &Path, include_down: bool) -> Result<Import> {
    let mut import = Import::default();
    let entries = sorted_entries(&persistent_dir(src)?)?;

    // Computed up front, by name only (not whether each one actually gets
    // imported — a `down` file or a missing `run` script could still drop
    // it) — see the `coldplug_afters` parameter on `convert_one` for why
    // every *other* unit needs to know these names before any of them are
    // written, regardless of where alphabetical sorting puts the udev
    // daemon itself relative to them.
    let coldplug_afters: Vec<String> = entries
        .iter()
        .filter_map(|e| e.file_name().into_string().ok())
        .filter(|n| looks_like_udev_daemon(n))
        .map(|n| format!("{n}-coldplug"))
        .collect();

    for entry in entries {
        let path = entry.path();
        if !path.is_dir() {
            continue;
        }
        let Ok(name) = entry.file_name().into_string() else {
            import.skip(path.display().to_string(), "non-UTF-8 directory name");
            continue;
        };

        // The udev daemon itself must not wait on its own coldplug (that's
        // already `after = [udevd]` the other way around, in
        // `write_coldplug_unit` — this would be a cycle) — and there's
        // nothing to add anyway if no udev daemon was found at all.
        // Nor do login prompts: they don't need it, and are what's left to
        // log in with if it hangs.
        let extra_after: &[String] = if coldplug_afters.is_empty()
            || looks_like_udev_daemon(&name)
            || name.contains("getty")
        {
            &[]
        } else {
            &coldplug_afters
        };

        import.add(&name, convert_one(&path, &name, include_down, extra_after));
    }

    // runit itself has no service directory for udev coldplug (`udevadm
    // trigger --action=add && udevadm settle`) — real runit-based distros
    // run it directly from their stage-1 boot script, before runsvdir
    // ever starts a single service, so there's nothing under `src` for
    // this scan to find and convert. Skipping it isn't just cosmetic:
    // without it, PCI/USB devices never get their driver modules loaded
    // via udev's own uevent-triggered `modprobe`, so e.g. a network
    // card's kernel driver may never initialize at all — no interface,
    // not even under the wrong name. Generate the same companion unit
    // `examples/network/udev-trigger.toml` exists for, automatically,
    // whenever something that looks like the udev daemon itself made it
    // into this import.
    let coldplug: Vec<Unit> = import
        .units
        .iter()
        .filter(|u| looks_like_udev_daemon(&u.name))
        .map(|u| coldplug_unit(&u.name))
        .collect();
    import.units.extend(coldplug);

    Ok(import)
}

/// Heuristic: does this imported service name look like the udev/eudev
/// daemon itself, as opposed to some other unrelated service? Void's own
/// package names its service `udevd`; matched loosely (case-insensitive
/// substring) rather than exactly in case another distro's naming
/// differs slightly.
fn looks_like_udev_daemon(name: &str) -> bool {
    let lower = name.to_ascii_lowercase();
    lower == "udevd" || lower.contains("udev")
}

/// The `<udev_name>-coldplug` companion unit — see the comment in
/// [`convert`] for why this exists.
fn coldplug_unit(udev_name: &str) -> Unit {
    Unit {
        name: format!("{udev_name}-coldplug"),
        origin: format!("nothing: generated alongside the imported '{udev_name}' service"),
        // The sleep is a real wart, not a style choice: apollod has no
        // readiness/notify protocol (unlike systemd's Type=notify for
        // udevd), so `after` only orders start, not "actually listening".
        exec: ["/bin/sh", "-c", "sleep 1 && udevadm trigger --action=add && udevadm settle"]
            .map(String::from)
            .to_vec(),
        oneshot: true,
        after: vec![udev_name.into()],
        notes: vec![
            "runit performs udev coldplug from its own stage-1 boot script, not as a \
             service, so there was nothing to convert; without it, drivers that rely on \
             udev's uevent-triggered modprobe (e.g. a NIC's) may never get loaded"
                .into(),
        ],
        ..Unit::default()
    }
}

/// Converts one service, or returns the reason it was skipped.
///
/// `extra_after` is the `<udev_name>-coldplug` unit name(s) (see
/// `convert`) this unit should be ordered after, if any were found in this
/// import — real-world finding: a service that scans for network
/// interfaces once at startup (e.g. `dhcpcd`) and gives up if none exist
/// yet doesn't reliably notice one appearing later, even with its own udev
/// hotplug monitor active, if it started before coldplug ran. Since
/// there's no general way to tell which imported services care about
/// hardware being present and which don't, every unit gets this ordering
/// whenever a udev daemon was found in the same import — a unit that
/// doesn't care just starts ~1s later than it otherwise would.
fn convert_one(
    path: &Path,
    name: &str,
    include_down: bool,
    extra_after: &[String],
) -> Result<Unit, String> {
    let run = executable(&path.join("run"))?;

    // A `down` file means this service starts disabled under runit —
    // often because it's one of several mutually-exclusive alternatives
    // for the same role (e.g. several agetty variants for consoles that
    // may or may not exist on a given machine, or one of two competing
    // time-sync daemons), left for `sv up` or a hardware-detection script
    // to enable selectively. apollo has no "loaded but not started"
    // state, so converting one of these means it auto-starts immediately
    // and, if it's not actually applicable to this machine, crash-loops
    // (found on a real boot: over a dozen agetty variants for
    // nonexistent consoles, plus a duplicate time daemon, all fighting
    // for the same lock file). Skipped by default for that reason;
    // --include-down opts back into converting it anyway.
    let has_down = path.join("down").exists();
    if has_down && !include_down {
        return Err(
            "has a 'down' file (starts disabled under runit, likely one of several \
             alternatives — see --include-down) — not imported"
                .into(),
        );
    }

    let mut note_bits = Vec::new();
    if has_down {
        note_bits.push(
            "had a 'down' file (started disabled under runit) — apollo has no equivalent \
             yet, so this unit WILL auto-start; converted anyway because of --include-down"
                .to_string(),
        );
    }
    if path.join("log").is_dir() {
        note_bits.push(
            "had a 'log/' service — runit piped its output there (typically through \
             svlogd, for rotation); apollo has no equivalent log-service concept, so \
             this isn't migrated. The main service's own output is still captured, \
             just via apollod's own /var/log/apollo/<name>.log instead"
                .to_string(),
        );
    }
    if path.join("finish").exists() {
        note_bits.push(
            "had a 'finish' script — runit ran this on exit for cleanup; apollo has no \
             equivalent hook, it was not migrated"
                .to_string(),
        );
    }
    if !extra_after.is_empty() {
        note_bits.push(format!(
            "ordered after {} — a udev daemon was part of this import, and a service \
             that only scans for network/hardware interfaces once at startup won't \
             reliably notice one appearing later (found on a real boot: dhcpcd started \
             before coldplug created its interface, logged 'no interfaces have a \
             carrier', and never tried again)",
            extra_after.join(", ")
        ));
    }
    Ok(Unit {
        name: name.into(),
        origin: format!("the runit service {}", path.display()),
        // Exec the run script directly (no `sh -c` wrapper) — same as runsv
        // itself does, relying on the script's own shebang line.
        exec: vec![run],
        // runsv restarts a service's run script whenever it exits, forever,
        // by default — runit has no native one-shot concept to map to
        // apollo's "no"/"on-failure", so "always" is the faithful default
        // here; edit by hand afterward for any service that's actually
        // meant to run once.
        restart: Restart::Always,
        // runsv always chdirs into the service's own directory before
        // running it, so `run` scripts routinely reference sibling files
        // (`./env`, `./auto`, ...) by relative path — matching that here is
        // what makes those keep working under apollo instead of failing to
        // find them against apollod's own cwd.
        working_dir: Some(absolute(path)?),
        after: extra_after.to_vec(),
        notes: note_bits,
        ..Unit::default()
    })
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::common::testing::*;

    /// Void's layout: /var/service -> /run/... -> /etc/runit/runsvdir/...
    #[test]
    fn units_do_not_depend_on_the_enabled_symlink() {
        let t = TempDir::new();
        t.file("etc/default/sshd/run", "#!/bin/sh\n");
        let link = t.path().join("service");
        std::os::unix::fs::symlink(t.path().join("etc/default"), &link).unwrap();
        let i = convert(&link, false).unwrap();
        std::fs::remove_file(&link).unwrap();
        assert!(Path::new(&unit(&i, "sshd").exec[0]).exists());
        assert!(convert(Path::new("/dev"), false).is_err());
    }

    #[test]
    fn converts_services_and_adds_coldplug() {
        let t = TempDir::new();
        t.file("udevd/run", "#!/bin/sh\n");
        t.file("dhcpcd/run", "#!/bin/sh\n");
        t.file("agetty-ttyS9/run", "#!/bin/sh\n");
        t.file("agetty-ttyS9/down", "");
        t.file("empty/finish", "");
        let i = convert(t.path(), false).unwrap();
        assert_eq!(unit(&i, "dhcpcd").after, ["udevd-coldplug"]);
        assert!(unit(&i, "udevd").after.is_empty());
        assert_eq!(unit(&i, "udevd-coldplug").after, ["udevd"]);
        assert!(unit(&i, "udevd-coldplug").oneshot);
        assert!(unit(&i, "dhcpcd").exec[0].ends_with("/dhcpcd/run"));
        assert!(skip_reason(&i, "agetty-ttyS9").contains("down"));
        assert!(skip_reason(&i, "empty").contains("run"));
    }
}
