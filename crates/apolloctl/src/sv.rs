//! A stand-in for runit's `sv`, used when apolloctl is run by that name.
//!
//! runit `run` scripts call `sv` to wait for each other, typically
//! `sv check dbus || exit 1` as their first line. The real one only talks
//! to runit, so under apollo it always fails and the service with it.
//! apollod puts this one first in its units' `PATH`.

use crate::request;
use apollo_proto::{Request, Response, UnitInfo, UnitState};
use std::path::Path;
use std::process::{Command, Stdio};
use std::thread;
use std::time::{Duration, Instant};

const USAGE: &str = "usage: sv [-v] [-w seconds] <command> <service>...
commands under apollo: status, check, up, start, down, stop, restart";

/// sv's own exit codes: the number of services that failed (at most 99),
/// or 100 for a usage error.
pub fn run(args: impl Iterator<Item = String>, socket: &Path) -> i32 {
    let mut wait = Duration::from_secs(7);
    let mut always_wait = false;
    let mut args = args.peekable();
    while let Some(flag) = args.next_if(|a| a.starts_with('-')) {
        let seconds = match flag.as_str() {
            "-v" => {
                always_wait = true;
                continue;
            }
            "-w" => args.next(),
            f => f.strip_prefix("-w").map(String::from),
        };
        let Some(s) = seconds.and_then(|s| s.parse().ok()) else {
            eprintln!("{USAGE}");
            return 100;
        };
        wait = Duration::from_secs(s);
        always_wait = true;
    }
    let command = args.next().unwrap_or_default();
    let services: Vec<String> = args.collect();
    // The long names wait for the result, the runsv-style ones don't.
    let (action, waits) = match command.as_str() {
        "s" | "status" => (Action::Status, false),
        "c" | "check" => (Action::Check, true),
        "u" | "up" | "o" | "once" => (Action::Start, always_wait),
        "start" => (Action::Start, true),
        "d" | "down" => (Action::Stop, always_wait),
        "stop" | "force-stop" | "shutdown" | "force-shutdown" => (Action::Stop, true),
        "restart" | "force-restart" => (Action::Restart, true),
        _ => {
            eprintln!("{USAGE}");
            return 100;
        }
    };
    if services.is_empty() {
        eprintln!("{USAGE}");
        return 100;
    }

    let deadline = Instant::now() + wait;
    let mut failed = 0;
    for service in &services {
        // Can be a path to the service directory.
        let name = service.trim_end_matches('/').rsplit('/').next().unwrap_or("");
        match act(name, action, waits, deadline, socket) {
            Ok(u) => println!("{}", describe(&u)),
            Err(why) => {
                println!("fail: {name}: {why}");
                failed += 1;
            }
        }
    }
    failed.min(99)
}

#[derive(Clone, Copy, PartialEq)]
enum Action {
    Status,
    Check,
    Start,
    Stop,
    Restart,
}

fn act(
    name: &str,
    action: Action,
    waits: bool,
    deadline: Instant,
    socket: &Path,
) -> Result<UnitInfo, String> {
    let unit = || Request::Status { name: name.into() };
    // Units can be running before apollod has opened its socket.
    let before = loop {
        match status(socket, unit()) {
            Err(Failure::NoAnswer(_)) if waits && Instant::now() < deadline => pause(),
            other => break other.map_err(Failure::message)?,
        }
    };
    let req = match action {
        Action::Status | Action::Check => None,
        Action::Start => Some(Request::Start { name: name.into() }),
        Action::Stop if before.pid.is_none() => None,
        Action::Stop => Some(Request::Stop { name: name.into() }),
        Action::Restart => Some(Request::Restart { name: name.into() }),
    };
    if let Some(req) = req {
        match request(socket, &req) {
            Ok(Response::Error(e)) => return Err(e),
            Ok(_) => {}
            Err(e) => return Err(format!("{e:#}")),
        }
    }
    loop {
        let u = status(socket, unit()).map_err(Failure::message)?;
        let done = match action {
            Action::Status => true,
            Action::Stop => u.pid.is_none(),
            Action::Restart if u.pid == before.pid => false,
            Action::Check | Action::Start | Action::Restart => {
                u.state == UnitState::Running && available(&u, deadline)
            }
        };
        if done || !waits {
            return Ok(u);
        }
        if Instant::now() >= deadline {
            return Err(format!("timed out ({})", u.state));
        }
        pause();
    }
}

fn pause() {
    thread::sleep(Duration::from_millis(100));
}

/// Runs the service's own `check` script, if it has one, which tells
/// whether it's ready and not just started.
fn available(u: &UnitInfo, deadline: Instant) -> bool {
    let Some(dir) = &u.working_dir else { return true };
    if !dir.join("check").is_file() {
        return true;
    }
    let child = Command::new("./check")
        .current_dir(dir)
        .stdin(Stdio::null())
        .spawn();
    let Ok(mut child) = child else { return false };
    loop {
        match child.try_wait() {
            Ok(Some(status)) => return status.success(),
            Ok(None) if Instant::now() < deadline => thread::sleep(Duration::from_millis(20)),
            _ => {
                let _ = child.kill();
                let _ = child.wait();
                return false;
            }
        }
    }
}

enum Failure {
    NoAnswer(String),
    Refused(String),
}

impl Failure {
    fn message(self) -> String {
        match self {
            Failure::NoAnswer(m) | Failure::Refused(m) => m,
        }
    }
}

fn status(socket: &Path, req: Request) -> Result<UnitInfo, Failure> {
    match request(socket, &req) {
        Ok(Response::Unit(u)) => Ok(u),
        Ok(Response::Error(e)) => Err(Failure::Refused(e)),
        Ok(_) => Err(Failure::Refused("unexpected reply from apollod".into())),
        Err(e) => Err(Failure::NoAnswer(format!("{e:#}"))),
    }
}

fn describe(u: &UnitInfo) -> String {
    match u.pid {
        Some(pid) => format!("run: {}: (pid {pid})", u.name),
        None => format!("down: {}: ({})", u.name, u.state),
    }
}
