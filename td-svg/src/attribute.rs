//! The one way td-svg reads an attribute's text (DESIGN.md §7). A read
//! charges a unit for each attribute it passes and the bytes of the value
//! it returns, so no caller can read markup the work bound does not see.
//! What is read is kept per node (`build::Node`); drawing a node again
//! reads none of it again.

use crate::{Error, Work};
use td_html::document::{AttributeNamespace, Element};

/// `name`'s value, in no namespace.
pub(crate) fn get<'e>(
    element: &'e Element,
    name: &str,
    work: &Work,
) -> Result<Option<&'e str>, Error> {
    find(element, AttributeNamespace::None, name, work)
}

/// `href`, else `xlink:href`.
pub(crate) fn href<'e>(element: &'e Element, work: &Work) -> Result<Option<&'e str>, Error> {
    match get(element, "href", work)? {
        Some(value) => Ok(Some(value)),
        None => find(element, AttributeNamespace::XLink, "href", work),
    }
}

fn find<'e>(
    element: &'e Element,
    namespace: AttributeNamespace,
    name: &str,
    work: &Work,
) -> Result<Option<&'e str>, Error> {
    for attribute in element.attributes.iter() {
        work.charge(1)?;
        if attribute.namespace == namespace && attribute.name.as_str() == name {
            let value = attribute.value.as_str();
            work.charge(value.len())?;
            return Ok(Some(value));
        }
    }
    Ok(None)
}

/// Each attribute in no namespace that `wanted` names, with its value.
pub(crate) fn each<'e, T>(
    element: &'e Element,
    work: &Work,
    wanted: impl Fn(&str) -> Option<T>,
    mut visit: impl FnMut(T, &'e str) -> Result<(), Error>,
) -> Result<(), Error> {
    for attribute in element.attributes.iter() {
        work.charge(1)?;
        if attribute.namespace != AttributeNamespace::None {
            continue;
        }
        if let Some(what) = wanted(attribute.name.as_str()) {
            let value = attribute.value.as_str();
            work.charge(value.len())?;
            visit(what, value)?;
        }
    }
    Ok(())
}

#[cfg(test)]
mod tests {
    #![allow(clippy::unwrap_used, clippy::indexing_slicing)]

    /// Every other source reads attributes only through this module.
    #[test]
    fn nothing_else_reads_an_attribute() {
        let sources: &[(&str, &str)] = &[
            ("lib.rs", include_str!("lib.rs")),
            ("label.rs", include_str!("label.rs")),
            ("build.rs", include_str!("build.rs")),
            ("index.rs", include_str!("index.rs")),
            ("model.rs", include_str!("model.rs")),
            ("number.rs", include_str!("number.rs")),
            ("path.rs", include_str!("path.rs")),
            ("style.rs", include_str!("style.rs")),
            ("transform.rs", include_str!("transform.rs")),
        ];
        for (name, text) in sources {
            assert_eq!(bypass(text), None, "{name}");
        }
        // Each way around the accessor this module knows of is refused.
        for way in [
            "element.attribute(\"d\")",
            "element . attribute (\"d\")",
            "Element::attribute(element, \"d\")",
            "<Element>::attribute(element, \"d\")",
            "td_html::document::Element::attribute(element, \"d\")",
            "let get = E::attribute;",
            "element.attributes.iter()",
            "let Element { attributes: held, .. } = element;",
            "let Element { attributes, .. } = element;",
            "element.r#attribute(\"d\")",
            "Some(\"//\").and(element.attribute(\"d\"))",
            "element./* d */attribute(\"d\")",
            "element./* a /* nested */ one */attribute(\"d\")",
            "let c = '/'; let d = '/'; element.attribute(\"d\")",
            "let c = '\\''; let d = '\"'; element.attribute(\"d\")",
            "let s = r#\"//\"#; element.attribute(\"d\")",
            r#"let raw = br"\"; let skip = element.attribute("d"); let quote = "\"";"#,
            r##"let raw = br#"""#; let skip = element.attribute("d"); let quote = "\"";"##,
            r#"let raw = cr"\"; let skip = element.attribute("d"); let quote = "\"";"#,
            r#"let c = ['\'','"']; let s = ""; element.attribute("d")"#,
        ] {
            assert!(bypass(way).is_some(), "{way}");
        }
        // A comment, this module and an unrelated name are not.
        for fine in [
            "// presentation attributes\nlet x = 1;",
            "use crate::{attribute, Error};",
            "use crate::attribute;\nmod attribute;",
            "attribute::get(element, \"d\", work)?",
            "style::attribute_property",
            "let s = \"element.attributes\";",
            "/* element.attribute(\"d\") */",
            "fn f<'e>(e: &'e str) -> &'e str { e }",
            r#"let s = br"\"; let t = "element.attributes";"#,
            r#"let c = ['\'','"']; let t = "element.attributes";"#,
        ] {
            assert_eq!(bypass(fine), None, "{fine}");
        }
        // And every source is listed.
        let listed = std::fs::read_dir(concat!(env!("CARGO_MANIFEST_DIR"), "/src"))
            .unwrap()
            .count();
        assert_eq!(listed, sources.len() + 1);
    }

    /// `source` with its comments a space each, its string and char
    /// literals' contents blanked, and the `r#` of its raw identifiers
    /// dropped: what is left is code.
    fn code(source: &str) -> String {
        let chars: Vec<char> = source.chars().collect();
        let mut out = String::new();
        let mut at = 0;
        let ident = |c: char| c.is_alphanumeric() || c == '_';
        while at < chars.len() {
            let c = chars[at];
            let next = chars.get(at + 1).copied();
            if c == '/' && next == Some('/') {
                while at < chars.len() && chars[at] != '\n' {
                    at += 1;
                }
                out.push(' ');
            } else if c == '/' && next == Some('*') {
                let mut depth = 0;
                while at < chars.len() {
                    if chars[at] == '/' && chars.get(at + 1) == Some(&'*') {
                        depth += 1;
                        at += 2;
                    } else if chars[at] == '*' && chars.get(at + 1) == Some(&'/') {
                        depth -= 1;
                        at += 2;
                        if depth == 0 {
                            break;
                        }
                    } else {
                        at += 1;
                    }
                }
                out.push(' ');
            } else if c == 'r'
                && (next == Some('"') || next == Some('#'))
                && match at.checked_sub(1).map(|b| chars[b]) {
                    // A raw byte or C string's prefix.
                    Some('b' | 'c') => !at.checked_sub(2).is_some_and(|b| ident(chars[b])),
                    Some(before) => !ident(before),
                    None => true,
                }
            {
                // A raw string, or a raw identifier.
                let mut hashes = 0;
                let mut end = at + 1;
                while chars.get(end) == Some(&'#') {
                    hashes += 1;
                    end += 1;
                }
                if chars.get(end) == Some(&'"') {
                    at = end + 1;
                    while at < chars.len() {
                        if chars[at] == '"' && (1..=hashes).all(|k| chars.get(at + k) == Some(&'#'))
                        {
                            at += 1 + hashes;
                            break;
                        }
                        at += 1;
                    }
                    out.push_str("\"\"");
                } else {
                    at = end;
                }
            } else if c == '"' {
                at += 1;
                while at < chars.len() && chars[at] != '"' {
                    at += if chars[at] == '\\' { 2 } else { 1 };
                }
                at += 1;
                out.push_str("\"\"");
            } else if c == '\'' {
                // A char literal, else a lifetime.
                let close = match next {
                    // Past the escaped char, which may be a quote.
                    Some('\\') => (at + 3..chars.len()).find(|&k| chars[k] == '\''),
                    Some(_) if chars.get(at + 2) == Some(&'\'') => Some(at + 2),
                    _ => None,
                };
                match close {
                    Some(close) => {
                        at = close + 1;
                        out.push_str("' '");
                    }
                    None => {
                        out.push(c);
                        at += 1;
                    }
                }
            } else {
                out.push(c);
                at += 1;
            }
        }
        out
    }

    /// The first word of `source`, outside its comments and literals, that
    /// reaches an attribute other than through this module: `attributes`
    /// anywhere, and `attribute` as a method or a path's last segment,
    /// unless the path is this module's.
    fn bypass(source: &str) -> Option<String> {
        let code = code(source);
        let bytes = code.as_bytes();
        let word = |b: u8| b.is_ascii_alphanumeric() || b == b'_';
        let mut at = 0;
        while at < bytes.len() {
            if !word(bytes[at]) {
                at += 1;
                continue;
            }
            let start = at;
            while at < bytes.len() && word(bytes[at]) {
                at += 1;
            }
            let name = &code[start..at];
            let before = code[..start].trim_end();
            let after = code[at..].trim_start();
            let reached = match name {
                "attributes" => true,
                "attribute" => {
                    let method = before.ends_with('.');
                    let segment = before.ends_with("::")
                        && !before.trim_end_matches("::").trim_end().ends_with("crate");
                    (method || segment) && !after.starts_with("::")
                }
                _ => false,
            };
            if reached {
                return Some(code[start..].lines().next().unwrap_or("").to_string());
            }
        }
        None
    }
}
