//! The PostgreSQL store's schema ledger, held to exactly the schema
//! the mapping is of: td-mta's migrations 1 to
//! [`td_mta_schema::SOURCE_VERSION`], each with its SHA-256 as td-mta
//! records it, under one store epoch. A store at another version, or
//! whose migrations differ, is refused before anything is read.

use crate::error::Error;
use crate::source::Source;

/// The SHA-256 of each of td-mta's migrations, version 1 first, as
/// `postgres_schema::checksum` records it in `schema_migrations`. This
/// crate does not build from td-mta's sources; the PostgreSQL test
/// (`tests/postgres.rs`) recomputes these from them at run time.
pub const CHECKSUMS: &[&str] = &[
    "3b28a0dad91d0d90e7f166fb9b71d9eb2490185b13245001918864f27863cfd8",
    "a9da7c428798eec15643273984035b96a04dc72a923bdee4f01a65f9363693a6",
    "8b93e1465ec090e56f8c418b190c80bdc16ca3ee095ad83724907981084377d3",
    "6d5486bde2c7bcff93a1099b38d8d7e3bd4a6c5dbdba4d44f4a4b3a2e94318df",
    "cf9907d72d53b8331f5cc146283cacd73f5c67ef4ade7ddc02ba218455449994",
    "9a7aa52d064cf4686a41b06bec61a33ed16e4f244bf4e1be2d4b2a7d7a4d0f0c",
    "c5d7278458cf3c3f3c852a13520797bc736166b8061eadadf3ad2944dbd7045c",
    "3dc1480df007118e1052d9e9cca2aa22e229f020a76a2d7a42b3f0f1a4604375",
    "717a16149d5dc37fbbdf41420f216509a1df03e1251fd63a3d808813587a7b3c",
    "ae589758e8d4ef363e60fbc395c863b24b0210e363d14a048cabe236e083f012",
    "6e9374ec65225ea9843cdd6b9936935e1f0a7fd79b8e07c52c0fb60a9316ddbd",
    "600e32ab1247964fc255893b0ceb2187bfb19e08b4930e40bd482a024ac399fa",
    "89c9f9dad3a1943d88dfeb528917002f8355a56c408926d7d34d8d17aeccc345",
    "7a98dbc0c610a48989f10d0d2ee595a03e1ff02951fbc78e2a435ccd944f9ba6",
    "a7902c510569681e69cbca1e229e5b849c022fb65c08d699a428567d53c99b90",
    "389d445e6a2f7472c3b43561dcd1bef29dfd9ff7d9c31447b9ad6a5a293900d6",
    "b1f7fa9dfd86dbb5e6b7e8662d958801349bb90205bd53a9e165e9b7fc1ffd60",
    "1a8e4a29fc88fcbaa0313d9820e82bdff6758a263392219f1c72b5e3799feddb",
    "50b4d68a5b6ffdab6c5ae7b29e9e85f7bceab70ad07ec5baa78047e95c2ffbf4",
    "27701e69e2b624ef0f5f7141c0b4354b6f46e8b15ecb9a767227f69a02070849",
    "73382629fa42010c488d98e426d80ae1228f1f0786f7b5b9bcaa8823a60f00ae",
    "5e3429fbd41fab815aa400493df09863f7f4f7f0cef25785132723675d9430ac",
    "18b195d2c9026bf1fbc415ba9f1f2dedc84743ce97178c3e168fd268ef48b9aa",
    "c85e921e56c931d8c622cfd5977b33a86df20d8945d2d1d99a61e34b26846fba",
    "e25af22fa68901296b25b735155d3274b1cf8717e2513bf67c328e0fe25a4266",
    "c7f3e587213197be095a9ecb774b83d382201ceec90472d5c00303b29c5fa7e6",
    "2012363b10bdc37a4a4e70d9c62884f824af901807a0556d3c307f60e6bf2e4c",
    "4512e197d476b6751b259553321c116ebc4c125d8146b123085cd1da35bdc29d",
    "4b6ad6c435c5dcf83f54db6933fb815f76ad90146ec439322e46752ffc68a3b5",
    "4a7e41813da5fc8199ab139c9d7ecd14b9f3f168b141e5a9159343b095b49a08",
    "aec56b5f9a2bd7bf4446e540ad486d7c20c7c7c601b6919c044566c85a155c3f",
    "0e7b8eec6d7b7875368123b0348d9ea51d655e813482413a1eea11869ec11fa6",
    "ce89459a3ad17868fac1ee9a67019743d10a75477bac46c72e20298da0f2ba54",
    "c58d9ebf6f83ee1df28e8771ef88b7f25195565b83702a515c3e91913123b46a",
    "053fea3e491607798a3be37aa93149b373cf7f028dcd104cf374e54bfe68010e",
    "e14d3f2292a8ea04a0a0d47565d9de047f159a75622cb959ce66caf4ff3dfa2c",
    "8c36cf8f7e2eec4b87996a6009dfaab935032b8134f8ab76d851f164db73ee83",
    "d2cf2f86e79c0b96e8c854005dbbb1a9b3c1793eb932e8a0c290693be2cee80d",
    "395e3b109c52ab96f21156fe07bf14cf257a3cd49ef09254f1ba2e876c346546",
    "f4e7b8eaacf53a09ea00aa5becf4b5b60149848f8d7d22d0d3cfeadc238762ff",
    "12d447d4ec565c5f30acd96540345987834473f0a97de1fee5505a3c05f08672",
    "242c88ad5885dad46e86916bb54ef36413fe83f12989be3fb9e08cd6c00ed533",
    "6b2199c3e0c3cf1ecd3653ab7beb14692373b55ed3b3f22206a12fa678210eff",
    "a011b30f5079d94070b3a008dcf122d0b347c5d273c43aa5ed7cc9dd59cdee88",
    "4f90b66fa27a63781b79292fcbf1b035cdc4f2887deac7ff874ea153fca54bdf",
    "04b10d27a92306b0039b633b19b90868f8714e22dd2711f79611c3eb57241fee",
];

/// Whether `sum` is the SHA-256 the hex digits `hex` spell.
pub fn is_sum(hex: &str, sum: &[u8]) -> bool {
    let digit = |c: u8| match c {
        b'0'..=b'9' => Some(c - b'0'),
        b'a'..=b'f' => Some(c - b'a' + 10),
        _ => None,
    };
    let h = hex.as_bytes();
    h.len() == 64
        && sum.len() == 32
        && h.chunks(2).zip(sum).all(|(p, &b)| match p {
            [hi, lo] => digit(*hi).zip(digit(*lo)).map(|(x, y)| x << 4 | y) == Some(b),
            _ => false,
        })
}

/// Hold the store's ledger to [`CHECKSUMS`]: its store epoch.
pub fn check(src: &mut Source) -> Result<[u8; 16], Error> {
    let mut present = false;
    src.query(
        "SELECT pg_catalog.to_regclass('td_mta.schema_migrations') IS NOT NULL",
        &[],
        &mut |r| {
            present = r
                .get::<bool>(0)
                .map_err(|_| Error::Schema("a catalog row"))?;
            Ok(())
        },
    )?;
    if !present {
        return Err(Error::Schema("no td_mta.schema_migrations"));
    }
    let limit = i64::try_from(CHECKSUMS.len() + 1).map_err(|_| Error::Plan("the ledger"))?;
    let mut n = 0usize;
    let mut epoch: Option<[u8; 16]> = None;
    let mut failed = None;
    src.query(
        "SELECT version, checksum, store_epoch FROM td_mta.schema_migrations \
         ORDER BY version LIMIT $1",
        &[&limit],
        &mut |r| {
            let bad = Error::Schema("a ledger row of another shape");
            let version: i32 = r.get(0).map_err(|_| bad)?;
            let sum: &[u8] = r.get(1).map_err(|_| bad)?;
            let e: &[u8] = r.get(2).map_err(|_| bad)?;
            let e: [u8; 16] = e.try_into().map_err(|_| bad)?;
            n += 1;
            if usize::try_from(version).ok() != Some(n) {
                failed.get_or_insert(Error::Schema(
                    "a ledger whose versions are not 1, 2, 3, ...",
                ));
            } else if !CHECKSUMS.get(n - 1).is_some_and(|c| is_sum(c, sum)) {
                failed.get_or_insert(if n > CHECKSUMS.len() {
                    Error::Schema("a ledger past the version this converter maps")
                } else {
                    Error::Schema("a migration other than td-mta's at its version")
                });
            } else if epoch.is_some_and(|x| x != e) {
                failed.get_or_insert(Error::Schema("a ledger of two store epochs"));
            }
            epoch = Some(e);
            Ok(())
        },
    )?;
    if let Some(e) = failed {
        return Err(e);
    }
    if n != CHECKSUMS.len() {
        return Err(Error::Schema(
            "a ledger short of the version this converter maps",
        ));
    }
    epoch.ok_or(Error::Schema("an empty ledger"))
}

/// The export header's store id and epoch: functions of the PostgreSQL
/// store epoch alone, so that one store converts to the same bytes.
/// The imported store takes a new epoch of its own.
pub fn identity(epoch: &[u8; 16]) -> ([u8; 16], [u8; 16]) {
    let derive = |tag: &[u8]| {
        let d = td_db::checksum::sha256_parts(&[tag, epoch]);
        let mut x = [0u8; 16];
        x.copy_from_slice(d.get(..16).unwrap_or(&[0; 16]));
        x
    };
    (
        derive(b"td-mta-pg2db store id\n"),
        derive(b"td-mta-pg2db store epoch\n"),
    )
}
