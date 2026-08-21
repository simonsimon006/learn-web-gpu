//! Disables the ASUS Zenbook Duo's lower (ScreenPad Plus) display through
//! GNOME's `org.gnome.Mutter.DisplayConfig` D-Bus API while the detachable
//! keyboard covers it, and re-enables it when the keyboard is removed.
//! Meant to be invoked by the udev rule in `udev/99-zenbook-duo-keyboard.rules`.

mod display_config;
mod keyboard;
mod privsep;
mod state;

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

const USAGE: &str = "\
usage: zenbook-duo-screen [auto|enable|disable|toggle|dump]

  auto      follow the keyboard: docked disables the lower screen, undocked
            enables it. The default, and what the udev rule uses (it passes
            the uevent's `add`/`remove`, both of which mean auto).
  enable    force the lower screen on,  ignoring the keyboard
  disable   force the lower screen off, ignoring the keyboard
  toggle    flip whatever Mutter currently reports
  dump      print Mutter's current state and the config `enable` would send,
            without changing anything. Run this with the lower screen OFF to
            see why enabling it fails.";

/// What to do about the lower screen.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
enum Mode {
    /// Read the hardware and follow it. Debounced, because udev wakes us
    /// mid-burst and the triggering event says nothing about the end state.
    Auto,
    /// Force a state regardless of where the keyboard is. Applied immediately:
    /// a human typed this, so there is no event burst to wait out.
    Force(Desired),
    /// Report what Mutter says and what we would send it. Changes nothing.
    Dump,
}

/// The state the lower screen should end up in.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
enum Desired {
    On,
    Off,
    /// Whatever it currently is not.
    Flip,
}

/// `Err` carries a ready-to-print message; a mistyped verb is a usage error,
/// not a failure worth an `anyhow` backtrace.
fn parse_mode(arg: &str) -> std::result::Result<Mode, String> {
    Ok(match arg {
        // udev passes the uevent action; both mean "go look at the hardware".
        "auto" | "add" | "remove" => Mode::Auto,
        "enable" | "on" => Mode::Force(Desired::On),
        "disable" | "off" => Mode::Force(Desired::Off),
        "toggle" => Mode::Force(Desired::Flip),
        "dump" | "status" => Mode::Dump,
        other => return Err(format!("unrecognised argument {other:?}\n\n{USAGE}")),
    })
}

fn main() -> Result<()> {
    // Default to `info`: under udev/systemd there is no RUST_LOG in the
    // environment, and env_logger's own default (`error`) would silence
    // every diagnostic this program emits.
    env_logger::Builder::from_env(Env::default().default_filter_or("info")).init();

    let arg = std::env::args().nth(1).unwrap_or_else(|| "auto".into());
    if matches!(arg.as_str(), "-h" | "--help" | "help") {
        println!("{USAGE}");
        return Ok(());
    }
    // Parsed before the privilege drop so a typo fails immediately and
    // visibly, instead of being silently swallowed the way any unknown word
    // used to be.
    let mode = match parse_mode(&arg) {
        Ok(mode) => mode,
        Err(message) => {
            eprintln!("{message}");
            std::process::exit(2);
        }
    };

    // udev invokes us as root; re-launch as the desktop user so we can talk
    // to their GNOME session bus, then do the real work in that process.
    if nix::unistd::geteuid().is_root() {
        let code = privsep::relaunch_as_session_user(&arg)?;
        std::process::exit(code);
    }

    // An explicit command must not silently do nothing just because a udev
    // instance happens to hold the lock, so wait our turn instead of bailing.
    // Auto keeps skipping: another instance is already handling the burst.
    let Some(_lock) = acquire_lock(mode != Mode::Auto) else {
        log::info!("[{arg}] another instance holds the lock, skipping");
        return Ok(());
    };

    let connection =
        zbus::blocking::Connection::session().context("connecting to the GNOME session bus")?;
    let proxy = DisplayConfigProxyBlocking::new(&connection)
        .context("creating the org.gnome.Mutter.DisplayConfig proxy")?;

    match mode {
        Mode::Auto => run_auto(&proxy, &arg)?,
        Mode::Force(desired) => {
            log::info!("[{arg}] forcing lower screen {desired:?}");
            apply_lower_screen(&proxy, desired)?;
        }
        Mode::Dump => dump(&proxy)?,
    }

    Ok(())
}

/// Prints everything needed to work out why a config is being rejected:
/// what Mutter reports, the logical sizes it implies, whether a saved layout
/// is usable, and the exact config `enable` would send. Changes nothing.
fn dump(proxy: &DisplayConfigProxyBlocking<'_>) -> Result<()> {
    let (serial, monitors, logical_monitors, _properties) = proxy
        .get_current_state()
        .context("calling GetCurrentState")?;

    println!("serial: {serial}");
    println!("keyboard docked: {:?}", keyboard::is_keyboard_attached());

    println!("\n=== physical monitors ===");
    for m in &monitors {
        println!(
            "{} (vendor={:?} product={:?}, {} modes)",
            m.spec.connector,
            m.spec.vendor,
            m.spec.product,
            m.modes.len()
        );
        for mode in &m.modes {
            let current = display_config::prop_bool(&mode.properties, "is-current");
            let preferred = display_config::prop_bool(&mode.properties, "is-preferred");
            // Only the interesting ones - a panel can advertise dozens.
            if !current && !preferred {
                continue;
            }
            println!(
                "  {:<24} {}x{} @{:.3}  preferred_scale={}  supported={:?}{}{}",
                mode.id,
                mode.width,
                mode.height,
                mode.refresh_rate,
                mode.preferred_scale,
                mode.supported_scales,
                if current { "  [CURRENT]" } else { "" },
                if preferred { "  [PREFERRED]" } else { "" },
            );
        }
    }

    println!("\n=== logical monitors (the layout Mutter is running) ===");
    for lm in &logical_monitors {
        let connectors: Vec<&str> = lm.monitors.iter().map(|m| m.connector.as_str()).collect();
        println!(
            "{:?} x={} y={} scale={} (bits {:#018x}) transform={} primary={}",
            connectors,
            lm.x,
            lm.y,
            lm.scale,
            lm.scale.to_bits(),
            lm.transform,
            lm.primary
        );
        // The logical extent Mutter derives from this, which is what
        // adjacency is actually checked against.
        if let Some(mode) = current_mode(&monitors, connectors[0]) {
            println!(
                "    logical extent: {}x{}  => occupies y {}..{}",
                (mode.width as f64 / lm.scale).round() as i32,
                (mode.height as f64 / lm.scale).round() as i32,
                lm.y,
                lm.y + (mode.height as f64 / lm.scale).round() as i32,
            );
        } else {
            println!("    (no is-current mode reported for {})", connectors[0]);
        }
    }

    println!("\n=== saved layout ===");
    match state::load(&monitors, LOWER_SCREEN_CONNECTOR) {
        Some(saved) => {
            println!("usable - `enable` would replay this verbatim:");
            for lm in &saved {
                println!("  {}", describe(lm));
            }
        }
        None => println!("not usable - `enable` would fall back to derived geometry"),
    }

    println!("\n=== what `enable` would send ===");
    let lower_on = logical_monitors.iter().any(|lm| {
        lm.monitors
            .iter()
            .any(|m| m.connector == LOWER_SCREEN_CONNECTOR)
    });
    if lower_on {
        println!(
            "(skipped: {LOWER_SCREEN_CONNECTOR} is currently ON, so this would be a no-op.\n\
             Run `zenbook-duo-screen disable` first, then `dump` again.)"
        );
    } else {
        match enable_lower_screen(&monitors, &logical_monitors) {
            Ok(config) => {
                for lm in &config {
                    println!("  {}", describe(lm));
                }
            }
            Err(err) => println!("could not even build a config: {err:#}"),
        }
    }

    Ok(())
}

fn describe(lm: &ApplyLogicalMonitor) -> String {
    let monitors: Vec<String> = lm
        .monitors
        .iter()
        .map(|m| format!("{}@{}", m.connector, m.mode_id))
        .collect();
    format!(
        "x={} y={} scale={} transform={} primary={} {:?}",
        lm.x, lm.y, lm.scale, lm.transform, lm.primary, monitors
    )
}

/// Follows the hardware: debounce, apply, then re-check in case the keyboard
/// moved while we were mid-apply (those events are dropped by the lock, so
/// nothing else would retrigger us).
fn run_auto(proxy: &DisplayConfigProxyBlocking<'_>, arg: &str) -> Result<()> {
    std::thread::sleep(DEBOUNCE);

    let mut last_applied: Option<bool> = None;
    for pass in 0..MAX_PASSES {
        let docked = keyboard::is_keyboard_attached()?;
        if last_applied == Some(docked) {
            break;
        }
        log::info!("[{arg}] pass {pass}: keyboard docked={docked}");
        // Docked means the keyboard physically covers the lower screen.
        apply_lower_screen(proxy, if docked { Desired::Off } else { Desired::On })?;
        last_applied = Some(docked);
        std::thread::sleep(SETTLE);
    }

    Ok(())
}

/// Serialises against other instances so two of these can't race each other
/// into Mutter. `wait` blocks until the lock is free (explicit commands);
/// otherwise this returns `None` immediately if someone else holds it.
fn acquire_lock(wait: bool) -> Option<Flock<std::fs::File>> {
    let runtime_dir = std::env::var("XDG_RUNTIME_DIR").unwrap_or_else(|_| "/tmp".to_string());
    let path = format!("{runtime_dir}/zenbook-duo-screen.lock");
    let file = OpenOptions::new()
        .create(true)
        .truncate(false)
        .write(true)
        .open(path)
        .ok()?;
    let how = if wait {
        FlockArg::LockExclusive
    } else {
        FlockArg::LockExclusiveNonblock
    };
    Flock::lock(file, how).ok()
}

fn apply_lower_screen(proxy: &DisplayConfigProxyBlocking<'_>, desired: Desired) -> Result<()> {
    let (serial, monitors, logical_monitors, _properties) = proxy
        .get_current_state()
        .context("calling GetCurrentState")?;

    let currently_enabled = logical_monitors.iter().any(|lm| {
        lm.monitors
            .iter()
            .any(|m| m.connector == LOWER_SCREEN_CONNECTOR)
    });

    let want_enabled = match desired {
        Desired::On => true,
        Desired::Off => false,
        Desired::Flip => !currently_enabled,
    };

    if currently_enabled == want_enabled {
        log::info!(
            "lower screen already {}, nothing to do",
            state_name(want_enabled)
        );
        return Ok(());
    }

    let new_logical_monitors = if want_enabled {
        enable_lower_screen(&monitors, &logical_monitors)?
    } else {
        // Record the layout we're about to tear down, so re-enabling can
        // replay it instead of deriving the geometry from scratch.
        match logical_monitors
            .iter()
            .map(|lm| to_apply_logical_monitor(lm, &monitors))
            .collect::<Result<Vec<_>>>()
        {
            Ok(full) => state::save(&full),
            Err(err) => log::warn!("could not snapshot the current layout: {err:#}"),
        }
        disable_lower_screen(&monitors, &logical_monitors)?
    };

    // Built before the call because the config is moved into it, and this is
    // exactly what we need to see when Mutter rejects it.
    let attempted = new_logical_monitors
        .iter()
        .map(describe)
        .collect::<Vec<_>>()
        .join("\n  ");

    proxy
        .apply_monitors_config(
            serial,
            METHOD_TEMPORARY,
            new_logical_monitors,
            HashMap::new(),
        )
        .with_context(|| format!("ApplyMonitorsConfig rejected this layout:\n  {attempted}"))?;

    log::info!("lower screen {}", state_name(want_enabled));
    Ok(())
}

fn state_name(enabled: bool) -> &'static str {
    if enabled { "enabled" } else { "disabled" }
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

/// Brings the lower screen back.
///
/// Prefers replaying the layout saved when it was switched off, because that
/// layout came out of Mutter and is therefore one Mutter accepts. Only when
/// there is nothing usable saved does this fall back to deriving the
/// geometry, which has to reproduce Mutter's own rounding
/// (`roundf(size / scale)`) closely enough that the rectangles touch exactly
/// - otherwise the config is rejected as "Logical monitors not adjacent".
fn enable_lower_screen(
    monitors: &[MonitorInfo],
    logical_monitors: &[LogicalMonitorInfo],
) -> Result<Vec<ApplyLogicalMonitor>> {
    if let Some(restored) = state::load(monitors, LOWER_SCREEN_CONNECTOR) {
        log::info!("replaying the layout saved when the lower screen was switched off");
        return Ok(restored);
    }

    log::info!("no usable saved layout; deriving one below {UPPER_SCREEN_CONNECTOR}");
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
