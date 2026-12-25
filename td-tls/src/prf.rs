//! TLS 1.2's key schedule: one pseudorandom function (RFC 5246 5) over one
//! master secret, bound to the handshake it came from (RFC 7627).
use super::schedule::{Digest, Secret};
use super::signature::Side;
use super::suite::{Hash, Suite};
use super::Error;
use td_primitives::ct;

const MASTER: usize = 48;
/// A Finished's contents, for every suite td takes.
pub(crate) const VERIFY: usize = 12;
/// Two keys of 32 octets and two of the longer kind of IV.
const MAX_BLOCK: usize = 2 * (32 + 12);

/// P_hash into all of `out`.
fn prf(hash: Hash, secret: &[u8], label: &[u8], seed: [&[u8]; 2], out: &mut [u8]) {
    let [one, other] = seed;
    let mut a = Secret::mac(hash, secret, &[label, one, other]);
    for part in out.chunks_mut(hash.len()) {
        let block = Secret::mac(hash, secret, &[a.as_bytes(), label, one, other]);
        for (to, from) in part.iter_mut().zip(block.as_bytes()) {
            *to = *from;
        }
        a = Secret::mac(hash, secret, &[a.as_bytes()]);
    }
}

/// A connection's master secret. Wiped when dropped.
pub(crate) struct MasterSecret {
    bytes: [u8; MASTER],
    suite: Suite,
}

impl Drop for MasterSecret {
    fn drop(&mut self) {
        ct::zero(&mut self.bytes);
    }
}

/// A direction's key and IV. Octets the suite has no use for are zero.
pub(crate) struct Traffic {
    pub(crate) key: [u8; 32],
    pub(crate) iv: [u8; 12],
}

impl Drop for Traffic {
    fn drop(&mut self) {
        ct::zero(&mut self.key);
        ct::zero(&mut self.iv);
    }
}

impl Traffic {
    /// To be filled.
    pub(crate) fn blank() -> Self {
        Self {
            key: [0; 32],
            iv: [0; 12],
        }
    }
}

impl MasterSecret {
    /// The extended master secret: from the key exchange and the transcript
    /// through ClientKeyExchange. td has no other kind.
    pub(crate) fn new(suite: Suite, shared: &[u8], transcript: &Digest) -> Self {
        let mut bytes = [0; MASTER];
        let label = b"extended master secret";
        let seed = [transcript.as_bytes(), &[]];
        prf(suite.hash(), shared, label, seed, &mut bytes);
        Self { bytes, suite }
    }

    /// What the client's records and the server's are sealed with.
    pub(crate) fn traffic(
        &self,
        client: &[u8; 32],
        server: &[u8; 32],
    ) -> Result<[Traffic; 2], Error> {
        let (key, iv) = self.suite.lengths();
        let mut block = [0; MAX_BLOCK];
        let taken = block.get_mut(..2 * (key + iv)).ok_or(Error::Limit)?;
        let label = b"key expansion";
        prf(
            self.suite.hash(),
            &self.bytes,
            label,
            [server, client],
            taken,
        );
        let mut rest = &block[..];
        let mut both = [Traffic::blank(), Traffic::blank()];
        let [client, server] = &mut both;
        for (part, length) in [
            (&mut client.key[..], key),
            (&mut server.key, key),
            (&mut client.iv, iv),
            (&mut server.iv, iv),
        ] {
            let (from, more) = rest.split_at_checked(length).ok_or(Error::Limit)?;
            for (to, from) in part.iter_mut().zip(from) {
                *to = *from;
            }
            rest = more;
        }
        ct::zero(&mut block);
        Ok(both)
    }

    /// A Finished's contents, over the transcript before it.
    pub(crate) fn finished(&self, side: Side, transcript: &Digest) -> [u8; VERIFY] {
        let label = match side {
            Side::Client => b"client finished",
            Side::Server => b"server finished",
        };
        let mut verify = [0; VERIFY];
        let seed = [transcript.as_bytes(), &[]];
        prf(self.suite.hash(), &self.bytes, label, seed, &mut verify);
        verify
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    /// The answer the working group's list settled on for SHA-256; RFC 5246
    /// has none.
    #[test]
    fn the_known_answer() {
        let secret = [
            0x9b, 0xbe, 0x43, 0x6b, 0xa9, 0x40, 0xf0, 0x17, 0xb1, 0x76, 0x52, 0x84, 0x9a, 0x71,
            0xdb, 0x35,
        ];
        let seed = [
            0xa0, 0xba, 0x9f, 0x93, 0x6c, 0xda, 0x31, 0x18, 0x27, 0xa6, 0xf7, 0x96, 0xff, 0xd5,
            0x19, 0x8c,
        ];
        let expected = [
            0xe3, 0xf2, 0x29, 0xba, 0x72, 0x7b, 0xe1, 0x7b, 0x8d, 0x12, 0x26, 0x20, 0x55, 0x7c,
            0xd4, 0x53, 0xc2, 0xaa, 0xb2, 0x1d, 0x07, 0xc3, 0xd4, 0x95, 0x32, 0x9b, 0x52, 0xd4,
            0xe6, 0x1e, 0xdb, 0x5a, 0x6b, 0x30, 0x17, 0x91, 0xe9, 0x0d, 0x35, 0xc9, 0xc9, 0xa4,
            0x6b, 0x4e, 0x14, 0xba, 0xf9, 0xaf, 0x0f, 0xa0, 0x22, 0xf7, 0x07, 0x7d, 0xef, 0x17,
            0xab, 0xfd, 0x37, 0x97, 0xc0, 0x56, 0x4b, 0xab, 0x4f, 0xbc, 0x91, 0x66, 0x6e, 0x9d,
            0xef, 0x9b, 0x97, 0xfc, 0xe3, 0x4f, 0x79, 0x67, 0x89, 0xba, 0xa4, 0x80, 0x82, 0xd1,
            0x22, 0xee, 0x42, 0xc5, 0xa7, 0x2e, 0x5a, 0x51, 0x10, 0xff, 0xf7, 0x01, 0x87, 0x34,
            0x7b, 0x66,
        ];
        let mut out = [0; 100];
        prf(Hash::Sha256, &secret, b"test label", [&seed, &[]], &mut out);
        assert_eq!(out, expected);
        // The seed's two parts are one.
        let (one, other) = seed.split_at(7);
        prf(Hash::Sha256, &secret, b"test label", [one, other], &mut out);
        assert_eq!(out, expected);
    }
}
