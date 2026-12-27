//! Display verified report metadata separately from untrusted check output.
use super::*;

pub(super) fn show(page: &mut Page<'_, impl Reservations>, data: &[u8]) -> Result<(), Failure> {
    let record = ready::Record::parse(data)?;
    let job = &record.request;
    let [topic, pin, source, through] = job.selection;
    let stage = if job.prior.is_some() {
        "Result check"
    } else {
        "Full check"
    };
    let verdict = if record.verdict == "pass" {
        "Passed"
    } else {
        "Failed"
    };
    page.markup(format_args!("<h1>{stage} of "))?;
    branch(page, topic)?;
    page.text(" @ ")?;
    history::short_hex(page, through)?;
    page.markup(format_args!("</h1><p><strong>{verdict}</strong>"))?;
    if job.attempt > 1 {
        page.markup(format_args!(", attempt {}", job.attempt))?;
    }
    page.markup(format_args!(
        r#" &middot; ran {} ms</p><nav class="tools"><a href="?history={}">Original PR history</a>"#,
        record.millis, job.ticket
    ))?;
    log::link(page, job.id)?;
    page.text("</nav>")?;
    if let Some((attempt, digest)) = job.prior {
        page.markup(format_args!(
            "<p>This result reused attempt {attempt} of the full check. Only the commit records were checked again.</p>
            <p>Full report <code>{}</code></p>",Id::Sha256(digest)
        ))?;
    }
    page.text("<dl>")?;
    for (title, value) in [
        ("Submission", pin),
        ("Source base", source),
        ("Through", through),
        ("Main", job.against),
        ("Result", job.result),
        ("Tree", job.tree),
        ("Scope", job.scope),
        ("Check key", job.key),
        ("PR", job.ticket),
    ] {
        page.markup(format_args!("<dt>{title}</dt><dd><code>"))?;
        page.review_text(value.as_bytes(), false)?;
        page.text("</code></dd>")?;
    }
    for (title, id) in [
        ("Job", job.id),
        ("Suite", Id::Sha256(job.suite)),
        ("Builder binary", Id::Sha256(record.builder)),
        ("Bundle", Id::Sha256(record.bundle)),
        ("Report", Id::Sha256(Sha256::digest(data))),
        ("Complete output", Id::Sha256(record.output)),
    ] {
        page.markup(format_args!("<dt>{title}</dt><dd><code>{id}</code></dd>"))?;
    }
    page.text("</dl>")?;
    if !record.manifest.is_empty() {
        timings(page, record.manifest)?;
    }
    page.text("<h2>Check output</h2><p>Submitted code can print arbitrary text here.</p>")?;
    // Even an input of only carriage returns fits after escaping.
    let mut start = record.log.len().saturating_sub(96 * 1024);
    // Avoid turning a single split UTF-8 character into a binary log.
    if start > 0 {
        for _ in 0..3 {
            if !record.log.get(start).is_some_and(|b| b & 0xc0 == 0x80) {
                break;
            }
            start += 1;
        }
    }
    let shown = record.log.get(start..).ok_or_else(invalid)?;
    if (shown.len() as u64) < record.length {
        page.markup(format_args!(
            "<p>Showing the last {} of {} bytes. The report retains {} bytes.</p>",
            shown.len(),
            record.length,
            record.log.len()
        ))?;
    }
    page.text("<pre class=\"commit\">")?;
    page.review_text(shown, true)?;
    Ok(page.text("</pre>")?)
}

struct Secs(u64);

impl std::fmt::Display for Secs {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        write!(f, "{}.{}&nbsp;s", self.0 / 1000, (self.0 % 1000) / 100)
    }
}

const SLOWEST: usize = 15;
/// The run names a dozen phases; more come from the code under check.
const PHASES: usize = 32;

/// Where the run's time went, from the builder's manifest: the totals per
/// kind, each phase and the slowest checks.
fn timings(page: &mut Page<'_, impl Reservations>, manifest: &[u8]) -> Result<(), Failure> {
    let t = ready::manifest_totals(manifest);
    page.text(
        "<h2>Where the time went</h2><p>From the builder's manifest. Times of \
         checks that ran side by side add up past the whole run.</p>",
    )?;
    let omitted = ready::manifest_omitted(manifest);
    if omitted > 0 {
        page.markup(format_args!(
            "<p id=\"omitted\"><strong>{omitted} answers are missing from the manifest.</strong> \
             What follows counts without them. If the check failed, a step among them may be why, \
             so it gets no second run by itself.</p>"
        ))?;
    }
    page.text("<dl>")?;
    for (title, millis) in [
        ("Whole ready", t.ready_ms),
        ("Preflight steps", t.preflights_ms),
        ("Cargo commands", t.cargo_ms),
        ("Cargo compiling", t.cargo_compile_ms),
        ("Gates", t.gates_ms),
        ("Recipe checks", t.recipe_checks_ms),
        ("Recipe builds", t.recipe_build_ms),
    ] {
        page.markup(format_args!("<dt>{title}</dt><dd>{}</dd>", Secs(millis)))?;
    }
    page.markup(format_args!(
        "<dt>Checks</dt><dd>{} answered, {} of them reused from earlier checks, {} left to main</dd></dl>",
        t.checks, t.reused, t.deferred
    ))?;
    let mut slowest: [Option<ready::ManifestEntry<'_>>; SLOWEST] = [None; SLOWEST];
    page.text("<h3>Phases</h3><dl>")?;
    let mut phases = 0;
    for e in ready::manifest_entries(manifest) {
        if e.kind == "phase" {
            phases += 1;
            if phases <= PHASES {
                page.text("<dt>")?;
                page.review_text(e.name.as_bytes(), false)?;
                page.markup(format_args!("</dt><dd>{}</dd>", Secs(e.millis)))?;
            }
            continue;
        }
        if !matches!(e.kind, "cargo" | "gate" | "recipe-check") {
            continue;
        }
        let mut carry = Some(e);
        for slot in slowest.iter_mut() {
            match (carry, *slot) {
                (Some(c), Some(s)) if c.millis > s.millis => {
                    *slot = Some(c);
                    carry = Some(s);
                }
                (Some(c), None) => {
                    *slot = Some(c);
                    carry = None;
                }
                _ => {}
            }
        }
    }
    page.text("</dl><h3>Slowest checks</h3><dl>")?;
    for e in slowest.iter().flatten() {
        page.text("<dt><code>")?;
        page.review_text(e.name.as_bytes(), false)?;
        page.text("</code></dt><dd>")?;
        page.markup(format_args!("{} ", Secs(e.millis)))?;
        page.review_text(e.kind.as_bytes(), false)?;
        page.text(", ")?;
        page.review_text(e.answer.as_bytes(), false)?;
        if e.detail != "-" {
            page.text(", ")?;
            page.review_text(e.detail.as_bytes(), false)?;
        }
        page.text("</dd>")?;
    }
    Ok(page.text("</dl>")?)
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn timings_come_from_the_manifest_escaped() {
        let manifest = b"td-ready-manifest 1\ntree a\nagainst b\nbuilder c\nrecorder d\n\
phase\tready\t-\t-\t90000\t-\tthis\n\
cargo\tcargo test <b>\tpass\tcargo-binary\t40000\tcompile=30000\tthis\n\
gate\tstore-gc\tpass\tk\t5000\t-\tthis\n\
end 3 0\n";
        let alloc = td_alloc::Alloc::UNLIMITED;
        let mut page = Page {
            admission: &alloc,
            body: Vec::new(),
        };
        assert!(timings(&mut page, manifest).is_ok());
        let html = String::from_utf8_lossy(&page.body);
        for part in [
            "Whole ready</dt><dd>90.0&nbsp;s",
            "Cargo compiling</dt><dd>30.0&nbsp;s",
            "cargo test &lt;b&gt;",
            "2 answered",
        ] {
            assert!(html.contains(part), "{part}: {html}");
        }
        let (slowest, next) = (html.find("cargo test"), html.find("store-gc"));
        assert!(slowest.is_some() && next.is_some() && slowest < next);
        assert!(!html.contains("missing from the manifest"), "{html}");
        let cut = String::from_utf8_lossy(manifest).replace("end 3 0", "end 3 31");
        page.body.clear();
        assert!(timings(&mut page, cut.as_bytes()).is_ok());
        let html = String::from_utf8_lossy(&page.body);
        assert!(html.contains("31 answers are missing"), "{html}");
    }

    #[test]
    fn bounded_untrusted_output() {
        let sha = "a".repeat(64);
        let tip = "b".repeat(40);
        let base = "c".repeat(40);
        let line=format!("{sha} full {sha} refs/heads/work/example 1:{tip} {base} {tip} {base} {tip} {tip} candidate {sha} {sha} 1 0 -");
        let mut data =
            format!("td-forge ready 1\n{line}\nfail {sha} {sha} {sha} 500000 42\n").into_bytes();
        let len = data.len() + 256 * 1024;
        data.resize(len - 96 * 1024 - 1, b' ');
        data.extend_from_slice("λ→ cargo ".as_bytes());
        data.extend_from_slice(b"</pre><script>alert(1)</script>\n\x1b\r");
        data.resize(len, b'\r');
        let alloc = td_alloc::Alloc::UNLIMITED;
        let mut page = Page {
            admission: &alloc,
            body: Vec::new(),
        };
        assert!(show(&mut page, &data).is_ok());
        let html = String::from_utf8_lossy(&page.body);
        assert!(!html.contains("<script>"));
        for part in [
            "Failed",
            &format!("?log={sha}"),
            "42 ms",
            "&lt;script&gt;",
            "\\x1b",
            "U+000D",
            "98303 of 500000",
            "→ cargo",
            "262144 bytes",
        ] {
            assert!(html.contains(part), "{part}");
        }
    }
}
