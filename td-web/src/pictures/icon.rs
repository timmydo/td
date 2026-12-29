//! An explicitly linked tab icon shares the page's picture lanes. It
//! never enters the layout's set of background pictures.
use super::*;
use td_alloc::Resident;
use td_html::document::Namespace;
use td_ui::chrome::TAB_ICON;
use td_ui::picture::Fitted;

const TYPES: &[&str] = &[
    "image/png",
    "image/jpeg",
    "image/gif",
    "image/webp",
    "image/x-icon",
    "image/vnd.microsoft.icon",
];
const LIMITS: td_picture::Limits = td_picture::Limits {
    body: 64 << 10,
    work: 4 << 20,
};
pub(super) const REQUEST: Ask = Ask {
    accept: "image/png,image/jpeg,image/gif,image/webp,image/x-icon,image/vnd.microsoft.icon",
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
        let href = e.attribute("href")?.trim_matches(|c: char| c <= ' ');
        (!href.is_empty() && href.len() <= crate::address::MAX_URL).then_some(href)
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

/// `asked` gives the address asked for a named one instead.
pub(super) fn find(
    tree: &Tree,
    page: &Url,
    memory: &Budget,
    asked: impl Fn(Url) -> Url,
) -> Option<crate::address::Held<Url>> {
    if !page.https {
        return None;
    }
    let mut candidates = candidates(tree)?.peekable();
    candidates.peek()?;
    let mut scratch = td_alloc::Scratch::new(memory).ok()?;
    let base = tree.base(page, &mut scratch).ok()?;
    for href in candidates {
        let resolved = match crate::address::resolve(memory, &base, href) {
            Ok(resolved) => resolved,
            Err(td_url::AddressError::Storage) => return None,
            Err(_) => continue,
        };
        let (Reference::Fetch { url, .. }, room) = resolved.into_charged() else {
            continue;
        };
        let url = crate::address::Held::redirect(memory, asked(url), None, room).ok()?;
        if url.origin() == page.origin() && fetch::check_address(&url, None).is_ok() {
            return Some(url);
        }
    }
    None
}

pub(super) fn accepts(loaded: &Loaded) -> bool {
    loaded.reply.body.len() as u64 <= LIMITS.body && subresource::complete(loaded, TYPES)
}

/// On the render thread. Only the 16-by-16 fit survives decoding.
pub(super) fn decode(reply: &fetch::Reply, term: &Budget) -> Result<Inline, Why> {
    let mime = reply
        .header("content-type")
        .and_then(|v| v.split(';').next())
        .ok_or(Why::Failed)?;
    let mime = TYPES
        .iter()
        .copied()
        .find(|s| mime.trim().eq_ignore_ascii_case(s))
        .ok_or(Why::Failed)?;
    let original = match mime {
        "image/x-icon" | "image/vnd.microsoft.icon" => ico(&reply.body, term)?,
        _ => raster(
            Format::from_mime(mime).ok_or(Why::Failed)?,
            &reply.body,
            term,
            None,
        )?,
    };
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

fn raster(
    format: Format,
    body: &[u8],
    term: &Budget,
    side: Option<usize>,
) -> Result<Resident<Fitted>, Why> {
    let plan = td_picture::plan(term, format, body, LIMITS).map_err(|_| Why::Failed)?;
    let (w, h) = plan.dimensions();
    if w != h || w > 256 || side.is_some_and(|size| size != w) {
        return Err(Why::Size);
    }
    td_picture::decode_inline(format, body, term, LIMITS)
        .map(|(fit, _)| fit)
        .map_err(|_| Why::Failed)
}

// ICO's directory is bounded by the admitted body. Inspect its headers
// once and decode just one image, preferring a native fit to resampling.
fn ico(body: &[u8], term: &Budget) -> Result<Resident<Fitted>, Why> {
    let [0, 0, 1, 0, lo, hi, ..] = body else {
        return Err(Why::Failed);
    };
    let end = 6 + 16 * usize::from(u16::from_le_bytes([*lo, *hi]));
    let entries = body.get(6..end).ok_or(Why::Failed)?;
    let (side, _, bytes) = entries
        .as_chunks::<16>()
        .0
        .iter()
        .filter_map(|entry| {
            // Older writers can leave the entry's reserved byte set.
            let [w, h, _, _, _, _, a, b, rest @ ..] = entry;
            if w != h {
                return None;
            }
            let side = if *w == 0 { 256 } else { usize::from(*w) };
            let size = word(rest, 0)?;
            let start = word(rest, 4)?;
            if start < end {
                return None;
            }
            let data = body.get(start..start.checked_add(size)?)?;
            if !data.starts_with(b"\x89PNG\r\n\x1a\n") && word(data, 0)? != 40 {
                return None;
            }
            Some((side, u16::from_le_bytes([*a, *b]), data))
        })
        .min_by_key(|(side, depth, _)| {
            (
                *side < TAB_ICON,
                side.abs_diff(TAB_ICON),
                std::cmp::Reverse(*depth),
            )
        })
        .ok_or(Why::Failed)?;
    if bytes.starts_with(b"\x89PNG\r\n\x1a\n") {
        raster(Format::Png, bytes, term, Some(side))
    } else {
        dib(bytes, side, term)
    }
}

fn word(bytes: &[u8], offset: usize) -> Option<usize> {
    let raw = bytes.get(offset..)?.first_chunk::<4>()?;
    Some(u32::from_le_bytes(*raw) as usize)
}

// A BITMAPINFOHEADER followed by optional BGR palette, bottom-up
// colour rows and the one-bit AND mask. Both planes are DWORD padded.
fn dib(bytes: &[u8], side: usize, term: &Budget) -> Result<Resident<Fitted>, Why> {
    let [1, 0, depth, 0] = bytes.get(12..16).ok_or(Why::Failed)? else {
        return Err(Why::Failed);
    };
    if word(bytes, 4) != Some(side)
        || word(bytes, 8) != Some(2 * side)
        || word(bytes, 16) != Some(0)
        || !matches!(depth, 1 | 4 | 8 | 24 | 32)
    {
        return Err(Why::Failed);
    }
    let bits = usize::from(*depth);
    let max_colors = if bits <= 8 { 1 << bits } else { 0 };
    let colors = match word(bytes, 32).ok_or(Why::Failed)? {
        0 => max_colors,
        used if used <= max_colors => used,
        _ => return Err(Why::Failed),
    };
    let start = 40 + 4 * colors;
    let palette = bytes.get(40..start).ok_or(Why::Failed)?;
    let stride = (side * bits).div_ceil(32) * 4;
    let mask_stride = side.div_ceil(32) * 4;
    let end = start + side * stride;
    let pixels = bytes.get(start..end).ok_or(Why::Failed)?;
    // Legacy 32-bit images reserve the fourth byte, leaving it zero.
    let alpha = bits == 32 && pixels.as_chunks::<4>().0.iter().any(|[_, _, _, a]| *a != 0);
    let mask = bytes.get(end..end + mask_stride * side);
    if !alpha && mask.is_none() {
        return Err(Why::Failed);
    }
    // Directory dimensions are a single byte each (zero means 256).
    let charge = term.charge(side * side * 4).map_err(|_| Why::Room)?;
    let mut image = Fitted::transparent(term, side, side).ok_or(Why::Room)?;
    for (i, out) in image.bgra.as_chunks_mut::<4>().0.iter_mut().enumerate() {
        let x = i % side;
        let y = side - 1 - i / side;
        let at = y * stride + x * bits / 8;
        let byte = |p: usize| pixels.get(p).copied().ok_or(Why::Failed);
        if !alpha {
            let m = mask
                .and_then(|m| m.get(y * mask_stride + x / 8))
                .ok_or(Why::Failed)?;
            if m & (0x80 >> (x % 8)) != 0 {
                continue;
            }
        }
        let a = if alpha { byte(at + 3)? } else { 255 };
        let color = if bits <= 8 {
            let index = (usize::from(byte(at)?) >> (8 - bits - x * bits % 8)) & (max_colors - 1);
            palette.get(index * 4..)
        } else {
            pixels.get(at..)
        };
        let [b, g, r, ..] = color.ok_or(Why::Failed)? else {
            return Err(Why::Failed);
        };
        let premul = |c: u8| ((u16::from(c) * u16::from(a) + 127) / 255) as u8;
        *out = [premul(*b), premul(*g), premul(*r), a];
    }
    let held = image.bgra.capacity();
    Resident::new(image, charge, held).map_err(|_| Why::Room)
}
