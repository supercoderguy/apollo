//! The control socket: one `apolloctl` connection in, one request read, one
//! response written, connection closed. Simple request/response, no
//! persistent sessions.

use crate::supervisor::Event;
use anyhow::Context;
use apollo_proto::Request;
use nix::sys::socket::{getsockopt, sockopt::PeerCredentials};
use std::io::ErrorKind;
use std::os::unix::fs::{DirBuilderExt, FileTypeExt, PermissionsExt};
use std::os::unix::net::{UnixListener, UnixStream};
use std::path::Path;
use std::sync::mpsc;
use std::thread;
use std::time::Duration;

/// How long a client may take to send its request or read the response, so
/// a stuck one can't hold its thread forever.
const CLIENT_TIMEOUT: Duration = Duration::from_secs(5);

pub fn serve(socket_path: &Path, events_tx: mpsc::Sender<Event>) -> anyhow::Result<()> {
    match std::fs::symlink_metadata(socket_path) {
        Ok(m) if m.file_type().is_socket() => std::fs::remove_file(socket_path)
            .with_context(|| format!("removing stale socket {}", socket_path.display()))?,
        // A mistyped --socket shouldn't delete whatever is there.
        Ok(_) => anyhow::bail!("{} exists and isn't a socket", socket_path.display()),
        Err(e) if e.kind() == ErrorKind::NotFound => {}
        Err(e) => {
            return Err(e).with_context(|| format!("checking {}", socket_path.display()));
        }
    }
    if let Some(parent) = socket_path.parent() {
        std::fs::DirBuilder::new()
            .recursive(true)
            .mode(0o700)
            .create(parent)
            .with_context(|| format!("creating directory {}", parent.display()))?;
    }

    let listener = UnixListener::bind(socket_path)
        .with_context(|| format!("binding control socket {}", socket_path.display()))?;

    // Without restricting the socket's own permissions,
    // any local user could connect and control apollod. `UnixListener::bind`
    // creates it with umask-derived (typically world-connectable)
    // permissions, so lock it down to owner-only right after binding.
    // `handle_conn` checks who's connecting too, which also covers the
    // moment before this takes effect.
    std::fs::set_permissions(socket_path, std::fs::Permissions::from_mode(0o600))
        .with_context(|| format!("restricting permissions on {}", socket_path.display()))?;

    eprintln!("apollod: listening on {}", socket_path.display());

    for stream in listener.incoming() {
        let stream = match stream {
            Ok(s) => s,
            Err(e) => {
                eprintln!("apollod: accept error: {e}");
                // Likely out of file descriptors; don't spin on it.
                thread::sleep(Duration::from_millis(100));
                continue;
            }
        };
        let tx = events_tx.clone();
        thread::spawn(move || {
            if let Err(e) = handle_conn(stream, tx) {
                eprintln!("apollod: connection error: {e:#}");
            }
        });
    }
    Ok(())
}

fn handle_conn(mut stream: UnixStream, events_tx: mpsc::Sender<Event>) -> anyhow::Result<()> {
    // Requests are carried out unconditionally from here on.
    let peer = getsockopt(&stream, PeerCredentials).context("identifying client")?;
    if peer.uid() != 0 && peer.uid() != nix::unistd::geteuid().as_raw() {
        anyhow::bail!("refused a client running as uid {}", peer.uid());
    }
    stream.set_read_timeout(Some(CLIENT_TIMEOUT))?;
    stream.set_write_timeout(Some(CLIENT_TIMEOUT))?;

    let req: Request = apollo_proto::read_message(&mut stream).context("reading request")?;

    let (resp_tx, resp_rx) = mpsc::channel();
    events_tx
        .send(Event::Command { req, resp_tx })
        .map_err(|_| anyhow::anyhow!("supervisor loop is no longer running"))?;
    let resp = resp_rx
        .recv()
        .map_err(|_| anyhow::anyhow!("supervisor loop dropped the response channel"))?;

    apollo_proto::write_message(&mut stream, &resp).context("writing response")?;
    Ok(())
}
