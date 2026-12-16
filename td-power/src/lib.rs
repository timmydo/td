//! Read-only laptop identification for model-specific power policy.
#![forbid(unsafe_code)]

use std::fs::File;
use std::io::Read;
use std::path::Path;

/// Read a short sysfs attribute including its final newline. An oversized
/// value must never match by truncation.
pub fn attribute<'a>(path: &Path, storage: &'a mut [u8]) -> Option<&'a str> {
    read_attribute(File::open(path).ok()?, storage)
}

fn read_attribute(mut file: impl Read, storage: &mut [u8]) -> Option<&str> {
    let mut used = 0;
    loop {
        let mut extra = [0];
        let rest = if used == storage.len() {
            &mut extra[..]
        } else {
            storage.get_mut(used..)?
        };
        let count = match file.read(rest) {
            Err(error) if error.kind() == std::io::ErrorKind::Interrupted => continue,
            result => result.ok()?,
        };
        if count == 0 {
            return std::str::from_utf8(storage.get(..used)?)
                .ok()?
                .strip_suffix('\n');
        }
        if used == storage.len() {
            return None;
        }
        used += count;
    }
}

/// The AMD ThinkPad T14s Gen 4 machine type measured in KERNEL-POWER.md.
pub fn t14s() -> bool {
    fn dmi<'a>(path: &str, buf: &'a mut [u8; 64]) -> Option<&'a str> {
        attribute(Path::new(path), buf)
    }
    matches_t14s(
        dmi("/sys/class/dmi/id/sys_vendor", &mut [0; 64]),
        dmi("/sys/class/dmi/id/product_version", &mut [0; 64]),
        dmi("/sys/class/dmi/id/product_name", &mut [0; 64]),
    )
}

fn matches_t14s(vendor: Option<&str>, version: Option<&str>, product: Option<&str>) -> bool {
    vendor == Some("LENOVO")
        && version == Some("ThinkPad T14s Gen 4")
        && product.is_some_and(|name| name.starts_with("21F9"))
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn require_a_complete_attribute() {
        let mut buf = [0; 5];
        assert_eq!(read_attribute(&b"abcd\n"[..], &mut buf), Some("abcd"));
        assert_eq!(read_attribute(&b"abcd\nx"[..], &mut buf), None);
        assert_eq!(read_attribute(&b"abc\n"[..], &mut buf), Some("abc"));
        assert_eq!(read_attribute(&b"abc"[..], &mut buf), None);
        assert_eq!(read_attribute(&b"abc\nx"[..], &mut buf), None);
        assert_eq!(read_attribute(&b"\xff\n"[..], &mut buf), None);
    }

    #[test]
    fn only_the_measured_machine_type_opts_in() {
        let vendor = Some("LENOVO");
        let version = Some("ThinkPad T14s Gen 4");
        let product = Some("21F9S0JF30");
        assert!(matches_t14s(vendor, version, product));
        assert!(!matches_t14s(vendor, version, Some("21F6S0JF30")));
        assert!(!matches_t14s(vendor, Some("ThinkPad T14 Gen 4"), product));
        assert!(!matches_t14s(Some("other"), version, product));
        assert!(!matches_t14s(vendor, version, None));
    }
}
