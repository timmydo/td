//! A source-level allocation debt ratchet, not a type/allocator proof.
use std::collections::BTreeMap;
use std::fs;
use std::path::Path;

type Inventory = BTreeMap<(String, String), usize>;
pub(crate) const INVENTORY: &str = "builder/allocation-debt.tsv";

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
    let code =
        td_engine::embed_scan::blank_literals(&td_engine::embed_scan::production_code(source));
    let tokens = tokens(&code);
    let mut counts = BTreeMap::new();
    for (i, token) in tokens.iter().enumerate() {
        let before = i
            .checked_sub(1)
            .and_then(|n| tokens.get(n))
            .map(String::as_str);
        let next = tokens.get(i + 1).map(String::as_str);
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
        if let Some(category) = category {
            *counts.entry(category.to_string()).or_insert(0) += 1;
        }
    }
    counts
}

fn walk(root: &Path, path: &Path, inventory: &mut Inventory) -> Result<(), String> {
    let meta = fs::symlink_metadata(path).map_err(|e| format!("{}: {e}", path.display()))?;
    if meta.file_type().is_symlink() {
        return Err(format!(
            "allocation scan refuses symlink {}",
            path.display()
        ));
    }
    if meta.is_dir() {
        for entry in fs::read_dir(path).map_err(|e| e.to_string())? {
            let entry = entry.map_err(|e| e.to_string())?;
            let name = entry.file_name();
            if matches!(
                name.to_str(),
                Some("target" | "tests" | "benches" | "examples" | ".git" | ".td-build-cache")
            ) {
                continue;
            }
            walk(root, &entry.path(), inventory)?;
        }
    } else if path.extension().is_some_and(|e| e == "rs") {
        let relative = path
            .strip_prefix(root)
            .map_err(|e| e.to_string())?
            .to_str()
            .ok_or("non-UTF-8 allocation scan path")?
            .to_string();
        let source = fs::read_to_string(path).map_err(|e| format!("{relative}: {e}"))?;
        for (operation, count) in operations(&source) {
            inventory.insert((relative.clone(), operation), count);
        }
    }
    Ok(())
}

fn inventory(root: &Path) -> Result<Inventory, String> {
    let mut out = Inventory::new();
    for entry in fs::read_dir(root).map_err(|e| e.to_string())? {
        let entry = entry.map_err(|e| e.to_string())?;
        let name = entry.file_name();
        let Some(name) = name.to_str() else {
            return Err("non-UTF-8 crate name".into());
        };
        if ["builder", "recipes", "engine", "net"].contains(&name) || name.starts_with("td-") {
            let path = entry.path();
            if path.join("Cargo.toml").is_file() {
                walk(root, &path, &mut out)?;
            }
        }
    }
    if out.is_empty() {
        return Err("allocation inventory is empty".into());
    }
    Ok(out)
}

pub(crate) fn render(root: &Path) -> Result<String, String> {
    let mut text = String::from(
        "# Production allocation debt: path, operation, count. See td-alloc/DESIGN.md.\n",
    );
    for ((path, operation), count) in inventory(root)? {
        use std::fmt::Write;
        writeln!(text, "{path}\t{operation}\t{count}").map_err(|e| e.to_string())?;
    }
    Ok(text)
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

pub(crate) fn check(root: &Path) -> Result<(), String> {
    check_owned_boundary(root)?;
    for path in [
        "td-mta/src/https_api_storage.rs",
        "td-mta/src/http_date.rs",
        "td-web/src/memory.rs",
        "td-web/src/worker.rs",
    ] {
        let source = fs::read_to_string(root.join(path)).map_err(|e| e.to_string())?;
        if path == "td-web/src/worker.rs" {
            worker_source(&source)?;
        } else {
            budgeted_source(&source)?;
        }
    }
    for path in TREE_STORAGE_SOURCES
        .iter()
        .chain(LAYOUT_STORAGE_SOURCES)
        .chain(UI_STORAGE_SOURCES)
    {
        budgeted_source(&fs::read_to_string(root.join(path)).map_err(|e| e.to_string())?)
            .map_err(|error| format!("{path}: {error}"))?;
    }
    let css = CSS_STORAGE_SOURCES.iter().map(|path| (path, false));
    for (path, svg) in css.chain(SVG_STORAGE_SOURCES.iter().map(|path| (path, true))) {
        let source = fs::read_to_string(root.join(path)).map_err(|e| e.to_string())?;
        let checked = if svg {
            svg_source(&source)
        } else {
            css_source(&source)
        };
        checked.map_err(|error| format!("{path}: {error}"))?;
    }
    for path in METHOD_STORAGE_SOURCES {
        method_source(&fs::read_to_string(root.join(path)).map_err(|e| e.to_string())?)
            .map_err(|error| format!("{path}: {error}"))?;
    }
    let recorded =
        fs::read_to_string(root.join(INVENTORY)).map_err(|e| format!("{INVENTORY}: {e}"))?;
    compare(&parse(&recorded)?, &inventory(root)?)
}

const UI_STORAGE_SOURCES: &[&str] = &[
    "td-font/src/prose/cache.rs",
    "td-draw/src/prose/items.rs",
    "td-ui/src/prose/pages.rs",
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
    "td-page/src/paint.rs",
    "td-page/src/paint/gradient.rs",
    "td-page/src/paint/rounded.rs",
    "td-page/src/paint/shadow.rs",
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
    "td-web/src/tabs.rs",
    "td-ui/src/clipboard_text.rs",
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
    "td-mta/src/jmap_request/replica.rs",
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
    for entry in fs::read_dir(&source).map_err(|e| e.to_string())? {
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
        let text = fs::read_to_string(entry.path()).map_err(|e| e.to_string())?;
        owned_source(&name, &text)?;
        seen.push(name);
    }
    if seen.len() != expected.len() {
        return Err("td-alloc: missing allocation source".into());
    }
    let manifest =
        fs::read_to_string(root.join("td-alloc/Cargo.toml")).map_err(|e| e.to_string())?;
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
        fs::create_dir_all(root.join("builder")).unwrap();
        fs::write(root.join(INVENTORY), render(root).unwrap()).unwrap();
        assert!(check(root).is_ok());
        let html = root.join("td-html/src/html5/tokenizer.rs");
        fs::write(&html, "fn leaked() { let x = Vec::<u8>::new(); }").unwrap();
        assert!(check(root)
            .unwrap_err()
            .contains("td-html/src/html5/tokenizer.rs"));
        fs::write(html, "fn storage() {}").unwrap();

        fs::write(
            root.join("td-example/src/new.rs"),
            "fn g() { let s = format!(\"x\"); }",
        )
        .unwrap();
        assert!(check(root).unwrap_err().contains("new.rs"));
    }
}
