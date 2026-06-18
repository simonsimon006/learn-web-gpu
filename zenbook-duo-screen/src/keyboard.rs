//! Detects whether the Zenbook Duo's detachable keyboard is currently
//! plugged in by looking for its USB device in sysfs, rather than trusting
//! the udev event that triggered us. Docking/undocking the keyboard makes
//! the kernel emit a burst of add/remove events for its several USB
//! sub-devices, so a single event's `ACTION` is not a reliable signal -
//! checking the actual hardware state after a short debounce is.

use std::fs;
use std::path::Path;

/// ASUSTeK Computer Inc.
const VENDOR_ID: &str = "0b05";
/// Zenbook Duo (UX8406) detachable keyboard.
const KEYBOARD_PRODUCT_ID: &str = "1b2c";

pub fn is_keyboard_attached() -> anyhow::Result<bool> {
    let usb_devices = Path::new("/sys/bus/usb/devices");
    if !usb_devices.is_dir() {
        anyhow::bail!("{} does not exist", usb_devices.display());
    }

    for entry in fs::read_dir(usb_devices)? {
        let path = entry?.path();
        let vendor = fs::read_to_string(path.join("idVendor")).unwrap_or_default();
        let product = fs::read_to_string(path.join("idProduct")).unwrap_or_default();
        if vendor.trim() == VENDOR_ID && product.trim() == KEYBOARD_PRODUCT_ID {
            return Ok(true);
        }
    }

    Ok(false)
}
