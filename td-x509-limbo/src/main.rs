//! Holds td-x509 to x509-limbo, C2SP's certificate path cases. The corpus is
//! a source pin only the td-x509-test recipe reads; `exceptions.txt` names
//! every case td judges otherwise, and why, and `refusals.txt` the error of
//! every other refusal. By hand, from a verified copy:
//!
//! ```text
//! cargo run --release --manifest-path td-x509-limbo/Cargo.toml -- limbo.json
//! ```

use std::collections::{BTreeMap, BTreeSet};
use std::process::ExitCode;
use td_json::arena::{self, Document, ParseLimits, Token, Value};
use td_x509::{Anchor, Anchors, Chain, ServerName};

const EXCEPTIONS: &str = include_str!("exceptions.txt");
const REFUSALS: &str = include_str!("refusals.txt");
/// How many cases the pinned corpus holds, so that a cut one does not pass.
const CASES: usize = 9810;
/// 2026-12-22, the corpus's date: "now" for a case that states no time.
const NOW: u64 = 1_797_959_776;

type Verdict = Result<(), td_x509::X509Error>;

fn main() -> ExitCode {
    let mut arguments = std::env::args_os().skip(1);
    let (Some(path), None) = (arguments.next(), arguments.next()) else {
        eprintln!("usage: td-x509-limbo LIMBO.JSON");
        return ExitCode::from(2);
    };
    let judged = std::fs::read(path)
        .map_err(|error| error.to_string())
        .and_then(|mut text| run(&mut text, EXCEPTIONS, REFUSALS));
    match judged {
        Ok(CASES) => {
            println!("PASS: td-x509 judges {CASES} x509-limbo cases as expected");
            ExitCode::SUCCESS
        }
        Ok(cases) => {
            eprintln!("td-x509-limbo: {cases} cases, not {CASES}");
            ExitCode::FAILURE
        }
        Err(wrong) => {
            eprintln!("td-x509-limbo: {wrong}");
            ExitCode::FAILURE
        }
    }
}

/// How many cases there are, or every one judged otherwise than listed.
fn run(text: &mut [u8], listed: &str, refusals: &str) -> Result<usize, String> {
    let mut tokens = vec![Token::EMPTY; 1 << 20];
    let limits = ParseLimits {
        max_bytes: 1 << 26,
        max_depth: 8,
        max_tokens: tokens.len(),
    };
    let corpus = arena::parse(text, &mut tokens, limits).map_err(|error| format!("{error:?}"))?;
    let mut exceptions = exceptions(listed)?;
    let (mut unseen, groups) = self::refusals(refusals)?;
    let mut refused = BTreeMap::new();
    let mut wrong = String::new();
    let mut cases = 0;
    for case in list(&corpus)? {
        cases += 1;
        let id = text_of(case, "id")?;
        let judged = judge(case).ok_or_else(|| format!("{id}: not a case"))?;
        let agreed = match text_of(case, "expected_result")? {
            "SUCCESS" => judged.is_ok(),
            "FAILURE" => judged.is_err(),
            other => return Err(format!("{id}: {other}")),
        };
        let verdict = match &judged {
            Ok(()) => "taken".to_owned(),
            Err(error) => format!("refused {error:?}"),
        };
        if let (true, Err(error)) = (agreed, &judged) {
            let group = id.rsplit_once("::").map_or(id, |(group, _)| group);
            let name = if groups.contains(group) { group } else { id };
            *refused.entry((name, format!("{error:?}"))).or_insert(0) += 1;
        }
        let listed = exceptions.remove(id);
        if listed != (!agreed).then_some(verdict.as_str()) {
            wrong.push_str(&format!("\n  {id}: {verdict}, listed as {listed:?}"));
        }
    }
    for id in exceptions.keys() {
        wrong.push_str(&format!("\n  {id}: listed, and not in the corpus"));
    }
    for ((name, error), count) in &refused {
        let listed = unseen.remove(&(*name, error.as_str()));
        if listed != Some(*count) {
            wrong.push_str(&format!(
                "\n  {name}: {count} refused {error}, listed as {listed:?}"
            ));
        }
    }
    for (name, error) in unseen.keys() {
        wrong.push_str(&format!("\n  {name}: listed, and not refused {error}"));
    }
    if wrong.is_empty() {
        Ok(cases)
    } else {
        Err(wrong)
    }
}

fn list<'a>(corpus: &Document<'a>) -> Result<impl Iterator<Item = Value<'a>>, String> {
    corpus
        .root()
        .get("testcases")
        .and_then(Value::as_array)
        .ok_or_else(|| "no test cases".to_owned())
}

fn text_of<'a>(case: Value<'a>, name: &str) -> Result<&'a str, String> {
    case.get(name)
        .and_then(Value::as_str)
        .ok_or_else(|| format!("a case without {name}"))
}

/// Each exception's verdict, by the case's name.
fn exceptions(listed: &str) -> Result<BTreeMap<&str, &str>, String> {
    let mut verdict = None;
    let mut exceptions = BTreeMap::new();
    for line in listed.lines() {
        if let Some(id) = line.strip_prefix("  ") {
            let verdict = verdict.ok_or_else(|| format!("{id} has no reason"))?;
            if exceptions.insert(id, verdict).is_some() {
                return Err(format!("{id} is listed twice"));
            }
        } else if !line.is_empty() && !line.starts_with('#') {
            let reason = line
                .split_once(": ")
                .filter(|(_, reason)| !reason.is_empty());
            verdict = Some(reason.ok_or_else(|| format!("{line}: no reason"))?.0);
        }
    }
    Ok(exceptions)
}

/// How many refusals by an error are listed, by a case's name or its group's.
type Refusals<'a> = BTreeMap<(&'a str, &'a str), usize>;

/// The list, and the groups in it.
fn refusals(listed: &str) -> Result<(Refusals<'_>, BTreeSet<&str>), String> {
    let (mut error, mut refusals, mut groups) = (None, BTreeMap::new(), BTreeSet::new());
    for line in listed.lines() {
        if let Some(name) = line.strip_prefix("  ") {
            let error = error.ok_or_else(|| format!("{name} has no error"))?;
            let (count, name) = match name.split_once(' ') {
                Some((count, group)) => {
                    groups.insert(group);
                    let count = count.parse().map_err(|_| format!("{line}: no number"))?;
                    (count, group)
                }
                None => (1, name),
            };
            if refusals.insert((name, error), count).is_some() {
                return Err(format!("{name} is listed twice"));
            }
        } else if !line.is_empty() && !line.starts_with('#') {
            error = Some(line);
        }
    }
    Ok((refusals, groups))
}

/// What td-x509 says, or `None` for a case of another shape.
fn judge(case: Value<'_>) -> Option<Verdict> {
    let ders = |name| {
        case.get(name)?
            .as_array()?
            .map(der)
            .collect::<Option<Vec<_>>>()
    };
    let mut presented = vec![der(case.get("peer_certificate")?)?];
    presented.append(&mut ders("untrusted_intermediates")?);
    let trusted = ders("trusted_certs")?;
    let now = match case.get("validation_time")? {
        time if time.is_null() => NOW,
        time => u64::try_from(td_civil::parse_rfc3339(time.as_str()?)?).ok()?,
    };
    let name = match (
        case.get("validation_kind")?.as_str()?,
        case.get("expected_peer_name")?,
    ) {
        // td-x509 holds a client to no name.
        ("CLIENT", name) if name.is_null() => None,
        // A case that names nobody is of its path alone, and a name is held
        // to the leaf only once there is a path.
        ("SERVER", name) if name.is_null() => {
            let judged = verify(&presented, &trusted, Some("none.invalid"), now);
            return Some(match judged {
                Err(td_x509::X509Error::Name) => Ok(()),
                judged => judged,
            });
        }
        ("SERVER", name) => {
            // A name of another kind than stated is not judged by its looks.
            let value = name.get("value")?.as_str()?;
            let address = matches!(ServerName::parse(value), Ok(ServerName::Ip(_)));
            match name.get("kind")?.as_str()? {
                "DNS" if !address => Some(value),
                "IP" if address => Some(value),
                _ => return None,
            }
        }
        _ => return None,
    };
    Some(verify(&presented, &trusted, name, now))
}

fn verify(presented: &[Vec<u8>], trusted: &[Vec<u8>], name: Option<&str>, now: u64) -> Verdict {
    // As the table of public roots takes one: what a person names is held to
    // less, which td-x509's own tests hold.
    let (mut anchors, mut refused) = (Vec::new(), None);
    for root in trusted {
        match Anchor::from_certificate(root) {
            Ok(anchor) => anchors.push(anchor),
            Err(error) => refused = refused.or(Some(error)),
        }
    }
    let chain = Chain::parse(presented.iter().map(Vec::as_slice))?;
    let judged = match name {
        Some(name) => {
            chain.verify_server(Anchors::Listed(&anchors), &ServerName::parse(name)?, now)
        }
        None => chain.verify_client(Anchors::Listed(&anchors), now),
    };
    match (judged, refused) {
        (Ok(_), _) => Ok(()),
        // Then the root's own fault is why there is no path.
        (Err(td_x509::X509Error::Untrusted), Some(error)) => Err(error),
        (Err(error), _) => Err(error),
    }
}

fn der(pem: Value<'_>) -> Option<Vec<u8>> {
    let base64: String = pem
        .as_str()?
        .lines()
        .filter(|line| !line.starts_with("-----"))
        .collect();
    td_encoding::from_base64(&base64)
}

#[cfg(test)]
mod tests {
    use super::*;

    /// One case, whose leaf is no certificate, in the corpus's shape.
    fn corpus(expected: &str) -> Vec<u8> {
        corpus_for(expected, "DNS", "a.b")
    }

    fn corpus_for(expected: &str, kind: &str, name: &str) -> Vec<u8> {
        format!(
            r#"{{"version":1,"testcases":[{{"id":"a::b","validation_kind":"SERVER",
            "trusted_certs":[],"untrusted_intermediates":[],"validation_time":null,
            "peer_certificate":"-----BEGIN CERTIFICATE-----\nMAA=\n-----END CERTIFICATE-----\n",
            "expected_result":"{expected}",
            "expected_peer_name":{{"kind":"{kind}","value":"{name}"}}}}]}}"#
        )
        .into_bytes()
    }

    const REFUSED: &str = "Encoding\n  a::b\n";

    /// By its name, or as one of its group.
    #[test]
    fn a_refusal_must_be_listed_by_its_error() {
        let judge = |listed: &str| run(&mut corpus("FAILURE"), "", listed);
        assert_eq!(judge(REFUSED), Ok(1));
        assert_eq!(judge("Encoding\n  1 a\n"), Ok(1));
        for wrong in [
            "",
            "Untrusted\n  a::b\n",
            "Encoding\n  2 a\n",
            "Encoding\n  a::b\n  a::c\n",
            "Encoding\n  a::b\n  a::b\n",
            "Encoding\n  a::b\nLimit\n  a::b\n",
            "Encoding\n  one a\n",
            "  a::b\n",
        ] {
            assert!(judge(wrong).is_err(), "{wrong}");
        }
        let excepted = "refused Encoding: why\n  a::b\n";
        assert!(run(&mut corpus("SUCCESS"), excepted, REFUSED).is_err());
    }

    #[test]
    fn a_disagreement_must_be_listed_as_it_is() {
        let run = |corpus: &mut [u8], listed: &str| run(corpus, listed, "");
        assert!(run(&mut corpus("SUCCESS"), "").is_err());
        let listed = "refused Encoding: why\n  a::b\n";
        assert_eq!(run(&mut corpus("SUCCESS"), listed).as_ref(), Ok(&1));
        for stale in [
            "refused Limit: why\n  a::b\n",
            "taken: why\n  a::b\n",
            "refused Encoding: why\n  a::b\n  a::c\n",
        ] {
            assert!(run(&mut corpus("SUCCESS"), stale).is_err(), "{stale}");
        }
        // It agrees, and its refusal is listed.
        assert!(super::run(&mut corpus("FAILURE"), listed, REFUSED).is_err());
        assert!(run(&mut corpus("PERHAPS"), "").is_err());
    }

    /// A root and its leaf for localhost, valid from 2025 to 2035: td-crypto's
    /// Ed25519 path (certificate_paths.txt).
    const ROOT: &str = "\
        3081ff3081b2a003020102020101300506032b657030173115301306035504030c0c7464\
        2d746573742d726f6f74301e170d3235303130313030303030305a170d33353031303130\
        30303030305a30173115301306035504030c0c74642d746573742d726f6f74302a300506\
        032b65700321003e98449189f89488f45f8c15e04335f550b885ca9ce97560add059e09c\
        9f6fd6a3233021300f0603551d130101ff040530030101ff300e0603551d0f0101ff0404\
        03020106300506032b6570034100da010c2f1b064413964573c367d7abaf012f188bb0bc\
        befae23596694759fabd36c02751db626e2b09bbae6c39e85919122957dc82523d250168\
        75136b842304";
    const LEAF: &str = "\
        3082015430820106a003020102020102300506032b657030173115301306035504030c0c\
        74642d746573742d726f6f74301e170d3235303130313030303030305a170d3335303130\
        313030303030305a30143112301006035504030c096c6f63616c686f7374305930130607\
        2a8648ce3d020106082a8648ce3d030107034200045fdd9d2bce9e453b685b15237ecce1\
        9c0e1db50266e213163a7fd6d214ac1e7263e9ea28640dd241bd4ea476b0c89b5c2494be\
        e0ed23e05f48261c30584057e7a34b3049300c0603551d130101ff04023000300e060355\
        1d0f0101ff04040302078030140603551d11040d300b82096c6f63616c686f7374301306\
        03551d25040c300a06082b06010505070301300506032b65700341000b06969a3d371ec9\
        ef90907b57398bbe939f4148099f9b8c910d5ce1a7551af6678d34a3906657ed8602219b\
        43604c094ddf17ec54462fe54fded06b89478c08";

    /// A case without a name is of its path alone, which this one's is good.
    #[test]
    fn a_path_is_judged_where_no_name_is() {
        let [root, leaf] = [ROOT, LEAF].map(|hex| {
            let der = td_encoding::from_hex(hex).unwrap_or_default();
            td_encoding::base64(&der)
        });
        let judge = |expected: &str, name: &str| {
            let case = corpus(expected);
            let case = String::from_utf8_lossy(&case)
                .replace("[],\"untrusted", &format!("[\"{root}\"],\"untrusted"))
                .replace("MAA=", &leaf)
                .replace(r#"{"kind":"DNS","value":"a.b"}"#, name);
            run(&mut case.into_bytes(), "", "")
        };
        let named = r#"{"kind":"DNS","value":"localhost"}"#;
        assert_eq!(judge("SUCCESS", named), Ok(1));
        assert_eq!(judge("SUCCESS", "null"), Ok(1));
        assert!(judge("FAILURE", "null").is_err());
    }

    /// A root td refuses is why there is no path, unless another one has it.
    #[test]
    fn a_refused_root_is_the_reason_for_no_path() {
        let [root, leaf] = [ROOT, LEAF].map(|hex| td_encoding::from_hex(hex).unwrap_or_default());
        let (good, bad) = (root.clone(), vec![0x30, 0]);
        let judge = |trusted: &[Vec<u8>]| {
            verify(std::slice::from_ref(&leaf), trusted, Some("localhost"), NOW)
        };
        let refused = Anchor::from_certificate(&bad).map(|_| ());
        assert!(refused.is_err());
        assert_ne!(refused, Err(td_x509::X509Error::Untrusted));
        assert_eq!(judge(std::slice::from_ref(&bad)), refused);
        assert_eq!(judge(&[bad, good]), Ok(()));
        assert_eq!(judge(&[]), Err(td_x509::X509Error::Untrusted));
    }

    #[test]
    fn a_client_is_held_to_no_name() {
        let judge = |name: &str| {
            let case = String::from_utf8_lossy(&corpus("FAILURE"))
                .replace("SERVER", "CLIENT")
                .replace(r#"{"kind":"DNS","value":"a.b"}"#, name);
            run(&mut case.into_bytes(), "", REFUSED)
        };
        assert_eq!(judge("null"), Ok(1));
        let refused = judge(r#"{"kind":"DNS","value":"a.b"}"#);
        assert_eq!(refused, Err("a::b: not a case".into()));
    }

    #[test]
    fn a_name_is_of_the_kind_the_case_says() {
        let judge = |kind, name| run(&mut corpus_for("FAILURE", kind, name), "", REFUSED).is_ok();
        for (kind, name) in [("DNS", "a.b"), ("IP", "192.0.2.7"), ("IP", "2001:db8::7")] {
            assert!(judge(kind, name), "{kind} {name}");
        }
        for (kind, name) in [
            ("DNS", "192.0.2.7"),
            ("DNS", "2001:db8::7"),
            ("IP", "a.b"),
            ("RFC822", "a@a.b"),
        ] {
            assert!(!judge(kind, name), "{kind} {name}");
        }
    }

    #[test]
    fn every_refusal_has_its_error() {
        assert!(refusals(REFUSALS)
            .is_ok_and(|(listed, groups)| { listed.len() > groups.len() && !groups.is_empty() }));
    }

    #[test]
    fn every_exception_has_one_reason() {
        assert!(exceptions(EXCEPTIONS).is_ok_and(|listed| listed.len() < 100));
        for refused in ["  a::b\n", "taken\n", "taken: \n", "taken: x\n  a\n  a\n"] {
            assert!(exceptions(refused).is_err(), "{refused}");
        }
    }
}
