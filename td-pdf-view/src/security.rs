//! ISO 32000-2 §7.6.4. Keep the variable-round password protocol here,
//! separate from td-primitives' fixed-time cipher implementations.
use td_pdf::{Authenticate, Credentials, Effort, Error, FileKey};
use td_primitives::{
    aes_gcm::{cbc_decrypt_256, cbc_encrypt_128},
    ct,
    sha::{Digest, Sha256, Sha384, Sha512},
};

struct HashScratch {
    k: [u8; 64],
    buffer: [u8; 64 * (127 + 64 + 48)],
}

impl Drop for HashScratch {
    fn drop(&mut self) {
        ct::zero(&mut self.k);
        ct::zero(&mut self.buffer);
    }
}

pub struct Password {
    bytes: [u8; 127],
    len: usize,
}

impl Password {
    pub fn new() -> Self {
        Self {
            bytes: [0; 127],
            len: 0,
        }
    }

    fn text(&self) -> &str {
        self.bytes
            .get(..self.len)
            .and_then(|b| core::str::from_utf8(b).ok())
            .unwrap_or("")
    }

    pub fn count(&self) -> usize {
        self.text().chars().count()
    }

    pub fn type_text(&mut self, s: &str) {
        let end = self.len.saturating_add(s.len());
        if let Some(space) = self.bytes.get_mut(self.len..end) {
            space.copy_from_slice(s.as_bytes());
            self.len = end;
        }
    }

    pub fn erase(&mut self) {
        if let Some((start, _)) = self.text().char_indices().next_back() {
            if let Some(tail) = self.bytes.get_mut(start..) {
                ct::zero(tail);
            }
            self.len = start;
        }
    }

    // Algorithms 2.A and 2.B. At most 287 rounds. The largest round
    // takes 64 copies of a password, SHA-512 digest and the full U.
    fn hash(
        &self,
        revision: u8,
        salt: &[u8],
        user: &[u8],
        effort: &mut Effort,
    ) -> Result<[u8; 32], Error> {
        let password = self.text().as_bytes();
        effort.charge((password.len() + salt.len() + user.len()) as u64)?;
        let mut initial = Sha256::new();
        initial.update(password);
        initial.update(salt);
        initial.update(user);
        let mut digest = initial.finalize();
        if revision == 5 {
            return Ok(digest);
        }
        let HashScratch { k, buffer } = &mut HashScratch {
            k: [0; 64],
            buffer: [0; 64 * (127 + 64 + 48)],
        };
        let (first, _) = k.split_at_mut(32);
        first.copy_from_slice(&digest);
        ct::zero(&mut digest);
        let mut n = 32;

        for round in 1..=287usize {
            let size = password.len() + n + user.len();
            effort.charge((size * 64) as u64)?;
            let data = buffer.get_mut(..size * 64).ok_or(Error::Encrypted)?;
            let key = k.get(..n).ok_or(Error::Encrypted)?;
            for part in data.chunks_exact_mut(size) {
                let (p, rest) = part.split_at_mut(password.len());
                let (h, u) = rest.split_at_mut(n);
                p.copy_from_slice(password);
                h.copy_from_slice(key);
                u.copy_from_slice(user);
            }
            let (key, iv) = key.split_first_chunk::<16>().ok_or(Error::Encrypted)?;
            let iv = iv.first_chunk::<16>().ok_or(Error::Encrypted)?;
            cbc_encrypt_128(key, iv, data.as_chunks_mut::<16>().0);
            let sum: usize = data.iter().take(16).map(|&b| b as usize).sum();
            n = match sum % 3 {
                0 => {
                    k.split_at_mut(32).0.copy_from_slice(&Sha256::digest(data));
                    32
                }
                1 => {
                    k.split_at_mut(48).0.copy_from_slice(&Sha384::digest(data));
                    48
                }
                _ => {
                    *k = Sha512::digest(data);
                    64
                }
            };
            if round >= 64 && usize::from(*data.last().ok_or(Error::Encrypted)?) <= round - 32 {
                digest.copy_from_slice(k.split_at(32).0);
                return Ok(digest);
            }
        }
        Err(Error::Encrypted)
    }
}

impl Drop for Password {
    fn drop(&mut self) {
        ct::zero(&mut self.bytes);
    }
}

impl Authenticate for Password {
    fn authenticate(
        &self,
        fields: &Credentials<'_>,
        effort: &mut Effort,
    ) -> Result<FileKey, Error> {
        for owner in [true, false] {
            let (entry, wrapped, user) = if owner {
                (fields.owner, fields.oe, fields.user.as_slice())
            } else {
                (fields.user, fields.ue, &[] as &[u8])
            };
            let (expected, salts) = entry.split_at(32);
            let (validation, salt) = salts.split_at(8);
            let mut hash = self.hash(fields.revision, validation, user, effort)?;
            let valid = ct::eq(&hash, expected);
            ct::zero(&mut hash);
            if !valid {
                continue;
            }
            let mut wrapping = self.hash(fields.revision, salt, user, effort)?;
            let mut key = *wrapped;
            cbc_decrypt_256(&wrapping, &[0; 16], key.as_chunks_mut().0);
            ct::zero(&mut wrapping);

            // Algorithm 13. The first CBC block with a zero IV is ECB.
            let mut perms = *fields.perms;
            cbc_decrypt_256(&key, &[0; 16], std::slice::from_mut(&mut perms));
            let (permissions, rest) = perms.split_at(4);
            let (high, rest) = rest.split_at(4);
            let (flag, rest) = rest.split_at(1);
            let metadata = if fields.metadata { b"T" } else { b"F" };
            if permissions != fields.permissions.to_le_bytes()
                || high != [255; 4]
                || flag != metadata
                || !rest.starts_with(b"adb")
            {
                ct::zero(&mut key);
                return Err(Error::Encrypted);
            }
            return Ok(FileKey::new(key, cbc_decrypt_256, owner));
        }
        Err(Error::Password)
    }
}

#[cfg(test)]
#[allow(clippy::unwrap_used, clippy::indexing_slicing)]
pub(crate) mod tests {
    use super::*;
    use std::sync::atomic::AtomicBool;
    use td_alloc::Budget;
    use td_pdf::{Document, Object};

    // File key 03 repeated, stream/string IV 02 repeated. Computed
    // separately with td-fido's AES, including the revision 6 rounds.
    const EMPTY:&str="/R 5 \
        /U <EF797C8118F02DFB649607DD5D3F8C7623048C9C063D532CC95C5ED7A898A64F31323334353637386162636465666768> \
        /UE <A08F4777AF8EA24E8F0D5867212514921B69DF81B72537AFCBE2F7F93417AD45> \
        /O <0662A86B991FAABB8E2BF6A80B0F796A58A045542B2F06CEAFF53D11CFC99AB361626364656667683132333435363738> \
        /OE <6820B102D32F7F26F93578F22416DEC9895C39DCAD388340AFF8FCBC091E5996>";
    const USER:&str="/R 5 \
        /U <6063FAA1A364DD3431BA89E0F406ADB68F71DA6CA78AA9CB0C30034EFA383F8F31323334353637386162636465666768> \
        /UE <959E5999C4D5A879BA96D5933FAD38E91897C9AA2C54F52BD69B05074ECBFFD2> \
        /O <9C4A9207CA6C5A7DA7D834426EC9F1D7FD399B900DB026E00F79340CAC7F276661626364656667683132333435363738> \
        /OE <CE6C21463AF75B9C3F2574CA6E7EE69929416FE0880B5F0F8DCC01EE172F2BF9>";
    const MODERN:&str="/R 6 \
        /U <CFBBEA731FD4FCFC17F6F021D6263A2564173ECFDE9289AE608EDC6234A23B8E31323334353637386162636465666768> \
        /UE <176A98ECDD8F25CDEA5C58FF6383D2F3E9C3313BFAD7A26D01E54DD8DF51E1BA> \
        /O <60A74EB016D7E969B665CCB4DE7E662515D82A089BB991C5C967D906BC8E695E61626364656667683132333435363738> \
        /OE <F2BB2B87DC8EEB74D4FD2AC46DB76046F918A328C4DE681B865C28200B25D3BE>";
    const PERMS: &str = "2CE1909D9E14E63A41C599BD9FCE0295";

    fn fixture(entries: &str, perms: &str) -> Vec<u8> {
        let objects=[
            "<< /Type /Catalog /Pages 2 0 R /Title <02020202020202020202020202020202C7B7BFFBC775445A4BE699F61845A15E> /Blank () /Empty 8 0 R /Large 9 0 R /Data 4 0 R /Plain 5 0 R /Metadata 6 0 R >>".to_owned(),
            "<< /Type /Pages /Count 1 /Kids [7 0 R] >>".to_owned(),
            format!("<< /Filter /Standard /V 5 /Length 256 /P -20 /EncryptMetadata false /CF << /StdCF << /CFM /AESV3 /Length 32 >> >> /StrF /StdCF /StmF /StdCF /Perms <{perms}> {entries} >>"),
            "<< /Length 32 /Filter /AHx >>".to_owned(),
            "<< /Length 3 /Filter /Crypt /DecodeParms << /Name /Identity >> >>".to_owned(),
            "<< /Type /Metadata /Length 3 >>".to_owned(),
            "<< /Type /Page /Parent 2 0 R /MediaBox [0 0 100 100] >>".to_owned(),
            "<< /Length 0 >>".to_owned(),
            "<< /Length 1024 >>".to_owned(),
        ];
        let mut out = b"%PDF-2.0\n".to_vec();
        let mut table = String::from("xref\n0 10\n0000000000 65535 f\r\n");
        for (i, body) in objects.iter().enumerate() {
            table += &format!("{:010} 00000 n\r\n", out.len());
            out.extend(format!("{} 0 obj\n{body}\n", i + 1).bytes());
            if i == 3 {
                out.extend(b"stream\n");
                out.extend([2; 16]);
                out.extend(0xF0DD42F66FD4B6EEAC8D4D8620C027FBu128.to_be_bytes());
                out.extend(b"\nendstream\n");
            } else if i == 7 || i == 8 {
                out.extend(b"stream\n");
                if i == 8 {
                    out.extend([1; 1024]);
                }
                out.extend(b"\nendstream\n");
            } else if i == 4 || i == 5 {
                out.extend(b"stream\nabc\nendstream\n");
            }
            out.extend(b"endobj\n");
        }
        table+=&format!("trailer\n<< /Size 10 /Root 1 0 R /Encrypt 3 0 R /ID [(x)(x)] >>\nstartxref\n{}\n%%EOF\n",out.len());
        out.extend(table.bytes());
        out
    }

    pub fn corrupt_pdf() -> Vec<u8> {
        fixture(USER, &"00".repeat(16))
    }

    pub fn locked_pdf() -> Vec<u8> {
        fixture(USER, PERMS)
    }

    #[test]
    fn standard_passwords_open_strings_and_streams_once() {
        let cancel = AtomicBool::new(false);
        let mut work = Effort::new(1 << 32, &cancel);
        let budget = Budget::new(4 << 20).unwrap();
        for (fields, text, copy) in [
            (EMPTY, "", false),
            (USER, "read", false),
            (USER, "owner", true),
            (MODERN, "read", false),
            (MODERN, "owner", true),
        ] {
            let bytes = fixture(fields, PERMS);
            let mut password = Password::new();
            password.type_text(text);
            let mut doc =
                Document::open_with(&bytes, &budget, 1 << 20, &mut work, Some(&password)).unwrap();
            assert_eq!(doc.copy_allowed(), copy);
            let root = doc.catalog().unwrap();
            let blank = doc.get(root, b"Blank", &mut work).unwrap();
            assert_eq!(doc.object(blank), Object::String(b""));
            let empty = doc.get(root, b"Empty", &mut work).unwrap();
            assert!(doc
                .stream(empty, 0, &budget, &mut work)
                .unwrap()
                .unwrap()
                .bytes()
                .is_empty());
            let large = doc.get(root, b"Large", &mut work).unwrap();
            let tiny = Budget::new(Budget::metadata_bytes()).unwrap();
            assert_eq!(
                doc.stream(large, 64, &tiny, &mut work).err(),
                Some(Error::Filter(td_pdf::FilterError::Limit))
            );
            let title = doc.get(root, b"Title", &mut work).unwrap();
            assert_eq!(doc.object(title), Object::String(b"string"));
            for field in [b"Data".as_slice(), b"Plain", b"Metadata", b"Data"] {
                let value = doc.get(root, field, &mut work).unwrap();
                let stream = doc
                    .stream(value, 4096, &budget, &mut work)
                    .unwrap()
                    .unwrap();
                assert_eq!(stream.bytes(), b"abc");
            }
        }
    }

    #[test]
    fn reject_bad_password_permissions_and_exhausted_work() {
        let cancel = AtomicBool::new(false);
        let mut work = Effort::new(1 << 32, &cancel);
        let budget = Budget::new(4 << 20).unwrap();
        let mut password = Password::new();
        assert_eq!(
            Document::open_with(&locked_pdf(), &budget, 4096, &mut work, Some(&password)).err(),
            Some(Error::Password)
        );
        password.type_text("read");
        let corrupt = corrupt_pdf();
        assert_eq!(
            Document::open_with(&corrupt, &budget, 4096, &mut work, Some(&password)).err(),
            Some(Error::Encrypted)
        );
        let mut tiny = Effort::new(1024, &cancel);
        assert_eq!(password.hash(6, &[0; 8], &[], &mut tiny), Err(Error::Work));
    }
}
