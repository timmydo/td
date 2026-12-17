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
        Self::read_files(
            Path::new("/run/td-media/provision"),
            Path::new("/run/td-media/admin.pub"),
        )
    }

    fn read_files(provision: &Path, admin: &Path) -> io::Result<Self> {
        let record = |path: &Path| {
            let bytes =
                crate::td_fs::read_bounded_real_file(path, "live server access", 64 * 1024)?;
            String::from_utf8(bytes).map_err(|_| invalid())
        };
        let provision = record(provision)?;
        let admin = match record(admin) {
            Ok(keys) => Some(keys),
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
        let (username, primary) = self.records()?;
        fingerprints(out, username, primary)?;
        if let Some(admin) = &self.admin {
            fingerprints(out, "td-admin (updates, rollback and reboot)", admin)?;
        } else {
            writeln!(
                out,
                "No administration key supplied. Remote updates are unavailable."
            )?;
        }
        Ok(())
    }
}

fn fingerprints(out: &mut impl Write, account: &str, keys: &str) -> io::Result<()> {
    for (index, line) in keys.split('\n').enumerate() {
        if index >= 64 {
            return Err(invalid());
        }
        fingerprint(out, account, &key_blob(line)?)?;
    }
    Ok(())
}

fn fingerprint(out: &mut impl Write, account: &str, blob: &[u8]) -> io::Result<()> {
    let mut encoded = [0; 44];
    let n = td_encoding::base64_into(&td_fido::digest(blob), &mut encoded).ok_or_else(invalid)?;
    let value =
        std::str::from_utf8(encoded.get(..n).ok_or_else(invalid)?).map_err(|_| invalid())?;
    writeln!(out, "{account}  SHA256:{}", value.trim_end_matches('='))
}

#[cfg(test)]
mod tests {
    use super::*;
    const BLOB: &str = "AAAAC3NzaC1lZDI1NTE5AAAAIAAAAAAAAAAAAAAAAAAAAAAAAAAAAAAAAAAAAAAAAAAA";

    #[test]
    fn each_role_shows_every_fingerprint_and_can_share_a_key() -> io::Result<()> {
        let mut blob = key_blob(&format!("ssh-ed25519 {BLOB}"))?;
        let mut admins = String::new();
        for i in 0..64 {
            if i != 0 {
                admins.push('\n');
            }
            *blob.last_mut().ok_or_else(invalid)? = i;
            admins.push_str(&format!(
                "ssh-ed25519 {} {}",
                td_encoding::base64(&blob),
                "x".repeat(256)
            ));
        }
        let temp = ::td_fs::TempDir::new("server-keys")?;
        let provision = temp.path().join("provision");
        let admin = temp.path().join("admin.pub");
        ::td_fs::replace(
            &provision,
            format!("td-provision-v1\nuser hedy\nssh-ed25519 {BLOB} ordinary\n").as_bytes(),
            0o600,
        )?;
        ::td_fs::replace(&admin, admins.as_bytes(), 0o600)?;
        let access = Access::read_files(&provision, &admin)?;
        assert_eq!(access.admin.as_deref(), Some(admins.as_str()));
        let mut output = Vec::new();
        access.describe(&mut output)?;
        let text = std::str::from_utf8(&output).map_err(|_| invalid())?;
        let mut lines = text.lines();
        let primary = lines
            .next()
            .and_then(|s| s.strip_prefix("hedy  "))
            .ok_or_else(invalid)?;
        let admins_shown = lines
            .map(|s| s.strip_prefix("td-admin (updates, rollback and reboot)  "))
            .collect::<Option<Vec<_>>>()
            .ok_or_else(invalid)?;
        assert_eq!(admins_shown.len(), 64);
        assert_eq!(admins_shown.first().copied(), Some(primary));
        assert_ne!(admins_shown.last().copied(), Some(primary));
        *blob.last_mut().ok_or_else(invalid)? = 64;
        ::td_fs::replace(
            &admin,
            format!("{admins}\nssh-ed25519 {}", td_encoding::base64(&blob)).as_bytes(),
            0o600,
        )?;
        assert!(Access::read_files(&provision, &admin).is_err());
        Ok(())
    }

    #[test]
    fn malformed_grants_and_nonprintable_comments_are_refused() {
        let mut access = Access {
            provision: format!("td-provision-v1\nuser hedy\nssh-ed25519 {BLOB} ordinary\n"),
            admin: None,
        };
        assert!(access.describe(&mut io::sink()).is_ok());
        for invalid in [
            "",
            "ssh-ed25519 invalid",
            "ssh-rsa blob",
            "restrict ssh-ed25519 blob",
            &format!("ssh-ed25519 {BLOB} \x1b[2J"),
            &format!("ssh-ed25519 {BLOB} {}", "x".repeat(257)),
        ] {
            access.admin = Some(format!("ssh-ed25519 {BLOB}\n{invalid}"));
            assert!(access.describe(&mut io::sink()).is_err());
        }
        access.admin = Some(String::new());
        assert!(access.describe(&mut io::sink()).is_err());
        access.admin = None;
        access.provision = access.provision.replace("ordinary", "\x1b[2J");
        assert!(access.describe(&mut io::sink()).is_err());
    }
}
