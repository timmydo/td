//! Best-effort policy for the measured T14s. Keep sysfs latency off
//! the input and audio node assignment path.
use crate::allocation::format_into;
use std::fmt;
use std::fs::OpenOptions;
use std::io::{self, Write};
use std::path::Path;
use std::time::Duration;

pub(super) fn start() {
    if !td_power::t14s() {
        return;
    }
    if let Err(error) = std::thread::Builder::new().spawn(watch) {
        let _ = writeln!(io::stderr().lock(), "td-seatd: power worker: {error}");
    }
}

fn watch() {
    let sys = Path::new("/sys");
    let mut cpu = CpuPolicy::default();
    enable_hda(sys);
    loop {
        if cpu.tick(sys) {
            let _ = writeln!(
                io::stderr().lock(),
                "td-seatd: CPU power preference unavailable"
            );
        }
        std::thread::sleep(Duration::from_secs(10));
    }
}

#[derive(Default)]
struct CpuPolicy {
    applied: Option<bool>,
    failed: bool,
    skip: u8,
}

impl CpuPolicy {
    /// Report the first failure until a successful write or check.
    fn tick(&mut self, sys: &Path) -> bool {
        let supply = on_ac(sys);
        if supply == self.applied && self.skip > 0 {
            self.skip -= 1;
            return false;
        }
        let ok = supply.is_some_and(|ac| apply_cpu(sys, ac));
        let report = !ok && !self.failed;
        self.failed = !ok;
        self.applied = supply.filter(|_| ok);
        self.skip = if ok { 5 } else { 0 };
        report
    }
}

fn on_ac(sys: &Path) -> Option<bool> {
    match read(
        format_args!("{}/class/power_supply/AC/online", sys.display()),
        &mut [0; 8],
    )? {
        "1" => Some(true),
        "0" => Some(false),
        _ => None,
    }
}

fn read<'a>(path: fmt::Arguments<'_>, value: &'a mut [u8]) -> Option<&'a str> {
    let mut buf = [0; 512];
    let path = format_into(&mut buf, path).ok()?;
    td_power::attribute(Path::new(path), value)
}

/// Only existing kernel attributes. Each store is one complete write.
fn store(path: &str, value: &[u8]) -> bool {
    let Ok(mut file) = OpenOptions::new().write(true).truncate(true).open(path) else {
        return false;
    };
    loop {
        match file.write(value) {
            Err(error) if error.kind() == io::ErrorKind::Interrupted => continue,
            result => return result.is_ok_and(|n| n == value.len()),
        }
    }
}

fn enable_hda(sys: &Path) {
    let mut buf = [0; 512];
    let Ok(path) = format_into(
        &mut buf,
        format_args!(
            "{}/module/snd_hda_intel/parameters/power_save",
            sys.display()
        ),
    ) else {
        return;
    };
    if td_power::attribute(Path::new(path), &mut [0; 16]) == Some("0") && !store(path, b"10\n") {
        let _ = writeln!(
            io::stderr().lock(),
            "td-seatd: HDA power saving unavailable"
        );
    }
}

fn apply_cpu(sys: &Path, ac: bool) -> bool {
    let mut ok = true;
    let mut found = false;
    for index in 0..16 {
        let mut storage = [0; 384];
        let Ok(dir) = format_into(
            &mut storage,
            format_args!("{}/devices/system/cpu/cpufreq/policy{index}", sys.display()),
        ) else {
            return false;
        };
        // Smaller CPUs and offline siblings leave gaps.
        match Path::new(dir).try_exists() {
            Ok(true) => {
                found = true;
                ok &= cpu_policy(dir, ac);
            }
            Ok(false) => {}
            Err(_) => ok = false,
        }
    }
    found && ok
}

fn cpu_policy(dir: &str, ac: bool) -> bool {
    if read(format_args!("{dir}/scaling_driver"), &mut [0; 32]) != Some("amd-pstate-epp") {
        return false;
    }
    let mut buf = [0; 512];
    let Ok(path) = format_into(
        &mut buf,
        format_args!("{dir}/energy_performance_preference"),
    ) else {
        return false;
    };
    match (td_power::attribute(Path::new(path), &mut [0; 64]), ac) {
        (Some("balance_performance"), false) => store(path, b"balance_power\n"),
        (Some("balance_power"), true) => store(path, b"balance_performance\n"),
        (Some(_), _) => true,
        (None, _) => false,
    }
}

#[cfg(test)]
mod tests {
    #![allow(clippy::unwrap_used)]
    use super::*;
    use std::fs;

    #[test]
    fn hda_only_enables_a_disabled_timeout() {
        let root = td_fs::TempDir::new("seat-hda").unwrap();
        let dir = root.path().join("module/snd_hda_intel/parameters");
        fs::create_dir_all(&dir).unwrap();
        let path = dir.join("power_save");
        enable_hda(root.path());
        assert!(!path.exists());
        for (initial, expected) in [("0\n", "10\n"), ("3\n", "3\n"), ("0x\n", "0x\n")] {
            fs::write(&path, initial).unwrap();
            enable_hda(root.path());
            assert_eq!(fs::read_to_string(&path).unwrap(), expected);
        }
    }

    fn policy(sys: &Path, index: u8, driver: &str, preference: &str) -> std::path::PathBuf {
        let dir = sys.join(format!("devices/system/cpu/cpufreq/policy{index}"));
        fs::create_dir_all(&dir).unwrap();
        fs::write(dir.join("scaling_driver"), driver).unwrap();
        let path = dir.join("energy_performance_preference");
        fs::write(&path, preference).unwrap();
        path
    }

    #[test]
    fn supply_must_be_known_and_switches_both_ways() {
        let root = td_fs::TempDir::new("seat-power").unwrap();
        let sys = root.path();
        let ac = sys.join("class/power_supply/AC");
        assert_eq!(on_ac(sys), None);
        fs::create_dir_all(&ac).unwrap();
        let online = ac.join("online");
        fs::write(&online, "10\n").unwrap();
        assert_eq!(on_ac(sys), None);
        for cpu in 0..16 {
            policy(sys, cpu, "amd-pstate-epp\n", "balance_performance\n");
        }
        for (power, expected) in [("0\n", "balance_power\n"), ("1\n", "balance_performance\n")] {
            fs::write(&online, power).unwrap();
            assert!(apply_cpu(sys, on_ac(sys).unwrap()));
            for cpu in 0..16 {
                let path = sys.join(format!(
                    "devices/system/cpu/cpufreq/policy{cpu}/energy_performance_preference"
                ));
                assert_eq!(fs::read_to_string(path).unwrap(), expected);
            }
        }
    }

    #[test]
    fn tick_retries_failures_and_refreshes_sparse_policies() {
        let root = td_fs::TempDir::new("seat-power-tick").unwrap();
        let sys = root.path();
        let ac = sys.join("class/power_supply/AC");
        fs::create_dir_all(&ac).unwrap();
        let online = ac.join("online");
        fs::write(&online, "0\n").unwrap();
        let mut cpu = CpuPolicy::default();
        assert!(cpu.tick(sys));
        assert!(!cpu.tick(sys));
        let path = policy(sys, 7, "amd-pstate-epp\n", "balance_performance\n");
        assert!(!cpu.tick(sys));
        assert_eq!(fs::read_to_string(&path).unwrap(), "balance_power\n");
        fs::write(&path, "balance_performance\n").unwrap();
        for _ in 0..5 {
            assert!(!cpu.tick(sys));
            assert_eq!(fs::read_to_string(&path).unwrap(), "balance_performance\n");
        }
        assert!(!cpu.tick(sys));
        assert_eq!(fs::read_to_string(&path).unwrap(), "balance_power\n");
        fs::write(&online, "?\n").unwrap();
        assert!(cpu.tick(sys));
        assert_eq!(fs::read_to_string(&path).unwrap(), "balance_power\n");
        fs::write(&online, "1\n").unwrap();
        assert!(!cpu.tick(sys));
        assert_eq!(fs::read_to_string(&path).unwrap(), "balance_performance\n");
        assert!(!store(root.path().to_str().unwrap(), b"0\n"));
    }

    #[test]
    fn other_preferences_and_drivers_survive_missing_policies() {
        let root = td_fs::TempDir::new("seat-power-missing").unwrap();
        let sys = root.path();
        let foreign = policy(sys, 0, "other\n", "balance_performance\n");
        let manual = policy(sys, 2, "amd-pstate-epp\n", "performance\n");
        let active = policy(sys, 15, "amd-pstate-epp\n", "balance_performance\n");
        assert!(!apply_cpu(sys, false));
        assert_eq!(
            fs::read_to_string(foreign).unwrap(),
            "balance_performance\n"
        );
        assert_eq!(fs::read_to_string(manual).unwrap(), "performance\n");
        assert_eq!(fs::read_to_string(active).unwrap(), "balance_power\n");
    }
}
