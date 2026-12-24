//! Operator-approved keys are private to one origin, integrator and store epoch.
use super::*;
use std::os::unix::fs::MetadataExt;
use td_primitives::ec::p256;

const FILE: &str = "credentials";
const HOST: &str = "host";
const MAX_KEYS: usize = 8;
const RECORD: usize = 32 + 32 + p256::PUBLIC_LEN + 1 + 4;

#[derive(Clone, Copy)]
pub(super) struct Credential {
    pub id: Digest32,
    pub handle: Digest32,
    pub public: [u8; p256::PUBLIC_LEN],
    pub backup: u8,
    pub count: u32,
}

type Records = [Option<Credential>; MAX_KEYS];

pub(super) struct Store {
    pub(super) root: Runtime,
    binding: Digest32,
}

fn take<const N: usize>(data: &mut &[u8]) -> io::Result<[u8; N]> {
    let (value, rest) = data.split_first_chunk().ok_or_else(invalid)?;
    *data = rest;
    Ok(*value)
}

fn append(keys: &mut Records, new: Credential) -> io::Result<()> {
    if keys
        .iter()
        .flatten()
        .any(|k| k.id == new.id || k.public == new.public)
    {
        return Err(invalid());
    }
    *keys.iter_mut().find(|k| k.is_none()).ok_or_else(invalid)? = Some(new);
    Ok(())
}

impl Store {
    pub(super) fn open(repo: &Path, path: &Path, host: &str, actor: &str) -> Result<Self, Failure> {
        let parent = directory(
            path.parent()
                .filter(|p| !p.as_os_str().is_empty())
                .unwrap_or(Path::new(".")),
        )?;
        td_fs::private_dir(path)?;
        parent.sync_all()?;
        let root = Runtime::lock(repo, path)?;
        let binding = connect(|db| {
            Objects::open(repo, &db.ready.store_id, false)?;
            let mut hash = Sha256::new();
            hash.update(b"td-forge review passkeys 1\0");
            hash.update(&db.ready.store_id);
            hash.update(&db.ready.store_epoch);
            hash.update(host.as_bytes());
            hash.update(b"\0");
            hash.update(actor.as_bytes());
            Ok(hash.finalize())
        })?;
        let store = Self { root, binding };
        store.bind_host(host)?;
        Ok(store)
    }

    /// Passkeys are scoped to one host. A handler started for another host
    /// than the recorded one resets them before recording its own, so a
    /// crash between the two repeats the reset. An absent record adopts
    /// the current host.
    fn bind_host(&self, host: &str) -> io::Result<()> {
        let mut scratch = [0; 128];
        let file = self.root.path(&mut scratch, HOST)?;
        let mut buf = [0; 256];
        let recorded = match td_fs::open_real_file(file, "review passkey host") {
            Ok((mut input, meta)) => {
                if meta.uid() != self.root.dir().metadata()?.uid()
                    || meta.mode() & 0o7777 != 0o600
                    || meta.nlink() != 1
                {
                    return Err(invalid());
                }
                let n = io::copy(&mut (&mut input).take(256), &mut &mut buf[..])? as usize;
                Some(buf.get(..n).filter(|_| n < 256).ok_or_else(invalid)?)
            }
            Err(e) if e.kind() == io::ErrorKind::NotFound => None,
            Err(e) => return Err(e),
        };
        if recorded == Some(host.as_bytes()) {
            return Ok(());
        }
        if recorded.is_some() {
            self.reset()?;
            writeln!(
                io::stderr(),
                "td-forge: review host is now {host}, revoked all passkeys"
            )?;
        }
        td_fs::replace_stream_strict(
            self.root.dir(),
            HOST.as_ref(),
            0o600,
            |out| out.write_all(host.as_bytes()),
            |tmp, dest| std::fs::rename(tmp, dest),
        )?;
        Ok(())
    }

    // Read under the session lock. Even an uncertain post-rename failure
    // cannot leave a revoked key usable through a stale in-memory copy.
    fn load(&self) -> io::Result<Records> {
        let mut entries = [None; MAX_KEYS];
        let mut scratch = [0; 128];
        let file = self.root.path(&mut scratch, FILE)?;
        let (mut input, meta) = match td_fs::open_real_file(file, "review passkeys") {
            Ok(pair) => pair,
            Err(e) if e.kind() == io::ErrorKind::NotFound => return Ok(entries),
            Err(e) => return Err(e),
        };
        if meta.uid() != self.root.dir().metadata()?.uid()
            || meta.mode() & 0o7777 != 0o600
            || meta.nlink() != 1
        {
            return Err(invalid());
        }
        let mut buf = [0; 64 + RECORD * MAX_KEYS];
        let data = buf
            .get_mut(..usize::try_from(meta.len()).map_err(|_| invalid())?)
            .ok_or_else(invalid)?;
        input.read_exact(data)?;
        let (mut rows, checksum) = data.split_last_chunk::<32>().ok_or_else(invalid)?;
        if input.read(&mut [0])? != 0
            || &Sha256::digest(rows) != checksum
            || take::<32>(&mut rows)? != self.binding
        {
            return Err(invalid());
        }
        while !rows.is_empty() {
            let id = take(&mut rows)?;
            let handle = take(&mut rows)?;
            let public = take::<{ p256::PUBLIC_LEN }>(&mut rows)?;
            let [backup] = take(&mut rows)?;
            let count = u32::from_be_bytes(take(&mut rows)?);
            if !matches!(backup, 0 | 8 | 24) || p256::uncompressed(&public).is_err() {
                return Err(invalid());
            }
            append(
                &mut entries,
                Credential {
                    id,
                    handle,
                    public,
                    backup,
                    count,
                },
            )?;
        }
        Ok(entries)
    }

    fn save(&self, entries: &Records) -> io::Result<()> {
        td_fs::replace_stream_strict(
            self.root.dir(),
            FILE.as_ref(),
            0o600,
            |out| {
                let mut hash = Sha256::new();
                let mut write = |field: &[u8]| {
                    hash.update(field);
                    out.write_all(field)
                };
                write(&self.binding)?;
                for k in entries.iter().flatten() {
                    write(&k.id)?;
                    write(&k.handle)?;
                    write(&k.public)?;
                    write(&[k.backup])?;
                    write(&k.count.to_be_bytes())?;
                }
                out.write_all(&hash.finalize())
            },
            |tmp, dest| std::fs::rename(tmp, dest),
        )?;
        Ok(())
    }

    pub(super) fn fingerprints(&self) -> io::Result<[Option<Digest32>; MAX_KEYS]> {
        Ok(self
            .load()?
            .map(|key| key.map(|k| Sha256::digest(&k.public))))
    }

    pub(super) fn reset(&self) -> io::Result<()> {
        self.save(&[None; MAX_KEYS])
    }

    pub(super) fn enroll(&self, credential: Credential) -> io::Result<()> {
        let mut keys = self.load()?;
        append(&mut keys, credential)?;
        self.save(&keys)
    }

    pub(super) fn authenticate(
        &self,
        id: Digest32,
        check: impl FnOnce(&mut Credential) -> Option<()>,
    ) -> io::Result<()> {
        let mut keys = self.load()?;
        let key = keys
            .iter_mut()
            .flatten()
            .find(|k| k.id == id)
            .ok_or_else(invalid)?;
        let before = (key.count, key.backup);
        check(key).ok_or_else(invalid)?;
        if (key.count, key.backup) != before {
            self.save(&keys)?;
        }
        Ok(())
    }
}

#[cfg(test)]
mod tests {
    #![allow(clippy::unwrap_used)]
    use super::*;
    use td_fs::TempDir;

    #[test]
    fn credentials_are_bounded_and_only_read_from_private_state() {
        let repo = TempDir::new("forge-pass-repo").unwrap();
        let root = TempDir::new("forge-pass-keys").unwrap();
        assert!(Store::open(
            repo.path(),
            &root.join("missing/keys"),
            "review.test",
            "alex"
        )
        .is_err());
        assert!(!root.join("missing").exists());
        let mut store = Store {
            root: Runtime::lock(repo.path(), root.path()).unwrap(),
            binding: [0; 32],
        };
        assert!(Runtime::lock(repo.path(), root.path()).is_err());
        let key = |i| Credential {
            id: [i; 32],
            handle: [i; 32],
            public: p256::SecretKey::from_bytes(&[i; 32])
                .unwrap()
                .public_key()
                .unwrap(),
            backup: 0,
            count: 0,
        };
        for i in 1..=MAX_KEYS as u8 {
            store.enroll(key(i)).unwrap();
        }
        assert!(store.enroll(key(9)).is_err());
        store.binding = [1; 32];
        assert!(store.load().is_err());
        store.binding = [0; 32];
        assert_eq!(store.load().unwrap().iter().flatten().count(), MAX_KEYS);
        let file = root.join(FILE);
        let mut data = std::fs::read(&file).unwrap();
        *data.last_mut().unwrap() ^= 1;
        std::fs::write(&file, data).unwrap();
        assert!(store.load().is_err());
        store.reset().unwrap();
        assert!(store.load().unwrap().iter().all(Option::is_none));
        let other = root.join("other");
        std::fs::rename(&file, &other).unwrap();
        std::os::unix::fs::symlink(&other, &file).unwrap();
        assert!(store.load().is_err());
        store.reset().unwrap();
        assert!(file.symlink_metadata().unwrap().is_file());
    }

    #[test]
    fn challenge_slots_expire_and_recover() {
        let repo = TempDir::new("forge-ephemeral-repo").unwrap();
        let root = TempDir::new("forge-ephemeral-keys").unwrap();
        let mut passkeys = Passkeys::new(Store {
            root: Runtime::lock(repo.path(), root.path()).unwrap(),
            binding: [0; 32],
        });
        let now = Instant::now();
        let mut active = [None; 16];
        for _ in 0..32 {
            passkeys
                .submit("review.test", "signin", None, now, &mut active)
                .unwrap();
        }
        assert!(passkeys
            .submit(
                "review.test",
                "signin",
                None,
                now + PENDING - Duration::from_secs(1),
                &mut active
            )
            .is_err());
        passkeys
            .submit("review.test", "signin", None, now + PENDING, &mut active)
            .unwrap();
        assert!(active.iter().all(Option::is_none));
    }
}
