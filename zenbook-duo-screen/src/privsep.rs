//! udev rules run as root with no GNOME session bus of their own, but
//! `org.gnome.Mutter.DisplayConfig` only lives on the logged-in user's
//! session bus. This module finds that user and re-executes the current
//! binary as them, pointed at their session bus.

use std::os::unix::fs::MetadataExt;
use std::process::Command;

use anyhow::{Context, Result};
use nix::unistd::{Uid, User};

pub struct SessionUser {
    pub username: String,
    pub runtime_dir: String,
    pub bus_address: String,
}

/// Finds the desktop user with an active session bus by scanning
/// `/run/user/<uid>/bus`. The Zenbook Duo is a single-user laptop, so when
/// several users have an active session (e.g. one switched away rather than
/// logged out), the one with the most recently used bus socket is assumed
/// to be the active one.
fn find_session_user() -> Result<SessionUser> {
    let mut candidates = Vec::new();
    for entry in std::fs::read_dir("/run/user").context("reading /run/user")? {
        let entry = entry?;
        let Some(uid) = entry
            .file_name()
            .to_str()
            .and_then(|s| s.parse::<u32>().ok())
        else {
            continue;
        };
        if uid < 1000 {
            continue;
        }
        let bus_path = entry.path().join("bus");
        if let Ok(meta) = std::fs::metadata(&bus_path) {
            candidates.push((uid, bus_path, meta.mtime()));
        }
    }

    candidates.sort_by_key(|(_, _, mtime)| *mtime);
    let (uid, bus_path, _) = candidates
        .pop()
        .context("no logged-in desktop user with an active session bus was found")?;

    let user = User::from_uid(Uid::from_raw(uid))
        .context("looking up the session user's passwd entry")?
        .with_context(|| format!("no passwd entry for uid {uid}"))?;

    Ok(SessionUser {
        username: user.name,
        runtime_dir: format!("/run/user/{uid}"),
        bus_address: format!("unix:path={}", bus_path.display()),
    })
}

/// Re-executes the current binary as the desktop user found by
/// [`find_session_user`], passing `action` through unchanged, and returns
/// the child's exit code.
pub fn relaunch_as_session_user(action: &str) -> Result<i32> {
    let user = find_session_user()?;
    let exe = std::env::current_exe().context("resolving current executable path")?;

    let status = Command::new("runuser")
        .arg("--preserve-environment")
        .arg("-u")
        .arg(&user.username)
        .arg("--")
        .arg(&exe)
        .arg(action)
        .env("XDG_RUNTIME_DIR", &user.runtime_dir)
        .env("DBUS_SESSION_BUS_ADDRESS", &user.bus_address)
        .status()
        .context("spawning runuser")?;

    Ok(status.code().unwrap_or(1))
}
