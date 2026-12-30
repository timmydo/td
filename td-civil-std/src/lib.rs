//! The system clock and local timezone source for applications using td-civil.
#![forbid(unsafe_code)]

use std::fs::File;
use std::io::{self, Read};
use std::path::Path;
use std::time::{SystemTime, UNIX_EPOCH};
use td_civil::{tzif::MAX_BYTES, Zone};

/// Seconds since the Unix epoch, from the system clock.
pub fn now_unix() -> i64 {
    match SystemTime::now().duration_since(UNIX_EPOCH) {
        Ok(d) => i64::try_from(d.as_secs()).unwrap_or(i64::MAX),
        Err(e) => i64::try_from(e.duration().as_secs())
            .map(|s| -s)
            .unwrap_or(i64::MIN),
    }
}

/// Read the timezone named by an absolute `TZ` path, or /etc/localtime.
/// The file must fit in `scratch` and within the TZif size limit. A missing,
/// malformed or oversized file yields UTC.
pub fn local_zone(scratch: &mut [u8]) -> Zone {
    let tz = std::env::var("TZ").ok();
    zone_from_file(Path::new(tz_file_path(tz.as_deref())), scratch).unwrap_or_else(Zone::utc)
}

fn tz_file_path(tz: Option<&str>) -> &str {
    tz.map(|value| value.strip_prefix(':').unwrap_or(value))
        .filter(|path| path.starts_with('/'))
        .unwrap_or("/etc/localtime")
}

/// Load an explicit TZif path without falling back to another zone.
pub fn zone_from_file(path: &Path, scratch: &mut [u8]) -> Option<Zone> {
    let file = File::open(path).ok()?;
    if !file.metadata().ok()?.is_file() {
        return None;
    }
    let limit = u64::try_from(MAX_BYTES).ok()?.checked_add(1)?;
    // The slice writer refuses overflow even when the file grows during the read.
    let mut remaining = &mut *scratch;
    let len = io::copy(&mut file.take(limit), &mut remaining).ok()?;
    Zone::from_tzif(scratch.get(..usize::try_from(len).ok()?)?)
}

#[cfg(test)]
#[allow(clippy::unwrap_used)]
mod tests {
    use super::*;
    use td_fs::TempDir;

    #[test]
    fn system_clock_and_local_zone_give_a_civil_time() {
        let unix = now_unix();
        assert!((1_577_836_800..7_258_118_400).contains(&unix));
        let (civil, offset) = local_zone(&mut vec![0; MAX_BYTES]).to_local(unix);
        assert!(civil.is_valid());
        assert!((-93_599..=93_599).contains(&offset));
    }

    #[test]
    fn only_absolute_tz_paths_override_localtime() {
        for tz in [
            None,
            Some(""),
            Some("Europe/Paris"),
            Some(":Europe/Paris"),
            Some("EST5EDT"),
        ] {
            assert_eq!(tz_file_path(tz), "/etc/localtime");
        }
        for tz in ["/test/zone", ":/test/zone"] {
            assert_eq!(tz_file_path(Some(tz)), "/test/zone");
        }
    }

    #[test]
    fn loads_a_linked_regular_zone_and_refuses_invalid_or_oversized_files() {
        let mut scratch = vec![0; MAX_BYTES];
        let dir = TempDir::new("civil-zone").unwrap();
        let file = dir.path().join("zone");
        let link = dir.path().join("localtime");
        std::os::unix::fs::symlink(&file, &link).unwrap();
        assert!(zone_from_file(&link, &mut scratch).is_none());
        assert!(zone_from_file(dir.path(), &mut scratch).is_none());
        assert!(zone_from_file(Path::new("/dev/null"), &mut scratch).is_none());
        let mut bytes = Vec::new();
        // Two empty transition tables, each with one local time type and its name.
        let padding = MAX_BYTES - (2 * (44 + 6 + 4) + b"\nIST-5:30\n".len());
        for extra in [padding, 0] {
            bytes.extend_from_slice(b"TZif3");
            bytes.extend_from_slice(&[0; 15]);
            for count in [0_u32, 0, 0, 0, 1, 4 + u32::try_from(extra).unwrap()] {
                bytes.extend_from_slice(&count.to_be_bytes());
            }
            bytes.extend_from_slice(&19_800_i32.to_be_bytes());
            bytes.extend_from_slice(b"\0\0IST\0");
            bytes.resize(bytes.len() + extra, 0);
        }
        bytes.extend_from_slice(b"\nIST-5:30\n");
        assert_eq!(bytes.len(), MAX_BYTES);
        std::fs::write(&file, &bytes).unwrap();
        assert!(zone_from_file(&link, &mut []).is_none());
        let short = scratch.get_mut(..MAX_BYTES - 1).unwrap();
        assert!(zone_from_file(&link, short).is_none());
        assert_eq!(
            zone_from_file(&link, &mut scratch).unwrap().offset_at(0),
            19_800
        );
        std::fs::write(&file, b"TZif3 not really").unwrap();
        assert!(zone_from_file(&link, &mut scratch).is_none());
        bytes.push(0);
        std::fs::write(file, bytes).unwrap();
        assert!(zone_from_file(&link, &mut scratch).is_none());
    }
}
