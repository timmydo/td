//! Read a bounded window of untrusted worker output without holding a connection open.
use super::*;

pub(super) fn link(page: &mut Page<'_, impl Reservations>, job: Id) -> Render {
    page.markup(format_args!(r#"<a href="?log={job}">Live log</a>"#))
}

pub(super) struct View {
    job: Id,
    offset: Option<u64>,
    window: Option<ready::LogPage>,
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
        let window = ready::read_log(admission, path, &job, offset)?;
        Ok(Self {
            job: Id::Sha256(job),
            offset,
            window,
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
        page.markup(format_args!(
            r#"<div class="row"><h1>Job log</h1><a href="?builders">Builders</a></div>
            <details><summary>Job ID</summary><code>{job}</code></details>"#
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
        if start > w.first {
            let prev = start
                .saturating_sub(ready::LOG_PAGE_BYTES as u64)
                .max(w.first);
            page.markup(format_args!(
                r#"<a href="?log={job}&amp;offset={prev}">Earlier</a>"#
            ))?;
        }
        if next < w.end {
            page.markup(format_args!(
                r#"<a href="?log={job}&amp;offset={next}">Later</a>"#
            ))?;
        }
        page.text("</nav><small>")?;
        if !w.data.is_empty() {
            page.markup(format_args!("Bytes {}–{next} of {}. ", start + 1, w.end))?;
        }
        if w.first != 0 {
            page.markup(format_args!(
                "The first {} bytes are no longer available. ",
                w.first
            ))?;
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
            tip: "",
        };
        let view = View {
            job: Id::Sha256([1; 32]),
            offset,
            window: Some(window),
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
            first: 100,
            data,
            active: true,
        };
        let html = render(log, None, true);
        for part in [
            "offset=125\">Pause",
            "offset=100\">Earlier",
            "first 100 bytes",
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
            first: 0,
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
                first: 0,
                data: Vec::new(),
                active,
            };
            let html = render(empty, None, active);
            assert_eq!(html.contains("Waiting for output"), active);
            assert!(!html.contains(">Earlier<") && !html.contains(">Later<"));
        }
    }
}
