//! The PDF standard security handler for AESV3 (ISO 32000-2 §7.6).
use crate::{store::Store, Dict, Effort, Error, Object, Value};

/// The direct fields of a standard revision 5 or 6 encryption dictionary.
pub struct Credentials<'a> {
    pub revision: u8,
    pub user: &'a [u8; 48],
    pub owner: &'a [u8; 48],
    pub ue: &'a [u8; 32],
    pub oe: &'a [u8; 32],
    pub permissions: i32,
    pub perms: &'a [u8; 16],
    pub metadata: bool,
}

/// Authenticate a supplied password and validate permissions. The reader
/// neither retains the password nor depends on the cipher implementation.
pub trait Authenticate {
    fn authenticate(&self, fields: &Credentials<'_>, effort: &mut Effort)
        -> Result<FileKey, Error>;
}

type Decrypt = fn(&[u8; 32], &[u8; 16], &mut [[u8; 16]]);

pub struct FileKey {
    key: [u8; 32],
    decrypt: Decrypt,
    owner: bool,
}

impl FileKey {
    /// `decrypt` decrypts complete blocks of AES-256-CBC in place.
    pub fn new(key: [u8; 32], decrypt: Decrypt, owner: bool) -> Self {
        Self {
            key,
            decrypt,
            owner,
        }
    }

    pub(crate) fn open(&self, data: &mut [u8], effort: &mut Effort) -> Result<usize, Error> {
        effort.charge_len(data.len())?;
        if data.is_empty() {
            return Ok(0);
        }
        let (iv, ciphertext) = data.split_first_chunk_mut::<16>().ok_or(Error::Encrypted)?;
        let (blocks, tail) = ciphertext.as_chunks_mut::<16>();
        if blocks.is_empty() || !tail.is_empty() {
            return Err(Error::Encrypted);
        }
        (self.decrypt)(&self.key, iv, blocks);
        let pad = *ciphertext.last().ok_or(Error::Encrypted)?;
        if !(1..=16).contains(&pad)
            || ciphertext
                .iter()
                .rev()
                .take(pad as usize)
                .any(|&b| b != pad)
        {
            return Err(Error::Encrypted);
        }
        let len = ciphertext.len() - pad as usize;
        data.copy_within(16..16 + len, 0);
        Ok(len)
    }
}

impl Drop for FileKey {
    fn drop(&mut self) {
        self.key.fill(0);
        core::hint::black_box(&mut self.key);
    }
}

pub(crate) struct Security {
    pub key: FileKey,
    pub strings: bool,
    streams: bool,
    embedded: bool,
    metadata: bool,
    pub copy: bool,
    filters: Value,
}

fn field<'a>(store: &'a Store, dict: Dict, name: &[u8]) -> Object<'a> {
    store.object(store.dict_get(dict, name).unwrap_or(Value::NULL))
}

fn bytes<const N: usize>(obj: Object<'_>) -> Result<&[u8; N], Error> {
    let Object::String(data) = obj else {
        return Err(Error::Encrypted);
    };
    data.try_into().map_err(|_| Error::Encrypted)
}

fn filter(
    store: &Store,
    filters: Value,
    name: Object<'_>,
    effort: &mut Effort,
) -> Result<bool, Error> {
    let name = match name {
        Object::Null | Object::Name(b"Identity") => return Ok(false),
        Object::Name(n) => n,
        _ => return Err(Error::Encrypted),
    };
    let Object::Dict(cf) = store.object(filters) else {
        return Err(Error::Encrypted);
    };
    effort.charge_len(cf.len())?;
    let Object::Dict(d) = field(store, cf, name) else {
        return Err(Error::Encrypted);
    };
    effort.charge_len(d.len() * 2)?;
    match (field(store, d, b"CFM"), field(store, d, b"Length")) {
        (Object::Name(b"AESV3"), Object::Null | Object::Int(32)) => Ok(true),
        (Object::Name(b"None") | Object::Null, _) => Ok(false),
        _ => Err(Error::Encrypted),
    }
}

impl Security {
    pub fn new(
        store: &Store,
        dict: Dict,
        auth: &dyn Authenticate,
        effort: &mut Effort,
    ) -> Result<Self, Error> {
        effort.charge_len(dict.len() * 16)?;
        let get = |name: &[u8]| field(store, dict, name);
        if get(b"Filter") != Object::Name(b"Standard")
            || get(b"V") != Object::Int(5)
            || !matches!(get(b"Length"), Object::Null | Object::Int(256))
        {
            return Err(Error::Encrypted);
        }
        let (Object::Int(revision @ (5 | 6)), Object::Int(p)) = (get(b"R"), get(b"P")) else {
            return Err(Error::Encrypted);
        };
        let metadata = match get(b"EncryptMetadata") {
            Object::Null => true,
            Object::Bool(b) => b,
            _ => return Err(Error::Encrypted),
        };
        let filters = store.dict_get(dict, b"CF").unwrap_or(Value::NULL);
        let streams = filter(store, filters, get(b"StmF"), effort)?;
        let strings = filter(store, filters, get(b"StrF"), effort)?;
        let embedded = match get(b"EFF") {
            Object::Null => streams,
            obj => filter(store, filters, obj, effort)?,
        };
        let fields = Credentials {
            revision: revision as u8,
            user: bytes(get(b"U"))?,
            owner: bytes(get(b"O"))?,
            ue: bytes(get(b"UE"))?,
            oe: bytes(get(b"OE"))?,
            permissions: i32::try_from(p).map_err(|_| Error::Encrypted)?,
            perms: bytes(get(b"Perms"))?,
            metadata,
        };
        let key = auth.authenticate(&fields, effort)?;
        let copy = key.owner || fields.permissions & 16 != 0;
        Ok(Self {
            key,
            strings,
            streams,
            embedded,
            metadata,
            copy,
            filters,
        })
    }

    pub fn stream(
        &self,
        store: &Store,
        dict: Dict,
        crypt: Option<Value>,
        effort: &mut Effort,
    ) -> Result<bool, Error> {
        effort.charge_len(dict.len())?;
        let kind = field(store, dict, b"Type");
        if kind == Object::Name(b"XRef") || (kind == Object::Name(b"Metadata") && !self.metadata) {
            return Ok(false);
        }
        if let Some(param) = crypt {
            let name = match store.object(param) {
                Object::Null => Object::Null,
                Object::Dict(d) => {
                    effort.charge_len(d.len())?;
                    field(store, d, b"Name")
                }
                _ => return Err(Error::Encrypted),
            };
            return filter(store, self.filters, name, effort);
        }
        Ok(if kind == Object::Name(b"EmbeddedFile") {
            self.embedded
        } else {
            self.streams
        })
    }
}
