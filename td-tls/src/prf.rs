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
#[allow(clippy::unwrap_used, clippy::indexing_slicing)]
mod tests {
    use super::*;

    fn unhex(text: &str) -> Vec<u8> {
        let digits: Vec<_> = text.chars().filter_map(|c| c.to_digit(16)).collect();
        let pairs = digits.chunks(2);
        pairs.map(|pair| (pair[0] << 4 | pair[1]) as u8).collect()
    }

    fn random(text: &str) -> [u8; 32] {
        unhex(text).try_into().unwrap()
    }

    /// NIST's CAVP answers for TLS 1.2 (SP 800-135, tls.rsp), the first for
    /// each hash: the premaster secret, the hellos' randoms, the master
    /// secret, the connection's randoms, each time the client's first, and
    /// the key block.
    const NIST: &[(Hash, [&str; 7])] = &[
        (
            Hash::Sha256,
            [
                "f8938ecc9edebc5030c0c6a441e213cd24e6f770a50dda07876f8d55da062bca
                 db386b411fd4fe4313a604fce6c17fbc",
                "36c129d01a3200894b9179faac589d9835d58775f9b5ea3587cb8fd0364cae8c",
                "f6c9575ed7ddd73e1f7d16eca115415812a43c2b747daaaae043abfb50053fce",
                "202c88c00f84a17a20027079604787461176455539e705be730890602c289a50
                 01e34eeb3a043e5d52a65e66125188bf",
                "62e1fd91f23f558a605f28478c58cf72637b89784d959df7e946d3f07bd1b616",
                "ae6c806f8ad4d80784549dff28a4b58fd837681a51d928c3e30ee5ff14f39868",
                "d06139889fffac1e3a71865f504aa5d0d2a2e89506c6f2279b670c3e1b74f531
                 016a2530c51a3a0f7e1d6590d0f0566b2f387f8d11fd4f731cdd572d2eae927f
                 6f2f81410b25e6960be68985add6c38445ad9f8c64bf8068bf9a6679485d966f
                 1ad6f68b43495b10a683755ea2b858d70ccac7ec8b053c6bd41ca299d4e51928",
            ],
        ),
        (
            Hash::Sha384,
            [
                "a5e2642633f5b8c81ad3fe0c2fe3a8e5ef806b06121dd10df4bb0fe857bfdcf5
                 22558e05d2682c9a80c741a3aab1716f",
                "abe4bf5527429ac8eb13574d2709e8012bd1a113c6d3b1d3aa2c3840518778ac",
                "cb6e0b3eb02976b6466dfa9651c2919414f1648fd3a7838d02153e5bd39535b6",
                "b4d49bfa87747fe815457bc3da15073d6ac73389e703079a3503c09e14bd559a
                 5b3c7c601c7365f6ea8c68d3d9596827",
                "954b5fe1849c2ede177438261f099a2fcd884d001b9fe1de754364b1f6a6dd8e",
                "1b1c8568344a65c30828e7483c0e353e2c68641c9551efae6927d9cd627a107c",
                "10fd89ef689c7ef033387b8a8f3e5e8e7c11f680f6bdd71fbac3246a73e98d45
                 d03185dde686e6b2369e4503e9dc5a6d2cee3e2bf2fa3f41d3de57dff3e197c8
                 a9d5f74cc2d277119d894f8584b07a0a5822f0bd68b3433ec6adaf5c9406c5f3
                 ddbb71bbe17ce98f3d4d5893d3179ef369f57aad908e2bf710639100c3ce7e0c",
            ],
        ),
    ];

    /// "key expansion" over the server's random and then the client's, cut as
    /// RFC 5246 6.3 cuts it: both keys, then both IVs, the client's first.
    fn assert_cut(hash: Hash, bytes: [u8; MASTER], client: &str, server: &str, block: &str) {
        let block = unhex(block);
        let mut suites = 0;
        for suite in Suite::ALL.iter().filter(|suite| suite.hash() == hash) {
            let suite = *suite;
            let master = MasterSecret { bytes, suite };
            let traffic = master.traffic(&random(client), &random(server)).unwrap();
            let (key, iv) = suite.lengths();
            let mut at = 0;
            let mut next = |length: usize| {
                at += length;
                &block[at - length..at]
            };
            for expected in [&traffic[0].key, &traffic[1].key] {
                assert_eq!(expected[..key], *next(key), "{suite:?}");
            }
            for expected in [&traffic[0].iv, &traffic[1].iv] {
                assert_eq!(expected[..iv], *next(iv), "{suite:?}");
            }
            suites += 1;
        }
        assert!(suites > 0);
    }

    #[test]
    fn nists_answers() {
        for (hash, fields) in NIST {
            let [premaster, hello, answer, secret, client, server, block] = fields;
            let mut out = [0; MASTER];
            let seed = [&unhex(hello)[..], &unhex(answer)];
            prf(*hash, &unhex(premaster), b"master secret", seed, &mut out);
            assert_eq!(out[..], unhex(secret));
            assert_cut(*hash, out, client, server, block);
        }
    }

    /// NIST's ACVP answers for RFC 7627, tcId 61 and 81: premaster secret,
    /// session hash, master secret, client random, server random, key block.
    const EXTENDED: &[(Hash, [&str; 6])] = &[
        (
            Hash::Sha256,
            [
                "5435419f9e7daf17b023fcbb4c7b5121be00330ed2c0796d9f952514d739b368
                 7bbb73441c3518f544371ec359dc4352",
                "2bfff6a764c088906cbf6ff8f3fa7617c135655e4aeb3dae2d6575a64a3f33c0",
                "80db6cdff2eef66118dcc1391b3d47f2b0f531bc3f4115c19212aebda2433ca2
                 f9edb122610a112657b93ebbdc9e282f",
                "b78500b41db9d274505c42472886bc7ab152d9107d9d4debac18b6f4da126b43",
                "eaf7fafd2166c20f01e4d670ebea0e36b75b41d2aa074e5e60cc5b53f206bf3e",
                "40f595c4cf3cf1e7a5ea25f8161210c72cfe05aa667dfed575a4d9059ec999d2
                 b413938447b487b08788c134499c8c0009c4a4fa32103138600c941527806263
                 00ee0377b8ec6e216679de762eb462396190cdd6e084302ca5fbd8ea7fd61a5d
                 cb9fd4dd0a8eb982d173ffa3eec3a4f8db34d98641bf8da9317a064d3496743f",
            ],
        ),
        (
            Hash::Sha384,
            [
                "6f06fdc0897b5239950ccabd05879fe18494f4b8c070ec5dfbcf86b35d67f00c
                 8ed640f172c9adfac930896eb009ce09",
                "c97c8a76af0603a80a8308d7932900e55f3b450a6024d1e441d1d0b952904419
                 05106f1981530eff83f7d7008b1d2496",
                "beee798a6efa76673d918bd05cf9134a90e3720451d2312bed15393892c11d96
                 131f02a796400fc01056511d60568f19",
                "5aca21cab5aa85c0102e7d45199bf4d2b97896b22ea6db53c6b6b46c7b6f7541",
                "31fc000ae7ba5f46c48363ee82dc4c8b11575462fb40634931f2bfd5951f5a55",
                "cc6d7dfd600cbae5e4633899987965b2d84b30a647a8396a54bd0ab216e16612
                 85c35636899c48d27751e50629778672d80591a27bf5b58ba38bad5885424511
                 7940d3448cc634cd45013e84276776c87b7fba11198c79823c4286bba9dd3770
                 eeb020336ff2c93b623a7c7553c4e55b76e5efdd4d284049c4a52770e7f19390",
            ],
        ),
    ];

    #[test]
    fn nists_extended_answers() {
        for (hash, fields) in EXTENDED {
            let [premaster, session, secret, client, server, block] = fields;
            let session = Digest::new(&unhex(session));
            for suite in Suite::ALL.iter().filter(|suite| suite.hash() == *hash) {
                let master = MasterSecret::new(*suite, &unhex(premaster), &session);
                assert_eq!(master.bytes[..], unhex(secret));
                assert_cut(*hash, master.bytes, client, server, block);
            }
        }
    }

    /// Derived, not published: NIST has no Finished. Each side's, for the
    /// shared secret 00, 01, .. 1f and a transcript of 40, 41, .., from a
    /// program of its own, written from FIPS 180-4, RFC 2104, RFC 5246 5 and
    /// 7.4.9 and RFC 7627 4, which also gives the CAVP answers above.
    #[test]
    fn the_derived_finished() {
        let shared: Vec<u8> = (0..32).collect();
        for (suite, client, server) in [
            (
                Suite::Aes128GcmSha256,
                "68b99228b9039a0fe74f2e29",
                "33486b251c1b9ace9e71575c",
            ),
            (
                Suite::Aes256GcmSha384,
                "dba05ba92e5b9fb15167ab41",
                "15f174d6dfbd213b6bdf31eb",
            ),
        ] {
            let transcript: Vec<u8> = (0x40..).take(suite.hash().len()).collect();
            let transcript = Digest::new(&transcript);
            let master = MasterSecret::new(suite, &shared, &transcript);
            for (side, expected) in [(Side::Client, client), (Side::Server, server)] {
                assert_eq!(master.finished(side, &transcript)[..], unhex(expected));
            }
        }
    }
}
