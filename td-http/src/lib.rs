//! HTTP/1.1 framing, HTTPS URI validation and bounded single-origin exchanges.
#![forbid(unsafe_code)]

pub mod config {
    pub mod endpoint;
    pub mod values;
}
#[path = "http_request.rs"]
mod framing;
pub mod http_request {
    pub use crate::framing::*;
    use td_transport::ports::Error as TransportError;
    pub fn decode_uri_component<'a>(
        value: &str,
        out: &'a mut [u8],
    ) -> Result<&'a str, TransportError> {
        decode_component(value, out).map_err(|error| match error {
            Error::Limit => TransportError::Capacity,
            _ => TransportError::Invalid,
        })
    }
}
use config::endpoint;
pub mod outbound_http;
mod outgoing;
mod reply;
