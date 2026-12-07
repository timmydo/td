//! A form's submission (DESIGN.md §10, "Form controls"; §11, "Forms"):
//! the method and action its submitter or it names, and, for a GET, the
//! action's URL with its query the form's entries urlencoded in UTF-8
//! (HTML §4.10.21.3, "mutate action URL"), and for a POST its body the
//! same entries (HTML's "submit as entity body"), written into buffers of
//! the budget given, the window's: a POST's body outlives its page.

use td_alloc::{Budget, BudgetError, BudgetShared, BudgetString};
use td_html::document::NodeId;
use td_page::controls::{self, Entries, State};
use td_page::tree::Tree;
use td_url::{Reference, Url, MAX_URL};

/// The most bytes a form's POST body holds: a form's fields, not an
/// upload (the fetch service takes 32 MiB, mail's attachments).
pub const MAX_FORM_BODY: usize = 1 << 20;

/// Where a form goes.
#[derive(Debug)]
pub enum Submission {
    /// To this reference, by GET, its entries as said.
    Get(Reference, Entries),
    /// To this reference's URL, the fragment its action named after, by
    /// POST, its
    /// body the entries urlencoded, in the budget given.
    Post(Reference, BudgetShared<BudgetString>, Entries),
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
    /// No memory for the URL or the body.
    Memory,
}

impl Refusal {
    pub fn says(self) -> &'static str {
        match self {
            Refusal::Action => "the form is not sent: its action is not an http or https address",
            Refusal::TooLong => "the form is not sent: its data makes an address past 2 KiB",
            Refusal::TooLarge => "the form is not sent: its data is past 1 MiB",
            Refusal::Memory => "the form is not sent: no memory",
        }
    }
}

/// An attribute of `node`'s, an HTML element's.
fn attribute<'a>(tree: &'a Tree, node: NodeId, name: &str) -> Option<&'a str> {
    tree.document().node(node)?.element()?.attribute(name)
}

/// What submitting form `form` by `submitter` does, against `page`, the
/// document's URL, and `base`, its base: the submitter's `formmethod`
/// and `formaction` before the form's `method` and `action`, an empty or
/// absent action the document's URL.
pub fn submission(
    tree: &Tree,
    form: NodeId,
    submitter: Option<NodeId>,
    state: &dyn State,
    (page, base): (&Url, &Url),
    budget: &Budget,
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
        // Written into room of the bound, then kept as a copy of its
        // length, the room let go first: history holds it.
        let mut scratch = td_alloc::BudgetString::with_capacity(budget, MAX_FORM_BODY)
            .map_err(|_| Refusal::Memory)?;
        let entries = write_entries(&mut scratch, tree, form, submitter, state)
            .map_err(|_| Refusal::TooLarge)?;
        let kept = BudgetString::copy(budget, &scratch).map_err(|_| Refusal::Memory)?;
        drop(scratch);
        let body = BudgetShared::new(budget, kept).map_err(|_| Refusal::Memory)?;
        let url = match resolved {
            Some(url) => url,
            None => Url::parse(&page.text()).map_err(|_| Refusal::Action)?,
        };
        return Ok(Submission::Post(
            Reference::Fetch { url, fragment },
            body,
            entries,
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
    write_entries(text, tree, form, submitter, state)
}

/// The form's entries urlencoded, `&` between, into `text`'s room alone.
fn write_entries(
    text: &mut BudgetString,
    tree: &Tree,
    form: NodeId,
    submitter: Option<NodeId>,
    state: &dyn State,
) -> Result<Entries, BudgetError> {
    let mut first = true;
    let mut put = |piece: &str| text.push_str_within_capacity(piece);
    let mut encoded = |name: &mut dyn Iterator<Item = char>,
                       value: &mut dyn Iterator<Item = char>|
     -> Result<(), BudgetError> {
        if !first {
            put("&")?;
        }
        first = false;
        component(name, &mut put)?;
        put("=")?;
        component(value, &mut put)
    };
    controls::form_entries(tree, form, submitter, state, &mut encoded)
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
    use td_page::controls::Unchanged;

    fn tree(html: &str, budget: &Budget) -> Tree {
        Tree::parse(html, td_page::tree::Source::Markup, budget).unwrap()
    }

    fn by_id(tree: &Tree, id: &str) -> NodeId {
        tree.document()
            .nodes()
            .find(|(_, n)| n.element().and_then(|e| e.attribute("id")) == Some(id))
            .map(|(node, _)| node)
            .unwrap()
    }

    fn sent(html: &str, submitter: Option<&str>) -> Result<Submission, Refusal> {
        let budget = Budget::new(1 << 22).unwrap();
        let tree = tree(html, &budget);
        let page = Url::parse("https://example.org/dir/page?old=1").unwrap();
        let base = Url::parse("https://example.org/base/").unwrap();
        let submitter = submitter.map(|id| by_id(&tree, id));
        submission(
            &tree,
            by_id(&tree, "f"),
            submitter,
            &Unchanged,
            (&page, &base),
            &budget,
        )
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
                assert_eq!(&**body, "q=a+b");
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
