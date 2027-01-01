//! Parser-inserted import maps. Mapping a name changes the reference
//! offered to the module source and grants no access to the target.
use super::{Budget, BudgetString, BudgetVec, Document, NodeId, Termination};
use crate::{address, script};
use td_json::arena::{self, ParseLimits, Token, Value};
use td_url::Url;

const LIMITS: ParseLimits = ParseLimits {
    max_bytes: 64 << 10,
    max_depth: 16,
    max_tokens: 4096,
};
// Relative names can expand the same long document base many times.
const MAX_NAMES: usize = 512 << 10;

type Table<T> = BudgetVec<(BudgetString, T)>;
type Entries = Table<Option<BudgetString>>;

// Different spellings that normalize alike lose their source order
// in the sorted JSON arena. Do not guess which key came last.
fn sorted<T>(mut table: Table<T>) -> Option<Table<T>> {
    table.sort_unstable_by(|a, b| a.0.cmp(&b.0));
    table.is_sorted_by(|a, b| a.0 < b.0).then_some(table)
}

pub(super) struct ImportMap {
    base: BudgetString,
    imports: Entries,
    scopes: Table<Entries>,
}

pub(super) fn url_like(name: &str) -> bool {
    name.starts_with('/')
        || name.starts_with("./")
        || name.starts_with("../")
        || name.split_once(':').is_some_and(|(scheme, _)| {
            let mut bytes = scheme.bytes();
            bytes.next().is_some_and(|b| b.is_ascii_alphabetic())
                && bytes.all(|b| b.is_ascii_alphanumeric() || matches!(b, b'+' | b'-' | b'.'))
        })
}

fn serialize(b: &Budget, url: &Url) -> Result<BudgetString, Termination> {
    let mut text =
        td_alloc::BudgetString::with_capacity(b, url.origin().len() + url.path_and_query().len())?;
    text.try_push_str(url.origin())?;
    text.try_push_str(url.path_and_query())?;
    Ok(text)
}

fn resolve(b: &Budget, base: &Url, text: &str) -> Result<Option<BudgetString>, Termination> {
    if text.contains('#') {
        return Ok(None);
    }
    let Some((url, _held)) = script::resolve(b, base, text, false)? else {
        return Ok(None);
    };
    Ok(Some(serialize(b, &url)?))
}

fn join(b: &Budget, base: &str, text: &str) -> Result<Option<BudgetString>, Termination> {
    let Some(url) = address::canonical(b, base)? else {
        return Ok(None);
    };
    let _held = b.charge(url.retained_bytes())?;
    resolve(b, &url, text)
}

fn entries(
    b: &Budget,
    base: &Url,
    object: Value<'_>,
    remaining: &mut usize,
) -> Result<Option<Entries>, Termination> {
    let Some(members) = object.as_object() else {
        return Ok(None);
    };
    let mut entries = td_alloc::BudgetVec::with_capacity(b, members.len())?;
    for (key, value) in members {
        if key.is_empty() {
            continue;
        }
        let key = if url_like(key) {
            let Some(key) = resolve(b, base, key)? else {
                return Ok(None);
            };
            key
        } else {
            BudgetString::copy(b, key)?
        };
        let target = match value.as_str().filter(|text| url_like(text)) {
            Some(text) => resolve(b, base, text)?
                .filter(|target| !key.ends_with('/') || target.ends_with('/')),
            None => None,
        };
        let bytes = key.len() + target.as_ref().map_or(0, |t| t.len());
        let Some(left) = remaining.checked_sub(bytes) else {
            return Ok(None);
        };
        *remaining = left;
        entries.try_push((key, target))?;
    }
    Ok(sorted(entries))
}

impl ImportMap {
    pub(super) fn read(
        b: &Budget,
        doc: &Document,
        id: NodeId,
        base: &Url,
        allowed: impl FnOnce(&[u8]) -> bool,
    ) -> Result<Option<Self>, Termination> {
        let mut bytes = BudgetVec::new(b)?;
        for text in doc.children(id).filter_map(|(_, node)| node.text()) {
            if text.len() > LIMITS.max_bytes.saturating_sub(bytes.len()) {
                return Ok(None);
            }
            bytes.try_extend_from_slice(text.as_bytes())?;
        }
        if bytes.is_empty() || !allowed(&bytes) {
            return Ok(None);
        }
        let mut tokens = BudgetVec::filled(b, bytes.len().min(LIMITS.max_tokens), Token::EMPTY)?;
        let Ok(parsed) = arena::parse(&mut bytes, &mut tokens, LIMITS) else {
            return Ok(None);
        };
        let root = parsed.root();
        if root.as_object().is_none()
            || root
                .get("integrity")
                .is_some_and(|v| v.as_object().is_none_or(|obj| obj.len() != 0))
        {
            return Ok(None);
        }
        let mut remaining = MAX_NAMES;
        let imports = if let Some(value) = root.get("imports") {
            let Some(entries) = entries(b, base, value, &mut remaining)? else {
                return Ok(None);
            };
            entries
        } else {
            BudgetVec::new(b)?
        };
        let mut scopes = BudgetVec::new(b)?;
        if let Some(value) = root.get("scopes") {
            let Some(members) = value.as_object() else {
                return Ok(None);
            };
            BudgetVec::try_reserve(&mut scopes, members.len())?;
            for (prefix, value) in members {
                let Some(prefix) = resolve(b, base, prefix)? else {
                    return Ok(None);
                };
                let Some(left) = remaining.checked_sub(prefix.len()) else {
                    return Ok(None);
                };
                remaining = left;
                let Some(map) = entries(b, base, value, &mut remaining)? else {
                    return Ok(None);
                };
                scopes.try_push((prefix, map))?;
            }
        }
        let Some(scopes) = sorted(scopes) else {
            return Ok(None);
        };
        Ok(Some(Self {
            base: serialize(b, base)?,
            imports,
            scopes,
        }))
    }

    /// Resolve against the final script URL, or the captured document
    /// base for inline scripts. Leave an unmapped URL to the host.
    pub(super) fn apply(
        &self,
        parent: Option<&str>,
        reference: &mut BudgetString,
    ) -> Result<bool, Termination> {
        let from = parent.unwrap_or(&self.base);
        let normalized = if url_like(reference) {
            let Some(url) = join(reference.budget(), from, reference)? else {
                return Ok(false);
            };
            Some(url)
        } else {
            None
        };
        let name = normalized.as_deref().unwrap_or(reference);
        // Among prefixes of one string, reverse key order is longest first.
        let scopes = self
            .scopes
            .iter()
            .rev()
            .filter(|(prefix, _)| matches(prefix, from))
            .map(|(_, entries)| entries);
        for entries in scopes.chain(core::iter::once(&self.imports)) {
            let Some((key, target)) = entries.iter().rev().find(|(key, _)| matches(key, name))
            else {
                continue;
            };
            // A matching null or invalid address stops all fallback.
            let Some(target) = target else {
                return Ok(false);
            };
            if name == key.as_str() {
                reference.clear();
                reference.try_push_str(target)?;
            } else {
                let Some(tail) = name.strip_prefix(key.as_str()) else {
                    return Ok(false);
                };
                let Some(mapped) = join(reference.budget(), target, tail)? else {
                    return Ok(false);
                };
                if !mapped.starts_with(target.as_str()) {
                    return Ok(false);
                }
                *reference = mapped;
            }
            return Ok(true);
        }
        Ok(normalized.is_some())
    }
}

fn matches(key: &str, name: &str) -> bool {
    name == key || key.ends_with('/') && name.starts_with(key)
}

#[cfg(test)]
#[allow(clippy::unwrap_used)]
mod tests {
    use super::*;

    const BASE: &str = "https://site.test/assets/";

    fn read(b: &Budget, base: &str, source: &str) -> Result<Option<ImportMap>, Termination> {
        let doc =
            td_html::document::parse(&format!("<script type=importmap>{source}</script>")).unwrap();
        let (id, _) = crate::dom::descendants(&doc, doc.root())
            .find(|(_, node)| node.element().is_some_and(|e| e.name.as_str() == "script"))
            .unwrap();
        ImportMap::read(
            b,
            &doc,
            id,
            &address::parse(&Budget::new(2 << 20).unwrap(), base).unwrap(),
            |bytes| bytes == source.as_bytes(),
        )
    }

    fn resolve(map: &ImportMap, parent: Option<&str>, input: &str) -> Option<BudgetString> {
        let mut reference = BudgetString::copy(map.base.budget(), input).unwrap();
        map.apply(parent, &mut reference)
            .unwrap()
            .then_some(reference)
    }

    #[test]
    fn address_keys_and_nested_scopes_use_their_own_bases() {
        let b = Budget::new(1 << 20).unwrap();
        let map=read(&b,BASE,r#"{
            "imports":{"pkg/":"./lib/", "pkg/ui/":"/ui/", "pkg/ui/x":"../choice", "./old":"./new", "unicode\u002dkey":"//example.org/path"},
            "scopes":{"/assets/":{"local":"./here"}, "/v2/":{"pkg/":"/two/"}, "/v2/main":{"pkg/ui/":"./scoped/","blocked":null}}
        }"#).unwrap().unwrap();
        for (from, name, expected) in [
            (None, "local", "https://site.test/assets/here"),
            (None, "pkg/ui/x", "https://site.test/choice"),
            (None, "pkg/ui/y", "https://site.test/ui/y"),
            (None, "pkg/name.js", "https://site.test/assets/lib/name.js"),
            (None, "unicode-key", "https://example.org/path"),
            (None, "./this/../old", "https://site.test/assets/new"),
            (None, "../script", "../script"),
            (
                Some("https://site.test/v2/main"),
                "pkg/ui/x",
                "https://site.test/assets/scoped/x",
            ),
            (
                Some("https://site.test/v2/main"),
                "pkg/a",
                "https://site.test/two/a",
            ),
            (
                Some("https://site.test/v2/main.js"),
                "pkg/ui/name",
                "https://site.test/two/ui/name",
            ),
            (
                Some("https://site.test/v2/main"),
                "../assets/old",
                "https://site.test/assets/new",
            ),
        ] {
            assert_eq!(
                resolve(&map, from, name).as_deref(),
                Some(expected),
                "{name}"
            );
        }
        assert!(resolve(&map, Some("https://site.test/v2/main"), "local").is_none());
    }

    #[test]
    fn a_block_or_a_path_escaping_its_prefix_stops_fallback() {
        let b = Budget::new(1 << 20).unwrap();
        let map=read(&b,BASE,r#"{
            "imports":{"pkg/":"/default/", "pkg/one":false,"pkg/bad/":"./file","pkg/not-url":"name","pkg/hash":"./a#x","pkg/file":"data:,12"},
            "scopes":{"/assets/":{"pkg/blocked":null,"pkg/ui/":"/here/"}}
        }"#).unwrap().unwrap();
        for name in [
            "pkg/blocked",
            "pkg/one",
            "pkg/bad/file",
            "pkg/not-url",
            "pkg/hash",
            "pkg/file",
            "absent",
            "pkg/ui/../other",
            "pkg/ui/%2e%2E/other",
            "pkg/ui//other",
            "pkg/ui/https://else.test/here/",
            "pkg/ui/file#fragment",
        ] {
            assert!(resolve(&map, None, name).is_none(), "{name}");
        }
        assert_eq!(
            resolve(&map, None, "pkg/ui/a/../ok").as_deref(),
            Some("https://site.test/here/ok")
        );
    }

    #[test]
    fn a_large_import_map_keeps_every_entry_or_rejects_the_whole_table() {
        let b = Budget::new(2 << 20).unwrap();
        let keys = (0..2046)
            .map(|n| format!(r#""chunk-{n}":"/{n}.js""#))
            .collect::<Vec<_>>()
            .join(",");
        let source = format!(r#"{{"imports":{{{keys}}}}}"#);
        assert!(source.len() < LIMITS.max_bytes);
        let map = read(&b, BASE, &source).unwrap().unwrap();
        assert_eq!(map.imports.len(), 2046);
        for n in [0, 999, 2045] {
            let expected = format!("https://site.test/{n}.js");
            assert_eq!(
                resolve(&map, None, &format!("chunk-{n}")).as_deref(),
                Some(expected.as_str())
            );
        }
        let excess = format!(r#"{{"imports":{{{keys},"extra":"/extra"}}}}"#);
        assert!(excess.len() < LIMITS.max_bytes);
        assert!(read(&b, BASE, &excess).unwrap().is_none());
    }

    #[test]
    fn empty_integrity_declares_no_hashes() {
        let b = Budget::new(1 << 20).unwrap();
        let map = read(&b, BASE, r#"{"imports":{"a":"/a"},"integrity":{}}"#)
            .unwrap()
            .unwrap();
        assert_eq!(
            resolve(&map, None, "a").as_deref(),
            Some("https://site.test/a")
        );
    }

    #[test]
    fn bad_maps_and_limits_do_not_install_partial_mappings() {
        let b = Budget::new(2 << 20).unwrap();
        for invalid in [
            "null",
            "{",
            "[]",
            r#"{"imports":[]}"#,
            r#"{"imports":{"a":"/a"},"scopes":{"/bad/":0}}"#,
            r#"{"imports":{"a":"/a","a":"/b"}}"#,
            r#"{"imports":{"/a":"/a","./../a":"/b"}}"#,
            r#"{"scopes":{"/a":{},"./../a":{}}}"#,
            r#"{"imports":{"a":"/a"},"integrity":{"/a":"sha256-x"}}"#,
            r#"{"imports":{"a":"/a"},"integrity":[]}"#,
            r#"{"imports":{"a":"/a"},"integrity":null}"#,
        ] {
            assert!(read(&b, BASE, invalid).unwrap().is_none(), "{invalid}");
        }
        let mut source = r#"{"imports":{"a":"./a"}}"#.to_string();
        source.push_str(&" ".repeat(LIMITS.max_bytes - source.len()));
        assert!(read(&b, BASE, &source).unwrap().is_some());
        source.push(' ');
        assert!(read(&b, BASE, &source).unwrap().is_none());
        let deep = format!(
            r#"{{"unused":{}1{}}}"#,
            "[".repeat(LIMITS.max_depth),
            "]".repeat(LIMITS.max_depth)
        );
        assert!(read(&b, BASE, &deep).unwrap().is_none());
        let many = format!(r#"{{"unused":[{}1]}}"#, "1,".repeat(LIMITS.max_tokens));
        assert!(read(&b, BASE, &many).unwrap().is_none());
        let base = format!("{BASE}{}/", "a".repeat(32768));
        let keys = (0..17)
            .map(|n| format!(r#""{n}":"./a""#))
            .collect::<Vec<_>>()
            .join(",");
        assert!(read(&b, &base, &format!(r#"{{"imports":{{{keys}}}}}"#))
            .unwrap()
            .is_none());
        assert_eq!(b.used(), Budget::metadata_bytes());
    }

    #[test]
    fn failed_reservations_prevent_partial_startup_and_release_the_charge() {
        let mut complete = false;
        for count in 0..200 {
            let b = Budget::with_reservation_limit(1 << 20, count).unwrap();
            let result = read(
                &b,
                BASE,
                r#"{"imports":{"a":"./a"},"scopes":{"/x/":{"b":"../b"}}}"#,
            );
            let ok = match result {
                Ok(map) => {
                    assert!(map.is_some());
                    true
                }
                Err(error) => {
                    assert_eq!(error, Termination::OutOfMemory);
                    false
                }
            };
            assert_eq!(b.used(), Budget::metadata_bytes());
            if ok {
                assert!(count > 0);
                complete = true;
                break;
            }
        }
        assert!(complete);
    }
}
