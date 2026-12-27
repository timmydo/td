//! Display verified report metadata separately from untrusted check output.
use super::*;
use crate::html::MAX_PAGE;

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
    let mut rest = Page {
        admission: page.admission,
        body: Vec::new(),
    };
    if !record.manifest.is_empty() {
        timings(&mut rest, record.manifest)?;
    }
    let left = room(&[page, &rest]);
    output(&mut rest, &record, left)?;
    let steps = ready::failed_steps(page.admission, record.manifest)?;
    failures(page, &steps, room(&[page, &rest]))?;
    Ok(page.add(&rest.body)?)
}

/// What a page that has these parts can still take, without what is written
/// around a part and at the page's end.
fn room(parts: &[&Page<'_, impl Reservations>]) -> usize {
    let used: usize = parts.iter().map(|part| part.body.len()).sum();
    MAX_PAGE.saturating_sub(used + 1024)
}

/// The end of the check's output, in `room` whatever it is: a byte of it takes
/// 15 at most, as a carriage return does.
fn output(
    page: &mut Page<'_, impl Reservations>,
    record: &ready::Record<'_>,
    room: usize,
) -> Result<(), Failure> {
    page.text("<h2>Check output</h2><p>Submitted code can print arbitrary text here.</p>")?;
    let most = (96 * 1024).min(room / 15);
    let mut start = record.log.len().saturating_sub(most);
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

/// How much of a page the failed steps' output takes at most, in the page's
/// own bytes, where the rest leaves that much.
const FAILURES: usize = 384 * 1024;

/// Each step that failed, with what it wrote last, as far as there is room.
fn failures(
    page: &mut Page<'_, impl Reservations>,
    steps: &[ready::Failed<'_>],
    room: usize,
) -> Result<(), Failure> {
    if steps.is_empty() {
        return Ok(());
    }
    page.text(
        "<h2 id=\"failed\">What failed</h2><p>Submitted code can print arbitrary text here.</p>",
    )?;
    let mut room = room.min(FAILURES);
    let mut text = Vec::new();
    // One step as the page shows it, at most 260 KiB: a character of what a
    // step said takes 16 bytes at most and one of its name 6.
    let mut shown = Page {
        admission: page.admission,
        body: Vec::new(),
    };
    for (nth, step) in steps.iter().enumerate() {
        shown.body.clear();
        shown.text("<h3><code>")?;
        shown.review_text(step.name.as_bytes(), false)?;
        shown.text("</code></h3>")?;
        match step.said() {
            None => shown.text("<p>The report does not have this step's own last output.</p>")?,
            Some(said) => {
                text.clear();
                for c in said {
                    let mut bytes = [0; 4];
                    let c = c.encode_utf8(&mut bytes).as_bytes();
                    td_alloc::extend_from_slice_in(page.admission, &mut text, c)
                        .map_err(|_| refs::Error::Allocation)?;
                }
                shown.text("<pre class=\"commit\">")?;
                shown.review_text(&text, true)?;
                shown.text("</pre>")?;
            }
        }
        ready::work(shown.body.len());
        let Some(left) = room.checked_sub(shown.body.len()) else {
            let left = steps.len() - nth;
            let (s, whose) = if left == 1 {
                ("", "its")
            } else {
                ("s", "their")
            };
            page.markup(format_args!(
                "<p>{left} more step{s} failed. This page has no room for {whose} output; \
                 <code>check-output</code> prints it.</p>"
            ))?;
            break;
        };
        room = left;
        page.add(&shown.body)?;
    }
    Ok(())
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
#[allow(clippy::unwrap_used)]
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

    fn page(alloc: &td_alloc::Alloc) -> Page<'_, td_alloc::Alloc> {
        Page {
            admission: alloc,
            body: Vec::new(),
        }
    }

    #[test]
    fn a_failed_step_shows_what_it_wrote_last() {
        let manifest = b"td-ready-manifest 1\n\
preflight\tcargo-test\tfail\t-\t9\t-\tthis\n\
cargo\tcargo test a\tpass\t-\t1\t-\tthis\n\
cargo\tcargo test b\tfail\t-\t1\t-\tthis\n\
gate\tg<\tfail\t-\t1\t-\tthis\n\
said\tcargo\tcargo test\tnot this\n\
said\tcargo\tcargo test b\t</pre>\\n\\tleft: \\'1\\' \\u{3bb}\\u{1b}\\\\n\\r\n\
end 4 0\n";
        let alloc = td_alloc::Alloc::UNLIMITED;
        let mut page = page(&alloc);
        let steps = |manifest| ready::failed_steps(&alloc, manifest).ok().unwrap();
        assert!(failures(&mut page, &steps(manifest), MAX_PAGE).is_ok());
        let html = String::from_utf8_lossy(&page.body);
        let ends = "</code></h3><pre class=\"commit\">&lt;/pre&gt;\n\tleft: ";
        assert!(
            html.contains(&format!("<h3><code>cargo test b{ends}")),
            "{html}"
        );
        for part in [
            "1&#39; λ",
            "\\n<em>U+000D</em></pre>",
            "g&lt;</code></h3><p>The report does not have",
        ] {
            assert!(html.contains(part), "{part}: {html}");
        }
        for part in ["cargo-test", "cargo test a", "not this", "more steps"] {
            assert!(!html.contains(part), "{part}: {html}");
        }
        page.body.clear();
        let none = b"td-ready-manifest 1\nend 0 0\n";
        assert!(failures(&mut page, &steps(none), MAX_PAGE).is_ok());
        assert!(page.body.is_empty());
        // Without room it says what it leaves out.
        for (room, left) in [
            (
                0,
                "2 more steps failed. This page has no room for their output",
            ),
            (
                200,
                "1 more step failed. This page has no room for its output",
            ),
        ] {
            page.body.clear();
            assert!(failures(&mut page, &steps(manifest), room).is_ok());
            let html = String::from_utf8_lossy(&page.body);
            assert!(html.contains(left), "{html}");
        }
    }

    /// A report of what grows most on a page: a quote takes six bytes and a
    /// carriage return 15.
    fn worst() -> Vec<u8> {
        use std::fmt::Write as _;
        let [sha, other] = ["a", "b"].map(|c| c.repeat(64));
        let hex = |data: &[u8]| Id::Sha256(Sha256::digest(data)).to_string();
        let name = "\"".repeat(509);
        let mut manifest = format!(
            "td-ready-manifest 1\ntree {sha}\nagainst {other}\nbuilder {sha}\nrecorder {sha}\n"
        );
        for i in 0..100 {
            let _ = writeln!(manifest, "phase\t{i:03}{name}\t-\t-\t1\t-\tthis");
        }
        for i in 0..200 {
            let _ = writeln!(manifest, "gate\t{i:03}{name}\tfail\t-\t1\t000{name}\tthis");
        }
        for i in 0..200 {
            let _ = writeln!(manifest, "said\tgate\t{i:03}{name}\t{}", "\\r".repeat(20));
        }
        manifest.push_str("end 300 9\n");
        let log = "\r".repeat(256 * 1024);
        let topic = format!("refs/heads/{}", "t".repeat(200));
        format!(
            "td-forge ready 2\n\
             {sha} full {sha} {topic} 1:{sha} {sha} {other} {other} {sha} {sha} candidate {sha} {sha} 1 0 -\n\
             fail {sha} {sha} {} {} 42 {} {}\n{manifest}{log}",
            hex(log.as_bytes()),
            log.len(),
            hex(manifest.as_bytes()),
            manifest.len()
        )
        .into_bytes()
    }

    /// Whatever a run writes and whatever else the page has, its report is
    /// shown: with less room it has fewer of the failed steps, and then less
    /// of the log.
    #[test]
    fn a_page_has_room_for_the_worst_report() {
        let data = worst();
        let end = "</main></body></html>";
        let mut last = usize::MAX;
        for (before, steps, whole) in [
            (include_str!("../review.html").len() + 1024, 100..120, true),
            (250 * 1024, 20..80, true),
            (MAX_PAGE - 1024 * 1024, 0..1, false),
            (MAX_PAGE - 240 * 1024, 0..1, false),
        ] {
            let alloc = td_alloc::Alloc::UNLIMITED;
            let mut page = page(&alloc);
            page.body.resize(before, b' ');
            assert!(show(&mut page, &data).is_ok(), "{before}");
            assert!(page.text(end).is_ok(), "{before}");
            let html = String::from_utf8_lossy(&page.body);
            let shown = html.matches("<h3><code>").count();
            assert!(steps.contains(&shown), "{before}: {shown}");
            let left = format!("{} more steps failed.", 200 - shown);
            assert!(html.contains(&left), "{before}");
            let (_, log) = html.split_once("Showing the last ").unwrap();
            let log = log.split(' ').next().unwrap().parse::<usize>().unwrap();
            assert_eq!(log == 96 * 1024, whole, "{before}: {log}");
            assert!(log <= last && html.ends_with(&format!("</pre>{end}")));
            last = log;
        }
    }

    /// Submitted code can write a manifest of all the bytes it may have.
    #[test]
    fn a_hostile_manifest_costs_a_page_no_more_than_its_size() {
        const SIZE: usize = 4 << 20;
        let fail = |i: usize| format!("gate\tg{i}\tfail\t-\t1\t-\tthis\n");
        let said = |i: usize, text: &str| format!("said\tgate\tg{i}\t{text}\n");
        let fill = |line: &dyn Fn(usize) -> String| {
            let mut all = String::new();
            for i in 0.. {
                let line = line(i);
                if all.len() + line.len() > SIZE {
                    break;
                }
                all.push_str(&line);
            }
            all
        };
        let most = 128 * 1024;
        for (what, manifest, end) in [
            (
                "one line of all",
                fail(0) + &said(0, &"\\r".repeat(SIZE / 2)),
                None,
            ),
            ("many steps", fill(&fail), Some("more steps failed.")),
            (
                "one step often",
                fill(&|_| fail(0)) + &said(0, &"\\r".repeat(most / 2)),
                None,
            ),
            (
                "the longest texts",
                fill(&|i| fail(i) + &said(i, &"\\r".repeat(most / 2))),
                Some("30 more steps failed."),
            ),
            (
                "texts of plain marks",
                fill(&|i| fail(i) + &said(i, &"&".repeat(most))),
                Some("more steps failed."),
            ),
            (
                "escapes without an end",
                fill(&|i| fail(i) + &said(i, &"\\u{".repeat(most / 3))),
                Some("more steps failed."),
            ),
        ] {
            let alloc = td_alloc::Alloc::UNLIMITED;
            let mut page = page(&alloc);
            let ((), work) = ready::counted::during(|| {
                let steps = ready::failed_steps(&alloc, manifest.as_bytes())
                    .ok()
                    .unwrap();
                assert!(failures(&mut page, &steps, MAX_PAGE).is_ok(), "{what}");
            });
            // A step in four bytes of it for the order, and what is shown.
            assert!(work < 2 * SIZE + SIZE / 4 + 8 * FAILURES, "{what}: {work}");
            assert!(page.body.len() < FAILURES + 1024, "{what}");
            let html = String::from_utf8_lossy(&page.body);
            assert_eq!(html.contains("more steps failed."), end.is_some(), "{what}");
            assert!(html.contains(end.unwrap_or("g0")), "{what}");
        }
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
