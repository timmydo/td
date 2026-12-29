//! The mesboot step vocabulary and its JSON wire format. The builder owns
//! template expansion, application policy and execution.

use crate::allocation::{self, Alloc};
use crate::application::ApplicationDeclaration;
use crate::json::Json;

pub fn strings(xs: &[&str]) -> Vec<String> {
    xs.iter().map(|x| x.to_string()).collect()
}

pub fn string_array(xs: &[String]) -> Json {
    Json::Arr(xs.iter().map(|x| Json::Str(x.clone())).collect())
}

/// A typed build STEP (the `mesboot` build system, #378 slices 2+3).
/// Steps are DATA — the engine (build::run_mesboot) executes them in order; the
/// only processes spawned are `Run` steps' argv (td interprets NO shell — a
/// configure script runs because its argv names the declared bash input).
/// Every string is a TEMPLATE: `{root}` (the build root), `{src}` ({root}/src,
/// where the primary source is unpacked), `{out}`, `{tools}` (the ToolFarm bin
/// dir, {root}/tools), and `{in:NAME}` (the store path of lock input NAME).
/// An unknown token is a hard error at execution.
#[derive(Clone, Debug, PartialEq, Eq)]
pub enum Step {
    /// Import the pinned Debian root's reviewed libc or GCC runtime files.
    DebianRuntime {
        kind: String,
    },
    /// Spawn argv[0] with argv[1..]; env EXACTLY as given (cleared otherwise —
    /// the chain's `env -i` + MAKEFLAGS= scrubbing, as engine policy); cwd=dir.
    Run {
        argv: Vec<String>,
        env: Vec<(String, String)>,
        dir: String,
    },
    /// Symlink name → target under {tools} (the recipe's PATH farm).
    ToolFarm {
        links: Vec<(String, String)>,
    },
    /// Write a file (wrapper scripts, config.cache, stub makefiles).
    WriteFile {
        path: String,
        content: String,
        exec: bool,
    },
    /// Unpack a source tarball (`.tar`/`.tar.gz`/`.tar.bz2`/`.tar.xz` by
    /// magic bytes) into dest with the ENGINE's own std-only readers — no
    /// tar/gzip/bzip2/xz package in the sandbox at all (re #469: an unpacker
    /// was every rung's excuse for host-tool inputs). `keep_top: false`
    /// strips the single top-level directory (`tar --strip-components=1`);
    /// the engine hard-errors if the tarball has no unique top-level dir.
    Unpack {
        input: String,
        dest: String,
        keep_top: bool,
    },
    /// Copy files (flat) into dest, made user-writable (build trees are written into).
    CopyFiles {
        files: Vec<String>,
        dest: String,
    },
    /// Recursive tree copy (kernel-header overlays, module trees).
    CopyTree {
        from: String,
        dest: String,
    },
    /// Copy one regular file to an exact destination path. `file` is the DATA
    /// side and may name a payload; `to` is inside this build's own output. A
    /// marked payload that upstream publishes as a bare executable rather than
    /// an archive reaches its `/app` entry name only through this step, and the
    /// mode comes from `exec` rather than from the fetched bytes.
    CopyFile {
        file: String,
        to: String,
        exec: bool,
    },
    /// Create and verify deterministic debug companions for every ET_EXEC and
    /// ET_DYN below `root`. `objcopy` is an explicitly declared target tool;
    /// the engine walks the tree and validates GNU build IDs, symbols and line
    /// tables without depending on a shell or host ELF utility.
    SplitDebugTree {
        root: String,
        objcopy: String,
    },
    /// Count hard-link-deduplicated files below every `lib/debug` in `root`,
    /// refuse the compiled ceiling, and write a stable machine-readable report.
    AssertDebugSize {
        root: String,
        report: String,
        scope: String,
        ceiling: u64,
    },
    /// Refuse unless two regular files are byte-identical. Used by bounded
    /// reproducibility oracles without adding a shell or comparison utility.
    CompareFiles {
        left: String,
        right: String,
    },
    /// Stage the transitive ELF-loader and symlink store closure of explicit
    /// roots under `dest`. Script interpreters and data-only `dlopen` paths are
    /// outside this step's graph. Every reachable store item must be a declared
    /// recipe input; the engine rejects ambient or merely transitive paths.
    StageRuntimeClosure {
        roots: Vec<String>,
        dest: String,
    },
    /// Compile builder-authenticated package exports into the image's resolver
    /// registry and compositor launcher table. Expected names are literal
    /// labels; package and runtime paths use the data channel.
    CompileApplicationTables {
        names: Vec<String>,
        packages: Vec<String>,
        runtimes: Vec<String>,
        registry: String,
        launcher: String,
    },
    /// Pack `root` as a deterministic EROFS image at `output` using the
    /// control-plane engine's dependency-free image writer.
    PackErofs {
        root: String,
        output: String,
    },
    /// Write a deterministic manifest of `(name, file)` SHA-256 entries.
    /// Names are artifact labels, while file paths are template-expanded.
    Sha256Manifest {
        output: String,
        entries: Vec<(String, String)>,
    },
    Symlink {
        target: String,
        link: String,
    },
    MkDir {
        path: String,
    },
    /// Create `path` (or resize it) to exactly `bytes`, engine-native.
    ///
    /// A disk image is a file of a declared SIZE and almost entirely hole, and
    /// the shell spelling of that is `dd … count=0 seek=N` — which needs a `dd`
    /// no roster declares, so a recipe reaching for one depends on a tool
    /// nothing checks. This is `set_len(2)`, which is what that `dd` does and
    /// what an installer's destination needs.
    ///
    /// Sparse where the filesystem has holes, which every filesystem td builds
    /// on does; a filesystem without them would allocate `bytes` for real.
    Truncate {
        path: String,
        bytes: u64,
    },
    /// Rewrite glibc text linker scripts under `dir/*.so`, stripping
    /// `<prefix>/lib/` from their member names. Real ELF shared objects are
    /// skipped by the engine's GNU-ld-script marker check.
    RelocateLdScripts {
        dir: String,
        prefix: String,
    },
    /// Assert products exist (and are executable files if exec) — fail HERE with
    /// a named path, not three rungs later.
    Require {
        paths: Vec<String>,
        exec: bool,
    },
    /// Apply literal, fail-closed text edits to a file in place — the host-free
    /// stand-in for `patch`/`sed` (re #469: a td recipe declares neither). Each
    /// edit replaces EVERY occurrence of `from` with `to`, requiring exactly
    /// `expect` (≥ 1) occurrences first, so a drift in the pinned source — or a
    /// transcription slip — reds the build instead of silently doing nothing.
    /// Edits apply in order (an edit sees the previous edits' result). Only
    /// `file` is template-expanded; `from`/`to` are LITERAL source text, so C
    /// braces and `{…}` pass through untouched. The engine also reds an empty
    /// `from`, an `expect` of 0, or any non-ASCII byte in `from`/`to` (the
    /// build-JSON wire reader is Latin-1, so only ASCII round-trips faithfully).
    SubstituteText {
        file: String,
        edits: Vec<TextEdit>,
    },
    /// Assert each product is a FULLY STATIC ELF — no `PT_INTERP` (host loader),
    /// no `DT_NEEDED` (host libc), no `DT_RPATH`/`DT_RUNPATH` — the runtime-
    /// provenance gate for a program that must run without a loader (re #469).
    /// A regression that reintroduced a program interpreter or a `libc.so`
    /// dependency would drag a host loader + glibc back in at run time —
    /// exactly the host-runtime ingress #469 closes. This reds the build,
    /// naming the offending binary and leak, so the leak never reaches a later
    /// recipe. Fails closed on a non-ELF too (the parser rejects bad magic).
    AssertStatic {
        paths: Vec<String>,
    },
    /// Check bounded PE32+ x86-64 EFI headers and a file-backed executable entry.
    AssertEfiApplication {
        path: String,
    },
    /// Validate the complete `files/` tree of a static seeded application.
    /// `entry` is the manifest's `/app/...` path and `runtime` is the declared
    /// payload name, not a template: the builder resolves it only through the
    /// payload map, so this check cannot accidentally reopen the tool channel.
    ValidateStaticApplication {
        entry: String,
        runtime: String,
    },
    /// Validate a foreign dynamic package against one selected runtime without
    /// executing either payload. `library_paths` are reviewed application
    /// search roots. `optional_targets` makes omitted extension trees explicit.
    ValidateDynamicApplication {
        entry: String,
        runtime: String,
        library_paths: Vec<String>,
        optional_targets: Vec<String>,
        optional_links: usize,
    },
}

/// One literal edit within a [`Step::SubstituteText`]: replace every occurrence
/// of `from` with `to`, requiring exactly `expect` (≥ 1) occurrences. `from`/`to`
/// must be ASCII (the build-JSON wire reader is Latin-1).
#[derive(Clone, Debug, PartialEq, Eq)]
pub struct TextEdit {
    pub from: String,
    pub to: String,
    pub expect: usize,
}

impl TextEdit {
    pub fn new(from: &str, to: &str, expect: usize) -> TextEdit {
        TextEdit {
            from: from.into(),
            to: to.into(),
            expect,
        }
    }

    fn to_json(&self) -> Json {
        Json::Obj(vec![
            ("from".into(), Json::Str(self.from.clone())),
            ("to".into(), Json::Str(self.to.clone())),
            // Counts ride as strings because the builder's minimal JSON API
            // intentionally exposes strings, arrays and booleans only.
            ("expect".into(), Json::Str(self.expect.to_string())),
        ])
    }
}

impl Step {
    /// `Run` with an empty env; chain `.env()` for each variable.
    pub fn run(dir: &str, argv: &[&str]) -> Step {
        Step::Run {
            argv: strings(argv),
            env: Vec::new(),
            dir: dir.into(),
        }
    }
    /// Add one env var to a `Run` (no-op on other variants).
    pub fn env(self, k: &str, v: &str) -> Step {
        match self {
            Step::Run { argv, mut env, dir } => {
                env.push((k.into(), v.into()));
                Step::Run { argv, env, dir }
            }
            other => other,
        }
    }
    /// Apply a list of literal, count-checked [`TextEdit`]s to `file` in place.
    pub fn substitute_text(file: &str, edits: Vec<TextEdit>) -> Step {
        Step::SubstituteText {
            file: file.into(),
            edits,
        }
    }
    /// Assert `paths` are fully static ELF binaries (no host loader/libc/run-path).
    pub fn assert_static(paths: &[&str]) -> Step {
        Step::AssertStatic {
            paths: strings(paths),
        }
    }
    /// Apply the target debug-companion policy to an installed package tree.
    pub fn split_debug_tree(root: &str, objcopy: &str) -> Step {
        Step::SplitDebugTree {
            root: root.into(),
            objcopy: objcopy.into(),
        }
    }
    pub fn assert_debug_size(root: &str, report: &str, scope: &str, ceiling: u64) -> Step {
        Step::AssertDebugSize {
            root: root.into(),
            report: report.into(),
            scope: scope.into(),
            ceiling,
        }
    }
    pub fn compare_files(left: &str, right: &str) -> Step {
        Step::CompareFiles {
            left: left.into(),
            right: right.into(),
        }
    }
    pub fn validate_static_application(declaration: &ApplicationDeclaration) -> Step {
        Step::ValidateStaticApplication {
            entry: declaration.entry().to_string(),
            runtime: declaration.runtime().to_string(),
        }
    }
    pub fn validate_dynamic_application(
        declaration: &ApplicationDeclaration,
        library_paths: &[&str],
        optional_targets: &[&str],
        optional_links: usize,
    ) -> Step {
        Step::ValidateDynamicApplication {
            entry: declaration.entry().to_string(),
            runtime: declaration.runtime().to_string(),
            library_paths: strings(library_paths),
            optional_targets: strings(optional_targets),
            optional_links,
        }
    }
    pub fn to_json(&self) -> Json {
        let pair_arr = |xs: &[(String, String)]| {
            Json::Arr(
                xs.iter()
                    .map(|(a, b)| Json::Arr(vec![Json::Str(a.clone()), Json::Str(b.clone())]))
                    .collect(),
            )
        };
        match self {
            Step::Run { argv, env, dir } => Json::Obj(vec![(
                "run".into(),
                Json::Obj(vec![
                    ("argv".into(), string_array(argv)),
                    ("env".into(), pair_arr(env)),
                    ("dir".into(), Json::Str(dir.clone())),
                ]),
            )]),
            Step::ToolFarm { links } => Json::Obj(vec![("toolFarm".into(), pair_arr(links))]),
            Step::WriteFile {
                path,
                content,
                exec,
            } => Json::Obj(vec![(
                "writeFile".into(),
                Json::Obj(vec![
                    ("path".into(), Json::Str(path.clone())),
                    ("content".into(), Json::Str(content.clone())),
                    ("exec".into(), Json::Bool(*exec)),
                ]),
            )]),
            Step::Unpack {
                input,
                dest,
                keep_top,
            } => Json::Obj(vec![(
                "unpack".into(),
                Json::Obj(vec![
                    ("input".into(), Json::Str(input.clone())),
                    ("dest".into(), Json::Str(dest.clone())),
                    ("keepTop".into(), Json::Bool(*keep_top)),
                ]),
            )]),
            Step::CopyFiles { files, dest } => Json::Obj(vec![(
                "copyFiles".into(),
                Json::Obj(vec![
                    ("files".into(), string_array(files)),
                    ("dest".into(), Json::Str(dest.clone())),
                ]),
            )]),
            Step::DebianRuntime { kind } => {
                Json::Obj(vec![("debianRuntime".into(), Json::Str(kind.clone()))])
            }
            Step::CopyTree { from, dest } => Json::Obj(vec![(
                "copyTree".into(),
                Json::Obj(vec![
                    ("from".into(), Json::Str(from.clone())),
                    ("dest".into(), Json::Str(dest.clone())),
                ]),
            )]),
            Step::CopyFile { file, to, exec } => Json::Obj(vec![(
                "copyFile".into(),
                Json::Obj(vec![
                    ("file".into(), Json::Str(file.clone())),
                    ("to".into(), Json::Str(to.clone())),
                    ("exec".into(), Json::Bool(*exec)),
                ]),
            )]),
            Step::SplitDebugTree { root, objcopy } => Json::Obj(vec![(
                "splitDebugTree".into(),
                Json::Obj(vec![
                    ("root".into(), Json::Str(root.clone())),
                    ("objcopy".into(), Json::Str(objcopy.clone())),
                ]),
            )]),
            Step::AssertDebugSize {
                root,
                report,
                scope,
                ceiling,
            } => Json::Obj(vec![(
                "assertDebugSize".into(),
                Json::Obj(vec![
                    ("root".into(), Json::Str(root.clone())),
                    ("report".into(), Json::Str(report.clone())),
                    ("scope".into(), Json::Str(scope.clone())),
                    ("ceiling".into(), Json::Num(ceiling.to_string())),
                ]),
            )]),
            Step::CompareFiles { left, right } => Json::Obj(vec![(
                "compareFiles".into(),
                Json::Obj(vec![
                    ("left".into(), Json::Str(left.clone())),
                    ("right".into(), Json::Str(right.clone())),
                ]),
            )]),
            Step::StageRuntimeClosure { roots, dest } => Json::Obj(vec![(
                "stageRuntimeClosure".into(),
                Json::Obj(vec![
                    ("roots".into(), string_array(roots)),
                    ("dest".into(), Json::Str(dest.clone())),
                ]),
            )]),
            Step::CompileApplicationTables {
                names,
                packages,
                runtimes,
                registry,
                launcher,
            } => Json::Obj(vec![(
                "compileApplicationTables".into(),
                Json::Obj(vec![
                    (
                        "format".into(),
                        Json::Str(crate::launcher::TABLES_FORMAT.into()),
                    ),
                    ("names".into(), string_array(names)),
                    ("packages".into(), string_array(packages)),
                    ("runtimes".into(), string_array(runtimes)),
                    ("registry".into(), Json::Str(registry.clone())),
                    ("launcher".into(), Json::Str(launcher.clone())),
                ]),
            )]),
            Step::PackErofs { root, output } => Json::Obj(vec![(
                "packErofs".into(),
                Json::Obj(vec![
                    ("format".into(), Json::Str(crate::EROFS_FORMAT.into())),
                    ("root".into(), Json::Str(root.clone())),
                    ("output".into(), Json::Str(output.clone())),
                ]),
            )]),
            Step::Sha256Manifest { output, entries } => Json::Obj(vec![(
                "sha256Manifest".into(),
                Json::Obj(vec![
                    ("output".into(), Json::Str(output.clone())),
                    ("entries".into(), pair_arr(entries)),
                ]),
            )]),
            Step::Symlink { target, link } => Json::Obj(vec![(
                "symlink".into(),
                Json::Obj(vec![
                    ("target".into(), Json::Str(target.clone())),
                    ("link".into(), Json::Str(link.clone())),
                ]),
            )]),
            Step::MkDir { path } => Json::Obj(vec![("mkDir".into(), Json::Str(path.clone()))]),
            // The size goes over as a STRING, as every other number in this
            // encoding does: a disk image is bigger than an f64 counts exactly,
            // and a JSON number that rounded would be a destination of the wrong
            // size with nothing to say so.
            Step::Truncate { path, bytes } => Json::Obj(vec![(
                "truncate".into(),
                Json::Obj(vec![
                    ("path".into(), Json::Str(path.clone())),
                    ("bytes".into(), Json::Str(bytes.to_string())),
                ]),
            )]),
            Step::RelocateLdScripts { dir, prefix } => Json::Obj(vec![(
                "relocateLdScripts".into(),
                Json::Obj(vec![
                    ("dir".into(), Json::Str(dir.clone())),
                    ("prefix".into(), Json::Str(prefix.clone())),
                ]),
            )]),
            Step::Require { paths, exec } => Json::Obj(vec![(
                "require".into(),
                Json::Obj(vec![
                    ("paths".into(), string_array(paths)),
                    ("exec".into(), Json::Bool(*exec)),
                ]),
            )]),
            Step::AssertEfiApplication { path } => Json::Obj(vec![(
                "assertEfiApplication".into(),
                Json::Obj(vec![("path".into(), Json::Str(path.clone()))]),
            )]),
            Step::AssertStatic { paths } => Json::Obj(vec![(
                "assertStatic".into(),
                Json::Obj(vec![("paths".into(), string_array(paths))]),
            )]),
            Step::ValidateStaticApplication { entry, runtime } => Json::Obj(vec![(
                "validateStaticApplication".into(),
                Json::Obj(vec![
                    ("entry".into(), Json::Str(entry.clone())),
                    ("runtime".into(), Json::Str(runtime.clone())),
                ]),
            )]),
            Step::ValidateDynamicApplication {
                entry,
                runtime,
                library_paths,
                optional_targets,
                optional_links,
            } => Json::Obj(vec![(
                "validateDynamicApplication".into(),
                Json::Obj(vec![
                    ("entry".into(), Json::Str(entry.clone())),
                    ("runtime".into(), Json::Str(runtime.clone())),
                    ("libraryPaths".into(), string_array(library_paths)),
                    ("optionalTargets".into(), string_array(optional_targets)),
                    (
                        "optionalLinks".into(),
                        Json::Num(optional_links.to_string()),
                    ),
                ]),
            )]),
            Step::SubstituteText { file, edits } => Json::Obj(vec![(
                "substituteText".into(),
                Json::Obj(vec![
                    ("file".into(), Json::Str(file.clone())),
                    (
                        "edits".into(),
                        Json::Arr(edits.iter().map(TextEdit::to_json).collect()),
                    ),
                ]),
            )]),
        }
    }
}

#[derive(Debug, PartialEq, Eq)]
pub enum DecodeError {
    Storage,
    Invalid(&'static str),
    Field(&'static str, &'static str),
}

impl std::fmt::Display for DecodeError {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        match self {
            Self::Storage => f.write_str("step storage refused"),
            Self::Invalid(reason) => f.write_str(reason),
            Self::Field(key, reason) => write!(f, "`{key}' {reason}"),
        }
    }
}

/// Inspect a marker without decoding or copying its input files.
pub fn operation(step: &Json) -> Option<(&str, &Json)> {
    let Json::Obj(entries) = step else {
        return None;
    };
    let [(name, body)] = entries.as_slice() else {
        return None;
    };
    Some((name, body))
}

type Decoded<T> = Result<T, DecodeError>;

fn string(value: Json, key: &'static str) -> Decoded<String> {
    match value {
        Json::Str(text) => Ok(text),
        _ => Err(DecodeError::Field(key, "requires a string")),
    }
}

fn array<T>(
    admission: &Alloc,
    value: Json,
    key: &'static str,
    decode: impl Fn(Json) -> Decoded<T>,
) -> Decoded<Vec<T>> {
    let Json::Arr(items) = value else {
        return Err(DecodeError::Field(key, "requires an array"));
    };
    let mut out =
        allocation::with_capacity_in(admission, items.len()).map_err(|_| DecodeError::Storage)?;
    for item in items {
        allocation::push_in(admission, &mut out, decode(item)?)
            .map_err(|_| DecodeError::Storage)?;
    }
    Ok(out)
}

fn pairs(admission: &Alloc, value: Json, key: &'static str) -> Decoded<Vec<(String, String)>> {
    array(admission, value, key, |item| {
        if let Json::Arr(pair) = item {
            let mut pair = pair.into_iter();
            if let (Some(Json::Str(a)), Some(Json::Str(b)), None) =
                (pair.next(), pair.next(), pair.next())
            {
                return Ok((a, b));
            }
        }
        Err(DecodeError::Field(key, "requires string pairs"))
    })
}

/// Move strings out of the parsed JSON, including large embedded sources.
/// Each field must be consumed once.
struct Fields(Vec<(String, Json)>);

impl Fields {
    fn new(body: Json) -> Decoded<Self> {
        match body {
            Json::Obj(fields) => Ok(Self(fields)),
            _ => Err(DecodeError::Invalid("expected an object")),
        }
    }

    fn take(&mut self, key: &'static str) -> Decoded<Json> {
        let index = self
            .0
            .iter()
            .position(|(k, _)| k == key)
            .ok_or(DecodeError::Field(key, "is missing"))?;
        Ok(self.0.swap_remove(index).1)
    }

    fn finish(self) -> Decoded<()> {
        if self.0.is_empty() {
            Ok(())
        } else {
            Err(DecodeError::Invalid("unexpected field"))
        }
    }

    fn text(&mut self, key: &'static str) -> Decoded<String> {
        string(self.take(key)?, key)
    }

    fn strings(&mut self, admission: &Alloc, key: &'static str) -> Decoded<Vec<String>> {
        array(admission, self.take(key)?, key, |item| {
            string(item, key).map_err(|_| DecodeError::Field(key, "contains a non-string"))
        })
    }

    fn flag(&mut self, key: &'static str) -> Decoded<bool> {
        match self.take(key)? {
            Json::Bool(value) => Ok(value),
            _ => Err(DecodeError::Field(key, "requires a boolean")),
        }
    }

    fn number<T: std::str::FromStr>(&mut self, key: &'static str) -> Decoded<T> {
        match self.take(key)? {
            Json::Num(text) if text.bytes().all(|b| b.is_ascii_digit()) => text.parse().ok(),
            _ => None,
        }
        .ok_or(DecodeError::Field(key, "requires an unsigned number"))
    }

    fn count<T: std::str::FromStr>(&mut self, key: &'static str) -> Decoded<T> {
        let value = self.text(key)?;
        let invalid = DecodeError::Field(key, "requires an unsigned decimal string");
        if !value.bytes().all(|b| b.is_ascii_digit()) {
            return Err(invalid);
        }
        value.parse().map_err(|_| invalid)
    }
}

impl TextEdit {
    fn from_json(value: Json) -> Decoded<Self> {
        let mut fields = Fields::new(value)?;
        let edit = Self {
            from: fields.text("from")?,
            to: fields.text("to")?,
            expect: fields.count("expect")?,
        };
        fields.finish()?;
        Ok(edit)
    }
}

impl Step {
    pub fn from_json(admission: &Alloc, value: Json) -> Decoded<Self> {
        let Json::Obj(mut operations) = value else {
            return Err(DecodeError::Invalid("expected a step object"));
        };
        let [(operation, body)] = operations.as_mut_slice() else {
            return Err(DecodeError::Invalid("expected exactly one step operation"));
        };
        let body = std::mem::replace(body, Json::Null);
        let mut fields = match operation.as_str() {
            "toolFarm" => {
                return Ok(Self::ToolFarm {
                    links: pairs(admission, body, "toolFarm")?,
                })
            }
            "mkDir" => {
                return Ok(Self::MkDir {
                    path: string(body, "mkDir")?,
                })
            }
            "debianRuntime" => {
                return Ok(Self::DebianRuntime {
                    kind: string(body, "debianRuntime")?,
                })
            }
            _ => Fields::new(body)?,
        };
        let step = match operation.as_str() {
            "run" => Self::Run {
                argv: fields.strings(admission, "argv")?,
                env: pairs(admission, fields.take("env")?, "env")?,
                dir: fields.text("dir")?,
            },
            "writeFile" => Self::WriteFile {
                path: fields.text("path")?,
                content: fields.text("content")?,
                exec: fields.flag("exec")?,
            },
            "unpack" => Self::Unpack {
                input: fields.text("input")?,
                dest: fields.text("dest")?,
                keep_top: fields.flag("keepTop")?,
            },
            "copyFiles" => Self::CopyFiles {
                files: fields.strings(admission, "files")?,
                dest: fields.text("dest")?,
            },
            "copyTree" => Self::CopyTree {
                from: fields.text("from")?,
                dest: fields.text("dest")?,
            },
            "copyFile" => Self::CopyFile {
                file: fields.text("file")?,
                to: fields.text("to")?,
                exec: fields.flag("exec")?,
            },
            "splitDebugTree" => Self::SplitDebugTree {
                root: fields.text("root")?,
                objcopy: fields.text("objcopy")?,
            },
            "assertDebugSize" => Self::AssertDebugSize {
                root: fields.text("root")?,
                report: fields.text("report")?,
                scope: fields.text("scope")?,
                ceiling: fields.number("ceiling")?,
            },
            "compareFiles" => Self::CompareFiles {
                left: fields.text("left")?,
                right: fields.text("right")?,
            },
            "stageRuntimeClosure" => Self::StageRuntimeClosure {
                roots: fields.strings(admission, "roots")?,
                dest: fields.text("dest")?,
            },
            "compileApplicationTables" => {
                if fields.text("format")? != crate::launcher::TABLES_FORMAT {
                    return Err(DecodeError::Invalid(
                        "unsupported compileApplicationTables format",
                    ));
                }
                Self::CompileApplicationTables {
                    names: fields.strings(admission, "names")?,
                    packages: fields.strings(admission, "packages")?,
                    runtimes: fields.strings(admission, "runtimes")?,
                    registry: fields.text("registry")?,
                    launcher: fields.text("launcher")?,
                }
            }
            "packErofs" => {
                if fields.text("format")? != crate::EROFS_FORMAT {
                    return Err(DecodeError::Invalid("unsupported packErofs format"));
                }
                Self::PackErofs {
                    root: fields.text("root")?,
                    output: fields.text("output")?,
                }
            }
            "sha256Manifest" => Self::Sha256Manifest {
                output: fields.text("output")?,
                entries: pairs(admission, fields.take("entries")?, "entries")?,
            },
            "symlink" => Self::Symlink {
                target: fields.text("target")?,
                link: fields.text("link")?,
            },
            "truncate" => Self::Truncate {
                path: fields.text("path")?,
                bytes: fields.count("bytes")?,
            },
            "relocateLdScripts" => Self::RelocateLdScripts {
                dir: fields.text("dir")?,
                prefix: fields.text("prefix")?,
            },
            "require" => Self::Require {
                paths: fields.strings(admission, "paths")?,
                exec: fields.flag("exec")?,
            },
            "substituteText" => Self::SubstituteText {
                file: fields.text("file")?,
                edits: array(
                    admission,
                    fields.take("edits")?,
                    "edits",
                    TextEdit::from_json,
                )?,
            },
            "assertStatic" => Self::AssertStatic {
                paths: fields.strings(admission, "paths")?,
            },
            "assertEfiApplication" => Self::AssertEfiApplication {
                path: fields.text("path")?,
            },
            "validateStaticApplication" => Self::ValidateStaticApplication {
                entry: fields.text("entry")?,
                runtime: fields.text("runtime")?,
            },
            "validateDynamicApplication" => Self::ValidateDynamicApplication {
                entry: fields.text("entry")?,
                runtime: fields.text("runtime")?,
                library_paths: fields.strings(admission, "libraryPaths")?,
                optional_targets: fields.strings(admission, "optionalTargets")?,
                optional_links: fields.number("optionalLinks")?,
            },
            _ => return Err(DecodeError::Invalid("unknown step kind")),
        };
        fields.finish()?;
        Ok(step)
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::json::parse;

    #[test]
    fn every_operation_preserves_its_wire_shape() {
        for wire in [
            r#"{"debianRuntime":"kind"}"#,
            r#"{"run":{"argv":["argv"],"env":[["a","b"]],"dir":"dir"}}"#,
            r#"{"toolFarm":[["a","b"]]}"#,
            r#"{"writeFile":{"path":"path","content":"content","exec":true}}"#,
            r#"{"unpack":{"input":"input","dest":"dest","keepTop":true}}"#,
            r#"{"copyFiles":{"files":["files"],"dest":"dest"}}"#,
            r#"{"copyTree":{"from":"from","dest":"dest"}}"#,
            r#"{"copyFile":{"file":"file","to":"to","exec":true}}"#,
            r#"{"splitDebugTree":{"root":"root","objcopy":"objcopy"}}"#,
            r#"{"assertDebugSize":{"root":"root","report":"report","scope":"scope","ceiling":2}}"#,
            r#"{"compareFiles":{"left":"left","right":"right"}}"#,
            r#"{"stageRuntimeClosure":{"roots":["roots"],"dest":"dest"}}"#,
            r#"{"compileApplicationTables":{"format":"launcher-app-id-v1","names":["names"],"packages":["packages"],"runtimes":["runtimes"],"registry":"registry","launcher":"launcher"}}"#,
            r#"{"packErofs":{"format":"zstd-shared-extents-v3","root":"root","output":"output"}}"#,
            r#"{"sha256Manifest":{"output":"output","entries":[["a","b"]]}}"#,
            r#"{"symlink":{"target":"target","link":"link"}}"#,
            r#"{"mkDir":"path"}"#,
            r#"{"truncate":{"path":"path","bytes":"18446744073709551615"}}"#,
            r#"{"relocateLdScripts":{"dir":"dir","prefix":"prefix"}}"#,
            r#"{"require":{"paths":["paths"],"exec":true}}"#,
            r#"{"substituteText":{"file":"file","edits":[{"from":"a","to":"b","expect":"2"}]}}"#,
            r#"{"assertStatic":{"paths":["paths"]}}"#,
            r#"{"assertEfiApplication":{"path":"path"}}"#,
            r#"{"validateStaticApplication":{"entry":"entry","runtime":"runtime"}}"#,
            r#"{"validateDynamicApplication":{"entry":"entry","runtime":"runtime","libraryPaths":["libraryPaths"],"optionalTargets":["optionalTargets"],"optionalLinks":2}}"#,
        ] {
            let value = parse(wire).unwrap();
            let step = Step::from_json(&Alloc::UNLIMITED, value.clone()).unwrap();
            assert_eq!(
                step.to_json().to_canonical(),
                value.to_canonical(),
                "{wire}"
            );
        }
    }

    #[test]
    fn rejects_ambiguous_or_malformed_steps() {
        for wire in [
            r#"{}"#,
            r#"{"mkDir":"a","debianRuntime":"b"}"#,
            r#"{"other":{}}"#,
            r#"{"writeFile":{"path":"p","content":"c","exec":"true"}}"#,
            r#"{"require":{"paths":[]}}"#,
            r#"{"require":{"paths":[],"exec":false,"extra":true}}"#,
            r#"{"toolFarm":[["a"]]}"#,
            r#"{"packErofs":{"format":"zstd-shared-extents-v2","root":"r","output":"o"}}"#,
            r#"{"truncate":{"bytes":"+1","path":"p"}}"#,
            r#"{"truncate":{"bytes":2,"path":"p"}}"#,
            r#"{"truncate":{"bytes":"18446744073709551616","path":"p"}}"#,
            r#"{"substituteText":{"file":"f","edits":[{"from":"a","to":"b","expect":"1","extra":false}]}}"#,
        ] {
            assert!(
                Step::from_json(&Alloc::UNLIMITED, parse(wire).unwrap()).is_err(),
                "{wire}"
            );
        }
    }

    #[test]
    fn decoding_charges_all_collection_storage() {
        let wire = r#"{"run":{"argv":["a"],"env":[["a","b"]],"dir":"."}}"#;
        for attempts in 0..2 {
            assert_eq!(
                Step::from_json(&Alloc::new(attempts), parse(wire).unwrap()),
                Err(DecodeError::Storage)
            );
        }
        assert!(Step::from_json(&Alloc::new(2), parse(wire).unwrap()).is_ok());
        assert!(Step::from_json(&Alloc::UNLIMITED, parse(wire).unwrap()).is_ok());
    }
}
