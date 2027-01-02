//! A source-level allocation debt ratchet, not a type/allocator proof.
use std::collections::BTreeMap;
use std::fs;
use std::path::Path;

type Inventory = BTreeMap<(String, String), usize>;
/// A list per crate that has any debt, `NAME.tsv`.
const LISTS: &str = "builder/allocation-debt";
/// The one list `LISTS` replaced, which a branch from before may bring back.
const RETIRED: &str = "builder/allocation-debt.tsv";

/// Whether `path` records debt: only this guard reads it.
pub(crate) fn is_record(path: &str) -> bool {
    path.strip_prefix(LISTS)
        .and_then(|rest| rest.strip_prefix('/')?.strip_suffix(".tsv"))
        .is_some_and(|name| !name.contains('/'))
}

fn tokens(code: &str) -> Vec<String> {
    let mut tokens = Vec::new();
    let mut word = String::new();
    for c in code.chars() {
        if c.is_alphanumeric() || c == '_' {
            word.push(c);
        } else {
            if !word.is_empty() {
                tokens.push(std::mem::take(&mut word));
            }
            if !c.is_whitespace() {
                tokens.push(c.to_string());
            }
        }
    }
    if !word.is_empty() {
        tokens.push(word);
    }
    tokens
}

fn operations(source: &str) -> BTreeMap<String, usize> {
    operations_in(source, false)
}

/// The arguments of the call whose `(` is at `open`: none for `()`, else
/// one more than the commas outside nested brackets and generics (a
/// turbofish and the generics nested in it, `->` not closing one).
/// `None` when it cannot tell: no call there, a macro fragment (`$`)
/// among the arguments, a top-level `<` that no `::` opens (a
/// comparison, a shift or a qualified path) or `|` (a closure's
/// parameters), unbalanced brackets, or nesting past its fixed stack.
fn call_arity(tokens: &[String], open: usize) -> Option<usize> {
    if tokens.get(open).map(String::as_str) != Some("(") {
        return None;
    }
    let mut stack = [b'('; 64];
    let mut len = 0usize;
    let mut commas = 0usize;
    let mut last = "(";
    let mut before_last = "";
    for token in tokens.iter().skip(open + 1) {
        let top = len.checked_sub(1).and_then(|n| stack.get(n)).copied();
        let opened = match token.as_str() {
            "$" => return None,
            "(" | "[" | "{" => token.bytes().next(),
            "<" if (last == ":" && before_last == ":") || top == Some(b'<') => Some(b'<'),
            "<" | "|" if top.is_none() => return None,
            ")" if top.is_none() => {
                return Some(match last {
                    "(" => 0,
                    "," => commas,
                    _ => commas + 1,
                });
            }
            ")" | "]" | "}" => {
                let pair = match top {
                    Some(b'(') => ")",
                    Some(b'[') => "]",
                    Some(b'{') => "}",
                    _ => return None,
                };
                if token != pair {
                    return None;
                }
                len -= 1;
                None
            }
            ">" if last != "-" && top == Some(b'<') => {
                len -= 1;
                None
            }
            "," if top.is_none() => {
                commas += 1;
                None
            }
            _ => None,
        };
        if let Some(bracket) = opened {
            *stack.get_mut(len)? = bracket;
            len += 1;
        }
        before_last = last;
        last = token.as_str();
    }
    None
}

/// alloc's inherent methods of `[T]`, `str` and `CStr` (and of their
/// boxes), which any crate whose graph loads alloc reaches through a
/// slice, `str` or `CStr` (td-alloc's owners deref to one), with the
/// arguments each takes; `None` where a closure argument defeats
/// counting them.
const ALLOC_INHERENT: &[(&str, Option<usize>, &str)] = &[
    ("concat", Some(0), "allocating-conversion"),
    ("to_vec", Some(0), "allocating-conversion"),
    ("to_vec_in", Some(1), "allocating-conversion"),
    ("into_vec", Some(0), "allocating-conversion"),
    ("into_string", Some(0), "allocating-conversion"),
    ("into_boxed_bytes", Some(0), "allocating-conversion"),
    ("to_string_lossy", Some(0), "allocating-conversion"),
    ("into_c_string", Some(0), "allocating-conversion"),
    ("to_lowercase", Some(0), "allocating-conversion"),
    ("to_uppercase", Some(0), "allocating-conversion"),
    ("to_ascii_lowercase", Some(0), "allocating-conversion"),
    ("to_ascii_uppercase", Some(0), "allocating-conversion"),
    ("into_boxed_slice", Some(0), "allocating-conversion"),
    ("into_boxed_str", Some(0), "allocating-conversion"),
    ("join", Some(1), "allocating-conversion"),
    ("connect", Some(1), "allocating-conversion"),
    ("repeat", Some(1), "allocating-conversion"),
    ("replace", Some(2), "allocating-conversion"),
    ("replacen", Some(3), "allocating-conversion"),
    ("sort", Some(0), "unchecked-growth-or-clone"),
    ("sort_by", None, "unchecked-growth-or-clone"),
    ("sort_by_key", None, "unchecked-growth-or-clone"),
    ("sort_by_cached_key", None, "unchecked-growth-or-clone"),
];

/// In a budget-only crate, an alloc inherent method (`r#` spelling
/// included) called as one: on a receiver with the arity it takes or one
/// `call_arity` cannot tell, or by any path but `core::mem::replace`
/// (an alias, import, projection or `Self` can name `str` or a slice by
/// any word); or named anywhere inside a macro (`in_macro`), where a
/// fragment can make it a method or path segment and a matcher can
/// drop the `.` or `fn` written before it.
fn alloc_inherent(tokens: &[String], i: usize, in_macro: bool) -> Option<&'static str> {
    let token = tokens.get(i)?;
    let &(_, arity, category) = ALLOC_INHERENT.iter().find(|(name, ..)| name == token)?;
    let at = |n: usize| tokens.get(n).map(String::as_str);
    let start = i
        .checked_sub(2)
        .filter(|&r| at(r) == Some("r") && at(r + 1) == Some("#"))
        .unwrap_or(i);
    let back = |n: usize| start.checked_sub(n).and_then(at);
    let before = back(1);
    let next = at(i + 1);
    // `core` names only the core crate there (`budget_only_source`).
    let mem_replace = token == "replace"
        && [back(2), back(3), back(4), back(5), back(6)]
            == [Some(":"), Some("mem"), Some(":"), Some(":"), Some("core")];
    let path = before == Some(":") && back(2) == Some(":") && !mem_replace;
    let method = before == Some(".")
        && (next == Some(":")
            || (next == Some("(")
                && arity.is_none_or(|n| call_arity(tokens, i + 1).is_none_or(|k| k == n))));
    (path || method || in_macro).then_some(category)
}

/// For each token, whether it lies inside a `macro_rules!` body or a
/// macro invocation's delimiters, where a fragment can stand for any
/// word. A keyword before `!(` is a negation, not an invocation, unless
/// written raw.
fn in_macro(tokens: &[String]) -> Vec<bool> {
    let mut flags = Vec::new();
    // Each open delimiter's flag, innermost last, as bits of a fixed
    // stack; past its depth every token counts as inside.
    let mut opened = 0u128;
    let mut depth = 0u32;
    let mut inside = 0u32;
    for (i, token) in tokens.iter().enumerate() {
        let back = |n: usize| {
            i.checked_sub(n)
                .and_then(|n| tokens.get(n))
                .map(String::as_str)
        };
        let word = |t: Option<&str>| {
            t.is_some_and(|t| {
                t.starts_with(|c: char| c.is_alphanumeric() || c == '_')
                    && ![
                        "if", "while", "match", "return", "in", "else", "break", "let",
                    ]
                    .contains(&t)
            })
        };
        let flag = match token.as_str() {
            "(" | "[" | "{" => {
                // `r#if!(..)` invokes, and `macro_rules! r#m` defines, a
                // macro whatever word follows the `r#`.
                let raw = |n: usize| back(n + 1) == Some("#") && back(n + 2) == Some("r");
                let invoked = back(1) == Some("!") && (word(back(2)) || raw(2));
                let defined = (back(2) == Some("!") && back(3) == Some("macro_rules"))
                    || (raw(1) && back(4) == Some("!") && back(5) == Some("macro_rules"));
                let opens = invoked || defined;
                let flag = inside > 0 || opens || depth >= 128;
                if depth < 128 && opens {
                    opened |= 1 << depth;
                    inside += 1;
                }
                depth = depth.saturating_add(1);
                flag
            }
            ")" | "]" | "}" => {
                let flag = inside > 0 || depth > 128;
                depth = depth.saturating_sub(1);
                if depth < 128 && opened & (1 << depth) != 0 {
                    opened &= !(1 << depth);
                    inside = inside.saturating_sub(1);
                }
                flag
            }
            _ => inside > 0 || depth >= 128,
        };
        flags.push(flag);
    }
    flags
}

/// Production code with its literals blanked but for an `L` where each
/// run of blanked bytes begins, so a literal still counts as an argument.
fn marked_literals(source: &str) -> String {
    let code = td_engine::embed_scan::production_code(source);
    let blanked = td_engine::embed_scan::blank_literals(&code);
    let mut out = blanked.clone().into_bytes();
    let mut inside = false;
    for (i, (&o, &b)) in code.as_bytes().iter().zip(blanked.as_bytes()).enumerate() {
        let literal = o != b' ' && b == b' ';
        if literal && !inside {
            if let Some(byte) = out.get_mut(i) {
                *byte = b'L';
            }
        }
        inside = literal;
    }
    String::from_utf8(out).unwrap_or(blanked)
}

fn operations_in(source: &str, budget_only: bool) -> BTreeMap<String, usize> {
    let code = if budget_only {
        marked_literals(source)
    } else {
        td_engine::embed_scan::blank_literals(&td_engine::embed_scan::production_code(source))
    };
    let tokens = tokens(&code);
    let macros = if budget_only {
        in_macro(&tokens)
    } else {
        Vec::new()
    };
    let mut counts = BTreeMap::new();
    for (i, token) in tokens.iter().enumerate() {
        let before = i
            .checked_sub(1)
            .and_then(|n| tokens.get(n))
            .map(String::as_str);
        let next = tokens.get(i + 1).map(String::as_str);
        if budget_only {
            let in_macro = macros.get(i).copied().unwrap_or(false);
            if let Some(category) = alloc_inherent(&tokens, i, in_macro) {
                *counts.entry(category.to_string()).or_insert(0) += 1;
                continue;
            }
        }
        let category = if ["alloc", "alloc_zeroed", "realloc", "dealloc"].contains(&token.as_str())
            && next == Some("(")
            && before != Some(".")
        {
            Some("raw-allocator")
        } else if next == Some("!") && ["vec", "format"].contains(&token.as_str()) {
            Some("allocation-macro")
        } else if before == Some(".")
            && [
                "collect",
                "to_vec",
                "to_owned",
                "to_string",
                "repeat",
                "concat",
                "join",
                "into_owned",
                "replace",
                "replacen",
                "to_lowercase",
                "to_uppercase",
                "into_boxed_slice",
                "into_boxed_str",
                "to_path_buf",
            ]
            .contains(&token.as_str())
            && matches!(next, Some("(" | ":"))
        {
            Some("allocating-conversion")
        } else if before == Some(".")
            && [
                "reserve",
                "reserve_exact",
                "shrink_to_fit",
                "shrink_to",
                "push",
                "push_front",
                "push_back",
                "push_str",
                "insert",
                "extend",
                "extend_from_slice",
                "resize",
                "resize_with",
                "append",
                "split_off",
                "clone",
                "clone_from",
                "sort",
                "sort_by",
                "sort_by_key",
            ]
            .contains(&token.as_str())
            && matches!(next, Some("(" | ":"))
        {
            Some("unchecked-growth-or-clone")
        } else if before == Some(".")
            && ["try_reserve", "try_reserve_exact"].contains(&token.as_str())
        {
            Some("direct-reservation")
        } else if before == Some(":")
            && !(i
                .checked_sub(6)
                .and_then(|n| tokens.get(n))
                .is_some_and(|owner| owner == "td_alloc")
                && i.checked_sub(3)
                    .and_then(|n| tokens.get(n))
                    .is_some_and(|owner| {
                        ["BudgetVec", "BudgetString", "BudgetMap"].contains(&owner.as_str())
                    }))
            && ["with_capacity", "from_iter"].contains(&token.as_str())
        {
            Some("allocating-constructor")
        } else if ["Box", "Arc", "Rc", "String", "Vec"].contains(&token.as_str())
            && next == Some(":")
        {
            // Include turbofish forms; stop at the first expression delimiter.
            let mut j = i + 1;
            let mut found = false;
            while let Some(part) = tokens.get(j) {
                if ["(", ";", "{", "}"].contains(&part.as_str()) {
                    break;
                }
                if (part == "from" || part == "from_iter")
                    || (["Box", "Arc", "Rc"].contains(&token.as_str())
                        && [
                            "new",
                            "new_cyclic",
                            "new_uninit",
                            "new_zeroed",
                            "new_uninit_slice",
                            "new_zeroed_slice",
                        ]
                        .contains(&part.as_str()))
                {
                    found = true;
                    break;
                }
                j += 1;
            }
            found.then_some("heap-owner")
        } else {
            None
        };
        // A name only a std receiver gives these meanings, and no
        // budget-only code holds one but through a call counted above.
        let category = category.filter(|c| !(budget_only && METHOD_OPERATIONS.contains(c)));
        if let Some(category) = category {
            *counts.entry(category.to_string()).or_insert(0) += 1;
        }
    }
    counts
}

fn named(path: &Path, error: std::io::Error) -> String {
    format!("{}: {error}", path.display())
}

fn read(path: &Path) -> Result<String, String> {
    fs::read_to_string(path).map_err(|e| named(path, e))
}

/// A source a built-in list names, none if the tree has no such file. The
/// tree may be a branch that removes one, checked by main's builder; that
/// lists and tree agree is a test of their own commit's builder.
fn listed(root: &Path, path: &str) -> Result<Option<String>, String> {
    let file = root.join(path);
    match fs::symlink_metadata(&file) {
        Err(e) if e.kind() == std::io::ErrorKind::NotFound => Ok(None),
        _ => read(&file).map(Some),
    }
}

fn walk(
    root: &Path,
    path: &Path,
    budget_only: bool,
    inventory: &mut Inventory,
) -> Result<(), String> {
    let meta = fs::symlink_metadata(path).map_err(|e| named(path, e))?;
    if meta.file_type().is_symlink() {
        return Err(format!(
            "allocation scan refuses symlink {}",
            path.display()
        ));
    }
    if meta.is_dir() {
        for entry in fs::read_dir(path).map_err(|e| named(path, e))? {
            let entry = entry.map_err(|e| e.to_string())?;
            let name = entry.file_name();
            if matches!(
                name.to_str(),
                Some("target" | "tests" | "benches" | "examples" | ".git" | ".td-build-cache")
            ) {
                continue;
            }
            walk(root, &entry.path(), budget_only, inventory)?;
        }
    } else if path.extension().is_some_and(|e| e == "rs") {
        let relative = path
            .strip_prefix(root)
            .map_err(|e| e.to_string())?
            .to_str()
            .ok_or("non-UTF-8 allocation scan path")?
            .to_string();
        let source = fs::read_to_string(path).map_err(|e| format!("{relative}: {e}"))?;
        if budget_only {
            budget_only_source(&source).map_err(|error| format!("{relative}: {error}"))?;
        }
        for (operation, count) in operations_in(&source, budget_only) {
            inventory.insert((relative.clone(), operation), count);
        }
    }
    Ok(())
}

/// Crates whose production code names neither `std` nor `alloc`, so no
/// std heap type, `vec!`, `format!`, `ToOwned` or `ToString` is in scope
/// there. Such a crate still loads alloc through td-alloc, so alloc's
/// inherent `[T]`, `str` and `CStr` methods (`to_vec`, `join`, ...)
/// stay reachable through any slice, `str` or `CStr`, td-alloc's owners'
/// included: those are counted as methods of their arity, by any path
/// and anywhere in a macro (`alloc_inherent`).
/// What else allocates needs a std receiver (`push`, `clone`, `collect`,
/// `try_reserve`, `with_capacity`), which such code can only get through
/// a call counted there or a td-alloc helper it may not name, so those
/// names are not counted: on td-alloc's owners they are admitted growth.
/// The guard holds the premise (td-alloc/DESIGN.md, "Adoption and
/// enforcement").
const BUDGET_ONLY_CRATES: &[&str] = &[
    "td-calendar",
    "td-ecma-regex",
    "td-js",
    "td-math",
    "td-nfc",
    "td-nocloud",
    "td-unicode",
];
/// The operations recognized by a method's name alone, which only a std
/// collection could make allocate.
const METHOD_OPERATIONS: &[&str] = &[
    "allocating-conversion",
    "unchecked-growth-or-clone",
    "direct-reservation",
    "allocating-constructor",
];
/// td-alloc's public helper functions (`td-alloc/src/lib.rs`), which
/// take or make std collections but for `format_into`, whose caller
/// slice a budget-only crate has no use for; it names none of them.
const STD_COLLECTION_HELPERS: &[&str] = &[
    "reserve_vec",
    "reserve_vec_exact",
    "with_capacity_in",
    "filled_vec",
    "copy_vec",
    "push_in",
    "extend_from_slice_in",
    "resize_in",
    "push_back",
    "reserve_string_in",
    "string_with_capacity_in",
    "push_str_in",
    "string_in",
    "format_into",
    "format_in",
    "write_fmt_in",
];

fn budget_only_crate(root: &Path, name: &str) -> Result<(), String> {
    let dir = root.join(name);
    for extra in ["build.rs", "src/main.rs", "src/bin"] {
        if fs::symlink_metadata(dir.join(extra)).is_ok() {
            return Err(format!("{name}: a budget-only crate has no {extra}"));
        }
    }
    let manifest =
        fs::read_to_string(dir.join("Cargo.toml")).map_err(|e| format!("{name}: {e}"))?;
    budget_only_manifest(&manifest).map_err(|error| format!("{name}/Cargo.toml: {error}"))?;
    let lib = fs::read_to_string(dir.join("src/lib.rs")).map_err(|e| format!("{name}: {e}"))?;
    budget_only_root(&lib).map_err(|error| format!("{name}/src/lib.rs: {error}"))
}

/// One library at `src/lib.rs`, no build script or other production target, and
/// dependencies among the budget-only crates and td-alloc. The test
/// profile may set its opt-level and nothing else. The reading
/// is by line, so what TOML could spell past it is refused: a key before
/// the first table, a quoted or dotted key (`"build"`, `lib.path`), and a
/// multi-line string, whose lines could pose as a table.
fn budget_only_manifest(manifest: &str) -> Result<(), String> {
    if manifest.contains("\"\"\"") || manifest.contains("'''") {
        return Err("a budget-only crate's manifest has no multi-line string".into());
    }
    let mut section = "";
    for line in manifest.lines().map(str::trim) {
        if line.is_empty() || line.starts_with('#') {
            continue;
        }
        if line.starts_with('[') {
            if !matches!(
                line,
                "[package]"
                    | "[workspace]"
                    | "[lib]"
                    | "[dependencies]"
                    | "[dev-dependencies]"
                    | "[package.metadata.td-gate]"
                    | "[lints.rust]"
                    | "[lints.clippy]"
                    | "[profile.test]"
            ) {
                return Err(format!("a budget-only crate has no {line} table"));
            }
            section = line;
            continue;
        }
        let key = line.split('=').next().unwrap_or("").trim();
        if section.is_empty()
            || key.is_empty()
            || !key
                .bytes()
                .all(|b| b.is_ascii_alphanumeric() || b == b'_' || b == b'-')
        {
            return Err(format!(
                "a budget-only crate's manifest sets only bare keys inside a table: {line}"
            ));
        }
        if (section == "[package]" && key == "build")
            || (section == "[lib]" && key == "path")
            || (section == "[profile.test]" && key != "opt-level")
        {
            return Err(format!("a budget-only crate sets no {section} {key}"));
        }
        if section == "[dependencies]" {
            let compact: String = line.split_whitespace().collect();
            let plain = format!("{key}={{path=\"../{key}\"}}");
            if (key != "td-alloc" && !BUDGET_ONLY_CRATES.contains(&key)) || compact != plain {
                return Err(format!(
                    "a budget-only crate depends only on td-alloc and budget-only crates, each as {{ path = \"../NAME\" }}: {line}"
                ));
            }
        }
    }
    Ok(())
}

/// The root declares `no_std` among its leading inner attributes.
fn budget_only_root(source: &str) -> Result<(), String> {
    let code =
        td_engine::embed_scan::blank_literals(&td_engine::embed_scan::production_code(source));
    let compact: String = code.split_whitespace().collect();
    let mut rest = compact.as_str();
    while rest.starts_with("#![") {
        // The whole attribute, to its `]` at depth zero.
        let mut depth = 0usize;
        let mut end = None;
        for (i, c) in rest.char_indices() {
            match c {
                '[' => depth += 1,
                ']' => {
                    depth = depth.saturating_sub(1);
                    if depth == 0 {
                        end = Some(i + 1);
                        break;
                    }
                }
                _ => {}
            }
        }
        let Some(end) = end else { break };
        let attr = rest.get(..end).unwrap_or("");
        if attr == "#![no_std]" || attr == "#![cfg_attr(not(test),no_std)]" {
            return Ok(());
        }
        rest = rest.get(end..).unwrap_or("");
    }
    Err("a budget-only crate's root declares no_std before its first item".into())
}

/// Directories the scan skips as test code, which no production module
/// of a budget-only crate may be.
const SKIPPED_MODULES: &[&str] = &["tests", "benches", "examples", "target"];

fn budget_only_source(source: &str) -> Result<(), String> {
    let code =
        td_engine::embed_scan::blank_literals(&td_engine::embed_scan::production_code(source));
    let tokens = tokens(&code);
    let macros = in_macro(&tokens);
    let mut attribute_depth = 0usize;
    let mut in_use = false;
    for (i, token) in tokens.iter().enumerate() {
        let at = |n: usize| tokens.get(n).map(String::as_str);
        let next = at(i + 1);
        match token.as_str() {
            // `use<..>` captures generics; it imports nothing.
            "use" if next != Some("<") => in_use = true,
            ";" => in_use = false,
            _ => {}
        }
        if attribute_depth == 0
            && token == "["
            && (i.checked_sub(1).and_then(at) == Some("#")
                || (i.checked_sub(1).and_then(at) == Some("!")
                    && i.checked_sub(2).and_then(at) == Some("#")))
        {
            attribute_depth = 1;
        } else if attribute_depth > 0 {
            match token.as_str() {
                "[" => attribute_depth += 1,
                "]" => attribute_depth -= 1,
                "path" if next == Some("=") => {
                    return Err("budget-only code mounts no file by a path attribute".into());
                }
                _ => {}
            }
        }
        // A macro can assemble `include!` from an `include` fragment.
        if matches!(token.as_str(), "std" | "alloc" | "extern" | "include")
            || STD_COLLECTION_HELPERS.contains(&token.as_str())
        {
            return Err(format!(
                "budget-only code names no {token}: it reaches the heap through td-alloc's owners"
            ));
        }
        // `core::mem::replace` is the one path `alloc_inherent` admits,
        // so `core` must be the core crate: a path's root before a named
        // segment, or what a `use` imports whole; never an item, import,
        // segment (`r#` spelling included), metavariable or generic
        // parameter (`<core: ::Tr<mem = str>>`), and never inside a
        // macro, whose matcher can split a path-shaped `core::x` into a
        // name it binds (`use self::shim as $c;`).
        if token == "core" {
            let start = i
                .checked_sub(2)
                .filter(|&r| at(r) == Some("r") && at(r + 1) == Some("#"))
                .unwrap_or(i);
            let back = |n: usize| start.checked_sub(n).and_then(at);
            let named =
                at(i + 3).is_some_and(|t| t.starts_with(|c: char| c.is_alphanumeric() || c == '_'));
            let root = if in_use {
                back(1) == Some("use")
                    || [back(1), back(2), back(3)] == [Some(":"), Some(":"), Some("use")]
            } else {
                [back(2), back(1)] != [Some(":"), Some(":")]
                    && next == Some(":")
                    && at(i + 2) == Some(":")
                    && named
            };
            if !root || macros.get(i).copied().unwrap_or(true) {
                return Err("budget-only code names core only as the root of a path".into());
            }
        }
        // `mod r#tests` names the same directory.
        let name = if next == Some("r") && at(i + 2) == Some("#") {
            at(i + 3)
        } else {
            next
        };
        if token == "mod" && name.is_some_and(|n| SKIPPED_MODULES.contains(&n)) {
            return Err(format!(
                "budget-only code declares no production module {}: the scan skips it",
                name.unwrap_or("")
            ));
        }
        // A macro's fragments could assemble a path attribute and a
        // module from words the scan above cannot see together, but the
        // `mod` itself must be written in the body or the invocation.
        if token == "mod" && macros.get(i).copied().unwrap_or(true) {
            return Err("budget-only code declares no module inside a macro".into());
        }
    }
    Ok(())
}

fn inventory(root: &Path) -> Result<Inventory, String> {
    let mut out = Inventory::new();
    for entry in fs::read_dir(root).map_err(|e| named(root, e))? {
        let entry = entry.map_err(|e| e.to_string())?;
        let name = entry.file_name();
        let Some(name) = name.to_str() else {
            return Err("non-UTF-8 crate name".into());
        };
        if ["builder", "recipes", "engine", "net"].contains(&name) || name.starts_with("td-") {
            let path = entry.path();
            if path.join("Cargo.toml").is_file() {
                let budget_only = BUDGET_ONLY_CRATES.contains(&name);
                if budget_only {
                    budget_only_crate(root, name)?;
                }
                walk(root, &path, budget_only, &mut out)?;
            }
        }
    }
    if out.is_empty() {
        return Err("allocation inventory is empty".into());
    }
    Ok(out)
}

fn rows<'a>(
    found: impl Iterator<Item = (&'a (String, String), &'a usize)>,
) -> Result<String, String> {
    use std::fmt::Write;
    let mut text = String::from(
        "# Production allocation debt: path, operation, count. See td-alloc/DESIGN.md.\n",
    );
    for ((path, operation), count) in found {
        writeln!(text, "{path}\t{operation}\t{count}").map_err(|e| e.to_string())?;
    }
    Ok(text)
}

pub(crate) fn render(root: &Path) -> Result<String, String> {
    rows(inventory(root)?.iter())
}

/// The crate a scanned path is in.
fn owner(path: &str) -> &str {
    path.split('/').next().unwrap_or(path)
}

fn remove(path: &Path) -> Result<(), String> {
    match fs::remove_file(path) {
        Err(e) if e.kind() != std::io::ErrorKind::NotFound => Err(named(path, e)),
        _ => Ok(()),
    }
}

/// Write the lists of `crates` from their sources, and delete the retired
/// one. A crate without debt, or that is gone, keeps no list.
pub(crate) fn write(root: &Path, crates: &[String]) -> Result<(), String> {
    let found = inventory(root)?;
    let lists = root.join(LISTS);
    let list = |name: &String| lists.join(format!("{name}.tsv"));
    for name in crates {
        if name.contains('/') || !(root.join(name).is_dir() || list(name).is_file()) {
            return Err(format!("{name} is no crate"));
        }
    }
    fs::create_dir_all(&lists).map_err(|e| named(&lists, e))?;
    for name in crates {
        let file = list(name);
        let own = found.iter().filter(|((path, _), _)| owner(path) == name);
        let mut own = own.peekable();
        if own.peek().is_none() {
            remove(&file)?;
        } else {
            fs::write(&file, rows(own)?).map_err(|e| named(&file, e))?;
        }
    }
    remove(&root.join(RETIRED))
}

fn parse(text: &str) -> Result<Inventory, String> {
    let mut out = Inventory::new();
    for line in text
        .lines()
        .filter(|line| !line.starts_with('#') && !line.is_empty())
    {
        let fields: Vec<_> = line.split('\t').collect();
        let [path, operation, count] = fields.as_slice() else {
            return Err("malformed allocation inventory row".into());
        };
        let count = count
            .parse::<usize>()
            .map_err(|_| "invalid allocation inventory count")?;
        if count == 0
            || out
                .insert((path.to_string(), operation.to_string()), count)
                .is_some()
        {
            return Err("duplicate or zero allocation inventory row".into());
        }
    }
    Ok(out)
}

fn recorded(root: &Path) -> Result<Inventory, String> {
    let lists = root.join(LISTS);
    let mut out = Inventory::new();
    for entry in fs::read_dir(&lists).map_err(|e| named(&lists, e))? {
        let entry = entry.map_err(|e| named(&lists, e))?;
        crate_list(&entry, &mut out).map_err(|e| format!("{}: {e}", entry.path().display()))?;
    }
    Ok(out)
}

/// What a tree that still has the retired list is told.
fn retired(root: &Path) -> Result<String, String> {
    let gone = format!("{RETIRED} is no longer read: each crate has its own list in {LISTS}/");
    let recorded = recorded(root).map_err(|e| format!("{gone}; {e}"))?;
    let found = inventory(root)?;
    let mut crates: Vec<&str> = Vec::new();
    for (key, _) in found
        .iter()
        .filter(|(key, count)| recorded.get(key) != Some(count))
        .chain(recorded.iter().filter(|(key, _)| !found.contains_key(key)))
    {
        crates.push(owner(&key.0));
    }
    crates.sort_unstable();
    crates.dedup();
    if crates.is_empty() {
        return Ok(format!("{gone}. Those are right; delete the old file"));
    }
    Ok(format!(
        "{gone}. `td-builder gate-crates allocation-inventory --write {}` writes the \
         lists this tree changes and deletes the old file; review their diff",
        crates.join(" ")
    ))
}

/// Add the rows of one crate's list to `out`.
fn crate_list(entry: &fs::DirEntry, out: &mut Inventory) -> Result<(), String> {
    let name = entry.file_name();
    let regular = entry.file_type().map_err(|e| e.to_string())?.is_file();
    let krate = name.to_str().filter(|_| regular);
    let krate = krate
        .and_then(|name| name.strip_suffix(".tsv"))
        .ok_or("not a crate's list, NAME.tsv")?;
    let rows = parse(&fs::read_to_string(entry.path()).map_err(|e| e.to_string())?)?;
    if rows.is_empty() {
        return Err("a crate without debt has no list; delete it".into());
    }
    for ((path, operation), count) in rows {
        if owner(&path) != krate {
            return Err(format!("{path} is no file of {krate}"));
        }
        out.insert((path, operation), count);
    }
    Ok(())
}

pub(crate) fn check(root: &Path) -> Result<(), String> {
    if fs::symlink_metadata(root.join(RETIRED)).is_ok() {
        return Err(retired(root)?);
    }
    check_owned_boundary(root)?;
    for (paths, checked) in STORAGE_SOURCES {
        for path in *paths {
            if let Some(source) = listed(root, path)? {
                checked(&source).map_err(|error| format!("{path}: {error}"))?;
            }
        }
    }
    compare(&recorded(root)?, &inventory(root)?)
}

type Checked = fn(&str) -> Result<(), String>;

/// Every built-in list of sources, and what holds in each.
const STORAGE_SOURCES: &[(&[&str], Checked)] = &[
    (BUDGETED_SOURCES, budgeted_source),
    (&["td-web/src/worker.rs"], worker_source),
    (TREE_STORAGE_SOURCES, budgeted_source),
    (LAYOUT_STORAGE_SOURCES, budgeted_source),
    (UI_STORAGE_SOURCES, budgeted_source),
    (CSS_STORAGE_SOURCES, css_source),
    (SVG_STORAGE_SOURCES, svg_source),
    (METHOD_STORAGE_SOURCES, method_source),
];

const BUDGETED_SOURCES: &[&str] = &[
    "td-mta/src/https_api_storage.rs",
    "td-mta/src/http_date.rs",
    "td-web/src/memory.rs",
];

const UI_STORAGE_SOURCES: &[&str] = &[
    "td-font/src/prose/cache.rs",
    "td-draw/src/prose/items.rs",
    "td-widgets/src/prose/pages.rs",
    "td-draw/src/prose.rs",
    "td-page/src/backdrop.rs",
    "td-page/src/controls.rs",
    "td-layout/src/fonts.rs",
    "td-page/src/faces.rs",
    "td-page/src/fonts.rs",
    "td-page/src/gather.rs",
    "td-picture/src/inline.rs",
    "td-page/src/memory.rs",
    "td-page/src/page.rs",
    "td-page/src/page/scroll.rs",
    "td-page/src/paint.rs",
    "td-page/src/paint/gradient.rs",
    "td-page/src/paint/rounded.rs",
    "td-page/src/paint/shadow.rs",
    "td-page/src/paint/stream.rs",
    "td-page/src/pipeline.rs",
    "td-page/src/search.rs",
    "td-layout/src/search.rs",
    "td-layout/src/source.rs",
    "td-page/src/sheets.rs",
    "td-page/src/sources.rs",
    "td-page/src/text.rs",
    "td-page/src/tree.rs",
    "td-page/src/validity.rs",
    "td-svg-paint/src/lib.rs",
    "td-page/src/view.rs",
    "td-web/src/files.rs",
    "td-web/src/fonts.rs",
    "td-web/src/forms.rs",
    "td-web/src/pictures.rs",
    "td-web/src/reader.rs",
    "td-web/src/submit.rs",
    "td-web/src/subresource.rs",
    "td-web/src/subresource/scripts.rs",
    "td-web/src/tabs.rs",
    "td-widgets/src/clipboard_text.rs",
];

const TREE_STORAGE_SOURCES: &[&str] = &[
    "td-dom/src/lib.rs",
    "td-html/src/html5/mod.rs",
    "td-html/src/html5/tokenizer.rs",
    "td-html/src/document/mod.rs",
    "td-html/src/document/builder.rs",
    "td-html/src/document/modes.rs",
    "td-html/src/document/tables.rs",
    "td-html/src/document/formatting.rs",
    "td-html/src/document/foreign.rs",
    "td-html/src/document/mutable.rs",
    "td-html/src/document/snapshot.rs",
    "td-html/src/document/fragment.rs",
];
const LAYOUT_STORAGE_SOURCES: &[&str] = &[
    "td-layout/src/lib.rs",
    "td-layout/src/inline.rs",
    "td-layout/src/block.rs",
    "td-layout/src/block/intrinsic.rs",
    "td-layout/src/block/table.rs",
    "td-layout/src/block/grid.rs",
    "td-layout/src/list.rs",
    "td-layout/src/generated.rs",
    "td-layout/src/text.rs",
];
const CSS_STORAGE_SOURCES: &[&str] = &[
    "td-css/src/lib.rs",
    "td-css/src/syntax.rs",
    "td-css/src/syntax/inline.rs",
    "td-css/src/selectors.rs",
    "td-css/src/cascade.rs",
    "td-css/src/cascade/index.rs",
    "td-css/src/conditions.rs",
    "td-css/src/fonts.rs",
    "td-css/src/values.rs",
    "td-css/src/values/layout.rs",
    "td-css/src/values/grid.rs",
    "td-css/src/values/content.rs",
    "td-css/src/values/decoration.rs",
    "td-css/src/values/image.rs",
    "td-css/src/values/background.rs",
    "td-css/src/variables.rs",
    "td-css/src/sharing.rs",
    "td-css/src/calc.rs",
];
/// td-svg names td-css's `Token::String` variant and no other owner.
const SVG_STORAGE_SOURCES: &[&str] = &[
    "td-svg/src/lib.rs",
    "td-svg/src/attribute.rs",
    "td-svg/src/build.rs",
    "td-svg/src/index.rs",
    "td-svg/src/label.rs",
    "td-svg/src/model.rs",
    "td-svg/src/number.rs",
    "td-svg/src/path.rs",
    "td-svg/src/style.rs",
    "td-svg/src/transform.rs",
];
const METHOD_STORAGE_SOURCES: &[&str] = &[
    "td-mta/src/jmap_request/creation_ids.rs",
    "td-mta/src/jmap_request/email_create.rs",
    "td-mta/src/jmap_request/email_get.rs",
    "td-mta/src/jmap_request/email_get_body.rs",
    "td-mta/src/jmap_request/email_destroy.rs",
    "td-mta/src/jmap_request/email_set.rs",
    "td-mta/src/jmap_request/mailbox_set.rs",
    "td-mta/src/jmap_request/submission_set.rs",
    "td-mta/src/jmap_request/get_ids.rs",
    "td-mta/src/jmap_request/push.rs",
    "td-mta/src/jmap_request/mailbox_get.rs",
    "td-mta/src/jmap_request/identity_get.rs",
    "td-mta/src/jmap_request/submission_get.rs",
    "td-mta/src/jmap_request/thread_get.rs",
];
fn standard_owners(code: &str, enum_variants: bool) -> bool {
    let mut previous = "";
    code.split(|c: char| !(c.is_alphanumeric() || c == '_'))
        .filter(|word| !word.is_empty())
        .any(|word| {
            let forbidden = [
                "Vec",
                "String",
                "Box",
                "Arc",
                "Rc",
                "HashMap",
                "BTreeMap",
                "VecDeque",
                "HashSet",
                "BTreeSet",
                "BinaryHeap",
            ]
            .contains(&word)
                && !(enum_variants && word == "String" && previous == "Kind");
            previous = word;
            forbidden
        })
}
fn budgeted_source(source: &str) -> Result<(), String> {
    let code =
        td_engine::embed_scan::blank_literals(&td_engine::embed_scan::production_code(source));
    if !operations(source).is_empty() || standard_owners(&code, false) {
        return Err(
            "guarded paths require budgeted or fixed storage; unbudgeted allocation is forbidden"
                .into(),
        );
    }
    Ok(())
}
fn worker_source(source: &str) -> Result<(), String> {
    budgeted_source(source)?;
    let code =
        td_engine::embed_scan::blank_literals(&td_engine::embed_scan::production_code(source));
    if code
        .split(|c: char| !(c.is_alphanumeric() || c == '_'))
        .any(|token| matches!(token, "mpsc" | "channel" | "sync_channel"))
    {
        return Err("render handoff requires its budget-owned mailbox, not std channels".into());
    }
    Ok(())
}
/// As `css_source`, but `String` only as `Token::String`: td-svg matches
/// td-css's quoted token by it and defines no variant of its own.
fn svg_source(source: &str) -> Result<(), String> {
    css_source(source)?;
    let code =
        td_engine::embed_scan::blank_literals(&td_engine::embed_scan::production_code(source));
    let word = |c: char| c.is_alphanumeric() || c == '_';
    let mut offset = 0;
    while let Some(found) = code.get(offset..).and_then(|rest| rest.find("String")) {
        let start = offset + found;
        let end = start + "String".len();
        let before = code.get(..start).unwrap_or("");
        let whole = !before.chars().next_back().is_some_and(word)
            && !code
                .get(end..)
                .and_then(|r| r.chars().next())
                .is_some_and(word);
        if whole {
            let path = before
                .trim_end()
                .strip_suffix("::")
                .map(str::trim_end)
                .and_then(|b| b.strip_suffix("Token"));
            if !path.is_some_and(|b| !b.chars().next_back().is_some_and(word)) {
                return Err("guarded SVG storage names String only as Token::String".into());
            }
        }
        offset = end;
    }
    Ok(())
}
fn css_source(source: &str) -> Result<(), String> {
    let code =
        td_engine::embed_scan::blank_literals(&td_engine::embed_scan::production_code(source));
    // CSS quoted tokens use a String enum variant backed by owned Text.
    // Normalize only those exact spellings, never the std owner or an alias.
    let compact = code
        .replace(" :: ", "::")
        .replace(":: ", "::")
        .replace(" ::", "::");
    let owners = compact
        .replace("Token::String", "Token::Quoted")
        .replace("Self::String", "Self::Quoted")
        .replace("String(Text)", "Quoted(Text)");
    if !operations(source).is_empty() || standard_owners(&owners, false) {
        return Err("guarded CSS storage requires fallible td-alloc owners".into());
    }
    Ok(())
}
fn method_source(source: &str) -> Result<(), String> {
    let code =
        td_engine::embed_scan::blank_literals(&td_engine::embed_scan::production_code(source));
    // Fixed Name/retention methods share std growth names. Their existing
    // counts, and admitted BudgetVec reservations, remain in the debt ratchet.
    if standard_owners(&code, true)
        || operations(source).keys().any(|kind| {
            !matches!(
                kind.as_str(),
                "unchecked-growth-or-clone" | "direct-reservation"
            )
        })
    {
        return Err("guarded JMAP method storage requires td-alloc owners".into());
    }
    Ok(())
}

fn check_owned_boundary(root: &Path) -> Result<(), String> {
    let source = root.join("td-alloc/src");
    let expected = ["budget.rs", "lib.rs", "owned.rs", "raw.rs", "storage.rs"];
    let mut seen = Vec::new();
    for entry in fs::read_dir(&source).map_err(|e| named(&source, e))? {
        let entry = entry.map_err(|e| e.to_string())?;
        if !entry.file_type().map_err(|e| e.to_string())?.is_file() {
            return Err("td-alloc: unexpected directory or symlink in allocation boundary".into());
        }
        let name = entry
            .file_name()
            .into_string()
            .map_err(|_| "td-alloc: non-UTF-8 source")?;
        if !expected.contains(&name.as_str()) {
            return Err(format!("td-alloc: unreviewed source {name}"));
        }
        let text = read(&entry.path())?;
        owned_source(&name, &text)?;
        seen.push(name);
    }
    if seen.len() != expected.len() {
        return Err("td-alloc: missing allocation source".into());
    }
    let manifest = read(&root.join("td-alloc/Cargo.toml"))?;
    if !manifest.contains("path = \"src/owned.rs\"") || root.join("td-alloc/build.rs").exists() {
        return Err("td-alloc: allocation root or build-script boundary changed".into());
    }
    Ok(())
}

fn owned_source(name: &str, source: &str) -> Result<(), String> {
    let code =
        td_engine::embed_scan::blank_literals(&td_engine::embed_scan::production_code(source));
    let compact: String = code.split_whitespace().collect();
    let tokens = tokens(&code);
    let count = |word: &str| tokens.iter().filter(|token| *token == word).count();
    // production_code strips test modules; the owned root also has one
    // test-only extern item for those modules.
    const TEST_STD: &[&str] = &[
        "#", "[", "cfg", "(", "test", ")", "]", "extern", "crate", "std", ";",
    ];
    let test_std =
        usize::from(name == "owned.rs" && tokens.windows(TEST_STD.len()).any(|w| w == TEST_STD));
    let raw_alloc = usize::from(
        name == "raw.rs"
            && tokens
                .split(|t| matches!(t.as_str(), ";" | "{" | "}" | "]"))
                .any(|item| item == ["extern", "crate", "alloc"]),
    );
    if name == "lib.rs"
        && !compact
            .split_inclusive(']')
            .take_while(|attr| attr.starts_with("#!["))
            .any(|attr| attr == "#![forbid(unsafe_code)]")
    {
        return Err("td-alloc: mounted helpers must forbid unsafe code".into());
    }
    let (words, blocks, allows) = if name == "raw.rs" {
        (9, 7, 9)
    } else {
        (0, 0, 0)
    };
    if count("std") != test_std
        || count("extern") != raw_alloc + test_std
        || count("unsafe") != words
        || compact.matches("unsafe{").count() != blocks
        || compact.matches("allow(unsafe_code)").count() != allows
        || compact.contains("include!")
        || compact.contains("include_bytes!")
        || compact.contains("include_str!")
        || compact.contains("cfg_attr")
        || compact.contains("global_allocator")
        || (name != "owned.rs" && compact.contains("#[path"))
    {
        return Err(format!(
            "td-alloc/{name}: allocation confinement changed; review UNSAFE.md, td-alloc"
        ));
    }
    if name == "owned.rs" {
        // The literal path is intentionally checked before blanking literals.
        if !source.contains("#[path = \"lib.rs\"]")
            || compact.matches("#[path").count() != 1
            || !compact.contains("#![deny(unsafe_code)]")
        {
            return Err("td-alloc: owned root confinement changed".into());
        }
    }
    Ok(())
}

fn compare(recorded: &Inventory, actual: &Inventory) -> Result<(), String> {
    for ((path, operation), count) in actual {
        let allowed = recorded
            .get(&(path.clone(), operation.clone()))
            .copied()
            .unwrap_or(0);
        if *count > allowed {
            return Err(format!("{path}: {operation} increased from {allowed} to {count}; use td-alloc or review a specific debt amendment"));
        }
    }
    for (key, allowed) in recorded {
        if actual.get(key) != Some(allowed) {
            return Err(format!(
                "{}: stale {} allocation debt; reduce the inventory",
                key.0, key.1
            ));
        }
    }
    Ok(())
}

#[cfg(test)]
mod tests {
    #![allow(clippy::unwrap_used)]
    use super::*;

    #[test]
    fn owned_allocation_boundary_rejects_new_unsafe_and_external_source() {
        owned_source("budget.rs", "fn safe() {}").unwrap();
        for source in [
            "unsafe fn added() {}",
            "include!(\"other.rs\");",
            "#[allow(unsafe_code)] fn added() {}",
            "#[cfg(windows)] extern crate std as platform;",
            "extern crate alloc as heap;",
            "#[path=\"other.rs\"] mod x;",
            "#[global_allocator] static A: A = A;",
        ] {
            assert!(owned_source("budget.rs", source).is_err());
        }
        assert!(owned_source("lib.rs", "#![deny(unsafe_code)]").is_err());
        assert!(owned_source("lib.rs", "mod nested { #![forbid(unsafe_code)] }").is_err());
        let root = include_str!("../../td-alloc/src/owned.rs");
        owned_source("owned.rs", root).unwrap();
        assert!(
            owned_source("owned.rs", &root.replace("#[cfg(test)]", "#[cfg(windows)]")).is_err()
        );
        let raw = include_str!("../../td-alloc/src/raw.rs");
        assert!(owned_source(
            "raw.rs",
            &raw.replace("extern crate alloc;", "pub(crate) extern crate alloc;")
        )
        .is_err());
        assert_eq!(
            operations("std::alloc::alloc(layout); alloc_zeroed(layout); realloc(p, l, n);")
                .get("raw-allocator"),
            Some(&3)
        );
    }

    #[test]
    fn request_storage_cannot_restore_unbudgeted_owners() {
        budgeted_source("fn f() { Buffer::filled(&budget, 16, 0u8)?; }").unwrap();
        for source in [
            "fn f() { Vec::new(); }",
            "fn f() { vec![0; 16]; }",
            "use std::vec::Vec as Other;",
            "fn f() { String::new(); }",
            "fn f() { bytes.try_reserve(16); }",
            "fn f() { std::alloc::alloc(layout); }",
        ] {
            assert!(budgeted_source(source).is_err());
        }
    }

    #[test]
    fn render_handoff_cannot_restore_boxes_or_std_channels() {
        worker_source("fn f() { BudgetShared::new(&memory, call)?; }").unwrap();
        worker_source("fn f() { JoinHandle::join(thread); }").unwrap();
        for source in [
            "fn f() { Box::new(job); }",
            "fn f() { std::sync::mpsc::channel(); }",
            "use std::sync::mpsc as queue;",
            "fn f() { sync_channel(1); }",
            "fn f() { String::new(); }",
        ] {
            assert!(worker_source(source).is_err());
        }
    }

    #[test]
    fn code_only_scan_covers_spacing_generics_and_macros() {
        let counts = operations(
            r###"
            // vec![1]; Box::new(1)
            const S: &str = r#"format!("x"); value.push(1)"#;
            fn live() { let a = std::vec ! [0; 4]; let b = Vec::<u8>::with_capacity(4);
                let c = std::sync::Arc::<u8>::new(3); xs . collect :: < Vec<_> > (); }
            #[cfg(test)] mod tests { fn ignored() { vec![0]; } }
        "###,
        );
        assert_eq!(counts.get("allocation-macro"), Some(&1));
        assert_eq!(counts.get("allocating-constructor"), Some(&1));
        assert_eq!(counts.get("heap-owner"), Some(&1));
        assert_eq!(counts.get("allocating-conversion"), Some(&1));
        assert_eq!(counts.len(), 4);
        let counts = operations("fn f() { allocation::from_iter(xs); td_alloc::with_capacity(4); td_alloc::BudgetVec::with_capacity(b, 4); }");
        assert_eq!(counts.get("allocating-constructor"), Some(&2));
    }

    #[test]
    fn raw_byte_and_c_literals_cannot_hide_following_allocations() {
        for prefix in ["br", "cr", "r"] {
            let source = format!(
                "fn data() {{ let _data = {prefix}#\"a \" b /*\"#; }}\nfn live() -> Vec<u8> {{ vec![0; 10] }}\nconst END: &str = \"done\";"
            );
            assert_eq!(
                operations(&source).get("allocation-macro"),
                Some(&1),
                "{prefix}"
            );
            let source = format!(
                "#[cfg(test)]\nmod tests {{ fn data() {{ let _data = {prefix}#\"a \" }} /*\"#; }} }}\nfn live() -> Vec<u8> {{ vec![0; 10] }}"
            );
            assert_eq!(
                operations(&source).get("allocation-macro"),
                Some(&1),
                "{prefix}"
            );
        }
    }

    #[test]
    fn growth_new_files_and_stale_debt_are_rejected() {
        let old = parse("a.rs\tallocation-macro\t1\n").unwrap();
        assert!(compare(&old, &old).is_ok());
        assert!(compare(&old, &parse("a.rs\tallocation-macro\t2\n").unwrap()).is_err());
        assert!(compare(&old, &parse("b.rs\tallocation-macro\t1\n").unwrap()).is_err());
        assert!(compare(&old, &Inventory::new()).is_err());
        assert!(parse("a.rs\tx\t1\na.rs\tx\t1\n").is_err());
    }

    #[test]
    fn each_crate_has_its_own_list() {
        assert!(is_record("builder/allocation-debt/td-a.tsv"));
        for path in [
            RETIRED,
            "builder/allocation-debt/../a.tsv",
            "builder/allocation-debt/a.rs",
            "builder/allocation-debts.tsv",
        ] {
            assert!(!is_record(path), "{path}");
        }
        let temp = crate::test_temp::TempDir::new("allocation-lists").unwrap();
        let root = temp.path();
        let rows = |owner: &str| format!("# debt\n{owner}/src/lib.rs\tallocation-macro\t2\n");
        assert!(recorded(root).unwrap_err().contains(LISTS));
        fs::create_dir_all(root.join(LISTS)).unwrap();
        let list = |name: &str| root.join(LISTS).join(name);
        for owner in ["td-a", "td-b"] {
            fs::write(list(&format!("{owner}.tsv")), rows(owner)).unwrap();
        }
        let both = parse(&(rows("td-a") + &rows("td-b"))).unwrap();
        assert_eq!(recorded(root).unwrap(), both);

        for (name, text, why) in [
            (
                "td-c.tsv",
                rows("td-a"),
                "td-a/src/lib.rs is no file of td-c",
            ),
            ("td-c.tsv", rows("td-c-d"), "is no file of td-c"),
            ("td-c.tsv", "# debt\n".into(), "has no list"),
            ("td-c.tsv", "td-c/src/lib.rs\n".into(), "malformed"),
            ("td-c.txt", rows("td-c"), "not a crate's list"),
        ] {
            fs::write(list(name), text).unwrap();
            let error = recorded(root).unwrap_err();
            assert!(error.contains(name) && error.contains(why), "{error}");
            fs::remove_file(list(name)).unwrap();
        }
        fs::create_dir(list("td-c.tsv")).unwrap();
        assert!(recorded(root).unwrap_err().contains("not a crate's list"));
    }

    /// A branch from before the split brings the one list back. The gate
    /// names the command that carries its changes over, for its crates alone.
    #[test]
    fn a_retired_list_is_refused_with_the_command_that_carries_it_over() {
        let temp = crate::test_temp::TempDir::new("allocation-retired").unwrap();
        let root = temp.path();
        let source = |name: &str, text: &str| {
            fs::create_dir_all(root.join(name).join("src")).unwrap();
            fs::write(root.join(name).join("Cargo.toml"), "").unwrap();
            fs::write(root.join(name).join("src/lib.rs"), text).unwrap();
        };
        let args =
            |names: &[&str]| -> Vec<String> { names.iter().map(|n| n.to_string()).collect() };
        for name in ["td-a", "td-b", "td-c", "td-d"] {
            source(name, "fn f() { vec![1]; }");
        }
        write(root, &args(&["td-a", "td-b", "td-c", "td-d"])).unwrap();
        let list = |name: &str| root.join(LISTS).join(name);
        let untouched = fs::read(list("td-a.tsv")).unwrap();

        fs::write(root.join(RETIRED), "").unwrap();
        let error = check(root).unwrap_err();
        assert!(error.contains("delete the old file"), "{error}");
        assert!(!error.contains("--write"), "{error}");

        // More debt, none left, a crate gone and a new one.
        source("td-b", "fn f() { vec![1]; vec![2]; }");
        source("td-c", "fn f() {}");
        fs::remove_dir_all(root.join("td-d")).unwrap();
        source("td-e", "fn f() { vec![1]; }");
        let error = check(root).unwrap_err();
        assert!(
            error.contains(
                "`td-builder gate-crates allocation-inventory --write td-b td-c td-d td-e`"
            ),
            "{error}"
        );
        for wrong in ["td-x", "../td-a", "td-a/src"] {
            assert!(write(root, &args(&["td-b", wrong]))
                .unwrap_err()
                .contains(wrong));
        }
        assert!(check(root).unwrap_err().contains(RETIRED));
        write(root, &args(&["td-b", "td-c", "td-d", "td-e"])).unwrap();
        assert!(!root.join(RETIRED).exists());
        compare(&recorded(root).unwrap(), &inventory(root).unwrap()).unwrap();
        assert_eq!(fs::read(list("td-a.tsv")).unwrap(), untouched);
        assert!(!list("td-c.tsv").exists() && !list("td-d.tsv").exists());
    }

    #[test]
    fn method_storage_refuses_standard_owners_and_conversions() {
        for source in [
            "fn f() { let x: Vec<u8> = Default::default(); }",
            "fn f() { String::new(); }",
            "fn f() { value.to_vec(); }",
            "fn f() { std::sync::Arc::new(3); }",
            "fn f() { vec![0; 42]; }",
        ] {
            assert!(method_source(source).is_err(), "{source}");
        }
        assert!(method_source("fn f() { let x = td_alloc::BudgetVec::with_capacity(b, 4); x.try_push(3); name.push(bytes); scan::Kind::String; }").is_ok());
    }

    #[test]
    fn svg_storage_allows_only_the_quoted_token_pattern() {
        assert!(svg_source("fn f() { match t { Token::String(url) => url } }").is_ok());
        for source in [
            "enum Token { String(Text) }",
            "fn f() { Self::String(value); }",
            "fn f() { String::new(); }",
            "fn f() { values.clone(); }",
            "fn f() { let v: Vec<u8> = Default::default(); }",
        ] {
            assert!(svg_source(source).is_err(), "{source}");
        }
    }

    #[test]
    fn css_storage_allows_only_the_quoted_token_variant() {
        assert!(css_source(
            "enum Token { String(Text) } fn f() { Token::String(value); Self::String(value); }"
        )
        .is_ok());
        for source in [
            "use std::string::String as Text;",
            "fn f() { String::new(); }",
            "fn f() { values.clone(); }",
            "fn f() { let v: Vec<u8> = Default::default(); }",
            "use std::collections::BTreeSet as Set;",
        ] {
            assert!(css_source(source).is_err(), "{source}");
        }
    }

    /// `check` cannot say this: its tree may be of another commit.
    #[test]
    fn every_listed_source_is_in_this_commit() {
        let root = Path::new(env!("CARGO_MANIFEST_DIR")).join("..");
        for path in STORAGE_SOURCES.iter().flat_map(|(paths, _)| *paths) {
            assert!(
                root.join(path).is_file(),
                "{path} is gone; take it off its list"
            );
        }
    }

    #[test]
    fn discovery_checks_untracked_sources_and_refuses_missing_inventory() {
        let temp = crate::test_temp::TempDir::new("allocation-guard").unwrap();
        let root = temp.path();
        fs::create_dir_all(root.join("td-example/src")).unwrap();
        fs::create_dir_all(root.join("td-alloc/src")).unwrap();
        fs::create_dir_all(root.join("td-mta/src/jmap_request")).unwrap();
        for path in TREE_STORAGE_SOURCES
            .iter()
            .chain(CSS_STORAGE_SOURCES)
            .chain(SVG_STORAGE_SOURCES)
            .chain(LAYOUT_STORAGE_SOURCES)
            .chain(UI_STORAGE_SOURCES)
        {
            let file = root.join(path);
            fs::create_dir_all(file.parent().unwrap()).unwrap();
            fs::write(file, "fn storage() {}").unwrap();
        }
        for path in METHOD_STORAGE_SOURCES {
            fs::write(root.join(path), "fn method() {}").unwrap();
        }
        fs::write(root.join("td-mta/src/http_date.rs"), "fn date() {}").unwrap();
        fs::create_dir_all(root.join("td-web/src")).unwrap();
        fs::write(root.join("td-web/src/memory.rs"), "fn memory() {}").unwrap();
        fs::write(root.join("td-web/src/worker.rs"), "fn worker() {}").unwrap();
        fs::write(
            root.join("td-mta/src/https_api_storage.rs"),
            "fn storage() {}",
        )
        .unwrap();
        fs::write(
            root.join("td-alloc/Cargo.toml"),
            include_str!("../../td-alloc/Cargo.toml"),
        )
        .unwrap();
        for (name, text) in [
            ("owned.rs", include_str!("../../td-alloc/src/owned.rs")),
            ("lib.rs", include_str!("../../td-alloc/src/lib.rs")),
            ("raw.rs", include_str!("../../td-alloc/src/raw.rs")),
            ("budget.rs", include_str!("../../td-alloc/src/budget.rs")),
            ("storage.rs", include_str!("../../td-alloc/src/storage.rs")),
        ] {
            fs::write(root.join("td-alloc/src").join(name), text).unwrap();
        }
        fs::write(
            root.join("td-example/Cargo.toml"),
            "[package]\nname = \"td-example\"\n",
        )
        .unwrap();
        fs::write(
            root.join("td-example/src/lib.rs"),
            "fn f() { let x = vec![1]; }",
        )
        .unwrap();
        assert!(check(root).is_err());
        write(root, &["td-alloc".to_string(), "td-example".to_string()]).unwrap();
        assert!(check(root).is_ok());
        let html = root.join("td-html/src/html5/tokenizer.rs");
        fs::write(&html, "fn leaked() { let x = Vec::<u8>::new(); }").unwrap();
        assert!(check(root)
            .unwrap_err()
            .contains("td-html/src/html5/tokenizer.rs"));
        fs::write(html, "fn storage() {}").unwrap();

        // A branch may remove any source a list names.
        for (paths, _) in STORAGE_SOURCES {
            let file = root.join(paths.first().unwrap());
            let text = fs::read_to_string(&file).unwrap();
            fs::remove_file(&file).unwrap();
            check(root).unwrap();
            // What is there and cannot be read is still refused, by name.
            fs::create_dir(&file).unwrap();
            assert!(check(root).unwrap_err().contains(paths.first().unwrap()));
            fs::remove_dir(&file).unwrap();
            fs::write(&file, text).unwrap();
        }

        fs::write(
            root.join("td-example/src/new.rs"),
            "fn g() { let s = format!(\"x\"); }",
        )
        .unwrap();
        assert!(check(root).unwrap_err().contains("new.rs"));
    }

    const BUDGET_ONLY_MANIFEST: &str = "[package]\nname = \"td-js\"\n\n[lib]\ndoctest = false\n\n[dependencies]\ntd-alloc = { path = \"../td-alloc\" }\ntd-math = { path = \"../td-math\" }\n";
    /// Methods spelled like std growth, each on td-alloc's storage or a
    /// type of td-js's own: the false positives budget-only crates shed.
    /// `concat(a, b)`, `join()` and `replace(x)` have arities alloc's
    /// methods of those names do not, and `mem::replace` is core's.
    const BUDGET_ONLY_BODY: &str = "fn f() { heap.collect()?; heap.concat(a, b)?; units.clone().next(); v.try_reserve(1)?; v.try_reserve_exact(1)?; BudgetVec::with_capacity(&b, 4)?; arena.insert(x); s.push(u); ValueKind::String; t.join(); o.replace(x); core::mem::replace(&mut a, b); }";

    fn budget_only_root_dir() -> crate::test_temp::TempDir {
        let temp = crate::test_temp::TempDir::new("allocation-budget-only").unwrap();
        let root = temp.path();
        for name in ["td-js", "td-example"] {
            fs::create_dir_all(root.join(name).join("src")).unwrap();
            fs::write(
                root.join(name).join("src/lib.rs"),
                "//! A crate.\n#![cfg_attr(not(test), no_std)]\n#![forbid(unsafe_code)]\nmod heap;\n#[cfg(test)]\nmod tests;\n#[cfg(test)]\nmod more { use std::vec::Vec; }\n",
            )
            .unwrap();
            fs::write(root.join(name).join("src/heap.rs"), BUDGET_ONLY_BODY).unwrap();
        }
        fs::write(root.join("td-js/Cargo.toml"), BUDGET_ONLY_MANIFEST).unwrap();
        fs::write(
            root.join("td-example/Cargo.toml"),
            "[package]\nname = \"td-example\"\n",
        )
        .unwrap();
        temp
    }

    #[test]
    fn budget_only_crates_shed_method_named_false_positives() {
        let temp = budget_only_root_dir();
        let found = inventory(temp.path()).unwrap();
        assert!(
            !found.keys().any(|(path, _)| path.starts_with("td-js/")),
            "{found:?}"
        );
        // The same body anywhere else still counts every name.
        for operation in [
            "allocating-conversion",
            "unchecked-growth-or-clone",
            "direct-reservation",
            "allocating-constructor",
        ] {
            assert!(
                found.contains_key(&("td-example/src/heap.rs".to_string(), operation.to_string())),
                "{operation}"
            );
        }
    }

    /// alloc's `[T]` and `str` methods stay reachable in a budget-only
    /// crate (td-alloc loads alloc, and its owners deref to slices), so
    /// each is counted there, called as a method of its arity or by
    /// path; so are the allocation macros.
    #[test]
    fn budget_only_crates_count_alloc_inherent_methods() {
        for (body, operation) in [
            ("fn f() { b.to_vec().len(); }", "allocating-conversion"),
            ("fn f() { s.repeat(3); }", "allocating-conversion"),
            ("fn f() { parts.concat(); }", "allocating-conversion"),
            ("fn f() { parts.join(\",\"); }", "allocating-conversion"),
            (
                "fn f() { s.replace(\"a\", \"b\"); }",
                "allocating-conversion",
            ),
            (
                "fn f() { s.replacen(\"a\", \"b\", 1); }",
                "allocating-conversion",
            ),
            ("fn f() { s.to_lowercase(); }", "allocating-conversion"),
            (
                "fn f() { s.to_ascii_uppercase(); }",
                "allocating-conversion",
            ),
            ("fn f() { b.into_boxed_slice(); }", "allocating-conversion"),
            ("fn f() { c.to_string_lossy(); }", "allocating-conversion"),
            ("fn f() { c.into_c_string(); }", "allocating-conversion"),
            ("fn f() { b.into_vec(); }", "allocating-conversion"),
            ("fn f() { s.into_string(); }", "allocating-conversion"),
            ("fn f() { s.into_boxed_bytes(); }", "allocating-conversion"),
            ("fn f() { b.to_vec_in(a); }", "allocating-conversion"),
            ("fn f() { b.to_vec::<>(); }", "allocating-conversion"),
            (
                "fn f() { names.map(str::to_lowercase); }",
                "allocating-conversion",
            ),
            ("fn f() { <[u8]>::to_vec(&b); }", "allocating-conversion"),
            ("fn f() { v.sort(); }", "unchecked-growth-or-clone"),
            (
                "fn f() { v.sort_by(|a, b| a.cmp(b)); }",
                "unchecked-growth-or-clone",
            ),
            (
                "fn f() { v.sort_by_cached_key(|a| *a); }",
                "unchecked-growth-or-clone",
            ),
            ("fn f() { vec![1]; }", "allocation-macro"),
        ] {
            let temp = budget_only_root_dir();
            fs::write(temp.path().join("td-js/src/heap.rs"), body).unwrap();
            let found = inventory(temp.path()).unwrap();
            assert_eq!(
                found.get(&("td-js/src/heap.rs".to_string(), operation.to_string())),
                Some(&1),
                "{body}"
            );
        }
    }

    #[test]
    fn call_arity_counts_top_level_arguments() {
        let arity = |s: &str| call_arity(&tokens(s), 0);
        assert_eq!(arity("()"), Some(0));
        assert_eq!(arity("(a)"), Some(1));
        assert_eq!(arity("(a, f(b, c), [d, e])"), Some(3));
        assert_eq!(arity("(a, b,)"), Some(2));
        assert_eq!(arity("(a"), None);
        assert_eq!(arity("x"), None);
        // Generics nested in a turbofish, and `->` inside one.
        assert_eq!(arity("(make::<Result<A, B>, C>())"), Some(1));
        assert_eq!(arity("(f::<Result<A, B>, C>(x), y)"), Some(2));
        assert_eq!(arity("(make::<fn() -> u8, u8>())"), Some(1));
        assert_eq!(arity("(f::<{ N > 3 }, u8>(), y)"), Some(2));
        // What it cannot tell: a qualified path, a comparison, a closure.
        assert_eq!(arity("(<T as Trait<A, B>>::SEP)"), None);
        assert_eq!(arity("(a < b, c)"), None);
        assert_eq!(arity("(|a, b| a)"), None);
        assert_eq!(arity("(f(a < b, c > d), e)"), Some(2));
        assert_eq!(arity("(a, f::<A)"), None);
    }

    #[test]
    fn budget_only_crates_refuse_every_way_to_a_std_heap() {
        for (body, refusal) in [
            ("extern crate alloc;", "names no extern"),
            ("use alloc::vec::Vec;", "names no alloc"),
            (
                "fn f() { let v = std::vec::Vec::<u8>::new(); }",
                "names no std",
            ),
            (
                "fn f() { let mut v = td_alloc::copy_vec(&a, &[1])?; v.push(2); }",
                "names no copy_vec",
            ),
            (
                "fn f() { td_alloc::push_in(&a, &mut v, 1)?; }",
                "names no push_in",
            ),
            ("include!(\"other.rs\");", "names no include"),
            ("#[path = \"other.rs\"] mod other;", "by a path attribute"),
            (
                "#[cfg_attr(not(test), path = \"../../td-std/src/lib.rs\")] mod other;",
                "by a path attribute",
            ),
            ("mod tests;", "production module tests"),
            ("pub mod benches { }", "production module benches"),
        ] {
            let temp = budget_only_root_dir();
            fs::write(temp.path().join("td-js/src/heap.rs"), body).unwrap();
            let error = inventory(temp.path()).unwrap_err();
            assert!(
                error.contains("td-js/src/heap.rs") && error.contains(refusal),
                "{body}: {error}"
            );
        }
        for (path, text, refusal) in [
            ("td-js/src/lib.rs", "mod heap;", "declares no_std"),
            (
                "td-js/src/lib.rs",
                "#![cfg_attr(feature = \"x\", no_std)]\nmod heap;",
                "declares no_std",
            ),
            (
                "td-js/src/lib.rs",
                "const X: &str = \"#![no_std]\";\nmod heap;",
                "declares no_std",
            ),
            (
                "td-js/src/lib.rs",
                "mod heap;\nmod m { #![no_std] }",
                "declares no_std",
            ),
            (
                "td-js/src/lib.rs",
                "mod heap;\nmod m {\n    #![allow(dead_code)]\n    #![no_std]\n}",
                "declares no_std",
            ),
            ("td-js/src/main.rs", "fn main() {}", "has no src/main.rs"),
            ("td-js/build.rs", "fn main() {}", "has no build.rs"),
            (
                "td-js/Cargo.toml",
                "[package]\nname = \"td-js\"\n[dependencies]\ntd-json = { path = \"../td-json\" }\n",
                "depends only on",
            ),
            (
                "td-js/Cargo.toml",
                "[package]\nname = \"td-js\"\n[dependencies]\ntd-alloc = { path = \"../td-std\", package = \"td-std\" }\n",
                "depends only on",
            ),
            (
                "td-js/Cargo.toml",
                "[package]\nname = \"td-js\"\n[dependencies]\ntd-alloc = { path = \"../td-std\" }\n",
                "depends only on",
            ),
            (
                "td-js/Cargo.toml",
                "[package]\nname = \"td-js\"\n[build-dependencies]\ntd-alloc = { path = \"../td-alloc\" }\n",
                "no [build-dependencies] table",
            ),
            (
                "td-js/Cargo.toml",
                "[package]\nname = \"td-js\"\nbuild = \"gen.rs\"\n",
                "sets no [package] build",
            ),
            (
                "td-js/Cargo.toml",
                "[package]\nname = \"td-js\"\n[lib]\npath = \"lib.rs\"\n",
                "sets no [lib] path",
            ),
            (
                "td-js/Cargo.toml",
                "[package]\nname = \"td-js\"\n[[bin]]\nname = \"x\"\n",
                "no [[bin]] table",
            ),
        ] {
            let temp = budget_only_root_dir();
            fs::write(temp.path().join(path), text).unwrap();
            let error = inventory(temp.path()).unwrap_err();
            assert!(
                error.contains("td-js") && error.contains(refusal),
                "{path}: {error}"
            );
        }
    }
    /// Each public item, impl, alias, trait and enum in `code`, as its
    /// tokens: an item's signature to its body or `;` (a function's
    /// where-clause included), a field to its comma at depth zero, a
    /// `use` to its `;`, and a trait or enum whole.
    fn public_surface(code: &str) -> Vec<Vec<String>> {
        let words = tokens(&td_engine::embed_scan::blank_literals(
            &td_engine::embed_scan::production_code(code),
        ));
        let at = |n: usize| words.get(n).map(String::as_str);
        let mut items = Vec::new();
        let mut i = 0;
        while let Some(word) = at(i) {
            let prev = i.checked_sub(1).and_then(at);
            let starts = (word == "pub" && at(i + 1) != Some("("))
                || (matches!(word, "impl" | "type")
                    && matches!(prev, None | Some("}" | ";" | "{" | "]" | "unsafe")));
            if !starts {
                i += 1;
                continue;
            }
            let (mut paren, mut angle, mut brace) = (0usize, 0usize, 0usize);
            let mut kind = "";
            let mut item = Vec::new();
            while let Some(t) = at(i) {
                item.push(t.to_string());
                let last = i.checked_sub(1).and_then(at);
                i += 1;
                if kind.is_empty() && paren == 0 && matches!(t, "fn" | "use" | "trait" | "enum") {
                    kind = t;
                }
                let whole = matches!(kind, "use" | "trait" | "enum");
                match t {
                    "(" | "[" => paren += 1,
                    ")" | "]" => paren = paren.saturating_sub(1),
                    "<" => angle += 1,
                    ">" if !matches!(last, Some("-" | "=")) => angle = angle.saturating_sub(1),
                    "{" if whole => brace += 1,
                    "}" if brace > 0 => {
                        brace -= 1;
                        if brace == 0 && kind != "use" {
                            break;
                        }
                    }
                    "{" | "}" if paren == 0 => break,
                    ";" if paren == 0 && brace == 0 => break,
                    "," if paren == 0
                        && angle == 0
                        && brace == 0
                        && !matches!(kind, "fn" | "use") =>
                    {
                        break;
                    }
                    _ => {}
                }
            }
            items.push(item);
        }
        items
    }

    /// The std collections a public td-alloc item may not name. `IntoIter`
    /// is spelled by every `IntoIterator` impl, so only a bare one (std's,
    /// imported) counts.
    fn names_std_collection(item: &[String]) -> bool {
        item.iter().enumerate().any(|(i, w)| {
            let prev = i
                .checked_sub(1)
                .and_then(|n| item.get(n))
                .map(String::as_str);
            [
                "Vec",
                "String",
                "VecDeque",
                "Box",
                "Rc",
                "Arc",
                "Cow",
                "BTreeMap",
                "BTreeSet",
                "HashMap",
                "HashSet",
                "BinaryHeap",
                "LinkedList",
                "vec",
                "string",
                "collections",
                "td_std",
            ]
            .contains(&w.as_str())
                || (w == "IntoIter" && !matches!(prev, Some("type" | ":")))
        })
    }

    /// The free functions a helpers source declares public at its top
    /// level, `const`, `unsafe` or `extern` ones included.
    fn public_functions(code: &str) -> Vec<String> {
        let code =
            td_engine::embed_scan::blank_literals(&td_engine::embed_scan::production_code(code));
        code.lines()
            .filter(|line| line.starts_with("pub ") || line.starts_with("pub\t"))
            .filter_map(|line| {
                let words = tokens(line);
                let at = words.iter().position(|w| w == "fn")?;
                let qualified = words
                    .get(1..at)?
                    .iter()
                    .all(|w| matches!(w.as_str(), "const" | "unsafe" | "async" | "extern"));
                qualified.then(|| words.get(at + 1).cloned()).flatten()
            })
            .collect()
    }

    #[test]
    fn td_alloc_surface_reading_sees_whole_items() {
        let found = |code: &str| {
            public_surface(code)
                .iter()
                .filter(|item| names_std_collection(item))
                .count()
        };
        // Parameters past the first line, return types, where-clauses,
        // trait methods, enum variants, fields and the wider collections.
        for code in [
            "impl<K> M<K> {\n    pub fn get<F>(\n        &mut self,\n        key: K,\n        f: F,\n    ) -> Result<&mut Vec<u8>, Error>\n    where\n        F: FnOnce(),\n    {\n    }\n}",
            "pub fn f<F>(x: F) -> u8\nwhere\n    F: Into<u8>,\n    F: Into<Vec<u8>>,\n{\n}",
            "pub trait T {\n    fn f(&self) -> Vec<u8>;\n}",
            "pub enum E {\n    A,\n    B(Vec<u8>),\n}",
            "pub struct S {\n    pub a: u8,\n    pub b: BTreeSet<u8>,\n}",
            "pub struct S(pub HashSet<u8>);",
            "use td_std::vec::IntoIter;\npub fn f() -> IntoIter<u8> {}",
            "pub const fn f() -> BinaryHeap<u8> {}",
        ] {
            assert_eq!(found(code), 1, "{code}");
        }
        for code in [
            "impl<T> IntoIterator for B<T> {\n    type IntoIter = It<T>;\n    fn into_iter(self) -> Self::IntoIter {}\n}",
            "pub(super) fn vector<T>(out: &mut Vec<T>) {}",
            "pub use storage::{\n    Arena, BudgetVec,\n};",
        ] {
            assert_eq!(found(code), 0, "{code}");
        }
        assert_eq!(
            public_functions("pub fn a() {}\npub const fn b() {}\npub unsafe fn c<T>() {}\npub struct D;\npub(super) fn e() {}\n    pub fn method() {}\n"),
            ["a", "b", "c"]
        );
    }

    /// The helpers a budget-only crate may not name are td-alloc's surface
    /// over std collections as far as a reading of its sources finds: its
    /// mounted helpers' public free functions, with no re-export, alias or
    /// module beside them, and no other public item, impl, associated
    /// type, trait or enum of td-alloc naming a std collection.
    #[test]
    fn std_collection_helpers_cover_td_allocs_std_surface() {
        let root = Path::new(env!("CARGO_MANIFEST_DIR")).join("../td-alloc/src");
        let helpers = fs::read_to_string(root.join("lib.rs")).unwrap();
        let mut named = public_functions(&helpers);
        let mut listed = STD_COLLECTION_HELPERS.to_vec();
        named.sort_unstable();
        listed.sort_unstable();
        assert_eq!(named, listed);
        for refused in ["pub use", "pub type", "pub mod"] {
            assert!(!helpers.contains(refused), "{refused}");
        }
        let mut sources = 0;
        for entry in fs::read_dir(&root).unwrap() {
            let path = entry.unwrap().path();
            sources += 1;
            for item in public_surface(&fs::read_to_string(&path).unwrap()) {
                // A listed helper is the one public item that may.
                let helper = item.iter().position(|w| w == "fn").is_some_and(|f| {
                    item.get(f + 1)
                        .is_some_and(|name| STD_COLLECTION_HELPERS.contains(&name.as_str()))
                });
                assert!(
                    helper || !names_std_collection(&item),
                    "{}: {}",
                    path.display(),
                    item.join(" ")
                );
            }
        }
        assert!(sources >= 5);
    }

    #[test]
    fn budget_only_crates_refuse_hidden_mounts_and_aliases() {
        for (body, refusal) in [
            (
                "macro_rules! m { ($($a:tt)*) => { #[$($a)*] mod other; } }",
                "module inside a macro",
            ),
            ("mod r#tests;", "production module tests"),
            // The fragments assemble `#[path = "..."] mod other;`.
            (
                "macro_rules! m { ($p:ident, $e:tt, $f:literal, $k:tt, $n:ident) => { #[$p $e $f] $k $n; }; } m!(path, =, \"../../td-std/src/lib.rs\", mod, other);",
                "module inside a macro",
            ),
            ("fn f() { m![{ mod other; }] }", "module inside a macro"),
            (
                "macro_rules! i { ($m:ident, $b:tt, $f:literal) => { $m $b ($f); } } i!(include, !, \"other.rs\");",
                "names no include",
            ),
            ("mod core { pub mod mem {} }", "core only as the root"),
            ("use crate::shim::core;", "core only as the root"),
            ("use crate::shim::{core::{self}};", "core only as the root"),
            ("use crate::shim as core;", "core only as the root"),
            ("fn f<core>() {}", "core only as the root"),
            ("fn f() { crate::core::mem::replace(a, b, c); }", "core only as the root"),
            ("fn f() { crate::r#core::mem::replace(a, b, c); }", "core only as the root"),
            // A generic parameter shadows the crate: `core::mem` is `str`.
            (
                "fn f<core: ::td_math::M<mem = str>>(s: &str) { core::mem::replace(s, \"a\", \"b\"); }",
                "core only as the root",
            ),
            // The matcher splits the path-shaped invocation and imports
            // a module of `type mem = str;` as `core`.
            (
                "macro_rules! alias { ($c:ident :: $($r:tt)*) => { use self::shim as $c; }; } alias!(core::shim);",
                "core only as the root",
            ),
            ("fn f() { m!(core::mem::swap(a, b)) }", "core only as the root"),
            // A raw name defines or invokes a macro too.
            (
                "macro_rules! r#m { ($($a:tt)*) => { #[$($a)*] mod other; } }",
                "module inside a macro",
            ),
            ("fn f() { r#if!{ mod other; } }", "module inside a macro"),
        ] {
            let temp = budget_only_root_dir();
            fs::write(temp.path().join("td-js/src/heap.rs"), body).unwrap();
            let error = inventory(temp.path()).unwrap_err();
            assert!(error.contains(refusal), "{body}: {error}");
        }
        let temp = budget_only_root_dir();
        fs::write(
            temp.path().join("td-js/src/lib.rs"),
            "#![cfg_attr(any(), x([]#![no_std]))]\nmod heap;",
        )
        .unwrap();
        assert!(inventory(temp.path())
            .unwrap_err()
            .contains("declares no_std"));
        // A macro forwarding its own attributes mounts nothing; arrays
        // are no slices; `core` as a path's root or a whole import is the
        // core crate.
        for body in [
            "macro_rules! m { ($(#[$doc:meta])* $n:ident) => { $(#[$doc])* fn $n() {} } }",
            "type Hash = [u8; 32];",
            "use core::fmt::Write; use core; use ::core::mem; use r#core::cmp; fn f() -> core::cmp::Ordering { S { ops: core::mem::replace(&mut a, b) }; }",
            // `use<..>` imports nothing, so the body's `core` is a root.
            "fn f<'a>() -> impl Sized + use<'a> { core::mem::replace(&mut a, b) }",
        ] {
            let temp = budget_only_root_dir();
            fs::write(temp.path().join("td-js/src/heap.rs"), body).unwrap();
            assert!(
                !inventory(temp.path())
                    .unwrap()
                    .keys()
                    .any(|(path, _)| path.starts_with("td-js/")),
                "{body}"
            );
        }
    }

    /// Any word can name `str` or a slice (an alias, an import, a
    /// projection, `Self`), so every path to an alloc inherent name counts
    /// but `core::mem::replace`; so does such a name anywhere in a macro,
    /// where a fragment can make it a method or a matcher drop its `.`
    /// (a raw-named macro's body included); a field of that name is no
    /// call.
    #[test]
    fn budget_only_crates_count_alloc_inherent_paths_raw_names_and_fragments() {
        for (body, count) in [
            (
                "type S<T> = [T]; type B = S<u8>; fn f() { B::to_vec(&b); }",
                1,
            ),
            (
                "use core::primitive::str as S; fn f() { S::to_lowercase(s); }",
                1,
            ),
            (
                "fn f() { <BudgetVec<u8> as core::ops::Deref>::Target::to_vec(&b); }",
                1,
            ),
            (
                "impl Tr for str { fn f(s: &Self) { Self::repeat(s, 3); } }",
                1,
            ),
            ("use core::mem; fn f() { mem::replace(&mut a, b); }", 1),
            ("fn f() { u8::to_ascii_uppercase(&b); }", 1),
            ("fn f() { core::mem::replace(&mut a, b); }", 0),
            (
                "fn f() { b.r#to_vec(); s.r#repeat(3); str::r#to_lowercase(s); }",
                3,
            ),
            (
                "macro_rules! m { ($a:ident) => { x.$a() } } fn f() { m!(to_vec); }",
                1,
            ),
            // A matcher can drop the `.` or `fn` written before the name.
            (
                "macro_rules! m { (. $n:ident) => { b.$n() } } fn f() { m!(. to_vec); }",
                1,
            ),
            (
                "macro_rules! m { (fn $n:ident) => { b.$n() } } fn f() { m!(fn to_vec); }",
                1,
            ),
            (
                "macro_rules! m { ($r:expr, $a:tt) => { $r.join $a } } fn f() { m!(v, (\",\")); }",
                1,
            ),
            // The body of a raw-named macro is a macro body.
            (
                "macro_rules! r#m { ($r:expr, $a:tt) => { $r.to_vec $a } }",
                1,
            ),
            (
                "fn f() { self.replace = cfg.repeat; node.concat; o.join; }",
                0,
            ),
        ] {
            let temp = budget_only_root_dir();
            fs::write(temp.path().join("td-js/src/heap.rs"), body).unwrap();
            let found = inventory(temp.path()).unwrap();
            let counted: usize = found
                .iter()
                .filter(|((path, _), _)| path == "td-js/src/heap.rs")
                .map(|(_, n)| n)
                .sum();
            assert_eq!(counted, count, "{body}: {found:?}");
        }
    }

    /// A budget-only manifest is read by line; whatever TOML could spell
    /// past that reading is refused.
    #[test]
    fn budget_only_manifests_refuse_keys_the_line_reading_misses() {
        for text in [
            "dependencies.td-std = { path = \"../td-std\" }\n[package]\nname = \"td-js\"\n",
            "lib.path = \"other.rs\"\n[package]\nname = \"td-js\"\n",
            "[package]\nname = \"td-js\"\n\"build\" = \"gen.rs\"\n",
            "[package]\nname = \"td-js\"\n'build' = \"gen.rs\"\n",
            "[package]\nname = \"td-js\"\n[lib]\n\"path\" = \"other.rs\"\n",
            "[package]\nname = \"td-js\"\n[dependencies]\ntd-alloc.path = \"../td-std\"\n",
            "lib = { path = \"other.rs\" }\n[package]\nname = \"td-js\"\n",
            "package = { build = \"gen.rs\" }\n",
            // `build` is still [package]'s: the string ends at `end = """`.
            "[package]\nname = \"td-js\"\ndescription = \"\"\"\n[dev-dependencies]\nend = \"\"\"\nbuild = \"gen.rs\"\n",
            "[package]\nname = \"td-js\"\ndescription = '''\n[dev-dependencies]\nend = '''\nbuild = \"gen.rs\"\n",
            "[package]\nname = \"td-js\"\n[profile.test]\nrustflags = [\"--cfg\", \"x\"]\n",
            "[package]\nname = \"td-js\"\n[profile.test]\noverflow-checks = false\n",
            "[package]\nname = \"td-js\"\n[profile.release]\nopt-level = 2\n",
            "[package]\nname = \"td-js\"\n[profile.test.package.td-alloc]\nopt-level = 2\n",
        ] {
            assert!(budget_only_manifest(text).is_err(), "{text}");
        }
        budget_only_manifest(BUDGET_ONLY_MANIFEST).unwrap();
        budget_only_manifest(&format!(
            "{BUDGET_ONLY_MANIFEST}\n[profile.test]\nopt-level = 2\n"
        ))
        .unwrap();
    }

    #[test]
    fn arity_sees_through_generics_and_counts_macro_fragments() {
        for body in [
            "fn f() { s.replace(f::<A, B>(x), \"y\"); }",
            "fn f() { parts.join(g::<A, B>()); }",
            "fn f() { s.replace($($t)*); }",
            "fn f() { b.to_vec($($t)*); }",
            "fn f() { parts.connect(\",\"); }",
            "fn f() { parts.join(make::<Result<A, B>, C>()); }",
            "fn f() { s.replace(f::<Result<A, B>, C>(x), \"y\"); }",
            "fn f() { parts.join(make::<fn() -> u8, u8>()); }",
            "fn f() { parts.join(<T as Trait<A, B>>::SEP); }",
            "fn f() { parts.join(|a, b| a); }",
        ] {
            let temp = budget_only_root_dir();
            fs::write(temp.path().join("td-js/src/heap.rs"), body).unwrap();
            let found = inventory(temp.path()).unwrap();
            assert_eq!(
                found.get(&(
                    "td-js/src/heap.rs".to_string(),
                    "allocating-conversion".to_string()
                )),
                Some(&1),
                "{body}"
            );
        }
    }
}
