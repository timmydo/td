//! The filename is also one word on the compositor's control socket.

use core::fmt;

#[derive(Clone, Copy, Debug, Eq, PartialEq)]
pub struct Name {
    bytes: [u8; 255],
    len: u8,
}

impl Name {
    pub fn parse(text: &str) -> Result<Self, &'static str> {
        if !text
            .as_bytes()
            .first()
            .is_some_and(u8::is_ascii_alphanumeric)
            || !text
                .bytes()
                .all(|b| b.is_ascii_alphanumeric() || b"-_.".contains(&b))
        {
            return Err("a job name must start with an ASCII letter or digit and use only letters, digits, dash, dot or underscore");
        }
        let mut bytes = [0; 255];
        let len =
            u8::try_from(text.len()).map_err(|_| "job name exceeds the filesystem's 255 bytes")?;
        bytes
            .get_mut(..text.len())
            .ok_or("job name too long")?
            .copy_from_slice(text.as_bytes());
        Ok(Self { bytes, len })
    }

    pub fn as_str(&self) -> &str {
        self.bytes
            .get(..usize::from(self.len))
            .and_then(|bytes| core::str::from_utf8(bytes).ok())
            .unwrap_or_default()
    }
}

impl fmt::Display for Name {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        f.write_str(self.as_str())
    }
}
