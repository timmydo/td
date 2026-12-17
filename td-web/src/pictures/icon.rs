//! An explicitly linked tab icon shares the page's picture lanes. It
//! never enters the layout's set of background pictures.
use super::*;
use td_html::document::Namespace;
use td_ui::chrome::TAB_ICON;

const TYPES: &[&str] = &["image/png", "image/jpeg", "image/gif", "image/webp"];
const LIMITS: td_picture::Limits = td_picture::Limits {
    body: 64 << 10,
    work: 4 << 20,
};
pub(super) const REQUEST: Ask = Ask {
    accept: "image/png,image/jpeg,image/gif,image/webp",
    limit: LIMITS.body,
    ..PICTURE
};

fn candidates(tree: &Tree) -> Option<impl Iterator<Item = &str>> {
    let doc = tree.document();
    let element = |parent, name: &str| {
        doc.children(parent).take(128).find_map(|(id, node)| {
            let e = node.element()?;
            (e.namespace == Namespace::Html && e.name.as_str() == name).then_some(id)
        })
    };
    let head = element(element(doc.root(), "html")?, "head")?;
    let candidates = doc.children(head).take(128).filter_map(|(_, node)| {
        let e = node.element()?;
        if e.namespace != Namespace::Html || e.name.as_str() != "link" {
            return None;
        }
        let rel = e.attribute("rel")?;
        if rel.len() > 128
            || !rel
                .split_ascii_whitespace()
                .any(|s| s.eq_ignore_ascii_case("icon"))
        {
            return None;
        }
        let mime = e.attribute("type").unwrap_or("").trim();
        if (!mime.is_empty() && !TYPES.iter().any(|s| mime.eq_ignore_ascii_case(s)))
            || e.attribute("media").is_some()
            || e.attribute("integrity").is_some()
            || e.attribute("crossorigin")
                .is_some_and(|s| !s.is_empty() && !s.eq_ignore_ascii_case("anonymous"))
        {
            return None;
        }
        let href = e.attribute("href")?.trim();
        (!href.is_empty() && href.len() <= 2048).then_some(href)
    });
    Some(candidates.take(8))
}

/// Tree::same_images already compares the document base.
pub(crate) fn same_sources(before: &Tree, after: &Tree) -> bool {
    candidates(before)
        .into_iter()
        .flatten()
        .eq(candidates(after).into_iter().flatten())
}

pub(super) fn find(tree: &Tree, page: &Url) -> Option<Url> {
    if !page.https {
        return None;
    }
    let mut candidates = candidates(tree)?.peekable();
    candidates.peek()?;
    let base = match tree.base() {
        Some(href) => match td_url::resolve(page, href).ok()? {
            Reference::Fetch { url, .. } => Some(url),
            Reference::Other { .. } => return None,
        },
        None => None,
    };
    candidates.find_map(|href| {
        let Reference::Fetch { url, .. } =
            td_url::resolve(base.as_ref().unwrap_or(page), href).ok()?
        else {
            return None;
        };
        (url.origin() == page.origin()).then_some(url)
    })
}

pub(super) fn accepts(loaded: &Loaded) -> bool {
    loaded.reply.body.len() as u64 <= LIMITS.body && subresource::complete(loaded, TYPES)
}

/// On the render thread. Only the 16-by-16 fit survives decoding.
pub(super) fn decode(loaded: &Loaded, term: &Budget) -> Result<Inline, Why> {
    let reply = &loaded.reply;
    let mime = reply
        .header("content-type")
        .and_then(|v| v.split(';').next())
        .ok_or(Why::Failed)?;
    let format = TYPES
        .iter()
        .find(|s| mime.trim().eq_ignore_ascii_case(s))
        .and_then(|s| Format::from_mime(s))
        .ok_or(Why::Failed)?;
    let body = &reply.body;
    let plan = td_picture::plan(term, format, body, LIMITS).map_err(|_| Why::Failed)?;
    let (w, h) = plan.dimensions();
    if w != h || w > 256 {
        return Err(Why::Size);
    }
    let (original, _) =
        td_picture::decode_inline(format, body, term, LIMITS).map_err(|_| Why::Failed)?;
    let cost = original
        .fit_exact_cost(TAB_ICON, TAB_ICON)
        .ok_or(Why::Size)?;
    let charge = term
        .charge(TAB_ICON * TAB_ICON * 4)
        .map_err(|_| Why::Room)?;
    let _scratch = term.charge(cost.scratch).map_err(|_| Why::Room)?;
    let fit = original
        .fit_exact(term, TAB_ICON, TAB_ICON)
        .ok_or(Why::Room)?;
    let held = fit.bgra.capacity();
    let fit = td_alloc::Resident::new(fit, charge, held).map_err(|_| Why::Room)?;
    Ok(Inline::new(fit, (TAB_ICON, TAB_ICON), None))
}
