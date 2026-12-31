//! `power-button`: the ACPI power button as an orderly poweroff
//! (DESIGN.md §9, "The power button").
//!
//! Linux's ACPI button driver reports a press as `KEY_POWER` on an input
//! device named `Power Button`. This watches each such device and, on a
//! press, asks the running supervisor for `poweroff` over the control
//! socket, the same request `td-svc poweroff` makes, so every service is
//! stopped and `/etc/shutdown` runs before power goes. It is a unit, not
//! part of the supervisor: td-svc has no signal handlers and no input
//! devices, and a watcher that fails is restarted like any service.

use std::fs::File;
use std::io::Read;

use crate::logs::said;

pub(crate) const VERB: &str = "power-button";

const INPUT_CLASS: &str = "/sys/class/input";
const DEV_INPUT: &str = "/dev/input";
/// The name the ACPI button driver gives both its fixed and its device
/// power button, with sysfs's newline.
const NAME: &[u8] = b"Power Button\n";
const EV_KEY: u16 = 0x01;
const KEY_POWER: u16 = 116;
const PRESSED: i32 = 1;
/// `struct input_event` on x86-64: a 16-byte `timeval`, then the `u16` type,
/// the `u16` code and the `i32` value. The kernel hands out whole events.
const EVENT_BYTES: usize = 24;
/// More power buttons than any machine has; the rest are not watched.
const MAX_DEVICES: usize = 8;
const PATH_BYTES: usize = 4096;
const NAME_BYTES: usize = 64;

/// Watches every power button until each has stopped reporting, which is an
/// error the unit's restart answers. A machine with none has nothing to do.
pub(crate) fn run() -> Result<(), String> {
    run_with(INPUT_CLASS, DEV_INPUT, request_poweroff)
}

fn run_with(class: &str, dev: &str, press: fn()) -> Result<(), String> {
    let mut devices: [Option<File>; MAX_DEVICES] = Default::default();
    let found = find(class, dev, &mut devices)?;
    if found == 0 {
        crate::emit_err("td-svc power-button: no Power Button input device to watch\n");
        return Ok(());
    }
    let mut devices = devices.iter_mut().filter_map(Option::take);
    let first = devices.next();
    std::thread::scope(|scope| {
        // The first is watched here; only a further button costs a thread,
        // and one that cannot be had leaves that button unwatched.
        for file in devices {
            if let Err(error) = std::thread::Builder::new()
                .name("power-button".into())
                .spawn_scoped(scope, move || watch(file, press))
            {
                crate::emit_err(&said(format_args!(
                    "td-svc power-button: a power button is not watched: {error}\n"
                )));
            }
        }
        if let Some(file) = first {
            watch(file, press);
        }
    });
    Err(said(format_args!("every power button stopped reporting")))
}

/// Opens the event device of each input device under `class` named
/// [`NAME`], into `devices`, and says how many it opened. A device that
/// cannot be opened is reported and passed over; it fails the search only
/// when no other could be.
fn find(class: &str, dev: &str, devices: &mut [Option<File>]) -> Result<usize, String> {
    let entries = match std::fs::read_dir(class) {
        Ok(entries) => entries,
        Err(error) if error.kind() == std::io::ErrorKind::NotFound => return Ok(0),
        Err(error) => return Err(said(format_args!("read {class}: {error}"))),
    };
    let mut found = 0;
    let mut refused = false;
    for entry in entries {
        let entry = entry.map_err(|error| said(format_args!("read {class}: {error}")))?;
        let file_name = entry.file_name();
        let Some(event) = file_name.to_str().filter(|name| is_event(name)) else {
            continue;
        };
        let mut path = [0; PATH_BYTES];
        let name_path =
            td_alloc::format_into(&mut path, format_args!("{class}/{event}/device/name"))
                .map_err(|_| said(format_args!("{class}/{event}: path too long")))?;
        let mut name = [0; NAME_BYTES];
        if read_bounded(name_path, &mut name) != Some(NAME) {
            continue;
        }
        let Some(slot) = devices.get_mut(found) else {
            crate::emit_err("td-svc power-button: more power buttons than it watches\n");
            break;
        };
        let mut path = [0; PATH_BYTES];
        let device = td_alloc::format_into(&mut path, format_args!("{dev}/{event}"))
            .map_err(|_| said(format_args!("{dev}/{event}: path too long")))?;
        match File::open(device) {
            Ok(file) => {
                *slot = Some(file);
                found += 1;
            }
            Err(error) => {
                crate::emit_err(&said(format_args!(
                    "td-svc power-button: open {device}: {error}\n"
                )));
                refused = true;
            }
        }
    }
    if refused && found == 0 {
        return Err(said(format_args!("no power button could be opened")));
    }
    Ok(found)
}

/// `eventN`, the event interface of an input device.
fn is_event(name: &str) -> bool {
    name.strip_prefix("event")
        .is_some_and(|digits| !digits.is_empty() && digits.bytes().all(|b| b.is_ascii_digit()))
}

/// The whole of a small sysfs attribute, or `None` when it does not fit.
fn read_bounded<'a>(path: &str, storage: &'a mut [u8]) -> Option<&'a [u8]> {
    let mut file = File::open(path).ok()?;
    let mut length = 0;
    loop {
        let rest = storage.get_mut(length..)?;
        if rest.is_empty() {
            return None;
        }
        match file.read(rest) {
            Ok(0) => return storage.get(..length),
            Ok(count) => length += count,
            Err(error) if error.kind() == std::io::ErrorKind::Interrupted => {}
            Err(_) => return None,
        }
    }
}

/// Whether one `input_event` is a press of the power key. A release, an
/// autorepeat and the `EV_SYN` that ends each report are not.
fn is_press(event: &[u8; EVENT_BYTES]) -> bool {
    let field = |at: usize| event.get(at..at + 2).and_then(|b| b.try_into().ok());
    let value = event
        .get(20..24)
        .and_then(|b| b.try_into().ok())
        .map(i32::from_ne_bytes);
    field(16).map(u16::from_ne_bytes) == Some(EV_KEY)
        && field(18).map(u16::from_ne_bytes) == Some(KEY_POWER)
        && value == Some(PRESSED)
}

/// Reads whole events from `device` until it fails, calling `press` on each
/// press of the power key.
fn watch(mut device: impl Read, mut press: impl FnMut()) {
    let mut event = [0; EVENT_BYTES];
    loop {
        match device.read_exact(&mut event) {
            Ok(()) if is_press(&event) => press(),
            Ok(()) => {}
            Err(error) => {
                crate::emit_err(&said(format_args!(
                    "td-svc power-button: a power button stopped reporting: {error}\n"
                )));
                return;
            }
        }
    }
}

fn request_poweroff() {
    crate::emit_err("td-svc power-button: pressed; requesting poweroff\n");
    let Ok(mut bytes) = td_alloc::Budget::new(crate::control::STORAGE)
        .and_then(|budget| crate::control::receive_buffer(&budget, "poweroff"))
    else {
        crate::emit_err(crate::control::UNAVAILABLE);
        return;
    };
    match crate::control::ask_any("poweroff", &mut bytes) {
        Ok(reply) => {
            crate::emit_err("td-svc power-button: ");
            crate::emit_err(reply);
        }
        Err(error) => crate::emit_err(
            td_alloc::format_into(
                &mut [0; 512],
                format_args!("td-svc power-button: {error}\n"),
            )
            .unwrap_or("td-svc power-button: request failed\n"),
        ),
    }
}

#[cfg(test)]
mod tests {
    #![allow(clippy::unwrap_used, clippy::indexing_slicing)]
    use super::*;

    fn event(kind: u16, code: u16, value: i32) -> [u8; EVENT_BYTES] {
        let mut event = [0xa5; EVENT_BYTES];
        event[16..18].copy_from_slice(&kind.to_ne_bytes());
        event[18..20].copy_from_slice(&code.to_ne_bytes());
        event[20..24].copy_from_slice(&value.to_ne_bytes());
        event
    }

    #[test]
    fn only_a_press_of_the_power_key_is_a_press() {
        assert!(is_press(&event(EV_KEY, KEY_POWER, PRESSED)));
        for other in [
            event(EV_KEY, KEY_POWER, 0),
            event(EV_KEY, KEY_POWER, 2),
            event(EV_KEY, 143, PRESSED),
            event(0, 0, 0),
            event(0x04, KEY_POWER, PRESSED),
        ] {
            assert!(!is_press(&other));
        }
    }

    /// Each press in the stream is one request, and a device that ends ends
    /// the watch; a torn event at the end is no press.
    #[test]
    fn a_watch_requests_once_per_press_until_the_device_ends() {
        let mut stream = Vec::new();
        for one in [
            event(EV_KEY, KEY_POWER, PRESSED),
            event(0, 0, 0),
            event(EV_KEY, KEY_POWER, 0),
            event(EV_KEY, KEY_POWER, PRESSED),
        ] {
            stream.extend_from_slice(&one);
        }
        stream.extend_from_slice(&event(EV_KEY, KEY_POWER, PRESSED)[..EVENT_BYTES - 1]);
        let mut presses = 0;
        watch(stream.as_slice(), || presses += 1);
        assert_eq!(presses, 2);
    }

    /// `class` and `dev` under a temporary root, with these devices.
    fn fixture(devices: &[(&str, &str)]) -> (td_fs::TempDir, String, String) {
        let root = td_fs::TempDir::new("td-svc-power-button").unwrap();
        let class = root.path().join("class");
        let dev = root.path().join("dev");
        std::fs::create_dir_all(&class).unwrap();
        std::fs::create_dir(&dev).unwrap();
        for (event, name) in devices {
            let device = class.join(event).join("device");
            std::fs::create_dir_all(&device).unwrap();
            std::fs::write(device.join("name"), name).unwrap();
            std::fs::write(dev.join(event), b"").unwrap();
        }
        let (class, dev) = (
            class.to_str().unwrap().to_owned(),
            dev.to_str().unwrap().to_owned(),
        );
        (root, class, dev)
    }

    #[test]
    fn the_devices_named_power_button_are_found() {
        let (root, class, dev) = fixture(&[
            ("event0", "AT Translated Set 2 keyboard\n"),
            ("event1", "Power Button\n"),
            ("event2", "Power Button\n"),
            ("event3", "Power Button extra\n"),
            ("mouse0", "Power Button\n"),
        ]);
        let mut devices: [Option<File>; MAX_DEVICES] = Default::default();
        assert_eq!(find(&class, &dev, &mut devices).unwrap(), 2);
        let mut one: [Option<File>; 1] = Default::default();
        assert_eq!(find(&class, &dev, &mut one).unwrap(), 1);
        // No input class at all is no button, not a failure.
        let absent = root.path().join("absent");
        assert_eq!(find(absent.to_str().unwrap(), &dev, &mut one).unwrap(), 0);
        // A button that cannot be opened is passed over while another is
        // watched, and fails the search only when none could be opened.
        std::fs::remove_file(root.path().join("dev/event1")).unwrap();
        assert_eq!(find(&class, &dev, &mut devices).unwrap(), 1);
        std::fs::remove_file(root.path().join("dev/event2")).unwrap();
        let error = find(&class, &dev, &mut devices).unwrap_err();
        assert!(error.contains("no power button could be opened"), "{error}");
        assert!(is_event("event12"));
        for name in ["event", "eventx", "event1a", "mouse0", "js0"] {
            assert!(!is_event(name), "{name}");
        }
    }

    fn never() {}

    /// No button is success with nothing watched; buttons that all stop
    /// reporting, here empty files, fail the run for the unit to restart.
    #[test]
    fn a_run_ends_in_success_only_without_a_button() {
        let (_root, class, dev) = fixture(&[("event0", "AT keyboard\n")]);
        assert_eq!(run_with(&class, &dev, never), Ok(()));
        let (_root, class, dev) =
            fixture(&[("event4", "Power Button\n"), ("event5", "Power Button\n")]);
        let error = run_with(&class, &dev, never).unwrap_err();
        assert!(error.contains("stopped reporting"), "{error}");
    }
}
