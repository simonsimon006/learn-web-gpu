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
use env_logger::Env;
use nix::fcntl::{Flock, FlockArg};

use display_config::{
    ApplyLogicalMonitor, ApplyMonitorRef, DisplayConfigProxyBlocking, LogicalMonitorInfo,
    METHOD_TEMPORARY, ModeInfo, MonitorInfo,
};

const LOWER_SCREEN_CONNECTOR: &str = "eDP-2";
const UPPER_SCREEN_CONNECTOR: &str = "eDP-1";

/// Time to let a docking/undocking udev event burst settle before trusting
/// the hardware state.
const DEBOUNCE: Duration = Duration::from_millis(600);

/// After applying a change, wait this long and re-check the hardware. Events
/// that arrive while we hold the lock are dropped by design, so without this
/// a dock/undock landing mid-apply would be lost with nothing to retrigger.
const SETTLE: Duration = Duration::from_millis(400);

/// Upper bound on apply/re-check rounds, so flapping hardware can't spin here.
const MAX_PASSES: usize = 3;

fn main() -> Result<()> {
    // Default to `info`: under udev/systemd there is no RUST_LOG in the
    // environment, and env_logger's own default (`error`) would silence
    // every diagnostic this program emits.
    env_logger::Builder::from_env(Env::default().default_filter_or("info")).init();

    let action = std::env::args().nth(1).unwrap_or_else(|| "unknown".into());

    // udev invokes us as root; re-launch as the desktop user so we can talk
    // to their GNOME session bus, then do the real work in that process.
    if nix::unistd::geteuid().is_root() {
        let code = privsep::relaunch_as_session_user(&action)?;
        std::process::exit(code);
    }

    let Some(_lock) = acquire_lock() else {
        log::info!("[{action}] another instance holds the lock, skipping");
        return Ok(());
    };

    std::thread::sleep(DEBOUNCE);

    // `action` is only ever a breadcrumb for the journal - the actual
    // decision comes from the hardware, since a dock/undock emits a burst of
    // events and whichever one woke us says nothing about the final state.
    let mut last_applied: Option<bool> = None;
    for pass in 0..MAX_PASSES {
        let attached = keyboard::is_keyboard_attached()?;
        if last_applied == Some(attached) {
            break;
        }
        log::info!("[{action}] pass {pass}: keyboard attached={attached}");
        apply_lower_screen_state(attached)?;
        last_applied = Some(attached);
        std::thread::sleep(SETTLE);
    }

    Ok(())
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

    // Keyboard docked over the lower screen means it should be off, so the
    // desired state is simply the inverse of the keyboard's presence.
    let desired_enabled = !keyboard_attached;
    if lower_screen_enabled == desired_enabled {
        log::info!(
            "lower screen already {}, nothing to do",
            if desired_enabled {
                "enabled"
            } else {
                "disabled"
            }
        );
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
    let mut kept: Vec<ApplyLogicalMonitor> = logical_monitors
        .iter()
        .filter(|lm| {
            !lm.monitors
                .iter()
                .any(|m| m.connector == LOWER_SCREEN_CONNECTOR)
        })
        .map(|lm| to_apply_logical_monitor(lm, monitors))
        .collect::<Result<_>>()?;

    if kept.is_empty() {
        anyhow::bail!("refusing to disable {LOWER_SCREEN_CONNECTOR}: it is the only active screen");
    }

    // If the lower screen happened to be the primary one, dropping it would
    // leave a config with no primary at all, which Mutter rejects.
    if !kept.iter().any(|lm| lm.primary) {
        kept[0].primary = true;
    }

    Ok(kept)
}

/// Carries every existing logical monitor over unchanged and appends a new
/// one for the lower screen, placed directly below the upper screen.
///
/// The Y offset has to be the *upper* screen's logical height - its current
/// mode height in physical pixels divided by the scale that logical monitor
/// is running at. Using the lower screen's own height or scale (as an earlier
/// version did) puts the two rectangles at a distance that doesn't match the
/// upper screen's real extent, and Mutter rejects the whole config with
/// "Logical monitors not adjacent".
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

    let (x, y, scale) = match upper {
        Some(upper) => {
            let upper_mode = current_mode(monitors, UPPER_SCREEN_CONNECTOR).with_context(|| {
                format!(
                    "{UPPER_SCREEN_CONNECTOR} is in the layout but reports no current mode, \
                     so the lower screen cannot be positioned below it"
                )
            })?;
            let upper_logical_height = (upper_mode.height as f64 / upper.scale).round() as i32;
            // Both Duo panels are identical, so mirror the upper screen's
            // scale when the lower one can do it; otherwise fall back.
            (
                upper.x,
                upper.y + upper_logical_height,
                pick_scale(mode, Some(upper.scale)),
            )
        }
        None => (0, 0, pick_scale(mode, None)),
    };

    new_config.push(ApplyLogicalMonitor {
        x,
        y,
        scale,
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

/// Mutter only accepts scales a mode actually advertises, so fall back to the
/// mode's preferred scale when the one we'd like isn't on the list.
fn pick_scale(mode: &ModeInfo, desired: Option<f64>) -> f64 {
    const TOLERANCE: f64 = 1e-6;
    if let Some(desired) = desired
        && mode
            .supported_scales
            .iter()
            .any(|s| (s - desired).abs() < TOLERANCE)
    {
        return desired;
    }
    mode.preferred_scale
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
            let mode = current_mode(monitors, &m.connector)
                .with_context(|| format!("no current mode found for {}", m.connector))?;
            Ok(ApplyMonitorRef {
                connector: m.connector.clone(),
                mode_id: mode.id.clone(),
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

fn current_mode<'a>(monitors: &'a [MonitorInfo], connector: &str) -> Option<&'a ModeInfo> {
    monitors
        .iter()
        .find(|m| m.spec.connector == connector)?
        .modes
        .iter()
        .find(|mode| display_config::prop_bool(&mode.properties, "is-current"))
}
