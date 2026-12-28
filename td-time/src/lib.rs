//! Time settings, SNTP packets and synchronization policy.
#![cfg_attr(not(test), no_std)]
#![forbid(unsafe_code)]

use core::time::Duration;

pub mod ntp;

/// The consent readers also compile this source with their own prelude.
pub mod request {
    use td_std::prelude::*;
    include!("request.rs");
}

/// Why the service leaves a clock as it is until a person sets it.
pub const TOO_FAR: &str = "clock differs by more than one day; manual correction required";

pub fn automatic_time(current: u64, observed: u64, enabled: bool) -> Result<u64, &'static str> {
    if !enabled {
        return Err("automatic synchronization was disabled");
    }
    request::check_epoch(observed / 1000)?;
    if current.abs_diff(observed) > 86_400_000 {
        return Err(TOO_FAR);
    }
    Ok(observed)
}

pub fn resumed(boot_elapsed: u64, awake_elapsed: Duration) -> bool {
    u128::from(boot_elapsed) > awake_elapsed.as_millis().saturating_add(5000)
}
