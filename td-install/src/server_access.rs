//! Public account grants from the same read-only medium as the deployment.
use std::io::{self, Write};
use std::path::Path;

pub struct Access {
    provision: String,
    pub admin: Option<String>,
}

fn invalid() -> io::Error {
    io::Error::new(
        io::ErrorKind::InvalidData,
        "invalid server installation provision",
    )
}

fn key_blob(line: &str) -> io::Result<[u8; 51]> {
    let mut fields = line.splitn(3, ' ');
    let mut bytes = [0; 51];
    if fields.next() != Some("ssh-ed25519") {
        return Err(invalid());
    }
    let blob = fields.next().ok_or_else(invalid)?;
    if blob.len() != 68
        || td_encoding::from_base64_into(blob.as_bytes(), &mut bytes) != Some(51)
        || !bytes.starts_with(b"\0\0\0\x0bssh-ed25519\0\0\0\x20")
        || fields
            .next()
            .is_some_and(|s| s.len() > 256 || !s.bytes().all(|b| (32..127).contains(&b)))
    {
        return Err(invalid());
    }
    Ok(bytes)
}

impl Access {
    pub fn read() -> io::Result<Self> {
        let record = |path, limit| {
            let bytes =
                crate::td_fs::read_bounded_real_file(Path::new(path), "live server access", limit)?;
            String::from_utf8(bytes).map_err(|_| invalid())
        };
        let provision = record("/run/td-media/provision", 65536)?;
        let admin = match record("/run/td-media/admin.pub", 512) {
            Ok(key) => Some(key),
            Err(e) if e.kind() == io::ErrorKind::NotFound => None,
            Err(e) => return Err(e),
        };
        let access = Self { provision, admin };
        access.describe(&mut io::sink())?;
        Ok(access)
    }

    pub fn records(&self) -> io::Result<(&str, &str)> {
        let (username, keys) = self
            .provision
            .strip_prefix("td-provision-v1\nuser ")
            .and_then(|s| s.split_once('\n'))
            .ok_or_else(invalid)?;
        if username.len() > 32
            || !username
                .as_bytes()
                .first()
                .is_some_and(u8::is_ascii_lowercase)
            || !username
                .bytes()
                .all(|b| b.is_ascii_lowercase() || b.is_ascii_digit() || matches!(b, b'-' | b'_'))
        {
            return Err(invalid());
        }
        Ok((username, keys.strip_suffix('\n').ok_or_else(invalid)?))
    }

    pub fn describe(&self, out: &mut impl Write) -> io::Result<()> {
        let admin = self.admin.as_deref().map(key_blob).transpose()?;
        let (username, primary) = self.records()?;
        for (index, line) in primary.split('\n').enumerate() {
            let blob = key_blob(line)?;
            if index >= 64 || admin.as_ref() == Some(&blob) {
                return Err(invalid());
            }
            fingerprint(out, username, &blob)?;
        }
        if let Some(blob) = admin {
            fingerprint(out, "td-admin (updates, rollback and reboot)", &blob)?;
        } else {
            writeln!(
                out,
                "No administration key supplied. Remote updates are unavailable."
            )?;
        }
        Ok(())
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    const BLOB: &str = "AAAAC3NzaC1lZDI1NTE5AAAAIAAAAAAAAAAAAAAAAAAAAAAAAAAAAAAAAAAAAAAAAAAA";

    #[test]
    fn disjoint_blobs_and_printable_comments_are_required() {
        let mut access = Access {
            provision: format!("td-provision-v1\nuser hedy\nssh-ed25519 {BLOB} ordinary\n"),
            admin: None,
        };
        assert!(access.describe(&mut io::sink()).is_ok());
        access.admin = Some(format!("ssh-ed25519 {BLOB} alternate comment"));
        assert!(access.describe(&mut io::sink()).is_err());
        access.admin = None;
        access.provision = access.provision.replace("ordinary", "\x1b[2J");
        assert!(access.describe(&mut io::sink()).is_err());
    }
}

fn fingerprint(out: &mut impl Write, account: &str, blob: &[u8]) -> io::Result<()> {
    let mut encoded = [0; 44];
    let n = td_encoding::base64_into(&td_fido::digest(blob), &mut encoded).ok_or_else(invalid)?;
    let value =
        std::str::from_utf8(encoded.get(..n).ok_or_else(invalid)?).map_err(|_| invalid())?;
    writeln!(out, "{account}  SHA256:{}", value.trim_end_matches('='))
}
