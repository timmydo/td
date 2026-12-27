//! Offline Test262 runner. See TEST262.md for the pin and expectations.
use super::run::{engine, Opts, TestHost};
use super::sha256::{to_base16, Sha256};
use crate::interp::I;
use crate::{Begun, Engine, ErrorKind, Outcome, ParseErrorKind as K, Termination};
use std::collections::BTreeMap;
use std::path::Path;

const TREE: &str = "8aacf97d482acc3766b4633707ad127ce1f99c0abe83d7be1b2bd22f3616c80f";
const EXPECTED: &str = include_str!("../../test262.expected");
type Files = BTreeMap<String, Vec<u8>>;

fn load(root: &Path, dir: &Path, files: &mut Files) {
    for entry in std::fs::read_dir(dir).unwrap() {
        let entry = entry.unwrap();
        let path = entry.path();
        let kind = entry.file_type().unwrap();
        if kind.is_dir() {
            load(root, &path, files)
        } else {
            assert!(kind.is_file());
            let name = path.strip_prefix(root).unwrap().to_str().unwrap();
            if name.ends_with(".js") {
                files.insert(name.to_string(), std::fs::read(path).unwrap());
            }
        }
    }
}

fn digest(files: &Files) -> String {
    let mut h = Sha256::new();
    for (k, v) in files {
        for field in [k.as_bytes(), v] {
            h.update(&(field.len() as u64).to_be_bytes());
            h.update(field);
        }
    }
    to_base16(&h.finalize())
}

#[derive(Debug, Default)]
struct Meta<'a> {
    flags: Vec<&'a str>,
    features: Vec<&'a str>,
    includes: Vec<&'a str>,
    phase: &'a str,
    error: &'a str,
}

impl<'a> Meta<'a> {
    // The pinned corpus uses flow lists and indented block lists.
    fn read(src: &'a str) -> Self {
        let block = src
            .split_once("/*---")
            .unwrap()
            .1
            .split_once("---*/")
            .unwrap()
            .0;
        let mut meta = Self::default();
        let mut field = "";
        let mut negative = false;
        for line in block.split(['\r', '\n']) {
            let mut value = line.trim();
            if value.is_empty() || value.starts_with('#') {
                continue;
            }
            if !line.starts_with(char::is_whitespace) && !line.starts_with('-') {
                let Some((name, v)) = value.split_once(':') else {
                    field = "";
                    continue;
                };
                field = name;
                value = v.trim();
            }
            value = value.split_once('#').map_or(value, |(s, _)| s.trim_end());
            let out = match field {
                "flags" => &mut meta.flags,
                "features" => &mut meta.features,
                "includes" => &mut meta.includes,
                "negative" => {
                    negative = true;
                    let fields = value.trim_start_matches('{').trim_end_matches('}');
                    for item in fields.split(',').map(str::trim).filter(|s| !s.is_empty()) {
                        let (key, v) = item.split_once(':').unwrap();
                        let v = v.trim().trim_matches(['\'', '"']);
                        match key.trim() {
                            "phase" => meta.phase = v,
                            "type" => meta.error = v,
                            _ => panic!("bad negative field {key}"),
                        }
                    }
                    continue;
                }
                _ => continue,
            };
            if value.is_empty() {
                continue;
            }
            let list = value
                .strip_prefix("- ")
                .or_else(|| value.strip_prefix('[')?.strip_suffix(']'))
                .unwrap();
            out.extend(
                list.split(',')
                    .map(|s| s.trim().trim_matches(['\'', '"']))
                    .filter(|s| !s.is_empty()),
            );
        }
        assert_eq!(negative, !meta.phase.is_empty());
        assert_eq!(negative, !meta.error.is_empty());
        assert!(matches!(
            meta.phase,
            "" | "parse" | "runtime" | "resolution"
        ));
        meta
    }

    fn has(&self, f: &str) -> bool {
        self.flags.contains(&f)
    }

    fn excluded(&self) -> bool {
        self.features.iter().any(|s| {
            matches!(
                *s,
                "Atomics"
                    | "SharedArrayBuffer"
                    | "Temporal"
                    | "decorators"
                    | "tail-call-optimization"
                    | "Intl"
            ) || s.starts_with("Intl.")
                || s.starts_with("Intl-")
                || s.starts_with("Atomics.")
                || s.starts_with("SharedArrayBuffer.")
                || s.starts_with("Temporal.")
        })
    }
    fn modes(&self) -> &'static [bool] {
        if self.has("module") || self.has("onlyStrict") {
            &[true]
        } else if self.has("noStrict") || self.has("raw") {
            &[false]
        } else {
            &[false, true]
        }
    }
}

fn negative(e: &Engine, error: &str, reason: crate::Value) -> bool {
    let Some(obj) = reason.object() else {
        return false;
    };
    let proto = e.heap().proto(obj).unwrap();
    let expected = match error {
        "AggregateError" => I::AggregateErrorProto,
        "URIError" => I::UriErrorProto,
        "Error" => I::ErrorProto,
        "SyntaxError" => I::SyntaxErrorProto,
        "ReferenceError" => I::ReferenceErrorProto,
        "TypeError" => I::TypeErrorProto,
        "RangeError" => I::RangeErrorProto,
        "EvalError" => I::EvalErrorProto,
        "Test262Error" => {
            let global = e.intr_obj(I::Global).unwrap();
            let prop = |o, name: &str| {
                super::run::own_props(e, o)
                    .into_iter()
                    .find(|(k, _, _)| k == name)?
                    .1
                    .object()
            };
            return prop(global, "Test262Error")
                .and_then(|f| prop(f, "prototype"))
                .is_some_and(|p| Some(p) == proto);
        }
        _ => panic!("unknown negative type {error}"),
    };
    Some(e.intr_obj(expected).unwrap()) == proto
}

// Resolution is entirely within the digested corpus. Names, including
// the entry, have a stable identity when a graph imports itself.
struct Corpus<'a> {
    files: &'a Files,
    names: std::cell::RefCell<Vec<&'a str>>,
    entry: &'a [u8],
}
impl crate::ModuleLoader for Corpus<'_> {
    fn source(&self, id: usize) -> Option<&[u8]> {
        if id == 0 {
            return Some(self.entry);
        }
        self.files
            .get(*self.names.borrow().get(id)?)
            .map(Vec::as_slice)
    }
    fn url(&self, id: usize) -> Option<&str> {
        self.names.borrow().get(id).copied()
    }
    fn resolve(&self, from: usize, specifier: &[u16]) -> Option<usize> {
        let spec = String::from_utf16(specifier).ok()?;
        let mut path = Path::new(self.url(from)?).parent()?.to_path_buf();
        for part in Path::new(&spec).components() {
            use std::path::Component::*;
            match part {
                CurDir => {}
                ParentDir if path.pop() => {}
                Normal(n) => path.push(n),
                _ => return None,
            }
        }
        let name = path.to_str()?;
        let mut names = self.names.borrow_mut();
        if let Some(i) = names.iter().position(|&n| n == name) {
            return Some(i);
        }
        let (key, _) = self.files.get_key_value(name)?;
        let id = names.len();
        names.push(key);
        Some(id)
    }
}

const SLICE: u64 = 1_000_000;
const RESUMES: u8 = 63;
fn finish(
    e: &mut Engine,
    host: &mut TestHost,
    mut out: Outcome,
    resumes: &mut u8,
) -> Result<Outcome, Termination> {
    while out == Outcome::Suspended && *resumes > 0 {
        *resumes -= 1;
        out = e.resume(host, SLICE)?;
    }
    Ok(out)
}

fn harness_result(out: Outcome) -> Option<char> {
    match out {
        Outcome::Normal => None,
        Outcome::Suspended => Some('L'),
        Outcome::Threw => Some('H'),
    }
}

fn execute(
    name: &str,
    src: &str,
    meta: &Meta,
    strict: bool,
    files: &Files,
) -> Result<char, Termination> {
    let module = meta.has("module");
    if module
        && meta.features.iter().any(|f| {
            matches!(
                *f,
                "import-defer"
                    | "import-attributes"
                    | "source-phase-imports"
                    | "explicit-resource-management"
            )
        })
    {
        return Ok('M');
    }
    let strict_source;
    let script = if strict && !module {
        strict_source = if src.starts_with("#!") {
            let (hash, body) = src
                .split_once(['\n', '\r', '\u{2028}', '\u{2029}'])
                .unwrap_or((src, ""));
            format!("{hash}\n'use strict';\n{body}")
        } else {
            format!("'use strict';\n{src}")
        };
        &strict_source
    } else {
        src
    };
    {
        let budget = td_alloc::Budget::new(64 << 20).unwrap();
        let mut ast = crate::Ast::new(&budget).unwrap();
        let mut scratch = crate::Scratch::new(&budget).unwrap();
        let parse = if module {
            crate::parse_module
        } else {
            crate::parse_script
        };
        match parse(
            script.as_bytes(),
            &super::options(false),
            &mut ast,
            &mut scratch,
        ) {
            Err(err) => {
                return Ok(match err.kind {
                    K::Internal => panic!("parser internal error"),
                    K::OutOfMemory
                    | K::TooDeep
                    | K::TooLarge
                    | K::Lex(ErrorKind::SourceTooLong) => 'L',
                    K::NotSupported(_) => 'U',
                    _ if meta.phase == "parse" && meta.error == "SyntaxError" => 'P',
                    _ => 'S',
                });
            }
            Ok(_) if module && meta.phase == "parse" => return Ok('F'),
            Ok(root) => match crate::compile::compile(&ast, root, &budget) {
                Ok(_) if meta.phase == "parse" => return Ok('F'),
                Ok(_) => {}
                Err(crate::CompileError::Internal) => panic!("compiler internal error"),
                Err(_) => return Ok('L'),
            },
        }
    }
    let (_budget, mut e) = engine(Opts {
        budget: 64 << 20,
        ..Opts::default()
    });
    e.install_test262().unwrap();
    let mut host = TestHost {
        deadline: Some(16_384),
        imports: true,
        ..TestHost::default()
    };
    let mut resumes = RESUMES;
    if !meta.has("raw") {
        let done = meta.has("async").then_some("doneprintHandle.js");
        for name in ["assert.js", "sta.js"]
            .into_iter()
            .chain(done)
            .chain(meta.includes.iter().copied())
        {
            let text = &files[&format!("harness/{name}")];
            let out = e.run_script(&mut host, text, SLICE)?;
            if let Some(code) = harness_result(finish(&mut e, &mut host, out, &mut resumes)?) {
                return Ok(code);
            }
        }
    }
    let loader = Corpus {
        files,
        names: std::cell::RefCell::new(vec![name]),
        entry: script.as_bytes(),
    };
    let mut out = if module {
        e.run_module(&mut host, &loader, 0, SLICE)?
    } else {
        e.run_script(&mut host, script.as_bytes(), SLICE)?
    };
    let link_error = module && e.begun() != Begun::Yes;
    out = finish(&mut e, &mut host, out, &mut resumes)?;
    let entry = if module && out == Outcome::Normal && e.result()?.object().is_some() {
        Some(e.heap.root(e.result()?)?)
    } else {
        None
    };
    for _ in 0..1024 {
        if out != Outcome::Normal {
            break;
        }
        let Some((from, spec)) = e.pending_import()? else {
            break;
        };
        let id = crate::ModuleLoader::resolve(
            &loader,
            from.unwrap_or(0),
            &spec.units().collect::<Vec<_>>(),
        );
        out = e.run_import(&mut host, &loader, id, SLICE)?;
        out = finish(&mut e, &mut host, out, &mut resumes)?;
    }
    if out == Outcome::Normal && e.pending_import()?.is_some() {
        return Ok('L');
    }
    let mut reason = e.result()?;
    if let Some(root) = entry {
        if out == Outcome::Normal {
            let obj = e.heap.rooted(&root)?.object().unwrap();
            match e.heap.class(obj)? {
                crate::heap::object::Class::Promise(crate::heap::promise::Record::Settled {
                    value,
                    rejected: true,
                }) => {
                    reason = *value;
                    out = Outcome::Threw;
                }
                crate::heap::object::Class::Promise(crate::heap::promise::Record::Pending {
                    ..
                }) => return Ok('A'),
                _ => {}
            }
        }
    }
    let expected_phase = if link_error { "resolution" } else { "runtime" };
    Ok(match out {
        Outcome::Normal if !meta.phase.is_empty() => 'F',
        Outcome::Normal
            if meta.has("async")
                && (host
                    .out
                    .lines()
                    .filter(|s| *s == "Test262:AsyncTestComplete")
                    .count()
                    != 1
                    || host.out.contains("Test262:AsyncTestFailure:")) =>
        {
            'A'
        }
        Outcome::Normal => 'P',
        Outcome::Threw if meta.phase == expected_phase && negative(&e, meta.error, reason) => 'P',
        Outcome::Threw => 'F',
        Outcome::Suspended => 'L',
    })
}

fn run(name: &str, bytes: &[u8], files: &Files) -> String {
    if !name.starts_with("test/")
        || name.starts_with("test/intl402/")
        || name.starts_with("test/staging/")
        || name.contains("_FIXTURE")
    {
        return String::new();
    }
    let Ok(src) = std::str::from_utf8(bytes) else {
        panic!("invalid UTF-8 {name}")
    };
    let meta = Meta::read(src);
    if meta.excluded() {
        return String::new();
    }
    meta.modes()
        .iter()
        .map(|&strict| match execute(name, src, &meta, strict, files) {
            Ok(c) => c,
            Err(Termination::OutOfMemory | Termination::Deadline) => 'L',
            Err(t) => panic!("{name} strict={strict} {t:?}"),
        })
        .collect()
}

#[test]
#[ignore = "requires the pinned Test262 corpus"]
fn pinned_suite() {
    let root = std::env::var_os("TD_TEST262_ROOT").unwrap();
    let root = Path::new(&root);
    let mut files = Files::new();
    for dir in ["harness", "test"] {
        load(root, &root.join(dir), &mut files)
    }
    assert_eq!(digest(&files), TREE);
    let mut results = BTreeMap::new();
    std::thread::scope(|scope| {
        let files = &files;
        let tasks: Vec<_> = (0..4)
            .map(|i| {
                std::thread::Builder::new()
                    .stack_size(8 << 20)
                    .spawn_scoped(scope, move || {
                        let mut cases = Vec::new();
                        for (name, src) in files.iter().skip(i).step_by(4) {
                            let status = run(name, src, files);
                            if !status.is_empty() {
                                cases.push((name, status))
                            }
                        }
                        cases
                    })
                    .unwrap()
            })
            .collect();
        for t in tasks {
            results.extend(t.join().unwrap())
        }
    });
    let mut dirs: BTreeMap<&str, Vec<_>> = BTreeMap::new();
    let mut counts = BTreeMap::new();
    for (path, code) in &results {
        dirs.entry(path.rsplit_once('/').unwrap().0)
            .or_default()
            .push((path, code.as_str()));
        for c in code.chars() {
            *counts.entry(c).or_insert(0usize) += 1
        }
    }
    eprintln!("{} files, {counts:?}", results.len());
    let expected: BTreeMap<_, _> = EXPECTED
        .lines()
        .map(|s| s.split_once(' ').unwrap())
        .collect();
    let mut ledger = String::new();
    let mut changes = 0;
    let filter = std::env::var("TD_TEST262_SHOW").ok();
    for (dir, cases) in dirs {
        let mut old = expected.get(dir).copied().unwrap_or("").split_whitespace();
        ledger.push_str(dir);
        for (path, status) in cases {
            if filter.as_ref().is_some_and(|f| path.contains(f)) {
                eprintln!("{path} {status}")
            }
            let before = old.next().unwrap_or("?");
            if before != status {
                if changes < 40 {
                    eprintln!("{path} {before} -> {status}")
                }
                changes += 1
            }
            ledger.push(' ');
            ledger.push_str(status);
        }
        ledger.push('\n');
    }
    if let Some(path) = std::env::var_os("TD_TEST262_RECORD") {
        let mut file = std::fs::File::create_new(path).unwrap();
        std::io::Write::write_all(&mut file, ledger.as_bytes()).unwrap();
    }
    assert!(
        ledger == EXPECTED,
        "{changes} changed expectations or a stale ledger"
    );
}

#[test]
fn resumptions_share_one_allowance() {
    let (_budget, mut e) = engine(Opts::default());
    let mut host = TestHost::default();
    let mut resumes = 1;
    let out = e
        .run_script(&mut host, b"let x=3;x++;if(x!==4) throw 1", 1)
        .unwrap();
    assert_eq!(out, Outcome::Suspended);
    assert_eq!(
        finish(&mut e, &mut host, out, &mut resumes),
        Ok(Outcome::Normal)
    );
    let out = e.run_script(&mut host, b"x++;x++;", 1).unwrap();
    let include = finish(&mut e, &mut host, out, &mut resumes).unwrap();
    assert_eq!(include, Outcome::Suspended);
    assert_eq!(harness_result(include), Some('L'));
    assert_eq!(harness_result(Outcome::Threw), Some('H'));
}

#[test]
fn host_and_modes() {
    let files = Files::from([
        ("harness/assert.js".into(), vec![]),
        (
            "harness/sta.js".into(),
            b"function Test262Error(){}".to_vec(),
        ),
        ("harness/inc.js".into(), b"var ok=true".to_vec()),
        (
            "harness/doneprintHandle.js".into(),
            b"function $DONE(){print('Test262:AsyncTestComplete')}".to_vec(),
        ),
    ]);
    let case = |src: &str| run("test/sample.js", src.as_bytes(), &files);
    assert_eq!(
        case("/*---\nnegative: {phase: parse, type: SyntaxError}\n---*/\n/(/"),
        "PP"
    );
    assert_eq!(case("/*---\n---*/\n/re/"), "PP");
    assert_eq!(
        case("/*---\rincludes: [inc.js]\r---*/\rif(!ok)throw 1"),
        "PP"
    );
    assert_eq!(
        case("/*---\nnegative: {phase: runtime, type: SyntaxError}\n---*/\n1n"),
        "FF"
    );
    assert_eq!(case("/*---\nnegative: {phase: runtime, type: 'TypeError'} # test\n---*/\n$262.detachArrayBuffer({})"),"PP");
    assert_eq!(case("/*---\nnegative:\n  phase: runtime\n  type: Test262Error\n---*/\nthrow new Test262Error()"),"PP");
    assert_eq!(
        case("/*---\nflags: [async]\n---*/\n$DONE(); print('Test262:AsyncTestFailure:Error')"),
        "AA"
    );
    assert_eq!(case("/*---\nfeatures: [Atomics.pause]\n---*/"), "");
    assert_eq!(
        case("#!test\rimplicit = true;\n/*---\nflags: [onlyStrict]\n---*/"),
        "F"
    );
    assert_eq!(case("/*---\nincludes: [inc.js]\n---*/\n$262.gc();$262.evalScript('let a=42');if(!ok || a!==42 || $262.global!==this)throw 1"),"PP");
    assert_eq!(
        case("/*---\nflags:\n  - onlyStrict\n---*/\nwith({}){}"),
        "S"
    );
    assert_eq!(case("/*---\nflags: [raw]\n---*/\nundeclared=1"), "P");
    assert_eq!(case("/*---\nflags: [async,noStrict]\n---*/\n$DONE()"), "P");
    assert_eq!(case("/*---\nflags: [async]\n---*/"), "AA");
    assert_eq!(
        case("/*---\nflags: [async]\n---*/\nPromise.resolve().then($DONE)"),
        "PP"
    );
    assert_eq!(
        case("/*---\nnegative:\n  phase: runtime\n  type: TypeError\n---*/\nnull.x"),
        "PP"
    );
    assert_eq!(
        case("/*---\nnegative:\n  phase: runtime\n  type: SyntaxError\n---*/\nlet x = ;"),
        "SS"
    );
    assert_eq!(
        case("/*---\nnegative:\n  phase: parse\n  type: SyntaxError\n---*/\nlet x = ;"),
        "PP"
    );
    assert_eq!(
        case("/*---\nnegative:\n  phase: parse\n  type: SyntaxError\n---*/\nclass C{}"),
        "FF"
    );
    assert_eq!(
        case("/*---\nnegative:\n  phase: parse\n  type: SyntaxError\n---*/\nfunction* f(){}"),
        "FF"
    );
    assert_eq!(case("/*---\nflags: [module]\n---*/"), "P");
    assert_eq!(case("/*---\nfeatures: [Temporal]\n---*/"), "");
    assert_eq!(case("/*---\n---*/\nimplicit=42"), "PF");
}

#[test]
fn digest_and_ledger_format() {
    let sample = Files::from([("a".to_string(), b"b".to_vec())]);
    assert_eq!(
        digest(&sample),
        "3c9d591045bc8876f9d0399bbfb05c6a412096e906f73278f98406cd5dca86df"
    );
    let mut last = "";
    let mut files = 0;
    for line in EXPECTED.lines() {
        let (dir, list) = line.split_once(' ').unwrap();
        assert!(dir.starts_with("test/") && dir > last);
        last = dir;
        for modes in list.split(' ') {
            assert!((1..=2).contains(&modes.len()));
            assert!(modes.chars().all(|c| "PUSMHFAL".contains(c)));
            files += 1
        }
    }
    assert!(files > 0)
}
