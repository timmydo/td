//! A form's submission (DESIGN.md, "Form controls"): the method, action
//! and encoding its submitter or it names, and, for a GET, the action's
//! URL with its query the form's entries urlencoded in UTF-8 (HTML's
//! "mutate action URL"), and for a POST its body the same entries in the
//! form's encoding, urlencoded, `multipart/form-data` (RFC 7578, as
//! HTML's "multipart/form-data encoding algorithm" writes it) or
//! `text/plain` (HTML's "submit as entity body"), written into buffers of
//! the budget given, the window's: a POST's body outlives its page.

use td_alloc::{Budget, BudgetError, BudgetShared, BudgetString, BudgetVec};
use td_html::document::NodeId;
use td_page::controls::{self, Entries, State, Value};
use td_page::tree::Tree;
use td_url::{Reference, Url, MAX_URL};

/// The most bytes a form's POST body holds: a form's fields, not an
/// upload (the fetch service takes 32 MiB, mail's attachments).
pub const MAX_FORM_BODY: usize = 1 << 20;

/// How a POST's entries are written: its submitter's `formenctype`,
/// else its form's `enctype`, in any case; another or none is
/// `Urlencoded` (HTML's invalid value default).
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub enum Enctype {
    Urlencoded,
    Multipart,
    Plain,
}

/// A multipart body's boundary: `td-web-form-` and 16 hex digits of a
/// hash of the entries and a salt, tried again with the next salt while
/// the body holds it anywhere but its delimiters, `BOUNDARY_TRIES`
/// times.
const BOUNDARY_PREFIX: &str = "td-web-form-";
const BOUNDARY: usize = BOUNDARY_PREFIX.len() + 16;
const BOUNDARY_TRIES: u8 = 8;
const MULTIPART: &str = "multipart/form-data; boundary=";
/// The longest content type a body is sent as: a multipart one.
const MAX_MEDIA: usize = MULTIPART.len() + BOUNDARY;

/// A form's POST body, at most `MAX_FORM_BODY` bytes and the bytes of
/// the files it carries, the content type it is sent as, and the origin
/// of the document whose form wrote it, its `origin` header. Its bytes,
/// a password's or a chosen file's perhaps, are zeroed when it is
/// dropped, best effort.
#[derive(PartialEq, Eq)]
pub struct Body {
    bytes: BudgetVec<u8>,
    media: [u8; MAX_MEDIA],
    media_len: usize,
    files: bool,
    origin: BudgetString,
}

impl Body {
    pub fn bytes(&self) -> &[u8] {
        &self.bytes
    }

    /// The serialized origin of the document that sent it.
    pub fn origin(&self) -> &str {
        &self.origin
    }

    /// Whether it carries chosen files' bytes, which history does not
    /// keep (DESIGN.md, "Form controls").
    pub fn holds_files(&self) -> bool {
        self.files
    }

    /// Its `content-type`.
    pub fn content_type(&self) -> &str {
        let media = self.media.get(..self.media_len).unwrap_or_default();
        core::str::from_utf8(media).unwrap_or(FORM)
    }
}

impl core::fmt::Debug for Body {
    fn fmt(&self, f: &mut core::fmt::Formatter<'_>) -> core::fmt::Result {
        write!(
            f,
            "Body({} bytes, {})",
            self.bytes.len(),
            self.content_type()
        )
    }
}

impl Drop for Body {
    fn drop(&mut self) {
        self.bytes.fill(0);
        core::hint::black_box(self.bytes.as_slice());
    }
}

/// The content types a body is sent as but a multipart one.
const FORM: &str = "application/x-www-form-urlencoded";
const PLAIN: &str = "text/plain";

/// Where a form goes.
#[derive(Debug)]
pub enum Submission {
    /// To this reference, by GET, its entries as said.
    Get(Reference, Entries),
    /// To this reference's URL, the fragment its action named after, by
    /// POST, its body the entries in its encoding, in the budget given.
    Post(Reference, BudgetShared<Body>, Entries),
    /// Nowhere: a `dialog` form's method.
    Nowhere,
}

/// Why a form is not sent.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub enum Refusal {
    /// Its action is not an `http` or `https` URL, or is not one at all.
    Action,
    /// Its entries make a URL past `MAX_URL`.
    TooLong,
    /// Its entries make a body past `MAX_FORM_BODY`.
    TooLarge,
    /// Its entries hold every multipart boundary tried.
    Boundary,
    /// No memory for the URL or the body.
    Memory,
}

impl Refusal {
    pub fn says(self) -> &'static str {
        match self {
            Refusal::Action => "the form is not sent: its action is not an http or https address",
            Refusal::TooLong => "the form is not sent: its data makes an address past 2 KiB",
            Refusal::TooLarge => "the form is not sent: its data is past 1 MiB",
            Refusal::Boundary => "the form is not sent: its data holds every boundary tried",
            Refusal::Memory => "the form is not sent: no memory",
        }
    }
}

/// An attribute of `node`'s, an HTML element's.
fn attribute<'a>(tree: &'a Tree, node: NodeId, name: &str) -> Option<&'a str> {
    tree.document().node(node)?.element()?.attribute(name)
}

/// What submitting form `form` by `submitter` does, against `page`, the
/// document's URL, and `base`, its base: the submitter's `formmethod`,
/// `formaction` and `formenctype` before the form's `method`, `action`
/// and `enctype`, an empty or absent action the document's URL. A GET's
/// entries are urlencoded whatever the encoding. `files` is the bytes of
/// the files `state` holds, room a multipart body makes beside
/// `MAX_FORM_BODY`.
pub fn submission(
    tree: &Tree,
    form: NodeId,
    submitter: Option<NodeId>,
    state: &dyn State,
    (page, base): (&Url, &Url),
    (budget, files): (&Budget, usize),
) -> Result<Submission, Refusal> {
    let from = |name: &str, form_name: &str| {
        submitter
            .and_then(|s| attribute(tree, s, name))
            .or_else(|| attribute(tree, form, form_name))
    };
    let method = from("formmethod", "method").unwrap_or("get");
    if method.eq_ignore_ascii_case("dialog") {
        return Ok(Submission::Nowhere);
    }
    let post = method.eq_ignore_ascii_case("post");
    let action = from("formaction", "action").filter(|a| !a.is_empty());
    let (resolved, fragment) = match action {
        None => (None, None),
        Some(action) => match td_url::resolve(base, action) {
            Ok(Reference::Fetch { url, fragment }) => (Some(url), fragment),
            Ok(Reference::Other { .. }) | Err(_) => return Err(Refusal::Action),
        },
    };
    if post {
        let enctype = match from("formenctype", "enctype") {
            Some(e) if e.eq_ignore_ascii_case("multipart/form-data") => Enctype::Multipart,
            Some(e) if e.eq_ignore_ascii_case("text/plain") => Enctype::Plain,
            _ => Enctype::Urlencoded,
        };
        let written = Form {
            tree,
            form,
            submitter,
            state,
        };
        let (body, sent) = body(&written, enctype, budget, files, page.origin())?;
        let body = BudgetShared::new(budget, body).map_err(|_| Refusal::Memory)?;
        let url = match resolved {
            Some(url) => url,
            None => Url::parse(&page.text()).map_err(|_| Refusal::Action)?,
        };
        return Ok(Submission::Post(
            Reference::Fetch { url, fragment },
            body,
            sent,
        ));
    }
    let url = resolved.as_ref().unwrap_or(page);
    let mut text =
        td_alloc::BudgetString::with_capacity(budget, MAX_URL).map_err(|_| Refusal::Memory)?;
    let entries =
        write_get(&mut text, url, tree, form, submitter, state).map_err(|_| Refusal::TooLong)?;
    let url = Url::parse(&text).map_err(|_| Refusal::TooLong)?;
    Ok(Submission::Get(Reference::Fetch { url, fragment }, entries))
}

/// A form to write: its tree, node, submitter and the person's changes.
struct Form<'a> {
    tree: &'a Tree,
    form: NodeId,
    submitter: Option<NodeId>,
    state: &'a dyn State,
}

impl Form<'_> {
    fn entries<E>(&self, sink: &mut controls::EntrySink<'_, E>) -> Result<Entries, E> {
        controls::form_entries(self.tree, self.form, self.submitter, self.state, sink)
    }
}

/// A body written into room made once, never grown, its bytes zeroed
/// when dropped: what it held is copied out at its length first.
struct Out {
    bytes: BudgetVec<u8>,
}

impl Out {
    fn put(&mut self, piece: &[u8]) -> Result<(), BudgetError> {
        let room = self.bytes.capacity().saturating_sub(self.bytes.len());
        if piece.len() > room {
            return Err(BudgetError::Limit);
        }
        self.bytes.try_extend_from_slice(piece)
    }

    fn empty(&mut self) {
        self.bytes.fill(0);
        self.bytes.clear();
    }
}

impl Drop for Out {
    fn drop(&mut self) {
        self.bytes.fill(0);
        core::hint::black_box(self.bytes.as_slice());
    }
}

/// Form `form`'s POST body in `enctype`, with its entries' facts: room
/// for `MAX_FORM_BODY` and, in a multipart body, `files` more, the bytes
/// of the files its state holds.
fn body(
    form: &Form<'_>,
    enctype: Enctype,
    budget: &Budget,
    files: usize,
    origin: &str,
) -> Result<(Body, Entries), Refusal> {
    let files = if enctype == Enctype::Multipart {
        files
    } else {
        0
    };
    let mut out = Out {
        bytes: td_alloc::BudgetVec::with_capacity(budget, MAX_FORM_BODY.saturating_add(files))
            .map_err(|_| Refusal::Memory)?,
    };
    let mut media = [0u8; MAX_MEDIA];
    let mut media_len = 0;
    let mut name = |piece: &str| {
        if let Some(to) = media.get_mut(media_len..media_len + piece.len()) {
            to.copy_from_slice(piece.as_bytes());
            media_len += piece.len();
        }
    };
    let entries = match enctype {
        Enctype::Urlencoded => {
            name(FORM);
            urlencoded(form, &mut |piece| out.put(piece.as_bytes()))
                .map_err(|_| Refusal::TooLarge)?
        }
        Enctype::Plain => {
            name(PLAIN);
            plain(&mut out, form).map_err(|_| Refusal::TooLarge)?
        }
        Enctype::Multipart => {
            let (entries, boundary) = multipart(&mut out, form)?;
            name(MULTIPART);
            name(core::str::from_utf8(&boundary).unwrap_or(""));
            entries
        }
    };
    // Whether a file's bytes are among the parts: a page's files may be
    // another form's.
    let mut holds = false;
    if files > 0 {
        let _ = form.entries(&mut |_, value| {
            if let Value::File(Some(file)) = value {
                holds |= !file.bytes.is_empty();
            }
            Ok::<(), core::convert::Infallible>(())
        });
    }
    // A body holding files' bytes is sent from where it was written and
    // never kept, so never copied; another is kept at its length, the room
    // let go: history holds it.
    let bytes = if holds {
        let empty = td_alloc::BudgetVec::new(budget).map_err(|_| Refusal::Memory)?;
        core::mem::replace(&mut out.bytes, empty)
    } else {
        let mut kept = td_alloc::BudgetVec::with_capacity(budget, out.bytes.len())
            .map_err(|_| Refusal::Memory)?;
        kept.try_extend_from_slice(&out.bytes)
            .map_err(|_| Refusal::Memory)?;
        kept
    };
    drop(out);
    let mut sender =
        td_alloc::BudgetString::with_capacity(budget, origin.len()).map_err(|_| Refusal::Memory)?;
    sender.try_push_str(origin).map_err(|_| Refusal::Memory)?;
    Ok((
        Body {
            bytes,
            media,
            media_len,
            files: holds,
            origin: sender,
        },
        entries,
    ))
}

/// `url` with its query the form's entries, into `text`'s room alone.
fn write_get(
    text: &mut BudgetString,
    url: &Url,
    tree: &Tree,
    form: NodeId,
    submitter: Option<NodeId>,
    state: &dyn State,
) -> Result<Entries, BudgetError> {
    let path = url.path_and_query();
    let path = path.split_once('?').map_or(path, |(path, _)| path);
    text.push_str_within_capacity(url.origin())?;
    text.push_str_within_capacity(path)?;
    text.push_str_within_capacity("?")?;
    let form = Form {
        tree,
        form,
        submitter,
        state,
    };
    urlencoded(&form, &mut |piece| text.push_str_within_capacity(piece))
}

/// A value's scalars as a name-value pair's (HTML's "convert to a list
/// of name-value pairs"): a file its name, its line breaks as CR LF; no
/// file's none.
fn pair_value(
    value: Value<'_>,
    scalars: &mut dyn FnMut(&mut dyn Iterator<Item = char>) -> Result<(), BudgetError>,
) -> Result<(), BudgetError> {
    match value {
        Value::Text(text) => scalars(text),
        Value::File(file) => {
            let mut name = file.map_or("", |f| f.name).chars();
            let mut name = controls::crlf(&mut name);
            scalars(&mut name)
        }
    }
}

/// The form's entries urlencoded (WHATWG URL's
/// `application/x-www-form-urlencoded` serializer), `&` between, each
/// piece to `put`.
fn urlencoded(
    form: &Form<'_>,
    put: &mut dyn FnMut(&str) -> Result<(), BudgetError>,
) -> Result<Entries, BudgetError> {
    let mut first = true;
    form.entries(&mut |name, value| {
        if !first {
            put("&")?;
        }
        first = false;
        component(name, put)?;
        put("=")?;
        pair_value(value, &mut |scalars| component(scalars, put))
    })
}

/// Scalars urlencoded, each through its UTF-8.
fn component(
    scalars: &mut dyn Iterator<Item = char>,
    put: &mut dyn FnMut(&str) -> Result<(), BudgetError>,
) -> Result<(), BudgetError> {
    let mut utf8 = [0u8; 4];
    for c in scalars {
        td_url::form_component(c.encode_utf8(&mut utf8), put)?;
    }
    Ok(())
}

/// Scalars as UTF-8, each into `out`.
fn utf8(out: &mut Out, scalars: &mut dyn Iterator<Item = char>) -> Result<(), BudgetError> {
    let mut utf8 = [0u8; 4];
    for c in scalars {
        out.put(c.encode_utf8(&mut utf8).as_bytes())?;
    }
    Ok(())
}

/// The form's entries as HTML's `text/plain` encoding writes them: each
/// `name=value` and CR LF, nothing escaped.
fn plain(out: &mut Out, form: &Form<'_>) -> Result<Entries, BudgetError> {
    form.entries(&mut |name, value| {
        utf8(out, name)?;
        out.put(b"=")?;
        pair_value(value, &mut |scalars| utf8(out, scalars))?;
        out.put(b"\r\n")
    })
}

/// A multipart body's name or file name as HTML escapes it: LF as
/// `%0A`, CR as `%0D`, `"` as `%22`, nothing else.
fn escaped(out: &mut Out, scalars: &mut dyn Iterator<Item = char>) -> Result<(), BudgetError> {
    let mut utf8 = [0u8; 4];
    for c in scalars {
        out.put(match c {
            '\n' => b"%0A",
            '\r' => b"%0D",
            '"' => b"%22",
            _ => c.encode_utf8(&mut utf8).as_bytes(),
        })?;
    }
    Ok(())
}

/// A file's type as a part sends it: a type and a subtype of HTTP token
/// characters and nothing after (so no parameter, and no line break to
/// smuggle a header through), else `application/octet-stream`, as a file
/// of no type is sent. td-web names a file's type by its extension
/// (`files.rs`), always such a type.
fn part_type(media: &str) -> &str {
    let token = |part: &str| {
        !part.is_empty()
            && part
                .bytes()
                .all(|b| b.is_ascii_alphanumeric() || b"!#$%&'*+-.^_`|~".contains(&b))
    };
    match media.split_once('/') {
        Some((kind, sub)) if token(kind) && token(sub) => media,
        _ => "application/octet-stream",
    }
}

/// The form's entries as `multipart/form-data` parts between `boundary`'s
/// delimiters, with the delimiters written: each part a
/// `Content-Disposition` naming its entry, escaped, a file's its file
/// name and `Content-Type` too, then its value's bytes; a file input of
/// no file a part of an empty file name, typed
/// `application/octet-stream`, and no bytes.
fn write_multipart(
    out: &mut Out,
    form: &Form<'_>,
    boundary: &[u8],
) -> Result<(Entries, usize), BudgetError> {
    let mut parts = 0usize;
    let entries = form.entries(&mut |name, value| {
        parts += 1;
        out.put(b"--")?;
        out.put(boundary)?;
        out.put(b"\r\nContent-Disposition: form-data; name=\"")?;
        escaped(out, name)?;
        out.put(b"\"")?;
        match value {
            Value::Text(text) => {
                out.put(b"\r\n\r\n")?;
                utf8(out, text)?;
            }
            Value::File(file) => {
                out.put(b"; filename=\"")?;
                escaped(out, &mut file.map_or("", |f| f.name).chars())?;
                out.put(b"\"\r\nContent-Type: ")?;
                out.put(part_type(file.map_or("", |f| f.media)).as_bytes())?;
                out.put(b"\r\n\r\n")?;
                out.put(file.map_or(&[], |f| f.bytes))?;
            }
        }
        out.put(b"\r\n")
    })?;
    out.put(b"--")?;
    out.put(boundary)?;
    out.put(b"--\r\n")?;
    Ok((entries, parts + 1))
}

/// FNV-1a, 64 bits, of `bytes` from `hash`.
fn fnv(hash: u64, bytes: &[u8]) -> u64 {
    bytes.iter().fold(hash, |hash, &b| {
        (hash ^ u64::from(b)).wrapping_mul(0x0000_0100_0000_01b3)
    })
}
const FNV_BASIS: u64 = 0xcbf2_9ce4_8422_2325;

/// A hash of the form's entries, every name and value and each file's
/// name, type and bytes, for its boundary.
fn entries_hash(form: &Form<'_>) -> u64 {
    let mut hash = FNV_BASIS;
    let scalars = |hash: &mut u64, scalars: &mut dyn Iterator<Item = char>| {
        let mut utf8 = [0u8; 4];
        for c in scalars {
            *hash = fnv(*hash, c.encode_utf8(&mut utf8).as_bytes());
        }
    };
    let _ = form.entries(&mut |name, value| {
        scalars(&mut hash, name);
        hash = fnv(hash, &[0xff]);
        match value {
            Value::Text(text) => scalars(&mut hash, text),
            Value::File(file) => {
                hash = fnv(hash, &[0xfe]);
                if let Some(file) = file {
                    for piece in [file.name.as_bytes(), file.media.as_bytes(), file.bytes] {
                        hash = fnv(fnv(hash, piece), &[0xfe]);
                    }
                }
            }
        }
        hash = fnv(hash, &[0xff]);
        Ok::<(), core::convert::Infallible>(())
    });
    hash
}

/// The form's entries as a `multipart/form-data` body into `out`, and
/// the boundary it is delimited by: one its parts do not hold, found by
/// counting the boundary's every occurrence in the body written with it
/// (a boundary holds no line break, so one in a part or a head is never
/// one of a delimiter's).
fn multipart(out: &mut Out, form: &Form<'_>) -> Result<(Entries, [u8; BOUNDARY]), Refusal> {
    multipart_from(out, form, entries_hash(form))
}

/// The boundary `salt` makes of `seed`, a hash of the entries.
fn boundary(seed: u64, salt: u8) -> [u8; BOUNDARY] {
    let mut boundary = [0u8; BOUNDARY];
    let hash = fnv(fnv(FNV_BASIS, &seed.to_le_bytes()), &[salt]);
    for (at, byte) in boundary.iter_mut().enumerate() {
        *byte = match BOUNDARY_PREFIX.as_bytes().get(at) {
            Some(&b) => b,
            None => {
                let shift = 4 * (BOUNDARY - 1 - at);
                b"0123456789abcdef"
                    .get(((hash >> shift) & 0xf) as usize)
                    .copied()
                    .unwrap_or(b'0')
            }
        };
    }
    boundary
}

/// `multipart` from the boundaries `seed` makes.
fn multipart_from(
    out: &mut Out,
    form: &Form<'_>,
    seed: u64,
) -> Result<(Entries, [u8; BOUNDARY]), Refusal> {
    for salt in 0..BOUNDARY_TRIES {
        let boundary = boundary(seed, salt);
        out.empty();
        let (entries, delimiters) =
            write_multipart(out, form, &boundary).map_err(|_| Refusal::TooLarge)?;
        let held = out
            .bytes
            .windows(BOUNDARY)
            .filter(|window| *window == boundary)
            .count();
        if held == delimiters {
            return Ok((entries, boundary));
        }
    }
    Err(Refusal::Boundary)
}

/// Whether `url`'s host is this machine's: `localhost` itself,
/// a loopback IPv4 address or `::1`, to which a password sent
/// unencrypted is not
/// asked about.
pub fn local(url: &Url) -> bool {
    let host = url
        .destination
        .host
        .trim_start_matches('[')
        .trim_end_matches(']');
    // A loopback IPv4 address, written as one: four octets, the first
    // 127; a DNS name whose first label is `127` is not.
    let octet = |o: &str| {
        !o.is_empty()
            && o.len() <= 3
            && o.bytes().all(|b| b.is_ascii_digit())
            && o.parse::<u16>().is_ok_and(|n| n <= 255)
    };
    let (mut count, mut all) = (0usize, true);
    for o in host.split('.') {
        count += 1;
        all &= octet(o);
    }
    let loopback_v4 = count == 4 && all && host.split('.').next() == Some("127");
    // `localhost` alone: td's hosts file maps it, not names under it,
    // which the network's resolver may answer.
    host.eq_ignore_ascii_case("localhost") || loopback_v4 || host == "::1"
}

#[cfg(test)]
#[allow(clippy::unwrap_used, clippy::indexing_slicing, clippy::panic)]
mod tests {
    use super::*;
    use td_page::controls::{ChosenFile, Unchanged};

    fn tree(html: &str, budget: &Budget) -> Tree {
        Tree::parse(html, td_page::tree::Source::Markup, budget).unwrap()
    }

    /// A POST's body as text, its bytes' every boundary written `B`, and
    /// its content type so too.
    fn posted(html: &str, submitter: Option<&str>) -> (String, String) {
        match sent(html, submitter).unwrap() {
            Submission::Post(_, body, _) => {
                let media = body.content_type();
                let boundary = media
                    .strip_prefix(MULTIPART)
                    .map(str::to_string)
                    .unwrap_or_else(|| "\u{0}".into());
                let text = String::from_utf8_lossy(body.bytes()).replace(&boundary, "B");
                (text, media.replace(&boundary, "B"))
            }
            other => panic!("{other:?}"),
        }
    }

    /// A POST's body in its form's encoding, the submitter's
    /// `formenctype` before the form's `enctype`, in any case, another
    /// or none urlencoded: `multipart/form-data` as HTML writes it (a
    /// name's LF, CR and `"` escaped and nothing else, its line breaks
    /// CR LF first, as every name's; a file input of no file a part of an
    /// empty file name, typed `application/octet-stream`), `text/plain`
    /// as `name=value` lines, nothing escaped, and urlencoded; a file
    /// input of no file an empty value in each; a GET urlencoded whatever
    /// the encoding.
    #[test]
    fn a_post_is_written_in_its_forms_encoding() {
        let form = |enctype: &str| {
            format!(
                "<form id=f method=post enctype='{enctype}'><input name='a\"b' value='x'>\
                 <input type=hidden name='c&#10;d&#13;e' value=y>\
                 <input type=file name=up><textarea name=t>l1\nl2</textarea>\
                 <input type=submit id=s formenctype=text/plain></form>"
            )
        };
        let (body, media) = posted(&form("MULTIPART/form-data"), None);
        assert_eq!(media, "multipart/form-data; boundary=B");
        assert_eq!(
            body,
            "--B\r\nContent-Disposition: form-data; name=\"a%22b\"\r\n\r\nx\r\n\
             --B\r\nContent-Disposition: form-data; name=\"c%0D%0Ad%0D%0Ae\"\r\n\r\ny\r\n\
             --B\r\nContent-Disposition: form-data; name=\"up\"; filename=\"\"\r\n\
             Content-Type: application/octet-stream\r\n\r\n\r\n\
             --B\r\nContent-Disposition: form-data; name=\"t\"\r\n\r\nl1\r\nl2\r\n\
             --B--\r\n"
        );
        let (body, media) = posted(&form("multipart/form-data"), Some("s"));
        assert_eq!(media, "text/plain");
        assert_eq!(body, "a\"b=x\r\nc\r\nd\r\ne=y\r\nup=\r\nt=l1\r\nl2\r\n");
        for enctype in ["", "application/x-www-form-urlencoded", "text/html"] {
            let (body, media) = posted(&form(enctype), None);
            assert_eq!(media, "application/x-www-form-urlencoded", "{enctype:?}");
            assert_eq!(body, "a%22b=x&c%0D%0Ad%0D%0Ae=y&up=&t=l1%0D%0Al2");
        }
        let get = form("multipart/form-data").replace("method=post", "method=get");
        match sent(&get, None).unwrap() {
            Submission::Get(Reference::Fetch { url, .. }, _) => assert_eq!(
                url.text(),
                "https://example.org/dir/page?a%22b=x&c%0D%0Ad%0D%0Ae=y&up=&t=l1%0D%0Al2"
            ),
            other => panic!("{other:?}"),
        }
    }

    /// A multipart body's boundary is one no part holds: a value holding
    /// the first one tried is delimited by the next, which the body holds
    /// only as its delimiters; a form holding every one tried is refused;
    /// the boundary follows the entries.
    #[test]
    fn a_multipart_boundary_is_one_no_part_holds() {
        let budget = Budget::new(1 << 22).unwrap();
        let first = boundary(7, 0);
        let first = core::str::from_utf8(&first).unwrap();
        let write = |value: &str| {
            let html =
                format!("<form id=f><input name=a value='{value}'><input name=b value=c></form>");
            let tree = tree(&html, &budget);
            let form = Form {
                tree: &tree,
                form: by_id(&tree, "f"),
                submitter: None,
                state: &Unchanged,
            };
            let mut out = Out {
                bytes: BudgetVec::with_capacity(&budget, MAX_FORM_BODY).unwrap(),
            };
            multipart_from(&mut out, &form, 7).map(|(_, used)| {
                (
                    String::from_utf8(used.to_vec()).unwrap(),
                    out.bytes.to_vec(),
                )
            })
        };
        let (used, _) = write("plain").unwrap();
        assert_eq!(used, first, "the first tried, held nowhere");
        assert!(used.starts_with("td-web-form-") && used.len() == 28);
        let (used, body) = write(&format!("x{first}y")).unwrap();
        assert_ne!(used, first);
        let held = body
            .windows(used.len())
            .filter(|w| *w == used.as_bytes())
            .count();
        assert_eq!(held, 3, "two parts' delimiters and the close");
        let every: String = (0..BOUNDARY_TRIES)
            .map(|salt| String::from_utf8(boundary(7, salt).to_vec()).unwrap())
            .collect();
        assert_eq!(write(&every).err(), Some(Refusal::Boundary));
        // The entries' hash: a value changes it, the same entries do not.
        let media = |value: &str| {
            let html = format!(
                "<form id=f method=post enctype=multipart/form-data>\
                 <input name=a value='{value}'></form>"
            );
            match sent(&html, None).unwrap() {
                Submission::Post(_, body, _) => body.content_type().to_string(),
                other => panic!("{other:?}"),
            }
        };
        assert_ne!(media("one"), media("two"));
        assert_eq!(media("one"), media("one"));
    }

    /// A body past `MAX_FORM_BODY` is refused in every encoding.
    #[test]
    fn a_body_past_its_bound_is_refused_in_every_encoding() {
        let long = "x".repeat(MAX_FORM_BODY);
        for enctype in ["multipart/form-data", "text/plain", ""] {
            let html = format!(
                "<form id=f method=post enctype='{enctype}'><textarea name=a>{long}</textarea></form>"
            );
            assert_eq!(
                sent(&html, None).err(),
                Some(Refusal::TooLarge),
                "{enctype:?}"
            );
        }
    }

    fn by_id(tree: &Tree, id: &str) -> NodeId {
        tree.document()
            .nodes()
            .find(|(_, n)| n.element().and_then(|e| e.attribute("id")) == Some(id))
            .map(|(node, _)| node)
            .unwrap()
    }

    fn sent(html: &str, submitter: Option<&str>) -> Result<Submission, Refusal> {
        sent_with(html, submitter, &[])
    }

    /// Files a caller holds for the file input whose id is `up`.
    #[derive(Debug)]
    struct Held<'a> {
        node: NodeId,
        files: &'a [ChosenFile<'a>],
    }
    impl State for Held<'_> {
        fn file(&self, node: NodeId, index: usize) -> Option<ChosenFile<'_>> {
            self.files.get(index).copied().filter(|_| node == self.node)
        }
    }

    /// Form `f` of `html` submitted by `submitter`, the input `up`
    /// holding `files`, their bytes the room a multipart body is given.
    fn sent_with(
        html: &str,
        submitter: Option<&str>,
        files: &[ChosenFile<'_>],
    ) -> Result<Submission, Refusal> {
        let budget = Budget::new(1 << 23).unwrap();
        let tree = tree(html, &budget);
        let page = Url::parse("https://example.org/dir/page?old=1").unwrap();
        let base = Url::parse("https://example.org/base/").unwrap();
        let submitter = submitter.map(|id| by_id(&tree, id));
        let node = tree
            .document()
            .nodes()
            .find(|(_, n)| n.element().and_then(|e| e.attribute("id")) == Some("up"))
            .map_or(tree.document().root(), |(node, _)| node);
        let held = files.iter().map(|f| f.bytes.len()).sum();
        submission(
            &tree,
            by_id(&tree, "f"),
            submitter,
            &Held { node, files },
            (&page, &base),
            (&budget, held),
        )
    }

    const REPORT: ChosenFile<'static> = ChosenFile {
        name: "r\"e\nport.txt",
        media: "text/plain",
        bytes: b"one\r\ntwo",
    };
    const RAW: ChosenFile<'static> = ChosenFile {
        name: "raw\r.bin",
        media: "text/plain\r\nx-injected: 1",
        bytes: &[0, 0xff, b'\n'],
    };

    /// A file input's files in each encoding: in multipart each its part,
    /// its name's LF, CR and `"` escaped, its type when a clean type and
    /// subtype else `application/octet-stream`, its bytes as chosen; the
    /// body marked as holding files, past `MAX_FORM_BODY` by its files'
    /// room alone; in text/plain, urlencoded and a GET each file its name,
    /// its line breaks CR LF; and a file's bytes change the boundary.
    #[test]
    fn a_file_inputs_files_go_in_each_encoding() {
        let form = |enctype: &str| {
            format!(
                "<form id=f method=post enctype='{enctype}'>\
                 <input type=file name=up id=up multiple><input name=t value=v></form>"
            )
        };
        let post =
            |html: &str, files: &[ChosenFile<'_>]| match sent_with(html, None, files).unwrap() {
                Submission::Post(_, body, _) => {
                    let media = body.content_type().to_string();
                    let boundary = media
                        .strip_prefix(MULTIPART)
                        .map(str::to_string)
                        .unwrap_or_else(|| "\u{0}".into());
                    (
                        String::from_utf8_lossy(body.bytes()).replace(&boundary, "B"),
                        body.holds_files(),
                        media,
                    )
                }
                other => panic!("{other:?}"),
            };
        let (body, holds, _) = post(&form("multipart/form-data"), &[REPORT, RAW]);
        assert_eq!(
            body,
            "--B\r\nContent-Disposition: form-data; name=\"up\"; filename=\"r%22e%0Aport.txt\"\r\n\
             Content-Type: text/plain\r\n\r\none\r\ntwo\r\n\
             --B\r\nContent-Disposition: form-data; name=\"up\"; filename=\"raw%0D.bin\"\r\n\
             Content-Type: application/octet-stream\r\n\r\n\u{0}\u{fffd}\n\r\n\
             --B\r\nContent-Disposition: form-data; name=\"t\"\r\n\r\nv\r\n--B--\r\n"
        );
        assert!(holds);
        let (_, holds, _) = post(&form("multipart/form-data"), &[]);
        assert!(!holds, "no file, no bytes held");
        let (body, holds, _) = post(&form("text/plain"), &[REPORT, RAW]);
        assert_eq!(body, "up=r\"e\r\nport.txt\r\nup=raw\r\n.bin\r\nt=v\r\n");
        assert!(!holds, "names only");
        let (body, _, _) = post(&form(""), &[REPORT]);
        assert_eq!(body, "up=r%22e%0D%0Aport.txt&t=v");
        // Past `MAX_FORM_BODY` by the files' bytes, and only multipart.
        let big = vec![b'x'; MAX_FORM_BODY];
        let file = ChosenFile {
            bytes: &big,
            ..REPORT
        };
        assert!(sent_with(&form("multipart/form-data"), None, &[file]).is_ok());
        let media = |file| post(&form("multipart/form-data"), &[file]).2;
        let other = ChosenFile {
            bytes: b"one\r\nthree",
            ..REPORT
        };
        assert_ne!(media(REPORT), media(other));
    }

    fn get(html: &str, submitter: Option<&str>) -> (String, Option<String>) {
        match sent(html, submitter).unwrap() {
            Submission::Get(Reference::Fetch { url, fragment }, _) => (url.text(), fragment),
            other => panic!("{other:?}"),
        }
    }

    /// The action: none or empty the page's URL, its old query replaced
    /// (only empty: blank is a reference resolved against the base);
    /// written, resolved against the base, its fragment kept; the
    /// submitter's `formaction` and `formmethod` before the form's.
    #[test]
    fn a_get_goes_to_its_action_its_query_the_entries() {
        let field = "<input name=q value='a b'>";
        assert_eq!(
            get(&format!("<form id=f>{field}</form>"), None).0,
            "https://example.org/dir/page?q=a+b"
        );
        assert_eq!(
            get(&format!("<form id=f action=' '>{field}</form>"), None).0,
            "https://example.org/base/?q=a+b"
        );
        assert_eq!(
            get(
                &format!("<form id=f action='s?x=1#top'>{field}</form>"),
                None
            ),
            (
                "https://example.org/base/s?q=a+b".into(),
                Some("top".into())
            )
        );
        let with = format!(
            "<form id=f action=/a method=post>{field}\
             <input type=submit id=s formaction=/b formmethod=get></form>"
        );
        assert_eq!(get(&with, Some("s")).0, "https://example.org/b?q=a+b");
        // A POST: to the action whole, its query kept, its body the
        // entries; past `MAX_FORM_BODY`, refused.
        let posted =
            "<form id=f method=post action='/p?x=1#here'><input name=q value='a b'></form>";
        match sent(posted, None).unwrap() {
            Submission::Post(Reference::Fetch { url, fragment }, body, _) => {
                assert_eq!(url.text(), "https://example.org/p?x=1");
                assert_eq!(fragment.as_deref(), Some("here"));
                assert_eq!(body.bytes(), b"q=a+b");
                assert_eq!(body.content_type(), "application/x-www-form-urlencoded");
            }
            other => panic!("{other:?}"),
        }
        assert!(matches!(sent(&with, None), Ok(Submission::Post(..))));
        let big = format!(
            "<form id=f method=post><textarea name=q>{}</textarea></form>",
            "x".repeat(MAX_FORM_BODY)
        );
        assert_eq!(sent(&big, None).err(), Some(Refusal::TooLarge));
        assert!(matches!(
            sent("<form id=f method=dialog></form>", None),
            Ok(Submission::Nowhere)
        ));
        assert_eq!(
            sent("<form id=f action='javascript:alert(1)'></form>", None).err(),
            Some(Refusal::Action)
        );
        let long = format!(
            "<form id=f><input name=q value='{}'></form>",
            "x".repeat(MAX_URL)
        );
        assert_eq!(sent(&long, None).err(), Some(Refusal::TooLong));
    }

    #[test]
    fn this_machines_hosts_are_local() {
        for (url, is) in [
            ("http://localhost/", true),
            ("http://LocalHost:8080/", true),
            ("http://app.localhost/", false),
            ("http://127.evil.example/", false),
            ("http://127.0.0.1.nip.io/", false),
            ("http://127.1.2.3/", true),
            ("http://127.0.0.1/", true),
            ("http://[::1]/", true),
            ("http://example.org/", false),
            ("http://notlocalhost/", false),
            ("http://10.0.0.1/", false),
        ] {
            assert_eq!(local(&Url::parse(url).unwrap()), is, "{url}");
        }
    }
}
