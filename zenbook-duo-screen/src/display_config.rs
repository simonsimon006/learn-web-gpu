//! A thin binding to Mutter's `org.gnome.Mutter.DisplayConfig` D-Bus
//! interface (the same API GNOME Settings and `gnome-randr` use), just wide
//! enough to read the current monitor layout and enable/disable one output.

use std::collections::HashMap;

use serde::{Deserialize, Serialize};
use zbus::zvariant::{OwnedValue, Type};

/// `(ssss)`: connector, vendor, product, serial.
#[derive(Debug, Clone, Serialize, Deserialize, Type)]
pub struct MonitorSpec {
    pub connector: String,
    pub vendor: String,
    pub product: String,
    pub serial: String,
}

/// `(siiddada{sv})`: one mode a monitor can be driven at.
#[derive(Debug, Clone, Serialize, Deserialize, Type)]
pub struct ModeInfo {
    pub id: String,
    pub width: i32,
    pub height: i32,
    pub refresh_rate: f64,
    pub preferred_scale: f64,
    pub supported_scales: Vec<f64>,
    pub properties: HashMap<String, OwnedValue>,
}

/// `((ssss)a(siiddada{sv})a{sv})`: a physical monitor, as returned by
/// `GetCurrentState`.
#[derive(Debug, Clone, Serialize, Deserialize, Type)]
pub struct MonitorInfo {
    pub spec: MonitorSpec,
    pub modes: Vec<ModeInfo>,
    pub properties: HashMap<String, OwnedValue>,
}

/// `(ssss)`: a reference to a monitor inside a logical monitor, as returned
/// by `GetCurrentState` (no mode id - the active mode is found via each
/// mode's `is-current` property instead).
#[derive(Debug, Clone, Serialize, Deserialize, Type)]
pub struct LogicalMonitorRef {
    pub connector: String,
    pub vendor: String,
    pub product: String,
    pub serial: String,
}

/// `(iiduba(ssss)a{sv})`: one entry of the current layout.
#[derive(Debug, Clone, Serialize, Deserialize, Type)]
pub struct LogicalMonitorInfo {
    pub x: i32,
    pub y: i32,
    pub scale: f64,
    pub transform: u32,
    pub primary: bool,
    pub monitors: Vec<LogicalMonitorRef>,
    pub properties: HashMap<String, OwnedValue>,
}

/// `(ssa{sv})`: a monitor reference as expected by `ApplyMonitorsConfig`,
/// which (unlike the `GetCurrentState` output) needs an explicit mode id.
#[derive(Debug, Clone, Serialize, Type)]
pub struct ApplyMonitorRef {
    pub connector: String,
    pub mode_id: String,
    pub properties: HashMap<String, OwnedValue>,
}

/// `(iiduba(ssa{sv}))`: one logical monitor entry for `ApplyMonitorsConfig`.
#[derive(Debug, Clone, Serialize, Type)]
pub struct ApplyLogicalMonitor {
    pub x: i32,
    pub y: i32,
    pub scale: f64,
    pub transform: u32,
    pub primary: bool,
    pub monitors: Vec<ApplyMonitorRef>,
}

/// Apply the configuration immediately without persisting it to
/// `monitors.xml`, which is what we want for a state that should disappear
/// the moment the keyboard is reattached/detached again.
pub const METHOD_TEMPORARY: u32 = 1;

/// `(u, monitors, logical_monitors, properties)` as returned by
/// `GetCurrentState`.
pub type CurrentState = (
    u32,
    Vec<MonitorInfo>,
    Vec<LogicalMonitorInfo>,
    HashMap<String, OwnedValue>,
);

#[zbus::proxy(
    interface = "org.gnome.Mutter.DisplayConfig",
    default_service = "org.gnome.Mutter.DisplayConfig",
    default_path = "/org/gnome/Mutter/DisplayConfig"
)]
pub trait DisplayConfig {
    #[zbus(name = "GetCurrentState")]
    fn get_current_state(&self) -> zbus::Result<CurrentState>;

    #[zbus(name = "ApplyMonitorsConfig")]
    fn apply_monitors_config(
        &self,
        serial: u32,
        method: u32,
        logical_monitors: Vec<ApplyLogicalMonitor>,
        properties: HashMap<String, OwnedValue>,
    ) -> zbus::Result<()>;
}

pub fn prop_bool(properties: &HashMap<String, OwnedValue>, key: &str) -> bool {
    properties
        .get(key)
        .and_then(|value| bool::try_from(value.clone()).ok())
        .unwrap_or(false)
}
