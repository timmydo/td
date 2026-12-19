//! Fixed public files only. Never follow an entry to another path.
use super::{atom, invalid, retry, transport};
use std::io::{self, Read};
use std::path::Path;

pub(crate) fn delegation(role: &str) -> Option<(&'static str, &str)> {
    let mut words = role.split(' ');
    match (words.next()?, words.next(), words.next(), words.next()) {
        ("agent", Some(name), Some(grant), None) if atom(name) && atom(grant) => {
            Some(("Agent", name))
        }
        ("builder", Some(name), None, None) if atom(name) => Some(("Ready builder", name)),
        ("worker", Some(name), None, None) if atom(name) => Some(("Check worker", name)),
        ("advisor", Some(name), None, None) if atom(name) => Some(("Review worker", name)),
        ("reader", None, None, None) => Some(("Read main", "")),
        ("backup", None, None, None) => Some(("Backup export", "All submissions and reports")),
        ("retry", ..) => retry(role).map(|[name, ..]| ("Retry one job", name)),
        _ => None,
    }
}

#[derive(Clone, Copy)]
pub(crate) enum Source {
    Operators,
    Delegates,
    Publisher(&'static str),
    Hosts,
    Server,
}

pub(crate) enum List<'a> {
    Text(&'a str),
    Local,
}

fn read<'a>(path: &str, buf: &'a mut [u8]) -> io::Result<&'a str> {
    let (file, _) = td_fs::open_real_file(Path::new(path), "public keys")?;
    let mut reader = file.take(buf.len() as u64);
    let len = io::copy(&mut reader, &mut &mut *buf)? as usize;
    let data = buf
        .get(..len)
        .filter(|_| len < buf.len())
        .ok_or_else(invalid)?;
    std::str::from_utf8(data).map_err(|_| invalid())
}

impl Source {
    pub(crate) fn load(self, buf: &mut [u8]) -> io::Result<List<'_>> {
        let path = match self {
            Self::Operators => "/var/lib/td/forge-key",
            Self::Delegates => "/var/home/td-git/.ssh/authorized_keys",
            Self::Hosts => "/var/lib/td/forge-hosts",
            Self::Server => "/var/lib/td/ssh/ssh_host_ed25519_key.pub",
            Self::Publisher(name) => {
                let (config, public) = transport::public_files(name)?;
                if matches!(
                    read(config, &mut [0; 1025])?.trim_end(),
                    "local sha1" | "local sha256"
                ) {
                    return Ok(List::Local);
                }
                public
            }
        };
        match read(path, buf) {
            Err(e) if matches!(self, Self::Delegates) && e.kind() == io::ErrorKind::NotFound => {
                Ok(List::Text(""))
            }
            result => result.map(List::Text),
        }
    }
}

#[cfg(test)]
#[allow(clippy::unwrap_used)]
mod tests {
    use super::*;
    #[test]
    fn bounded_lists_require_regular_files() {
        let dir = td_fs::TempDir::new("key-inventory").unwrap();
        let file = dir.join("list");
        let link = dir.join("link");
        std::fs::write(&file, "abc").unwrap();
        std::os::unix::fs::symlink(&file, &link).unwrap();
        assert!(read(link.to_str().unwrap(), &mut [0; 4]).is_err());
        assert_eq!(read(file.to_str().unwrap(), &mut [0; 4]).unwrap(), "abc");
        assert!(read(file.to_str().unwrap(), &mut [0; 3]).is_err());
    }
}
