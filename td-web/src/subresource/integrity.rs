//! Subresource Integrity: what an `integrity` attribute asks of a body.
use td_js_web::script::Digests;
use td_primitives::sha::{Digest, Sha256, Sha384, Sha512};

/// The algorithms, weakest first.
#[derive(Clone, Copy, Eq, Ord, PartialEq, PartialOrd)]
enum Algorithm {
    Sha256,
    Sha384,
    Sha512,
}

/// Each supported algorithm and its supplied digest text. An
/// option after `?` is left out, as the specification has it.
fn named(value: &str) -> impl Iterator<Item = (Algorithm, &str)> {
    value.split_ascii_whitespace().filter_map(|one| {
        let one = one.split_once('?').map_or(one, |(digest, _)| digest);
        let (algorithm, text) = one.split_once('-')?;
        let algorithm = match algorithm {
            "sha256" => Algorithm::Sha256,
            "sha384" => Algorithm::Sha384,
            "sha512" => Algorithm::Sha512,
            _ => return None,
        };
        Some((algorithm, text))
    })
}

fn digests(value: &str) -> impl Iterator<Item = (Algorithm, &str)> {
    named(value).filter(|&(algorithm, text)| {
        decode(text, &mut [0; 64]).is_some_and(|n| n == length(algorithm))
    })
}

fn length(algorithm: Algorithm) -> usize {
    match algorithm {
        Algorithm::Sha256 => 32,
        Algorithm::Sha384 => 48,
        Algorithm::Sha512 => 64,
    }
}

fn decode(text: &str, out: &mut [u8; 64]) -> Option<usize> {
    td_encoding::from_base64_into(text.as_bytes(), out)
}

/// Whether `value` holds a digest td can check. Browsers load what has
/// none unchecked. td asks for nothing it was told to check and cannot.
pub fn readable(value: &str) -> bool {
    digests(value).next().is_some()
}

/// Whether `body` has one of the digests of the strongest algorithm named.
pub fn verifies(value: &str, body: &[u8]) -> bool {
    let Some(strongest) = digests(value).map(|(algorithm, _)| algorithm).max() else {
        return false;
    };
    matches(value, strongest, body, &mut Digests::default())
}

/// A malformed stronger digest cannot downgrade a script to a weaker one.
fn strongest(value: &str) -> Option<Algorithm> {
    let top = named(value).map(|(algorithm, _)| algorithm).max()?;
    digests(value)
        .any(|(algorithm, _)| algorithm == top)
        .then_some(top)
}

pub(super) fn script_readable(value: &str) -> bool {
    strongest(value).is_some()
}

pub(super) fn script_matches(value: &str, body: &[u8], cache: &mut Digests) -> bool {
    strongest(value).is_some_and(|top| matches(value, top, body, cache))
}

fn matches(value: &str, strongest: Algorithm, body: &[u8], cache: &mut Digests) -> bool {
    let found: &[u8] = match strongest {
        Algorithm::Sha256 => cache.sha256.get_or_insert_with(|| Sha256::digest(body)),
        Algorithm::Sha384 => cache.sha384.get_or_insert_with(|| Sha384::digest(body)),
        Algorithm::Sha512 => cache.sha512.get_or_insert_with(|| Sha512::digest(body)),
    };
    digests(value)
        .filter(|(algorithm, _)| *algorithm == strongest)
        .any(|(_, text)| {
            let mut wanted = [0; 64];
            decode(text, &mut wanted).is_some() && wanted.get(..found.len()) == Some(found)
        })
}

#[cfg(test)]
#[allow(clippy::unwrap_used)]
mod tests {
    use super::*;

    fn named(algorithm: &str, digest: &[u8]) -> String {
        let mut out = [0; 88];
        let n = td_encoding::base64_into(digest, &mut out).unwrap();
        format!(
            "{algorithm}-{}",
            std::str::from_utf8(out.get(..n).unwrap()).unwrap()
        )
    }

    #[test]
    fn the_strongest_algorithm_decides_and_any_of_its_digests_will_do() {
        let body = b"p{}";
        let weak = named("sha256", &Sha256::digest(body));
        let middle = named("sha384", &Sha384::digest(body));
        let strong = named("sha512", &Sha512::digest(body));
        let wrong = named("sha512", &Sha512::digest(b"other"));
        for (value, readable_, verified) in [
            (weak.clone(), true, true),
            (middle.clone(), true, true),
            (strong.clone(), true, true),
            (format!(" {wrong}\n{strong} "), true, true),
            (format!("{weak} {wrong}"), true, false),
            (format!("{wrong} {middle}"), true, false),
            (format!("{strong}?ct=text/css"), true, true),
            (format!("md5-abc {weak}"), true, true),
            ("md5-abc".into(), false, false),
            ("sha256-short".into(), false, false),
            (weak.replace("sha256", "sha512"), false, false),
            (weak.to_ascii_uppercase(), false, false),
            (String::new(), false, false),
        ] {
            assert_eq!(readable(&value), readable_, "{value}");
            assert_eq!(verifies(&value, body), verified, "{value}");
        }
    }
}
