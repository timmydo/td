//! Granted private pathname endpoints: the transport's Unix connector
//! (`transport::Client::with_unix`) reaches them, never resolving a name
//! and never falling back to TCP.
use std::io;
use td_fs::SocketPath;

pub(super) const MAX_ENDPOINTS: usize = 64;

pub(super) fn endpoint(text: &str) -> io::Result<SocketPath> {
    if text.bytes().any(|byte| byte.is_ascii_control()) {
        return Err(io::Error::new(
            io::ErrorKind::InvalidInput,
            "Unix endpoint contains a control byte",
        ));
    }
    SocketPath::new(std::path::Path::new(text))
}
