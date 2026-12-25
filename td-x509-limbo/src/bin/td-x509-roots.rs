//! Holds td-x509's table of public roots to the bundle it is made from, for
//! td-x509-test. After an update of the bundle, and of `roots.txt`:
//!
//! ```text
//! cargo run --release --manifest-path td-x509-limbo/Cargo.toml \
//!     --bin td-x509-roots -- --print cacert.pem > td-x509/src/roots.rs
//! ```

use std::collections::BTreeMap;
use std::process::ExitCode;
use td_primitives::sha::{Digest, Sha256};
use td_x509::{public_roots, Anchor};

const LISTED: &str = include_str!("../roots.txt");
const TABLE: &str = include_str!("../../../td-x509/src/roots.rs");

fn main() -> ExitCode {
    let arguments: Vec<_> = std::env::args_os().skip(1).collect();
    let (print, path) = match arguments.as_slice() {
        [path] => (false, path),
        [flag, path] if flag == "--print" => (true, path),
        _ => {
            eprintln!("usage: td-x509-roots [--print] BUNDLE.PEM");
            return ExitCode::from(2);
        }
    };
    let made = std::fs::read(path)
        .map_err(|error| error.to_string())
        .and_then(|bundle| table(&bundle, LISTED));
    match made {
        Ok(table) if print => {
            print!("{table}");
            ExitCode::SUCCESS
        }
        Ok(table) if table == TABLE => {
            println!(
                "PASS: td-x509's {} public roots are the bundle's",
                public_roots().count()
            );
            ExitCode::SUCCESS
        }
        Ok(_) => {
            eprintln!("td-x509-roots: td-x509/src/roots.rs is not what this bundle makes");
            ExitCode::FAILURE
        }
        Err(wrong) => {
            eprintln!("td-x509-roots: {wrong}");
            ExitCode::FAILURE
        }
    }
}

/// What the list says of one root.
enum Said {
    Constrained(Vec<u8>),
    /// After the last second of a day.
    Distrusted(u64),
    Omitted,
}

/// The last second of a day written 2026-12-25.
fn day_end(date: &str) -> Option<u64> {
    let end = td_civil::parse_rfc3339(&format!("{date}T23:59:59Z"))?;
    u64::try_from(end).ok()
}

/// The list: the bundle it was read for, and what it says by fingerprint.
fn listed(text: &str) -> Result<(&str, BTreeMap<&str, Said>), String> {
    let (mut bundle, mut report, mut roots) = (None, None, BTreeMap::new());
    for line in text.lines() {
        let words: Vec<_> = line.split(' ').collect();
        let (root, said) = match words.as_slice() {
            ["" | "#", ..] => continue,
            ["bundle", digest] if bundle.is_none() => {
                bundle = Some(*digest);
                continue;
            }
            ["report", date, digest]
                if report.is_none() && day_end(date).is_some() && digest.len() == 64 =>
            {
                report = Some(*digest);
                continue;
            }
            ["constrain", root, constraints] => {
                let constraints = td_encoding::from_hex(constraints);
                let constraints = constraints.ok_or_else(|| format!("{line}: not hexadecimal"))?;
                (root, Said::Constrained(constraints))
            }
            ["distrust-after", root, date] => {
                let last = day_end(date).ok_or_else(|| format!("{line}: not a day"))?;
                (root, Said::Distrusted(last))
            }
            ["omit", root] => (root, Said::Omitted),
            _ => return Err(format!("{line}: not of the list")),
        };
        if roots.insert(*root, said).is_some() {
            return Err(format!("{root} is listed twice"));
        }
    }
    report.ok_or("the list names no report")?;
    Ok((bundle.ok_or("the list names no bundle")?, roots))
}

/// The table's source.
fn table(bundle: &[u8], list: &str) -> Result<String, String> {
    let digest = td_encoding::hex(&Sha256::digest(bundle));
    let (read, mut said) = listed(list)?;
    if read != digest {
        return Err(format!(
            "roots.txt was read for {read}, and this bundle is {digest}"
        ));
    }
    let text = std::str::from_utf8(bundle).map_err(|error| error.to_string())?;
    let mut table = format!(
        "//! Made by td-x509-roots, not by hand (td-tls/DESIGN.md, \"Roots\"), of\n\
         //! Mozilla's data, under its Public License 2.0: https://mozilla.org/MPL/2.0/\n\
         use super::path::Root;\n\n\
         /// The SHA-256 of the bundle these are from.\n\
         pub const BUNDLE: &str = \"{digest}\";\n\n\
         pub(super) const ROOTS: &[Root] = &[\n"
    );
    for (name, der) in certificates(text)? {
        let fingerprint = td_encoding::hex(&Sha256::digest(&der)).to_uppercase();
        let (constraints, distrusted) = match said.remove(fingerprint.as_str()) {
            Some(Said::Omitted) => continue,
            Some(Said::Constrained(constraints)) => (Some(constraints), None),
            Some(Said::Distrusted(last)) => (None, Some(last)),
            None => (None, None),
        };
        let entry = root(&der, constraints.as_deref(), distrusted);
        let entry = entry.map_err(|error| format!("{name}: {error:?}"))?;
        table.push_str(&format!("    // {name}\n{entry}"));
    }
    if let Some(root) = said.keys().next() {
        return Err(format!("{root} is listed, and not in the bundle"));
    }
    table.push_str("];\n");
    Ok(table)
}

/// Each certificate, under the line its name is on.
fn certificates(text: &str) -> Result<Vec<(&str, Vec<u8>)>, String> {
    let (mut found, mut name, mut last) = (Vec::new(), "", "");
    let mut base64: Option<String> = None;
    for line in text.lines() {
        match (line, &mut base64) {
            ("-----BEGIN CERTIFICATE-----", None) => base64 = Some(String::new()),
            ("-----END CERTIFICATE-----", Some(all)) => {
                let der = td_encoding::from_base64(all);
                found.push((name, der.ok_or_else(|| format!("{name}: not base64"))?));
                base64 = None;
            }
            (_, Some(all)) => all.push_str(line),
            (_, None) if line.starts_with("===") => name = last,
            (_, None) => last = line,
        }
    }
    match base64 {
        None => Ok(found),
        Some(_) => Err(format!("{name}: has no end")),
    }
}

/// A root's entry: what `Anchor::from_certificate` would take from it, and
/// what the list says.
fn root(
    der: &[u8],
    constraints: Option<&[u8]>,
    distrusted: Option<u64>,
) -> Result<String, td_x509::X509Error> {
    let anchor = Anchor::from_certificate(der)?;
    // The table has no words for a root's own limits, and none has any.
    if anchor.is_limited() {
        return Err(td_x509::X509Error::Unsupported);
    }
    let constraints = match constraints {
        Some(constraints) => format!("Some({})", literal(constraints)),
        None => "None".to_owned(),
    };
    Ok(format!(
        "    Root {{\n        subject: {},\n        key: {},\n        \
         constraints: {constraints},\n        path_length: {:?},\n        \
         distrust_after: {distrusted:?},\n    }},\n",
        literal(anchor.subject()),
        literal(anchor.key()),
        anchor.path_length(),
    ))
}

fn literal(bytes: &[u8]) -> String {
    format!("b\"{}\"", bytes.escape_ascii())
}

#[cfg(test)]
mod tests {
    use super::*;

    fn read_for(bundle: &str, said: &str) -> String {
        let digest = td_encoding::hex(&Sha256::digest(bundle.as_bytes()));
        format!("# why\n\nbundle {digest}\nreport 2026-12-25 {digest}\n{said}")
    }

    fn bundle() -> String {
        let pem = "-----BEGIN CERTIFICATE-----\nMA\nA=\n-----END CERTIFICATE-----\n";
        format!("## of\n\nOne\n===\n# print\n{pem}\nTwo\n===\n{pem}")
    }

    #[test]
    fn each_certificate_is_under_its_name() {
        let bundle = bundle();
        let found = certificates(&bundle).unwrap_or_default();
        assert_eq!(found, [("One", vec![0x30, 0]), ("Two", vec![0x30, 0])]);
        let cut = bundle.trim_end().trim_end_matches('-');
        for wrong in [cut, &bundle.replace("MA", "M!")] {
            assert!(certificates(wrong).is_err());
        }
    }

    /// An update of either alone is refused, as is a root said twice or gone.
    #[test]
    fn the_list_is_of_this_bundle() {
        let bundle = bundle();
        let refused = |list: &str| table(bundle.as_bytes(), list).err().unwrap_or_default();
        // Which is as far as these two get: they are no certificates.
        assert_eq!(refused(&read_for(&bundle, "")), "One: Encoding");
        assert!(refused(&read_for("another", "")).starts_with("roots.txt was read for"));
        assert_eq!(refused(""), "the list names no report");
        let unread = read_for(&bundle, "").replace("report ", "# ");
        assert_eq!(refused(&unread), "the list names no report");
        let reported = read_for(&bundle, "").replace("bundle ", "# ");
        assert_eq!(refused(&reported), "the list names no bundle");
        let empty = table(b"", &read_for("", "")).unwrap_or_default();
        assert!(empty.ends_with("&[Root] = &[\n];\n"));
        let gone = table(b"", &read_for("", "omit AA\n")).err();
        assert!(gone.is_some_and(|wrong| wrong.contains("not in the bundle")));
        for wrong in [
            "omit AA\nomit AA\n",
            "constrain AA zz\n",
            "distrust-after AA\n",
            "distrust-after AA 2026-02-29\n",
            "distrust-after AA 2026-12-25T00:00:00Z\n",
            "report 2026-12-25 AA\n",
            "trust AA\n",
            "omit\n",
        ] {
            assert!(listed(&read_for("", wrong)).is_err(), "{wrong}");
        }
    }

    /// A day is trusted to its last second, 2027-01-01 being 1_798_761_600.
    #[test]
    fn a_date_is_the_end_of_its_day() {
        let list = read_for("", "distrust-after AA 2026-12-31\n");
        let said = listed(&list).map(|(_, mut said)| said.remove("AA"));
        assert!(matches!(
            said,
            Ok(Some(Said::Distrusted(last))) if last == 1_798_761_600 - 1
        ));
    }

    #[test]
    fn the_table_is_of_the_bundle_the_list_was_read_for() {
        assert_eq!(
            listed(LISTED).map(|(bundle, _)| bundle),
            Ok(td_x509::BUNDLE)
        );
    }
}
