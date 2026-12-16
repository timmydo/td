//! HTTP/1.1 framing, HTTPS URI validation and bounded single-origin exchanges.
#![forbid(unsafe_code)]

pub mod config {
    pub mod endpoint;
    pub mod values;
}
pub mod http_request;
pub mod outbound_http;
