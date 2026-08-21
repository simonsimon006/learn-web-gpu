//! Remembers the monitor layout that was in effect before the lower screen
//! was switched off, so switching it back on can replay that layout verbatim.
//!
//! Reconstructing the layout arithmetically instead (place eDP-2 at
//! `eDP-1.y + eDP-1.height / eDP-1.scale`) means reproducing Mutter's own
//! rounding exactly: it lays logical monitors out at `roundf(size / scale)`
//! and rejects the whole config with "Logical monitors not adjacent" if the
//! rectangles end up even one pixel apart. Fractional scales make that a
//! coin flip. A layout that came *out* of `GetCurrentState` is by
//! construction one Mutter accepts, so echo it back instead of deriving it.
//!
//! Replaying also preserves whatever arrangement the user actually had -
//! scale, position, primary flag, any external monitors - rather than
//! imposing the guess that the lower screen sits directly below the upper.
//!
//! The file lives in `XDG_RUNTIME_DIR` (tmpfs) so it cannot outlive the
//! session it describes.

use std::path::PathBuf;

use anyhow::{Context, Result};
use serde::{Deserialize, Serialize};

use crate::display_config::{ApplyLogicalMonitor, ApplyMonitorRef, MonitorInfo};

#[derive(Serialize, Deserialize)]
struct SavedMonitor {
    connector: String,
    mode_id: String,
}

#[derive(Serialize, Deserialize)]
struct SavedLogicalMonitor {
    x: i32,
    y: i32,
    /// The scale as raw IEEE-754 bits, *not* as a JSON number.
    ///
    /// serde_json does not round-trip f64 exactly - it writes
    /// `1.7500000476837158` back as `1.7500000476837159`, which parses to a
    /// different value. Mutter checks a requested scale against the mode's
    /// advertised `supported_scales`, so a scale that drifts by one ULP can
    /// be rejected as unsupported. Integers round-trip perfectly, so store
    /// the bit pattern and rebuild the exact same f64.
    scale_bits: u64,
    transform: u32,
    primary: bool,
    monitors: Vec<SavedMonitor>,
}

fn path() -> PathBuf {
    let dir = std::env::var("XDG_RUNTIME_DIR").unwrap_or_else(|_| "/tmp".to_string());
    PathBuf::from(dir).join("zenbook-duo-screen-layout.json")
}

/// Records the layout about to be torn down. Best-effort: failing to save
/// only costs us the fallback path on the way back, so it must never abort
/// the disable it precedes.
pub fn save(layout: &[ApplyLogicalMonitor]) {
    let saved: Vec<SavedLogicalMonitor> = layout
        .iter()
        .map(|lm| SavedLogicalMonitor {
            x: lm.x,
            y: lm.y,
            scale_bits: lm.scale.to_bits(),
            transform: lm.transform,
            primary: lm.primary,
            monitors: lm
                .monitors
                .iter()
                .map(|m| SavedMonitor {
                    connector: m.connector.clone(),
                    mode_id: m.mode_id.clone(),
                })
                .collect(),
        })
        .collect();

    let write = || -> Result<()> {
        let json = serde_json::to_string_pretty(&saved)?;
        std::fs::write(path(), json).with_context(|| format!("writing {}", path().display()))?;
        Ok(())
    };

    match write() {
        Ok(()) => log::debug!("saved layout to {}", path().display()),
        Err(err) => log::warn!("could not save layout ({err:#}); will recompute on restore"),
    }
}

/// Reads back a saved layout, but only if it still describes the hardware
/// currently attached: every connector must still be present, every saved
/// mode must still be offered, and `required` must appear in it. Anything
/// else (an external monitor unplugged since, a stale file) returns `None`
/// so the caller falls back to computing a layout.
pub fn load(monitors: &[MonitorInfo], required: &str) -> Option<Vec<ApplyLogicalMonitor>> {
    let path = path();
    let json = std::fs::read_to_string(&path).ok()?;
    let saved: Vec<SavedLogicalMonitor> = match serde_json::from_str(&json) {
        Ok(saved) => saved,
        Err(err) => {
            log::warn!("ignoring unreadable layout at {}: {err}", path.display());
            return None;
        }
    };

    let mut restored = Vec::with_capacity(saved.len());
    let mut has_required = false;

    for lm in &saved {
        let mut refs = Vec::with_capacity(lm.monitors.len());
        for m in &lm.monitors {
            let monitor = monitors
                .iter()
                .find(|mi| mi.spec.connector == m.connector)?;
            if !monitor.modes.iter().any(|mode| mode.id == m.mode_id) {
                log::info!(
                    "saved layout names mode {} on {}, which is no longer offered",
                    m.mode_id,
                    m.connector
                );
                return None;
            }
            has_required |= m.connector == required;
            refs.push(ApplyMonitorRef {
                connector: m.connector.clone(),
                mode_id: m.mode_id.clone(),
                properties: std::collections::HashMap::new(),
            });
        }
        restored.push(ApplyLogicalMonitor {
            x: lm.x,
            y: lm.y,
            scale: f64::from_bits(lm.scale_bits),
            transform: lm.transform,
            primary: lm.primary,
            monitors: refs,
        });
    }

    if !has_required {
        log::info!("saved layout does not include {required}, ignoring it");
        return None;
    }

    Some(restored)
}

#[cfg(test)]
mod tests {
    use std::collections::HashMap;

    use super::*;
    use crate::display_config::{ModeInfo, MonitorSpec};

    fn monitor(connector: &str, mode_ids: &[&str]) -> MonitorInfo {
        MonitorInfo {
            spec: MonitorSpec {
                connector: connector.to_string(),
                vendor: "ASUS".into(),
                product: String::new(),
                serial: String::new(),
            },
            modes: mode_ids
                .iter()
                .map(|id| ModeInfo {
                    id: (*id).to_string(),
                    width: 2880,
                    height: 1800,
                    refresh_rate: 60.0,
                    preferred_scale: 2.0,
                    supported_scales: vec![1.0, 2.0],
                    properties: HashMap::new(),
                })
                .collect(),
            properties: HashMap::new(),
        }
    }

    fn logical(connector: &str, mode_id: &str, y: i32, primary: bool) -> ApplyLogicalMonitor {
        ApplyLogicalMonitor {
            x: 0,
            y,
            // A fractional scale on purpose: this is exactly the case where
            // recomputing the geometry drifts off Mutter's own rounding.
            scale: 1.7500000476837158,
            transform: 0,
            primary,
            monitors: vec![ApplyMonitorRef {
                connector: connector.to_string(),
                mode_id: mode_id.to_string(),
                properties: HashMap::new(),
            }],
        }
    }

    /// One test, run sequentially: `save`/`load` go through a process-wide
    /// env var, so splitting these would race.
    #[test]
    fn saved_layout_round_trips_and_is_validated() {
        let dir = std::env::temp_dir().join("zenbook-duo-screen-test");
        std::fs::create_dir_all(&dir).unwrap();
        unsafe { std::env::set_var("XDG_RUNTIME_DIR", &dir) };
        let _ = std::fs::remove_file(path());

        // Nothing saved yet.
        let monitors = [monitor("eDP-1", &["m1"]), monitor("eDP-2", &["m2"])];
        assert!(load(&monitors, "eDP-2").is_none());

        let layout = vec![
            logical("eDP-1", "m1", 0, true),
            logical("eDP-2", "m2", 1029, false),
        ];
        save(&layout);

        // Replayed verbatim - in particular the fractional scale and the y
        // offset survive exactly, rather than being recomputed.
        let restored = load(&monitors, "eDP-2").expect("layout should load");
        assert_eq!(restored.len(), 2);
        assert_eq!(restored[1].monitors[0].connector, "eDP-2");
        assert_eq!(restored[1].monitors[0].mode_id, "m2");
        assert_eq!(restored[1].y, 1029);
        assert_eq!(restored[1].scale, 1.7500000476837158);
        assert!(restored[0].primary);
        assert!(!restored[1].primary);

        // Rejected when the required connector is absent from the hardware.
        assert!(load(&[monitor("eDP-1", &["m1"])], "eDP-2").is_none());

        // Rejected when a saved mode is no longer offered, e.g. the panel
        // came back advertising a different mode set.
        let changed = [monitor("eDP-1", &["m1"]), monitor("eDP-2", &["different"])];
        assert!(load(&changed, "eDP-2").is_none());

        // Rejected when the saved layout does not contain the screen we are
        // trying to bring back, so it would silently be a no-op.
        save(&[logical("eDP-1", "m1", 0, true)]);
        assert!(load(&monitors, "eDP-2").is_none());

        let _ = std::fs::remove_file(path());
    }
}
