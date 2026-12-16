//! The order, settings identity and last published key pair have one
//! durability point. Never overwrite a failed write with speculative state.
use crate::acme::{
    challenge::Current,
    order::{Persistence, Settings, State},
    Error,
};
use std::{
    fs::File,
    io::{self, Write},
    path::Path,
    sync::RwLock,
    time::{Duration, Instant},
};

const LIMIT: usize = 104 * 1024;

pub(super) struct Secrets(Vec<u8>);
impl Drop for Secrets {
    fn drop(&mut self) {
        self.0.fill(0);
        std::hint::black_box(&mut self.0);
    }
}

fn field<'a>(bytes: &mut &'a [u8], limit: usize) -> Result<&'a [u8], Error> {
    let (len, rest) = bytes.split_at_checked(4).ok_or(Error::Invalid)?;
    let n = u32::from_be_bytes(len.try_into().map_err(|_| Error::Invalid)?) as usize;
    if n > limit {
        return Err(Error::Capacity);
    }
    let (field, rest) = rest.split_at_checked(n).ok_or(Error::Invalid)?;
    *bytes = rest;
    Ok(field)
}

type Fields<'a> = (&'a [u8], &'a [u8], &'a [u8]);

/// Holds the exclusive lock for the life of the certificate manager.
pub struct Account<'a> {
    guard: File,
    path: &'a Path,
    identity: [u8; 32],
    current: &'a RwLock<Current>,
    alloc: &'a td_alloc::Alloc,
    data: Secrets,
    pub(super) published: bool,
}
impl Drop for Account<'_> {
    fn drop(&mut self) {
        // A concurrent fork can retain a copy of the descriptor until exec.
        let _ = self.guard.unlock();
    }
}

impl<'a> Account<'a> {
    pub fn open(
        path: &'a Path,
        settings: &Settings,
        current: &'a RwLock<Current>,
        alloc: &'a td_alloc::Alloc,
    ) -> Result<Self, Error> {
        use std::os::unix::fs::MetadataExt;
        let parent = path.parent().ok_or(Error::Invalid)?;
        td_fs::check_private_dir(parent).map_err(|_| Error::Database)?;
        let guard = File::open(parent).map_err(|_| Error::Database)?;
        guard.try_lock().map_err(|error| match error {
            std::fs::TryLockError::WouldBlock => Error::Conflict,
            std::fs::TryLockError::Error(_) => Error::Database,
        })?;
        let opened = guard.metadata().map_err(|_| Error::Database)?;
        let owner = std::fs::metadata("/proc/self")
            .map_err(|_| Error::Database)?
            .uid();
        let named = parent.symlink_metadata().map_err(|_| Error::Database)?;
        if named.dev() != opened.dev()
            || named.ino() != opened.ino()
            || opened.uid() != owner
            || !opened.is_dir()
            || opened.mode() & 0o077 != 0
        {
            return Err(Error::Database);
        }
        if let Ok(meta) = path.symlink_metadata() {
            if !meta.is_file()
                || meta.uid() != owner
                || meta.mode() & 0o077 != 0
                || meta.nlink() != 1
            {
                return Err(Error::Database);
            }
        }
        let identity = settings.identity()?;
        let mut account = Self {
            guard,
            path,
            identity,
            current,
            alloc,
            data: Secrets(Vec::new()),
            published: false,
        };
        match td_fs::read_bounded_real_file(path, "ACME checkpoint", LIMIT as u64) {
            Ok(bytes) => {
                account.data = Secrets(bytes);
                account.challenge(&account.resume()?)?;
            }
            Err(e) if e.kind() == io::ErrorKind::NotFound => {
                account.save(&State::initial()?, None)?
            }
            Err(_) => return Err(Error::Database),
        }
        Ok(account)
    }

    fn fields(&self) -> Result<Fields<'_>, Error> {
        let mut bytes = self
            .data
            .0
            .strip_prefix(&self.identity)
            .ok_or(Error::Conflict)?;
        let state = field(&mut bytes, 32768)?;
        let chain = field(&mut bytes, 65536)?;
        let key = field(&mut bytes, 4096)?;
        if !bytes.is_empty() || chain.is_empty() != key.is_empty() {
            return Err(Error::Invalid);
        }
        Ok((state, chain, key))
    }
    pub fn resume(&self) -> Result<State, Error> {
        let (encoded, chain, _) = self.fields()?;
        let state = State::decode(encoded)?;
        if chain.is_empty() != (state.expires_ms == 0) {
            return Err(Error::Invalid);
        }
        Ok(state)
    }
    pub fn pair(&self) -> Result<(&[u8], &[u8]), Error> {
        let (_, chain, key) = self.fields()?;
        Ok((chain, key))
    }
    pub(super) fn challenge(&self, state: &State) -> Result<(), Error> {
        let mut current = self.current.write().map_err(|_| Error::Conflict)?;
        current.token =
            td_alloc::string_in(self.alloc, &state.token).map_err(|_| Error::Capacity)?;
        current.authorization = td_alloc::string_in(self.alloc, &state.key_authorization)
            .map_err(|_| Error::Capacity)?;
        current.expires = Instant::now() + Duration::from_secs(150);
        Ok(())
    }
}

impl Persistence for Account<'_> {
    fn save(&mut self, state: &State, pair: Option<(&[u8], &[u8])>) -> Result<(), Error> {
        let (chain, key) = match pair {
            Some(pair) => pair,
            None if self.data.0.is_empty() => (&[][..], &[][..]),
            None => self.pair()?,
        };
        let encoded = Secrets(state.encode());
        if encoded.0.len() > 32768
            || chain.len() > 65536
            || key.len() > 4096
            || chain.is_empty() != key.is_empty()
            || chain.is_empty() != (state.expires_ms == 0)
        {
            return Err(Error::Capacity);
        }
        let n = 44 + encoded.0.len() + chain.len() + key.len();
        let mut data =
            Secrets(td_alloc::filled_vec(self.alloc, n, 0u8).map_err(|_| Error::Capacity)?);
        let mut out = &mut data.0[..];
        let mut write = || -> io::Result<()> {
            out.write_all(&self.identity)?;
            for value in [encoded.0.as_slice(), chain, key] {
                out.write_all(&(value.len() as u32).to_be_bytes())?;
                out.write_all(value)?;
            }
            Ok(())
        };
        write().map_err(|_| Error::Capacity)?;
        td_fs::replace(self.path, &data.0, 0o600).map_err(|_| Error::Database)?;
        self.data = data;
        self.published |= pair.is_some();
        self.challenge(state)
    }
}
