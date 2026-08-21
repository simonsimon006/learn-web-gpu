# zenbook-duo-screen

Turns off the ASUS Zenbook Duo's lower screen (ScreenPad Plus) through
GNOME's display API when the detachable keyboard is docked over it, and
turns it back on when the keyboard is removed - triggered by a udev rule, no
polling loop required.

## How it works

1. A udev rule (`udev/99-zenbook-duo-keyboard.rules`) matches the keyboard's
   USB device (ASUSTeK, `0b05:1bf2`) and runs this binary on dock/undock.
2. udev runs as root and has no GNOME session bus, so on startup the binary
   re-execs itself (via `runuser`) as the logged-in desktop user, pointed at
   that user's `org.gnome.Mutter.DisplayConfig` session bus.
3. Docking/undocking generates a burst of udev events for the keyboard's USB
   sub-devices, so rather than trust which event woke it up, the binary
   waits ~600ms for the burst to settle, then checks the real hardware state
   by scanning `/sys/bus/usb/devices` for the keyboard. A file lock ensures
   only one instance per burst actually talks to Mutter.

   Note the keyboard does **not** disappear when detached - it drops off USB
   and reconnects over Bluetooth under a *different* product id (`0b05:1bf3`).
   So "a Duo keyboard exists" is always true and tells you nothing; presence
   on the **USB bus** is what means "docked", and that is what is checked.
4. It calls `GetCurrentState`/`ApplyMonitorsConfig` on
   `org.gnome.Mutter.DisplayConfig` - the same D-Bus API GNOME Settings uses
   - to drop or add the `eDP-2` output from the current monitor layout.

## Before installing: confirm the hardware identifiers

The keyboard's USB id and the lower screen's connector name are hardcoded
(found from other Zenbook Duo Linux users' reports) but can vary by model
revision or kernel/driver version. Confirm both before relying on this:

```sh
# With the keyboard DOCKED, find its USB id:
lsusb | grep -i asus
# Or watch the transport switch as you undock - USB (bus 0003) becomes
# Bluetooth (bus 0005) with a different product id:
sudo dmesg -w | grep -i 'zenbook duo keyboard'
# Add the USB id to KEYBOARD_PRODUCT_IDS in src/keyboard.rs and to the
# ATTR{idProduct} alternation in the udev rule if yours is neither
# 1bf2 nor 1b2c. Do not add the Bluetooth id - that is the detached state.

# Find the lower screen's connector name:
busctl --user call org.gnome.Mutter.DisplayConfig \
  /org/gnome/Mutter/DisplayConfig org.gnome.Mutter.DisplayConfig \
  GetCurrentState | less
# Update LOWER_SCREEN_CONNECTOR / UPPER_SCREEN_CONNECTOR in src/main.rs if
# they're not eDP-2 / eDP-1.
```

## Build

```sh
cargo build --release
```

## Install

```sh
sudo install -Dm755 target/release/zenbook-duo-screen /usr/local/bin/zenbook-duo-screen
sudo install -Dm644 udev/99-zenbook-duo-keyboard.rules /etc/udev/rules.d/99-zenbook-duo-keyboard.rules
sudo udevadm control --reload
```

`runuser` (used to reach the desktop session) ships with `util-linux`, which
is installed on essentially every distribution by default.

## Troubleshooting

Logs go to syslog/the journal under the transient unit names udev creates
(`zenbook-duo-screen-add`/`zenbook-duo-screen-remove`):

```sh
journalctl -t zenbook-duo-screen -f
# or, while testing manually with verbose logs:
RUST_LOG=debug /usr/local/bin/zenbook-duo-screen add
```

If nothing happens on dock/undock, check that the udev rule is actually
firing and with the right tag:

```sh
udevadm monitor --environment --udev &
# dock/undock the keyboard and look for ZENBOOK_DUO_KEYBOARD=1
```
