//! Protocol code shared with the isolated HTTP build.
#![cfg_attr(not(test), no_std)]
#![forbid(unsafe_code)]

#[path = "../../td-http/src/config/endpoint.rs"]
pub mod endpoint;
#[path = "../../td-http/src/http_request.rs"]
pub mod request;
#[path = "../../td-http/src/config/values.rs"]
pub mod values;

#[path = "../../td-http/src/outgoing.rs"]
pub mod outgoing;

#[path = "../../td-http/src/reply.rs"]
pub mod reply;

#[path = "../../td-https/src/scgi.rs"]
pub mod scgi;

#[path = "../../td-https/src/gateway.rs"]
pub mod gateway;

#[path = "../../td-https/src/admission.rs"]
pub mod admission;

#[cfg(test)]
mod tests {
    use super::request::{decode_component, Error};
    use super::values::{certificate_name, dns_name};

    #[test]
    fn decoded_components_distinguish_syntax_and_capacity() {
        let mut out = [0; 3];
        assert_eq!(decode_component("%e2%82%ac", &mut out), Ok("€"));
        assert_eq!(decode_component("a+b", &mut out), Ok("a+b"));
        assert_eq!(decode_component("abcd", &mut out), Err(Error::Limit));
        for bad in ["%", "%a", "%ff", "%xz"] {
            assert_eq!(decode_component(bad, &mut out), Err(Error::Syntax));
        }
    }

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
