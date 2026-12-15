//! One CGI invocation serves one request for a fixed public store.
use super::*;
mod smart;
use std::env;
use td_git::{
    object::Mode,
    pack::{Error, RepoPath},
};

const PATH_LIMIT: usize = 4096;
const MAX_PAGE: usize = 2 << 20;
const MAX_PREVIEW: usize = 128 << 10;

fn literal(c: u8) -> bool {
    c.is_ascii_alphanumeric() || matches!(c, b'-' | b'.' | b'_' | b'~' | b'/')
}

fn decode<'a>(text: &str, buf: &'a mut [u8; PATH_LIMIT]) -> Option<&'a [u8]> {
    let mut bytes = text.bytes();
    let mut used = 0;
    while let Some(c) = bytes.next() {
        let value = if literal(c) {
            c
        } else if c == b'%' {
            let high = char::from(bytes.next()?).to_digit(16)?;
            let low = char::from(bytes.next()?).to_digit(16)?;
            (high * 16 + low) as u8
        } else {
            return None;
        };
        *buf.get_mut(used)? = value;
        used += 1;
    }
    buf.get(..used)
}

struct Page<'a, A> {
    admission: &'a A,
    body: Vec<u8>,
    tip: &'a str,
}

type Render = Result<(), Error>;

impl<A: Reservations> Page<'_, A> {
    fn add(&mut self, bytes: &[u8]) -> Render {
        if self.body.len().saturating_add(bytes.len()) > MAX_PAGE {
            return Err(Error::Limit);
        }
        td_alloc::extend_from_slice_in(self.admission, &mut self.body, bytes)?;
        Ok(())
    }

    fn text(&mut self, text: &str) -> Render {
        self.add(text.as_bytes())
    }

    fn escape(&mut self, bytes: &[u8], source: bool) -> Render {
        let utf8 = std::str::from_utf8(bytes).is_ok();
        let mut start = 0;
        for (i, &c) in bytes.iter().enumerate() {
            let mut buf = [0; 4];
            let entity = match c {
                b'<' => "&lt;",
                b'>' => "&gt;",
                b'&' => "&amp;",
                b'"' => "&quot;",
                b'\'' => "&#39;",
                b'\r' if source && bytes.get(i + 1) == Some(&b'\n') => "",
                b'\n' | b'\t' if source => continue,
                b'\\' if !source => "\\\\",
                _ if c.is_ascii_control() || (!utf8 && !c.is_ascii()) => {
                    format_into(&mut buf, format_args!("\\x{c:02x}")).map_err(|_| Error::Limit)?
                }
                _ => continue,
            };
            self.add(bytes.get(start..i).ok_or(Error::Limit)?)?;
            self.text(entity)?;
            start = i + 1;
        }
        self.add(bytes.get(start..).ok_or(Error::Limit)?)
    }

    fn url(&mut self, bytes: &[u8]) -> Render {
        for &b in bytes {
            if literal(b) {
                self.add(&[b])?;
            } else {
                let mut buf = [0; 3];
                self.text(
                    format_into(&mut buf, format_args!("%{b:02X}")).map_err(|_| Error::Limit)?,
                )?;
            }
        }
        Ok(())
    }

    fn link(&mut self, tree: bool, parent: &[u8], name: &[u8], label: &[u8]) -> Render {
        self.text(if tree {
            "<a href=\"?tree="
        } else {
            "<a href=\"?file="
        })?;
        self.text(self.tip)?;
        if !name.is_empty() {
            self.text("&amp;path=")?;
            if !parent.is_empty() {
                self.url(parent)?;
                self.text("/")?;
            }
            self.url(name)?;
        }
        self.text("\"><bdi>")?;
        self.escape(label, false)?;
        self.text("</bdi></a>")
    }

    fn start(&mut self, path: &[u8]) -> Render {
        self.text(include_str!("page.html"))?;
        self.text(self.tip)?;
        self.text("</code></header><main><h1>")?;
        if path.is_empty() {
            self.text("Repository files")?;
        } else {
            self.link(true, b"", b"", b"Files")?;
            self.text(" / <bdi>")?;
            self.escape(path, false)?;
            self.text("</bdi>")?;
        }
        self.text("</h1>")?;
        if !path.is_empty() {
            let parent = path
                .iter()
                .rposition(|&b| b == b'/')
                .and_then(|i| path.get(..i))
                .unwrap_or_default();
            self.link(true, b"", parent, b"Parent directory")?;
        }
        Ok(())
    }

    fn entry(&mut self, path: &[u8], entry: td_git::object::TreeEntry<'_>) -> Render {
        self.text("<tr><td>")?;
        let mode = match entry.mode {
            Mode::File => "File",
            Mode::Executable => "Executable",
            Mode::Directory => "Directory",
            Mode::Symlink => "Symlink",
            Mode::Gitlink => "Submodule",
        };
        if entry.mode == Mode::Gitlink
            || path.len() + entry.name.len() + usize::from(!path.is_empty()) > PATH_LIMIT
            || path.iter().filter(|&&b| b == b'/').count() >= 63
        {
            self.text("<bdi>")?;
            self.escape(entry.name, false)?;
            self.text("</bdi>")?;
        } else {
            self.link(entry.mode == Mode::Directory, path, entry.name, entry.name)?;
        }
        self.text("</td><td>")?;
        self.text(mode)?;
        self.text("</td><td><code>")?;
        let mut buf = [0; 64];
        let id = format_into(&mut buf, format_args!("{}", entry.id)).map_err(|_| Error::Limit)?;
        self.text(id.get(..12).ok_or(Error::Limit)?)?;
        self.text("</code></td></tr>")
    }

    fn file(&mut self, id: Id, body: &[u8]) -> Render {
        let mut buf = [0; 128];
        self.text(
            format_into(
                &mut buf,
                format_args!("<p>{} bytes &middot; <code>{id}</code></p>", body.len()),
            )
            .map_err(|_| Error::Limit)?,
        )?;
        if body.len() > MAX_PREVIEW {
            self.text("<p>Preview limited to 128 KiB. Clone the repository to read this file.</p>")
        } else if body.contains(&0) || std::str::from_utf8(body).is_err() {
            self.text("<p>Binary file. Clone the repository to read it.</p>")
        } else {
            self.text("<pre><code>")?;
            self.escape(body, true)?;
            self.text("</code></pre>")
        }
    }
}

fn render(admission: &impl Reservations, path: &Path, query: &str) -> Result<Vec<u8>, Failure> {
    let mut scratch = [0; PATH_LIMIT];
    let (expected, tree, raw) = if query.is_empty() {
        (None, true, b"".as_slice())
    } else {
        let (op, tail) = query.split_once('=').ok_or(Failure::Usage)?;
        let tree = match op {
            "file" => false,
            "tree" => true,
            _ => return Err(Failure::Usage),
        };
        let (id, raw) = match tail.split_once("&path=") {
            Some((id, text)) if !text.is_empty() => {
                (id, decode(text, &mut scratch).ok_or(Failure::Usage)?)
            }
            None if tree => (tail, b"".as_slice()),
            _ => return Err(Failure::Usage),
        };
        if !valid_id(id) {
            return Err(Failure::Usage);
        }
        (Some(id), tree, raw)
    };
    let entry = if raw.is_empty() {
        None
    } else {
        Some(RepoPath::new(raw).map_err(|_| Failure::Usage)?)
    };
    let mut buf = [0; 512];
    let selected = select(path, expected, &mut buf)?;
    let mut page = Page {
        admission,
        tip: selected.data.tip.id(),
        body: Vec::new(),
    };
    page.start(raw)?;
    selected.inspect(admission, |reader| {
        if tree {
            page.text(
                "<table><thead><tr><th>Name</th><th>Type</th><th>Object</th></tr></thead><tbody>",
            )?;
            reader.visit_tree(entry, |item| page.entry(raw, item))?;
            page.text("</tbody></table>")?;
        } else {
            let (id, body) = reader.read_path(entry.ok_or(Failure::Usage)?)?;
            page.file(id, &body)?;
        }
        Ok(())
    })?;
    page.text("</main></body></html>")?;
    Ok(page.body)
}

fn respond(mut out: impl Write, status: &str, body: &[u8]) -> Result<(), Failure> {
    write!(out, "Status: {status}\r\n")?;
    write!(out,"Content-Type: text/html; charset=utf-8\r\nContent-Security-Policy: default-src 'none'; style-src 'unsafe-inline'; base-uri 'none'; frame-ancestors 'none'\r\nX-Content-Type-Options: nosniff\r\nReferrer-Policy: no-referrer\r\nCache-Control: no-store\r\nContent-Length: {}\r\n\r\n",body.len())?;
    out.write_all(body)?;
    Ok(out.flush()?)
}

fn method_error(mut out: impl Write, allowed: &str) -> Result<(), Failure> {
    write!(out, "Status: 405 Method Not Allowed\r\nAllow: {allowed}\r\nCache-Control: no-store\r\nContent-Type: text/plain\r\nContent-Length: 0\r\n\r\n")?;
    Ok(out.flush()?)
}

pub(crate) fn run(
    admission: &impl Reservations,
    path: &Path,
    out: impl Write,
) -> Result<(), Failure> {
    let info = env::var_os("PATH_INFO").unwrap_or_default();
    if info == "/info/refs" || info == "/git-upload-pack" {
        return smart::run(admission, path, info == "/info/refs", out);
    }
    if env::var("REQUEST_METHOD").as_deref() != Ok("GET") {
        return method_error(out, "GET");
    }
    if !info.is_empty() && info != "/" {
        return respond(out, "404 Not Found", b"Unknown route.");
    }
    let query = env::var_os("QUERY_STRING").unwrap_or_default();
    let result = query
        .to_str()
        .ok_or(Failure::Usage)
        .and_then(|q| render(admission, path, q));
    match result {
        Ok(page) => respond(out, "200 OK", &page),
        Err(Failure::Usage) => respond(out, "400 Bad Request", b"Invalid request."),
        Err(Failure::StaleTip) => respond(
            out,
            "409 Conflict",
            b"Main has moved. <a href=\"?\">View current files</a>",
        ),
        Err(Failure::MissingBranch | Failure::Pack(Error::NotFile | Error::NotDirectory)) => {
            respond(out, "404 Not Found", b"No such entry.")
        }
        Err(Failure::Pack(Error::Limit)) => respond(
            out,
            "422 Unprocessable Content",
            b"View exceeds the display limit.",
        ),
        Err(_) => respond(out, "500 Internal Server Error", b"Snapshot unavailable."),
    }
}

#[cfg(test)]
#[allow(clippy::unwrap_used)]
mod tests {
    use super::*;
    use td_alloc::Alloc;

    #[test]
    fn rendering_limits_and_link_boundaries() {
        let admission = Alloc::UNLIMITED;
        let mut page = Page {
            admission: &admission,
            body: Vec::new(),
            tip: "1",
        };
        let id = Id::from_hex(td_git::Format::Sha1, &"1".repeat(40)).unwrap();
        let entry = || td_git::object::TreeEntry {
            id,
            name: b"x",
            mode: Mode::File,
        };
        for (path, link) in [
            ("a/".repeat(62) + "a", true),
            ("a/".repeat(63) + "a", false),
            ("a".repeat(PATH_LIMIT - 2), true),
            ("a".repeat(PATH_LIMIT - 1), false),
        ] {
            page.body.clear();
            page.entry(path.as_bytes(), entry()).unwrap();
            assert_eq!(
                std::str::from_utf8(&page.body).unwrap().contains("href="),
                link
            );
        }
        page.body.clear();
        page.add(&vec![0; MAX_PAGE]).unwrap();
        assert_eq!(page.text("!"), Err(Error::Limit));
        let mut refused = Page {
            admission: &Alloc::new(0),
            body: Vec::new(),
            tip: "",
        };
        assert_eq!(refused.text("x"), Err(Error::Allocation));
    }
}
