//! A retained ready report binds the exact claim and the trusted builder,
//! and from version 2 the per-check manifest the builder wrote for the run.
use super::*;

const MAGIC: &str = "td-forge ready 2\n";
/// Reports retained before the manifest, still read for priors and pages.
const MAGIC_V1: &str = "td-forge ready 1\n";
pub(super) const LOG: usize = 256 * 1024;
/// The most of a manifest that a report carries. Whoever reads a report
/// holds it in memory, and code under check can fill the manifest. An entry
/// takes some 120 bytes, so that 30,000 fit.
pub(in crate::repository::integrate) const MANIFEST: usize = 4 << 20;
pub(super) const LIMIT: usize = LOG + 3072 + MANIFEST;
const MANIFEST_MAGIC: &str = "td-ready-manifest 1\n";

fn digest(s: &str) -> io::Result<[u8; 32]> {
    checks::digest(s).map_err(|_| invalid())
}

fn positive(s: &str) -> io::Result<u64> {
    revision_number(s).map_err(|_| invalid())
}

fn number_field(s: &str) -> io::Result<u64> {
    previous_number(s).map_err(|_| invalid())
}

pub(in crate::repository::integrate) struct Request<'a> {
    pub line: &'a str,
    pub id: Id,
    pub suite: [u8; 32],
    pub ticket: &'a str,
    pub selection: [&'a str; 4],
    pub against: &'a str,
    pub result: &'a str,
    pub tree: &'a str,
    pub key: &'a str,
    pub scope: &'a str,
    pub attempt: u64,
    pub prior: Option<(u64, [u8; 32])>,
    /// The report of the run that failed, if this is the second one.
    pub first: Option<[u8; 32]>,
    /// The forge explicitly identified a second run of a single PR.
    pub compare: bool,
    pub format: Format,
}

impl<'a> Request<'a> {
    /// A clean check, which the worker gives itself. No submission's topic
    /// is main.
    pub fn clean(&self) -> bool {
        self.selection[0] == MAIN
    }

    pub fn parse(line: &'a str) -> Result<Self, Failure> {
        if line.len() > pull::HEADER || !line.bytes().all(|c| c == b' ' || c.is_ascii_graphic()) {
            return Err(invalid().into());
        }
        let mut fields = line.split(' ');
        let mut field = || fields.next().ok_or_else(invalid);
        let id = Id::Sha256(digest(field()?)?);
        let stage = field()?;
        let ticket = field()?;
        digest(ticket)?;
        let topic = field()?;
        let pin = field()?;
        let (revision, tip) = pin.split_once(':').ok_or_else(invalid)?;
        positive(revision)?;
        let source = field()?;
        let through = field()?;
        let against = field()?;
        let result = field()?;
        let tree = field()?;
        let scope = field()?;
        let suite = digest(field()?)?;
        let key = field()?;
        digest(key)?;
        let attempt = positive(field()?)?;
        let full = field()?;
        let proof = field()?;
        let known = match (full, proof) {
            ("0", "-") => None,
            _ => Some((positive(full)?, digest(proof)?)),
        };
        let (prior, first) = match (stage, known) {
            ("full", None) if matches!(scope, "candidate" | "split") => (None, None),
            ("full", Some((first, report)))
                if matches!(scope, "candidate" | "split") && first < attempt =>
            {
                (None, Some(report))
            }
            ("record", Some(_)) if scope == "split" && key == ticket => (known, None),
            _ => return Err(invalid().into()),
        };
        let compare = match fields.next() {
            None => false,
            Some("alone") if first.is_some() && topic != MAIN => true,
            _ => return Err(invalid().into()),
        };
        if fields.next().is_some()
            || !(submittable(topic) || topic == MAIN)
            || result == against
            || source == through
        {
            return Err(invalid().into());
        }
        let format = algorithm(if tip.len() == 40 { "sha1" } else { "sha256" })?;
        for value in [tip, source, through, against, result, tree] {
            Id::from_hex(format, value).ok_or_else(invalid)?;
        }
        Ok(Self {
            line,
            id,
            suite,
            ticket,
            selection: [topic, pin, source, through],
            against,
            result,
            tree,
            key,
            scope,
            attempt,
            prior,
            first,
            compare,
            format,
        })
    }
}

pub(in crate::repository::integrate) struct Record<'a> {
    pub request: Request<'a>,
    pub output: [u8; 32],
    pub length: u64,
    pub millis: u64,
    pub log: &'a [u8],
    pub bundle: [u8; 32],
    pub builder: [u8; 32],
    pub verdict: &'static str,
    /// The run's per-check manifest; empty in a version 1 report and in a
    /// failed run that wrote none.
    pub manifest: &'a [u8],
}

impl<'a> Record<'a> {
    pub fn parse(data: &'a [u8]) -> Result<Self, Failure> {
        let (current, rest) = match data.strip_prefix(MAGIC.as_bytes()) {
            Some(rest) => (true, rest),
            None => (
                false,
                data.strip_prefix(MAGIC_V1.as_bytes()).ok_or_else(invalid)?,
            ),
        };
        let mut lines = rest.splitn(3, |b| *b == b'\n');
        let mut next =
            || std::str::from_utf8(lines.next().ok_or_else(invalid)?).map_err(|_| invalid());
        let request = Request::parse(next()?)?;
        let mut fields = next()?.split(' ');
        let mut field = || fields.next().ok_or_else(invalid);
        let verdict = match field()? {
            "pass" => "pass",
            "fail" => "fail",
            _ => return Err(invalid().into()),
        };
        let builder = digest(field()?)?;
        let bundle = digest(field()?)?;
        let output = digest(field()?)?;
        let length = number_field(field()?)?;
        let millis = number_field(field()?)?;
        let (manifest_digest, manifest_length) = match current {
            true => (Some(digest(field()?)?), number_field(field()?)?),
            false => (None, 0),
        };
        let body = lines.next().ok_or_else(invalid)?;
        let split = usize::try_from(manifest_length)
            .ok()
            .filter(|n| *n <= MANIFEST)
            .ok_or_else(invalid)?;
        let (manifest, log) = body.split_at_checked(split).ok_or_else(invalid)?;
        if fields.next().is_some()
            || log.len() as u64 != length.min(LOG as u64)
            || (length <= LOG as u64 && Sha256::digest(log) != output)
            || manifest_digest.is_some_and(|d| Sha256::digest(manifest) != d)
        {
            return Err(invalid().into());
        }
        if current {
            bound_to_run(manifest, verdict, &request, &builder)?;
        }
        Ok(Self {
            request,
            output,
            length,
            millis,
            log,
            builder,
            bundle,
            verdict,
            manifest,
        })
    }

    /// Whether this full pass serves as `job`'s prior proof. The suite says
    /// which builders judge; one built from main can differ between the two.
    pub fn covers(&self, job: &Request<'_>, attempt: u64) -> bool {
        self.verdict == "pass"
            && self.request.prior.is_none()
            && self.request.scope == "split"
            && self.request.attempt == attempt
            && self.request.selection == job.selection
            && self.request.suite == job.suite
            && (self.request.ticket != job.ticket
                || (self.request.against, self.request.result, self.request.tree)
                    == (job.against, job.result, job.tree))
    }
}

/// The job and the bytes a report must name to be an answer.
pub(super) struct Asked<'a> {
    pub job: &'a Request<'a>,
    pub builder: [u8; 32],
    pub bundle: [u8; 32],
}

impl Asked<'_> {
    /// The report in `data`, if it answers this. A guest wrote it, so
    /// nothing may use a word of it before.
    pub fn answer<'r>(&self, data: &'r [u8]) -> Result<Record<'r>, Failure> {
        let report = Record::parse(data)?;
        if report.request.line != self.job.line
            || report.builder != self.builder
            || report.bundle != self.bundle
        {
            return Err(invalid().into());
        }
        Ok(report)
    }
}

/// A manifest names the run that wrote it: the claim's tree and main, and
/// the trusted builder the report names. A pass always carries one; a run
/// that failed before writing it may not. Its entries are the builder's
/// attestation and are not judged here.
fn bound_to_run(
    manifest: &[u8],
    verdict: &str,
    request: &Request<'_>,
    builder: &[u8; 32],
) -> Result<(), Failure> {
    if manifest.is_empty() {
        return match verdict {
            "fail" => Ok(()),
            _ => Err(invalid().into()),
        };
    }
    // Text lines only: no carriage return or control byte reaches a page.
    if !manifest
        .iter()
        .all(|b| matches!(b, b'\t' | b'\n' | b' '..=b'~'))
    {
        return Err(invalid().into());
    }
    let text = std::str::from_utf8(manifest).map_err(|_| invalid())?;
    let mut lines = text
        .strip_prefix(MANIFEST_MAGIC)
        .ok_or_else(invalid)?
        .split('\n');
    let mut named = |name: &str| {
        lines
            .next()
            .and_then(|line| line.strip_prefix(name))
            .and_then(|rest| rest.strip_prefix(' '))
            .ok_or_else(invalid)
    };
    let mut hex = [0; 64];
    let builder =
        format_into(&mut hex, format_args!("{}", Id::Sha256(*builder))).map_err(|_| invalid())?;
    if named("tree")? != request.tree
        || named("against")? != request.against
        || named("builder")? != builder
    {
        return Err(invalid().into());
    }
    digest(named("recorder")?)?;
    let body = text.strip_suffix('\n').ok_or_else(invalid)?;
    let (_, last) = body.rsplit_once('\n').ok_or_else(invalid)?;
    let mut end = last.strip_prefix("end ").ok_or_else(invalid)?.split(' ');
    for _ in 0..2 {
        number_field(end.next().ok_or_else(invalid)?)?;
    }
    if end.next().is_some() {
        return Err(invalid().into());
    }
    Ok(())
}

pub(super) fn encode(
    admission: &impl Reservations,
    request: &Request<'_>,
    builder: [u8; 32],
    bundle: [u8; 32],
    run: &sandbox::Run,
) -> Result<Vec<u8>, Failure> {
    let mut header = [0; 3072];
    let header = format_into(
        &mut header,
        format_args!(
            "{MAGIC}{}\n{} {} {} {} {} {} {} {}\n",
            request.line,
            run.verdict,
            Id::Sha256(builder),
            Id::Sha256(bundle),
            Id::Sha256(run.output),
            run.length,
            run.millis,
            Id::Sha256(Sha256::digest(&run.manifest)),
            run.manifest.len(),
        ),
    )
    .map_err(|_| invalid())?;
    let mut bytes = Vec::new();
    for part in [header.as_bytes(), &run.manifest, &run.log] {
        td_alloc::extend_from_slice_in(admission, &mut bytes, part)
            .map_err(|_| refs::Error::Allocation)?;
    }
    Ok(bytes)
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn prior_must_be_a_matching_full_pass() {
        let sha = "a".repeat(64);
        let tip = "b".repeat(40);
        let base = "c".repeat(40);
        let claim=format!("{sha} full {sha} refs/heads/work/example 1:{tip} {base} {tip} {base} {tip} {tip} split {sha} {sha} 1 0 -");
        for topic in ["main/other", "refs", "refs/heads/other"] {
            assert!(Request::parse(&claim.replace("work/example", topic)).is_err());
        }
        let current = claim
            .replace(" full ", " record ")
            .replace(" 0 -", &format!(" 1 {sha}"));
        let record = format!(
            "{MAGIC_V1}{claim}\npass {sha} {sha} {} 0 1\n",
            Id::Sha256(Sha256::digest(b""))
        );
        let covers = |full: &str, line: &str| {
            Record::parse(full.as_bytes())
                .is_ok_and(|r| Request::parse(line).is_ok_and(|j| r.covers(&j, 1)))
        };
        assert!(covers(&record, &current));
        let other = "d".repeat(64);
        let replay = current
            .replace(&format!("record {sha}"), &format!("record {other}"))
            .replace(&format!("{sha} 1 1"), &format!("{other} 1 1"))
            .replace(&format!("{tip} split"), &format!("{base} split"));
        assert!(covers(&record, &replay));
        assert!(!covers(&record.replace("pass", "fail"), &current));
        assert!(!covers(&record.replace(&claim, &current), &current));
        assert!(!covers(
            &record,
            &current.replace(&format!("{tip} split"), &format!("{base} split")),
        ));
    }

    #[test]
    fn a_full_check_may_name_the_run_that_failed_before_it() {
        let sha = "a".repeat(64);
        let tip = "b".repeat(40);
        let base = "c".repeat(40);
        let claim = |stage: &str, end: &str| {
            format!("{sha} {stage} {sha} refs/heads/work/example 1:{tip} {base} {tip} {base} {tip} {tip} split {sha} {sha} {end}")
        };
        let first = |line: &str| Request::parse(line).map(|r| (r.first, r.prior)).ok();
        let run = Some([0xaa; 32]);
        assert_eq!(first(&claim("full", "2 0 -")), Some((None, None)));
        assert_eq!(
            first(&claim("full", &format!("2 1 {sha}"))),
            Some((run, None))
        );
        assert_eq!(
            first(&claim("record", &format!("2 1 {sha}"))),
            Some((None, Some((1, [0xaa; 32]))))
        );
        let marked = claim("full", &format!("3 1 {sha} alone"));
        assert_eq!(first(&marked), Some((run, None)));
        for bad in [
            claim("full", "2 0 - alone"),
            claim("record", &format!("2 1 {sha} alone")),
            marked.replace("refs/heads/work/example", MAIN),
            marked.replace("alone", "other"),
            format!("{marked} alone"),
        ] {
            assert_eq!(first(&bad), None, "{bad}");
        }
        // Not itself, a later one or half a name.
        for end in [&format!("2 2 {sha}"), &format!("2 0 {sha}"), "2 1 -"] {
            assert_eq!(first(&claim("full", end)), None, "{end}");
        }
    }

    #[test]
    fn a_report_carries_the_manifest_of_its_own_run() -> Result<(), &'static str> {
        let sha = "a".repeat(64);
        let tip = "b".repeat(40);
        let base = "c".repeat(40);
        let claim=format!("{sha} full {sha} refs/heads/work/example 1:{tip} {base} {tip} {base} {tip} {tip} split {sha} {sha} 1 0 -");
        let request = Request::parse(&claim).map_err(|_| "claim")?;
        let builder = [0xaa; 32];
        let manifest = |tree: &str, against: &str, builder: &str| {
            format!(
                "{MANIFEST_MAGIC}tree {tree}\nagainst {against}\nbuilder {builder}\nrecorder {sha}\n\
                 cargo\tcargo test\tpass\t-\t12\tcompile=7\tthis\nend 1 0\n"
            )
            .into_bytes()
        };
        let ours = manifest(&tip, &base, &"aa".repeat(32));
        let encode_with = |verdict: &'static str, manifest: Vec<u8>| {
            let run = sandbox::Run {
                verdict,
                output: Sha256::digest(b"log"),
                length: 3,
                millis: 5,
                log: b"log".to_vec(),
                manifest,
            };
            let admission = td_alloc::Alloc::UNLIMITED;
            encode(&admission, &request, builder, [0xbb; 32], &run).map_err(|_| "encode")
        };
        let report = encode_with("pass", ours.clone())?;
        let parsed = Record::parse(&report).map_err(|_| "parse")?;
        assert_eq!(parsed.manifest, ours);
        assert_eq!(parsed.log, b"log");
        assert!(report.len() <= LIMIT);

        // Another run's manifest: a different tree, main or builder.
        for other in [
            manifest(&base, &base, &"aa".repeat(32)),
            manifest(&tip, &tip, &"aa".repeat(32)),
            manifest(&tip, &base, &"cc".repeat(32)),
        ] {
            assert!(Record::parse(&encode_with("pass", other)?).is_err());
        }
        // A pass with no manifest; a failure may have none.
        assert!(Record::parse(&encode_with("pass", Vec::new())?).is_err());
        assert!(Record::parse(&encode_with("fail", Vec::new())?).is_ok());
        // A manifest changed after the report bound its digest.
        let mut tampered = report.clone();
        let at = tampered
            .windows(5)
            .position(|w| w == b"\t12\tc")
            .ok_or("entry")?;
        *tampered.get_mut(at + 1).ok_or("entry")? = b'9';
        assert!(Record::parse(&tampered).is_err());
        // A carriage return, or an end line without its counts.
        let with_cr = String::from_utf8_lossy(&ours).replace("cargo test", "cargo\rtest");
        assert!(Record::parse(&encode_with("pass", with_cr.into_bytes())?).is_err());
        let bare_end = String::from_utf8_lossy(&ours).replace("end 1 0", "end x");
        assert!(Record::parse(&encode_with("pass", bare_end.into_bytes())?).is_err());
        // Cut short, or over the bound.
        let mut cut = ours.clone();
        cut.truncate(cut.len().saturating_sub("end 1 0\n".len()));
        assert!(Record::parse(&encode_with("pass", cut)?).is_err());
        let mut big = ours;
        big.resize(MANIFEST + 1, b'\n');
        assert!(Record::parse(&encode_with("pass", big)?).is_err());
        Ok(())
    }
}
