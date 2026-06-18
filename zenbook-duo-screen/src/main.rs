//! Disables the ASUS Zenbook Duo's lower (ScreenPad Plus) display through
//! GNOME's `org.gnome.Mutter.DisplayConfig` D-Bus API while the detachable
//! keyboard covers it, and re-enables it when the keyboard is removed.
//! Meant to be invoked by the udev rule in `udev/99-zenbook-duo-keyboard.rules`.

mod display_config;
mod keyboard;
mod privsep;

use std::collections::HashMap;
use std::fs::OpenOptions;
use std::time::Duration;

use anyhow::{Context, Result};
use nix::fcntl::{Flock, FlockArg};

use display_config::{
    ApplyLogicalMonitor, ApplyMonitorRef, DisplayConfigProxyBlocking, LogicalMonitorInfo,
    METHOD_TEMPORARY, MonitorInfo,
};

const LOWER_SCREEN_CONNECTOR: &str = "eDP-2";
const UPPER_SCREEN_CONNECTOR: &str = "eDP-1";

/// Time to let a docking/undocking udev event burst settle before trusting
/// the hardware state.
const DEBOUNCE: Duration = Duration::from_millis(600);

fn main() -> Result<()> {
    env_logger::init();

    let action = std::env::args().nth(1).unwrap_or_else(|| "unknown".into());

    // udev invokes us as root; re-launch as the desktop user so we can talk
    // to their GNOME session bus, then do the real work in that process.
    if nix::unistd::geteuid().is_root() {
        let code = privsep::relaunch_as_session_user(&action)?;
        std::process::exit(code);
    }

    let Some(_lock) = acquire_lock() else {
        log::info!("another instance is already applying a display change, skipping");
        return Ok(());
    };

    std::thread::sleep(DEBOUNCE);

    let attached = keyboard::is_keyboard_attached()?;
    log::info!("udev action={action}, keyboard attached={attached}");

    apply_lower_screen_state(attached)
}

/// Takes a non-blocking exclusive lock so that, when udev fires several of
/// these in quick succession, only one actually talks to Mutter; the rest
/// exit immediately and let the in-flight one (which debounces and
/// re-checks the hardware state) settle on the right outcome.
fn acquire_lock() -> Option<Flock<std::fs::File>> {
    let runtime_dir = std::env::var("XDG_RUNTIME_DIR").unwrap_or_else(|_| "/tmp".to_string());
    let path = format!("{runtime_dir}/zenbook-duo-screen.lock");
    let file = OpenOptions::new()
        .create(true)
        .truncate(false)
        .write(true)
        .open(path)
        .ok()?;
    Flock::lock(file, FlockArg::LockExclusiveNonblock).ok()
}

fn apply_lower_screen_state(keyboard_attached: bool) -> Result<()> {
    let connection =
        zbus::blocking::Connection::session().context("connecting to the GNOME session bus")?;
    let proxy = DisplayConfigProxyBlocking::new(&connection)
        .context("creating the org.gnome.Mutter.DisplayConfig proxy")?;

    let (serial, monitors, logical_monitors, _properties) = proxy
        .get_current_state()
        .context("calling GetCurrentState")?;

    let lower_screen_enabled = logical_monitors.iter().any(|lm| {
        lm.monitors
            .iter()
            .any(|m| m.connector == LOWER_SCREEN_CONNECTOR)
    });

    if keyboard_attached != lower_screen_enabled {
        log::info!("lower screen already in the desired state, nothing to do");
        return Ok(());
    }

    let new_logical_monitors = if keyboard_attached {
        disable_lower_screen(&monitors, &logical_monitors)?
    } else {
        enable_lower_screen(&monitors, &logical_monitors)?
    };

    proxy
        .apply_monitors_config(
            serial,
            METHOD_TEMPORARY,
            new_logical_monitors,
            HashMap::new(),
        )
        .context("calling ApplyMonitorsConfig")?;

    log::info!(
        "lower screen {}",
        if keyboard_attached {
            "disabled"
        } else {
            "enabled"
        }
    );
    Ok(())
}

/// Carries every logical monitor over to the new config except the one
/// showing the lower screen, which is how Mutter's API turns an output off.
fn disable_lower_screen(
    monitors: &[MonitorInfo],
    logical_monitors: &[LogicalMonitorInfo],
) -> Result<Vec<ApplyLogicalMonitor>> {
    logical_monitors
        .iter()
        .filter(|lm| {
            !lm.monitors
                .iter()
                .any(|m| m.connector == LOWER_SCREEN_CONNECTOR)
        })
        .map(|lm| to_apply_logical_monitor(lm, monitors))
        .collect()
}

/// Carries every existing logical monitor over unchanged and appends a new
/// one for the lower screen, placed directly below the upper screen and
/// using its last active mode (falling back to its preferred mode).
fn enable_lower_screen(
    monitors: &[MonitorInfo],
    logical_monitors: &[LogicalMonitorInfo],
) -> Result<Vec<ApplyLogicalMonitor>> {
    let mut new_config: Vec<ApplyLogicalMonitor> = logical_monitors
        .iter()
        .map(|lm| to_apply_logical_monitor(lm, monitors))
        .collect::<Result<_>>()?;

    let lower_monitor = monitors
        .iter()
        .find(|m| m.spec.connector == LOWER_SCREEN_CONNECTOR)
        .with_context(|| format!("Mutter did not report a {LOWER_SCREEN_CONNECTOR} monitor"))?;

    let mode = lower_monitor
        .modes
        .iter()
        .find(|mode| display_config::prop_bool(&mode.properties, "is-current"))
        .or_else(|| {
            lower_monitor
                .modes
                .iter()
                .find(|mode| display_config::prop_bool(&mode.properties, "is-preferred"))
        })
        .or_else(|| lower_monitor.modes.first())
        .with_context(|| format!("{LOWER_SCREEN_CONNECTOR} has no available modes"))?;

    let upper = logical_monitors.iter().find(|lm| {
        lm.monitors
            .iter()
            .any(|m| m.connector == UPPER_SCREEN_CONNECTOR)
    });
    let (x, y) = match upper {
        Some(upper) => (
            upper.x,
            upper.y + (mode.height as f64 / mode.preferred_scale).round() as i32,
        ),
        None => (0, 0),
    };

    new_config.push(ApplyLogicalMonitor {
        x,
        y,
        scale: mode.preferred_scale,
        transform: 0,
        primary: false,
        monitors: vec![ApplyMonitorRef {
            connector: LOWER_SCREEN_CONNECTOR.to_string(),
            mode_id: mode.id.clone(),
            properties: HashMap::new(),
        }],
    });

    Ok(new_config)
}

/// `GetCurrentState`'s logical monitor entries don't carry mode ids (the
/// active mode is implicit, flagged `is-current` on the monitor itself), but
/// `ApplyMonitorsConfig` requires one per monitor - so look it up here.
fn to_apply_logical_monitor(
    lm: &LogicalMonitorInfo,
    monitors: &[MonitorInfo],
) -> Result<ApplyLogicalMonitor> {
    let resolved_monitors = lm
        .monitors
        .iter()
        .map(|m| {
            let mode_id = current_mode_id(monitors, &m.connector)
                .with_context(|| format!("no current mode found for {}", m.connector))?;
            Ok(ApplyMonitorRef {
                connector: m.connector.clone(),
                mode_id,
                properties: HashMap::new(),
            })
        })
        .collect::<Result<_>>()?;

    Ok(ApplyLogicalMonitor {
        x: lm.x,
        y: lm.y,
        scale: lm.scale,
        transform: lm.transform,
        primary: lm.primary,
        monitors: resolved_monitors,
    })
}

fn current_mode_id(monitors: &[MonitorInfo], connector: &str) -> Option<String> {
    monitors
        .iter()
        .find(|m| m.spec.connector == connector)?
        .modes
        .iter()
        .find(|mode| display_config::prop_bool(&mode.properties, "is-current"))
        .map(|mode| mode.id.clone())
}
