//! Protocol code shared with the isolated HTTP build.
#![cfg_attr(not(test), no_std)]
#![forbid(unsafe_code)]

#[path = "../../td-http/src/config/endpoint.rs"]
pub mod endpoint;
#[path = "../../td-http/src/config/values.rs"]
pub mod values;

#[cfg(test)]
mod tests {
    use super::values::{certificate_name, dns_name};

    #[test]
    fn configured_names_leave_room_for_derived_names() {
        let label = "a".repeat(63);
        let configured = format!("{label}.{label}.{label}.{}", "b".repeat(51));
        let derived = format!("challenge.{configured}");
        assert!(dns_name(&configured).is_ok());
        assert!(dns_name(&derived).is_err());
        assert!(certificate_name(&derived).is_ok());
        assert!(certificate_name(&format!("{derived}a")).is_err());
        for name in ["", "a..test", "-test", "a-.test", "a.42", "a.test."] {
            assert!(dns_name(name).is_err());
            assert!(certificate_name(name).is_err());
        }
    }
}
