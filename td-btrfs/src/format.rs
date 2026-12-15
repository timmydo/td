//! Translate disk format failures at the I/O boundary.
use std::io;
pub use td_btrfs_format::format::*;

pub fn invalid(message: impl Into<String>) -> io::Error {
    io::Error::new(io::ErrorKind::InvalidData, message.into())
}

pub(crate) fn format_error(error: td_btrfs_format::Error) -> io::Error {
    io::Error::new(io::ErrorKind::InvalidData, error)
}

pub fn parse_uuid(text: &str) -> io::Result<[u8; 16]> {
    td_btrfs_format::format::parse_uuid(text).map_err(|error| match error {
        td_btrfs_format::Error::UuidShape => invalid(format!("{text:?} is not a canonical UUID")),
        other => format_error(other),
    })
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn disk_errors_keep_their_kind_and_cli_context() {
        let err = format_error(td_btrfs_format::Error::Checksum(SUPER_OFFSET));
        assert_eq!(err.kind(), io::ErrorKind::InvalidData);
        assert_eq!(
            err.to_string(),
            "superblock at byte 65536 fails its checksum"
        );
        assert_eq!(
            parse_uuid("bad")
                .err()
                .map(|error| (error.kind(), error.to_string())),
            Some((
                io::ErrorKind::InvalidData,
                r#""bad" is not a canonical UUID"#.into()
            ))
        );
    }
}
