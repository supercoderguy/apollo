mod common;
mod dinit;
mod openrc;
mod runit;
mod s6;
mod systemd;
mod sysvinit;

use anyhow::Result;
use clap::{Args, Parser, Subcommand};
use common::printable;
use std::path::PathBuf;

/// Converts service definitions from other init systems into apollo unit
/// files (`*.toml`) that can be dropped into an apollod config directory.
/// A one-time, offline conversion tool — doesn't talk to a running
/// apollod, doesn't need root itself (only whatever permissions reading
/// the source and writing the destination require).
#[derive(Parser, Debug)]
#[command(name = "apollo-import")]
struct Cli {
    #[command(subcommand)]
    command: Command,
}

#[derive(Args, Debug)]
struct Output {
    /// Directory to write the generated `*.toml` unit files into.
    dest: PathBuf,

    /// Overwrite a unit file that already exists at the destination.
    #[arg(long)]
    force: bool,

    /// Remove every existing `*.toml` file in `dest` before writing — use
    /// this for a full re-import so a service dropped from this run (e.g.
    /// now correctly skipped) doesn't leave its old generated unit behind,
    /// still present and still auto-starting. Removes *any* `.toml` there,
    /// not just ones this tool generated — don't point `dest` at a
    /// directory with hand-written units mixed in if using this.
    #[arg(long)]
    clean: bool,
}

#[derive(Subcommand, Debug)]
enum Command {
    /// Convert runit service directories (each holding an executable
    /// `run` script — e.g. Void Linux's `/etc/sv/`) into apollo units.
    Runit {
        /// Directory containing one subdirectory per runit service — the
        /// real, final location. The generated units point straight at
        /// each service's `run` script there; nothing is copied.
        src: PathBuf,

        #[command(flatten)]
        out: Output,

        /// Also convert services with a runit `down` file (starts
        /// disabled). Off by default: a `down` file usually marks one of
        /// several mutually-exclusive alternatives for the same role
        /// (e.g. several agetty variants for consoles that may not exist
        /// on this machine), and apollo has no "loaded but not started"
        /// state — converting one means it auto-starts immediately,
        /// which crash-loops if it isn't actually applicable here.
        #[arg(long)]
        include_down: bool,
    },

    /// Convert systemd `*.service` unit files (e.g.
    /// `/etc/systemd/system/multi-user.target.wants`) into apollo units.
    Systemd {
        /// Directory containing `*.service` files — the directory of
        /// units actually enabled for a target, not the master
        /// `/usr/lib/systemd/system` every package ships to. Entries may
        /// be symlinks (the common case for a `*.wants` directory); those
        /// are followed, nothing is copied.
        src: PathBuf,

        #[command(flatten)]
        out: Output,
    },

    /// Convert OpenRC service scripts (e.g. `/etc/runlevels/default`) into
    /// apollo units. Reads the scripts' variables without running them, and
    /// skips any that need more than that.
    Openrc {
        /// Directory of enabled services: a runlevel such as
        /// `/etc/runlevels/default`, not all of `/etc/init.d`.
        src: PathBuf,

        #[command(flatten)]
        out: Output,

        /// Directory with each service's settings.
        #[arg(long, default_value = "/etc/conf.d")]
        conf_dir: PathBuf,

        /// Also convert the `respawn` entries of this inittab, usually the
        /// login prompts: normally `/etc/inittab`.
        #[arg(long)]
        inittab: Option<PathBuf>,
    },

    /// Convert SysV init start links (e.g. `/etc/rc2.d`) into apollo units
    /// that run each init script's `start` once.
    Sysvinit {
        /// The runlevel directory this machine boots into: `/etc/rc2.d` on
        /// Debian, `/etc/rc3.d` or `/etc/rc5.d` elsewhere.
        src: PathBuf,

        #[command(flatten)]
        out: Output,

        /// Also convert the `respawn` entries of this inittab, usually the
        /// login prompts: normally `/etc/inittab`.
        #[arg(long)]
        inittab: Option<PathBuf>,
    },

    /// Convert dinit service files (e.g. `/etc/dinit.d`) into apollo units.
    Dinit {
        /// Directory containing dinit service description files.
        src: PathBuf,

        #[command(flatten)]
        out: Output,

        /// Convert only this service and everything it depends on, instead
        /// of every file in `src`. `--only boot` gives what dinit starts at
        /// boot. Can be repeated.
        #[arg(long, value_name = "SERVICE")]
        only: Vec<String>,
    },

    /// Convert s6 service directories or s6-rc source definitions into
    /// apollo units.
    S6 {
        /// Directory containing one subdirectory per service — an s6 scan
        /// directory, or an s6-rc *source* directory (not a compiled
        /// database). The generated units point straight at the scripts
        /// there; nothing is copied.
        src: PathBuf,

        #[command(flatten)]
        out: Output,

        /// Convert only this service or bundle and everything it pulls in,
        /// e.g. the bundle started at boot. Can be repeated.
        #[arg(long, value_name = "NAME")]
        only: Vec<String>,

        /// Also convert services with a `down` file (starts disabled) —
        /// see the same flag under `runit`.
        #[arg(long)]
        include_down: bool,
    },
}

fn main() -> Result<()> {
    let (import, out) = match Cli::parse().command {
        Command::Runit {
            src,
            out,
            include_down,
        } => (runit::convert(&src, include_down)?, out),
        Command::Systemd { src, out } => (systemd::convert(&src)?, out),
        Command::Openrc {
            src,
            out,
            conf_dir,
            inittab,
        } => (openrc::convert(&src, &conf_dir, inittab.as_deref())?, out),
        Command::Sysvinit { src, out, inittab } => {
            (sysvinit::convert(&src, inittab.as_deref())?, out)
        }
        Command::Dinit { src, out, only } => (dinit::convert(&src, &only)?, out),
        Command::S6 {
            src,
            out,
            only,
            include_down,
        } => (s6::convert(&src, &only, include_down)?, out),
    };
    // Nothing is written or removed until the source has been read.
    report(&common::write_units(
        import, &out.dest, out.force, out.clean,
    )?);
    Ok(())
}

fn report(summary: &common::Summary) {
    for path in &summary.cleaned {
        println!("removed (--clean): {}", printable(path));
    }
    for name in &summary.imported {
        println!("imported: {}", printable(name));
    }
    for (name, reason) in &summary.skipped {
        eprintln!("skipped {}: {}", printable(name), printable(reason));
    }
    for (name, note) in &summary.notes {
        eprintln!("note ({}): {}", printable(name), printable(note));
    }
    println!(
        "{} imported, {} skipped",
        summary.imported.len(),
        summary.skipped.len()
    );
}
