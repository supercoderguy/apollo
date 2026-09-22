//! Shared between apollo-import's source-specific converters (`runit.rs`,
//! `systemd.rs`): the summary type each one returns, TOML string escaping
//! for the generated unit files, and clearing out a destination directory
//! before a fresh import.

use anyhow::{Context, Result};
use std::fs;
use std::path::Path;

pub struct Summary {
    /// Names of services successfully converted.
    pub imported: Vec<String>,
    /// (name, reason) for services that couldn't be converted at all.
    pub skipped: Vec<(String, String)>,
    /// (name, note) for services converted but with something source-side
    /// that has no apollo equivalent yet — worth the user's attention.
    pub notes: Vec<(String, String)>,
    /// Paths of pre-existing `*.toml` files removed from `dest` up front
    /// because `clean` was set.
    pub cleaned: Vec<String>,
}

impl Summary {
    pub fn new() -> Self {
        Self {
            imported: Vec::new(),
            skipped: Vec::new(),
            notes: Vec::new(),
            cleaned: Vec::new(),
        }
    }
}

/// Removes every existing `*.toml` file directly under `dest`, recording
/// each one on `summary.cleaned`. See the `--clean` flag on each
/// subcommand for why: without this, a service dropped from a re-import
/// (e.g. now correctly skipped) leaves its old generated unit behind,
/// still there and still auto-starting.
pub fn clean_dest(dest: &Path, summary: &mut Summary) -> Result<()> {
    let mut existing: Vec<_> = fs::read_dir(dest)
        .with_context(|| format!("reading destination directory {}", dest.display()))?
        .collect::<std::io::Result<_>>()
        .with_context(|| format!("reading entries of {}", dest.display()))?;
    existing.sort_by_key(|e| e.file_name());
    for entry in existing {
        let path = entry.path();
        if path.extension().and_then(|e| e.to_str()) == Some("toml") {
            fs::remove_file(&path).with_context(|| format!("removing {}", path.display()))?;
            summary.cleaned.push(path.display().to_string());
        }
    }
    Ok(())
}

/// Minimal TOML basic-string escaping — good enough for filesystem paths,
/// service names, and command arguments, not a general-purpose TOML
/// writer.
pub fn toml_string(s: &str) -> String {
    let mut out = String::with_capacity(s.len() + 2);
    out.push('"');
    for c in s.chars() {
        match c {
            '\\' => out.push_str("\\\\"),
            '"' => out.push_str("\\\""),
            _ => out.push(c),
        }
    }
    out.push('"');
    out
}
