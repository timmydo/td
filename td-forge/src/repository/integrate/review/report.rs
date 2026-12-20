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
            "<p>This result reused attempt {attempt} of the full check. Only the review records were checked again.</p>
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
    page.text("</dl><h2>Check output</h2><p>Submitted code can print arbitrary text here.</p>")?;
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

#[cfg(test)]
mod tests {
    use super::*;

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
