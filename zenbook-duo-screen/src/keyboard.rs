//! Detects whether the Zenbook Duo's detachable keyboard is currently docked.
//!
//! The keyboard does not simply vanish when you detach it - it switches
//! transport. Docked, it enumerates over USB as `0b05:1bf2`; detached, it
//! reconnects over Bluetooth as `0b05:1bf3` and stays a perfectly live input
//! device:
//!
//! ```text
//! hid-generic 0003:0B05:1BF2.000D: USB HID v1.11 Keyboard [... Zenbook Duo Keyboard]
//! usb 3-6: USB disconnect, device number 5
//! hid-generic 0005:0B05:1BF3.0014: BLUETOOTH HID v2.04 Keyboard [ASUS Zenbook Duo Keyboard]
//! ```
//!
//! So "is a Zenbook Duo keyboard present?" is always true and useless here.
//! Presence *on the USB bus* is the signal that means "docked", which is what
//! this checks - deliberately ignoring the Bluetooth/uhid incarnation.
//!
//! The state is read from sysfs rather than inferred from the udev event that
//! triggered us, because docking emits a burst of events (one per HID
//! sub-function) and whichever one wakes us says nothing about where the
//! hardware ended up.

use std::fs;
use std::path::Path;

/// ASUSTeK Computer Inc.
const VENDOR_ID: &str = "0b05";

/// USB product ids for the docked keyboard, lowercase hex.
///
/// `1bf2` is confirmed from a UX8406 dmesg. `1b2c` is reported by other Duo
/// owners; it is kept because the id varies across model revisions
/// (UX8406MA / UX8406CA / UX8407AA) and matching an extra ASUS id costs
/// nothing. Only the *USB* id belongs here - never the Bluetooth one
/// (`1bf3`), which is precisely the detached state.
const KEYBOARD_PRODUCT_IDS: &[&str] = &["1bf2", "1b2c"];

pub fn is_keyboard_attached() -> anyhow::Result<bool> {
    let usb_devices = Path::new("/sys/bus/usb/devices");
    if !usb_devices.is_dir() {
        anyhow::bail!("{} does not exist", usb_devices.display());
    }

    for entry in fs::read_dir(usb_devices)? {
        let path = entry?.path();
        let vendor = fs::read_to_string(path.join("idVendor")).unwrap_or_default();
        if vendor.trim() != VENDOR_ID {
            continue;
        }
        let product = fs::read_to_string(path.join("idProduct")).unwrap_or_default();
        let product = product.trim();
        if KEYBOARD_PRODUCT_IDS.contains(&product) {
            log::debug!(
                "found docked keyboard {VENDOR_ID}:{product} at {}",
                path.display()
            );
            return Ok(true);
        }
    }

    Ok(false)
}
