//! Read a bounded window of untrusted worker output without holding a connection open.
use super::*;

pub(super) fn link(page: &mut Page<'_, impl Reservations>, job: Id) -> Render {
    page.markup(format_args!(r#"<a href="?log={job}">Live log</a>"#))
}

pub(super) struct View {
    job: Id,
    offset: Option<u64>,
    window: Option<ready::LogPage>,
    summary: Option<Summary>,
}

/// What the job checks, as a person names it.
struct Summary {
    stage: &'static str,
    style: &'static str,
    words: &'static str,
    running: bool,
    attempt: u64,
    topic: String,
    // The last commit the check covers: the tip, or a prefix's end.
    through: String,
    ticket: Id,
    finished: u64,
    builder: Option<(String, u64)>,
    // The branches a group's check is for, this one last.
    group: Vec<group::Member>,
}

impl Summary {
    fn read(
        admission: &impl Reservations,
        db: &mut Db<'_>,
        job: &[u8; 32],
    ) -> Result<Option<Self>, Failure> {
        let mut summary = None;
        let string =
            |s: &str| td_alloc::string_in(admission, s).map_err(|_| refs::Error::Allocation);
        db.query("job_summary", &[Arg::Value(Bytes(job))], |r| {
            let state = text(&r, 2)?;
            let (stage, style, words) = capacity::labels(text(&r, 0)?, state)?;
            summary = Some(Self {
                stage,
                style,
                words,
                running: state == "running",
                attempt: number(&r, 1)?,
                topic: string(text(&r, 3)?)?,
                through: string(text(&r, 4)?)?,
                ticket: Id::Sha256(bytes(&r, 5)?),
                finished: number(&r, 6)?,
                builder: None,
                group: Vec::new(),
            });
            Ok(())
        })?;
        if let Some(s) = &mut summary {
            s.group = group::of_job(admission, db, job)?;
            db.query("job_builder", &[Arg::Value(Bytes(job))], |r| {
                s.builder = Some((string(text(&r, 0)?)?, number(&r, 3)?));
                Ok(())
            })?;
        }
        Ok(summary)
    }

    /// "Full check of BRANCH @ COMMIT on BUILDER", its state and times.
    fn show(&self, page: &mut Page<'_, impl Reservations>) -> Render {
        page.markup(format_args!(r#"<div class="row"><h1>{} of "#, self.stage))?;
        if self.group.is_empty() {
            branch(page, &self.topic)?;
            page.text(" @ ")?;
            history::short_hex(page, &self.through)?;
        } else {
            automatic::names(page, self.group.iter().map(|m| m.topic.as_str()))?;
        }
        page.markup(format_args!(
            r#"</h1><span class="{}">{}</span></div><p>"#,
            self.style, self.words
        ))?;
        // A check claimed outside the builder pool names no builder.
        if let Some((name, claimed)) = &self.builder {
            page.text("On <strong>")?;
            page.escape(name.as_bytes(), false)?;
            page.text("</strong>")?;
            if self.attempt > 1 {
                page.markup(format_args!(", attempt {}", self.attempt))?;
            }
            capacity::ran(page, *claimed, self.finished, self.running)?;
            page.text("<br>")?;
        } else if self.attempt > 1 {
            page.markup(format_args!("Attempt {}<br>", self.attempt))?;
        }
        page.markup(format_args!(
            r#"<a href="?history={}">Decision history</a> &middot; <a href="?builders">Builders</a></p>"#,
            self.ticket
        ))
    }
}

impl View {
    pub(super) fn read(
        admission: &impl Reservations,
        path: &Path,
        query: &str,
    ) -> Result<Self, Failure> {
        let (id, offset) = match query.split_once("&offset=") {
            Some((id, number)) => (id, Some(previous_number(number)?)),
            None => (query, None),
        };
        let job = checks::digest(id)?;
        let (window, summary) = ready::read_log(admission, path, &job, offset, |db| {
            Summary::read(admission, db, &job)
        })?;
        Ok(Self {
            job: Id::Sha256(job),
            offset,
            window,
            summary,
        })
    }

    pub(super) fn follows(&self) -> bool {
        self.offset.is_none() && self.window.as_ref().is_some_and(|w| w.active)
    }

    pub(super) fn show(
        &self,
        page: &mut Page<'_, impl Reservations>,
    ) -> Result<&'static str, Failure> {
        let job = self.job;
        match &self.summary {
            Some(summary) => summary.show(page)?,
            None => page.text(
                r#"<div class="row"><h1>Job log</h1><a href="?builders">Builders</a></div>"#,
            )?,
        }
        page.markup(format_args!(
            "<details><summary>Job ID</summary><code>{job}</code></details>"
        ))?;
        let Some(w) = &self.window else {
            page.markup(format_args!(
                r#"<p>No log is available for this job. Output may not have started or the log may have expired.</p>
                <a href="?log={job}">Refresh</a>"#
            ))?;
            return Ok("404 Not Found");
        };
        let start = w.start;
        let next = start.checked_add(w.data.len() as u64).ok_or_else(invalid)?;
        page.text(r#"<nav class="tools" aria-label="Log controls">"#)?;
        if self.follows() {
            page.markup(format_args!(
                r#"<strong>Live</strong><span>Refreshes every 2 seconds where supported</span>
                <a href="?log={job}&amp;offset={start}">Pause</a>
                <a href="?log={job}">Refresh</a>"#
            ))?;
        } else if w.active {
            page.markup(format_args!(
                r#"<strong>Paused</strong><a href="?log={job}">Follow live</a>
                <a href="?log={job}&amp;offset={start}">Refresh</a>"#
            ))?;
        } else {
            page.text("<strong>Stream closed</strong>")?;
            if next < w.end {
                page.markup(format_args!(r#"<a href="?log={job}">Latest</a>"#))?;
            }
        }
        if let Some(prev) = w.earlier() {
            page.markup(format_args!(
                r#"<a href="?log={job}&amp;offset={prev}">Earlier</a>"#
            ))?;
        }
        if let Some(later) = w.later() {
            page.markup(format_args!(
                r#"<a href="?log={job}&amp;offset={later}">Later</a>"#
            ))?;
        }
        let gap = w.elided();
        if let Some(gap) = &gap {
            page.markup(format_args!(
                "</nav><p><strong>Output elided:</strong> bytes {}–{} of {}, {} bytes from the middle of this log, were not kept. The forge keeps the first {} MiB and the last {} MiB of each job's output.</p><small>",
                gap.start + 1,
                gap.end,
                w.end,
                gap.end - gap.start,
                ready::LOG_HEAD_BYTES >> 20,
                ready::LOG_TAIL_BYTES >> 20,
            ))?;
        } else {
            page.text("</nav><small>")?;
        }
        if !w.data.is_empty() {
            page.markup(format_args!("Bytes {}–{next} of {}. ", start + 1, w.end))?;
        }
        page.text("Worker output is untrusted and cannot establish a verdict.</small>")?;
        if w.data.is_empty() {
            page.text(if w.active && w.end == 0 {
                "<p>Waiting for output.</p>"
            } else {
                "<p>No output at this position.</p>"
            })?;
        } else {
            // A reversed column with one child starts at the bottom on each refresh.
            if self.offset.is_none() {
                page.text(r#"<div style="display:flex;flex-direction:column-reverse;max-height:60vh;overflow:auto" tabindex="0">"#)?;
            }
            page.text(r#"<pre class="commit" style="flex:none"><code>"#)?;
            if let Some(g) = gap.as_ref().filter(|g| g.end == start) {
                page.markup(format_args!(
                    "<em>[forge: {} earlier bytes elided]</em>\n",
                    g.end - g.start
                ))?;
            }
            // The guest console uses CRLF. Keep standalone carriage returns visible.
            for line in w.data.split_inclusive(|b| *b == b'\n') {
                let crlf = line.strip_suffix(b"\r\n");
                // A page boundary can split a character. Escape just the incomplete bytes.
                for part in crlf.unwrap_or(line).utf8_chunks() {
                    page.review_text(part.valid().as_bytes(), true)?;
                    page.review_text(part.invalid(), true)?;
                }
                if crlf.is_some() {
                    page.text("\n")?;
                }
            }
            if let Some(g) = gap.as_ref().filter(|g| g.start == next) {
                if !w.data.ends_with(b"\n") {
                    page.text("\n")?;
                }
                page.markup(format_args!(
                    "<em>[forge: {} later bytes elided]</em>",
                    g.end - g.start
                ))?;
            }
            page.text("</code></pre>")?;
            if self.offset.is_none() {
                page.text("</div>")?;
            }
        }
        Ok("200 OK")
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    fn render(window: ready::LogPage, offset: Option<u64>, follow: bool) -> String {
        let admission = td_alloc::Alloc::UNLIMITED;
        let mut page = Page {
            admission: &admission,
            body: Vec::new(),
        };
        let view = View {
            job: Id::Sha256([1; 32]),
            offset,
            window: Some(window),
            summary: None,
        };
        assert_eq!(view.follows(), follow);
        assert!(matches!(view.show(&mut page), Ok("200 OK")));
        String::from_utf8_lossy(&page.body).into_owned()
    }

    #[test]
    fn live_output_is_inert_even_at_a_character_boundary() {
        let mut data = vec![0x80];
        data.extend_from_slice("</pre><script>λ\u{202e}\x1b\nboot\r\ntest\rdone\r\n".as_bytes());
        data.resize(ready::LOG_PAGE_BYTES, b'\r');
        let log = ready::LogPage {
            start: 125,
            end: 125 + data.len() as u64,
            data,
            active: true,
        };
        let html = render(log, None, true);
        for part in [
            "offset=125\">Pause",
            "offset=0\">Earlier",
            "\\x80&lt;/pre&gt;&lt;script&gt;λ",
            "U+202E",
            "\\x1b",
            "boot\ntest<em>U+000D</em>done\n",
        ] {
            assert!(html.contains(part), "{part}");
        }
        assert!(!html.contains("<script>") && !html.contains(">Later<"));
    }

    #[test]
    fn only_the_live_tail_follows() {
        let start = ready::LOG_PAGE_BYTES as u64 + 1;
        let window = |active| ready::LogPage {
            start,
            end: start + 2 * ready::LOG_PAGE_BYTES as u64,
            data: vec![b'x'; ready::LOG_PAGE_BYTES],
            active,
        };
        let paused = render(window(true), Some(start), false);
        assert!(paused.contains("Follow live") && paused.contains(">Refresh<"));
        assert!(paused.contains("offset=1\">Earlier"));
        assert!(paused.contains(&format!(
            "offset={}\">Later",
            start + ready::LOG_PAGE_BYTES as u64
        )));
        let closed = render(window(false), Some(start), false);
        assert!(closed.contains("Stream closed") && closed.contains(">Latest<"));
        assert!(!closed.contains("Follow live"));
        for active in [false, true] {
            let empty = ready::LogPage {
                start: 0,
                end: 0,
                data: Vec::new(),
                active,
            };
            let html = render(empty, None, active);
            assert_eq!(html.contains("Waiting for output"), active);
            assert!(!html.contains(">Earlier<") && !html.contains(">Later<"));
        }
    }

    #[test]
    fn elided_output_is_announced_and_skipped() {
        let head = ready::LOG_HEAD_BYTES;
        let page = ready::LOG_PAGE_BYTES as u64;
        let end = head + ready::LOG_TAIL_BYTES + 1000;
        let window = |start, len| ready::LogPage {
            start,
            end,
            data: vec![b'x'; len],
            active: false,
        };
        let notice = format!(
            "<strong>Output elided:</strong> bytes {}–{} of {end}, 1000 bytes",
            head + 1,
            head + 1000
        );
        let tail = render(window(head + 1000, 7), Some(head + 1000), false);
        for part in [
            notice.as_str(),
            "first 8 MiB and the last 40 MiB",
            "<code><em>[forge: 1000 earlier bytes elided]</em>\nxxxxxxx</code>",
        ] {
            assert!(tail.contains(part), "{part}");
        }
        assert!(tail.contains(&format!("offset={}\">Earlier", head - page)));
        assert!(tail.contains(&format!("offset={}\">Later", head + 1007)));
        let last = render(window(head - 3, 3), Some(head - 3), false);
        assert!(last.contains(&notice));
        assert!(last.contains("xxx\n<em>[forge: 1000 later bytes elided]</em></code>"));
        assert!(last.contains(&format!("offset={}\">Later", head + 1000)));
        let line = ready::LogPage {
            data: b"xx\n".to_vec(),
            ..window(head - 3, 0)
        };
        let line = render(line, Some(head - 3), false);
        assert!(line.contains("<code>xx\n<em>[forge: 1000 later bytes elided]</em></code>"));
        // A log within head and tail announces nothing.
        let whole = ready::LogPage {
            end: head + ready::LOG_TAIL_BYTES,
            ..window(head, 7)
        };
        let html = render(whole, Some(head), false);
        assert!(!html.contains("elided"), "{html}");
    }

    #[test]
    fn a_job_reads_as_its_check_of_a_push_on_a_builder() {
        let admission = td_alloc::Alloc::UNLIMITED;
        let mut page = Page {
            admission: &admission,
            body: Vec::new(),
        };
        let summary = Summary {
            stage: "Full check",
            style: "badge good",
            words: "Passed",
            running: false,
            attempt: 2,
            topic: "refs/heads/work/<topic>".to_owned(),
            through: "0123456789abcdef0123456789abcdef01234567".to_owned(),
            ticket: Id::Sha256([7; 32]),
            finished: 65_000,
            builder: Some(("laptop".to_owned(), 5_000)),
            group: Vec::new(),
        };
        assert!(summary.show(&mut page).is_ok());
        let html = String::from_utf8_lossy(&page.body).into_owned();
        let expected = format!(
            "<div class=\"row\"><h1>Full check of <bdi>work/&lt;topic&gt;</bdi> @ <code>0123456789ab</code></h1><span class=\"badge good\">Passed</span></div><p>On <strong>laptop</strong>, attempt 2<br>Ran for 1m 0s<br><a href=\"?history={}\">Decision history</a>",
            "07".repeat(32)
        );
        assert!(html.starts_with(&expected), "{html}");
    }
}
