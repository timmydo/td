//! The recipe vocabulary as TYPED Rust — a faithful mirror of `tests/ts/td-spec.d.ts`.
//!
//! This is the whole point of moving the package surface off boa/TypeScript: the
//! union types (`BuildSystem`, the `Replacement`/`FileArg`/`Stmt` sums) become
//! Rust enums and the shapes become structs, so `rustc` enforces at compile time
//! exactly what `tsc` enforced via the ambient `.d.ts` — a malformed recipe does
//! not compile, the same property the `ts`/`tsgo-pin` gates buy today. Each type
//! carries a `to_json` producing the SAME JSON shape boa emitted, so the Guile
//! lowering bridge is unchanged (camelCase keys; an optional field is emitted iff
//! it is present, matching boa's "keys present in the object literal").

use crate::application::ApplicationDeclaration;
use crate::json::Json;
use td_engine::launcher::LauncherDeclaration;
use td_engine::permissions::PermissionPolicy;

use td_engine::build_step::{string_array as arr, strings as vs};
pub use td_engine::build_step::{Step, TextEdit};

/// Build systems td knows how to lower (mirrors `BuildSystem` in td-spec.d.ts).
/// `Mesboot` is the typed-STEP executor (#378 slices 2+3): the recipe carries
/// typed `steps` (below) and the engine's build::run_mesboot executes them.
/// The name is historical (it first ran the stage0 bootstrap ladder's rungs)
/// and is part of every derivation's JSON, so renaming it re-keys every output.
#[derive(Clone)]
pub enum BuildSystem {
    Gnu,
    Rust,
    Cmake,
    Mesboot,
    /// The upstream Rust dist TRANSFORM: NOT a compile. It assembles the pinned
    /// rustc/rust-std/Cargo/Clippy release components, links in its declared
    /// runtime (td glibc, gcc-runtime's libgcc_s, zlib), and retargets every
    /// executable onto td's glibc loader. `rust-toolchain` is its one recipe.
    RustDist,
}

impl BuildSystem {
    fn as_str(&self) -> &'static str {
        match self {
            BuildSystem::Gnu => "gnu",
            BuildSystem::Rust => "rust",
            BuildSystem::Cmake => "cmake",
            BuildSystem::Mesboot => "mesboot",
            BuildSystem::RustDist => "rust-dist",
        }
    }
}

/// An upstream source URI — a single URL or a list of mirror URLs (these lower to
/// DIFFERENT source derivations, so the shape is load-bearing — `Source` union).
#[derive(Clone)]
pub enum Uri {
    One(String),
    List(Vec<String>),
}

impl Uri {
    fn to_json(&self) -> Json {
        match self {
            Uri::One(u) => Json::Str(u.clone()),
            Uri::List(us) => Json::Arr(us.iter().map(|u| Json::Str(u.clone())).collect()),
        }
    }
}

/// An upstream source: a URI (or mirror list) + its nix-base32 sha256.
#[derive(Clone)]
pub struct Source {
    pub uri: Uri,
    pub sha256: String,
}

impl Source {
    pub fn one(uri: &str, sha256: &str) -> Source {
        Source {
            uri: Uri::One(uri.into()),
            sha256: sha256.into(),
        }
    }
    pub fn list(uris: &[&str], sha256: &str) -> Source {
        Source {
            uri: Uri::List(vs(uris)),
            sha256: sha256.into(),
        }
    }
    fn to_json(&self) -> Json {
        Json::Obj(vec![
            ("uri".into(), self.uri.to_json()),
            ("sha256".into(), Json::Str(self.sha256.clone())),
        ])
    }
}

/// A td-owned fixed-output source pin. These are the URL/sha256/file triples
/// that used to live in the external source lock directory; recipes carry them as
/// metadata so warmers/checks resolve from the typed catalog instead of an
/// external lock directory. They are intentionally not emitted into build JSON.
#[derive(Clone, Debug, PartialEq, Eq)]
pub struct SourcePin {
    pub key: String,
    pub url: String,
    pub sha256: String,
    pub file: String,
    /// applications/packages.md#the-sandboxed-application-marker: a prebuilt payload that is NOT a
    /// bootstrap seed and never becomes one. The mark rides the SOURCE pin rather than the finished
    /// package, because marking only the output would leave the packaging recipe free to execute
    /// the pinned bytes while building it, and would let a second recipe consume the same archive
    /// and emit an unmarked output.
    ///
    /// PRIVATE where the other four are public, so `mark_foreign` is the single
    /// spelling: a struct literal carrying `foreign: true` would set it without
    /// naming the thing being done, and the whole argument for a method over a
    /// fifth constructor argument is that a trust decision should be greppable
    /// by one token. Every reader is in this crate.
    foreign: bool,
}

impl SourcePin {
    pub fn new(key: &str, url: &str, sha256: &str, file: &str) -> SourcePin {
        SourcePin {
            key: key.into(),
            url: url.into(),
            sha256: sha256.into(),
            file: file.into(),
            foreign: false,
        }
    }

    /// A method rather than a fifth argument to `new`: a bare `true` at a call
    /// site is the least reviewable way to spell a trust decision, and this one
    /// is applications/packages.md#the-sandboxed-application-marker's reviewed exception to "no
    /// foreign binary in the build graph".
    pub fn mark_foreign(mut self) -> SourcePin {
        self.foreign = true;
        self
    }

    pub fn foreign(&self) -> bool {
        self.foreign
    }
}

/// A part of a `string-append`/`format` replacement (`RefPart` in td-spec.d.ts).
#[derive(Clone)]
pub enum RefPart {
    Lit(String),
    Output(String),
    Input(String),
    Var(String),
}

impl RefPart {
    fn to_json(&self) -> Json {
        match self {
            RefPart::Lit(x) => Json::Str(x.clone()),
            RefPart::Output(x) => Json::Obj(vec![("output".into(), Json::Str(x.clone()))]),
            RefPart::Input(x) => Json::Obj(vec![("input".into(), Json::Str(x.clone()))]),
            RefPart::Var(x) => Json::Obj(vec![("var".into(), Json::Str(x.clone()))]),
        }
    }
}

/// A `substitute*` replacement (`Replacement` union in td-spec.d.ts).
#[derive(Clone)]
pub enum Replacement {
    Lit(String),
    Var(String),
    Which(String),
    StringAppend(Vec<RefPart>),
    /// `{ format: [FMT, PART…] }`.
    Format(String, Vec<RefPart>),
}

impl Replacement {
    fn to_json(&self) -> Json {
        match self {
            Replacement::Lit(x) => Json::Str(x.clone()),
            Replacement::Var(x) => Json::Obj(vec![("var".into(), Json::Str(x.clone()))]),
            Replacement::Which(x) => Json::Obj(vec![("which".into(), Json::Str(x.clone()))]),
            Replacement::StringAppend(parts) => Json::Obj(vec![(
                "stringAppend".into(),
                Json::Arr(parts.iter().map(|p| p.to_json()).collect()),
            )]),
            Replacement::Format(fmt, parts) => {
                let mut a = vec![Json::Str(fmt.clone())];
                a.extend(parts.iter().map(|p| p.to_json()));
                Json::Obj(vec![("format".into(), Json::Arr(a))])
            }
        }
    }
}

/// A `substitute*` FILE argument (`FileArg` union in td-spec.d.ts).
#[derive(Clone)]
pub enum FileArg {
    Lit(String),
    List(Vec<String>),
    FindFiles(String, String),
    Cons(Box<FileArg>, Box<FileArg>),
}

impl FileArg {
    fn to_json(&self) -> Json {
        match self {
            FileArg::Lit(x) => Json::Str(x.clone()),
            FileArg::List(xs) => Json::Obj(vec![(
                "list".into(),
                Json::Arr(xs.iter().map(|x| Json::Str(x.clone())).collect()),
            )]),
            FileArg::FindFiles(d, r) => Json::Obj(vec![(
                "findFiles".into(),
                Json::Arr(vec![Json::Str(d.clone()), Json::Str(r.clone())]),
            )]),
            FileArg::Cons(a, b) => Json::Obj(vec![(
                "cons".into(),
                Json::Arr(vec![a.to_json(), b.to_json()]),
            )]),
        }
    }
}

/// One `substitute*` clause `((FROM MATCH-VAR…) TO)` (`Clause` in td-spec.d.ts).
#[derive(Clone)]
pub struct Clause {
    pub from: String,
    pub matches: Option<Vec<String>>,
    pub to: Replacement,
}

impl Clause {
    pub fn new(from: &str, to: Replacement) -> Clause {
        Clause {
            from: from.into(),
            matches: None,
            to,
        }
    }
    pub fn matching(mut self, xs: &[&str]) -> Clause {
        self.matches = Some(vs(xs));
        self
    }
    fn to_json(&self) -> Json {
        let mut o = vec![("from".into(), Json::Str(self.from.clone()))];
        if let Some(m) = &self.matches {
            o.push(("match".into(), arr(m)));
        }
        o.push(("to".into(), self.to.to_json()));
        Json::Obj(o)
    }
}

/// A phase-body statement (`Stmt` union in td-spec.d.ts).
#[derive(Clone)]
pub enum Stmt {
    Substitute {
        file: FileArg,
        clauses: Vec<Clause>,
    },
    LetWhich {
        binds: Vec<(String, String)>,
        body: Vec<Stmt>,
    },
    WithDefaultPortEncodingFalse {
        body: Vec<Stmt>,
    },
}

impl Stmt {
    fn to_json(&self) -> Json {
        match self {
            Stmt::Substitute { file, clauses } => Json::Obj(vec![
                ("substitute".into(), file.to_json()),
                (
                    "clauses".into(),
                    Json::Arr(clauses.iter().map(|c| c.to_json()).collect()),
                ),
            ]),
            Stmt::LetWhich { binds, body } => Json::Obj(vec![
                (
                    "letWhich".into(),
                    Json::Arr(
                        binds
                            .iter()
                            .map(|(n, p)| {
                                Json::Obj(vec![
                                    ("name".into(), Json::Str(n.clone())),
                                    ("prog".into(), Json::Str(p.clone())),
                                ])
                            })
                            .collect(),
                    ),
                ),
                (
                    "body".into(),
                    Json::Arr(body.iter().map(|s| s.to_json()).collect()),
                ),
            ]),
            Stmt::WithDefaultPortEncodingFalse { body } => Json::Obj(vec![
                ("withDefaultPortEncodingFalse".into(), Json::Bool(true)),
                (
                    "body".into(),
                    Json::Arr(body.iter().map(|s| s.to_json()).collect()),
                ),
            ]),
        }
    }
}

/// A flat `substitute*` over one source file (`Substitution` in td-spec.d.ts).
#[derive(Clone)]
pub struct Substitution {
    pub file: String,
    pub from: String,
    pub to: Replacement,
}

impl Substitution {
    pub fn new(file: &str, from: &str, to: Replacement) -> Substitution {
        Substitution {
            file: file.into(),
            from: from.into(),
            to,
        }
    }
    fn to_json(&self) -> Json {
        Json::Obj(vec![
            ("file".into(), Json::Str(self.file.clone())),
            ("from".into(), Json::Str(self.from.clone())),
            ("to".into(), self.to.to_json()),
        ])
    }
}

/// A custom build phase (`Phase` in td-spec.d.ts).
#[derive(Clone)]
pub struct Phase {
    pub position: String,
    pub anchor: String,
    pub name: String,
    pub lambda_args: Option<Vec<String>>,
    pub substitutions: Option<Vec<Substitution>>,
    pub return_true: Option<bool>,
    pub body: Option<Vec<Stmt>>,
}

impl Phase {
    pub fn new(position: &str, anchor: &str, name: &str) -> Phase {
        Phase {
            position: position.into(),
            anchor: anchor.into(),
            name: name.into(),
            lambda_args: None,
            substitutions: None,
            return_true: None,
            body: None,
        }
    }
    pub fn lambda_args(mut self, xs: &[&str]) -> Phase {
        self.lambda_args = Some(vs(xs));
        self
    }
    pub fn substitutions(mut self, xs: Vec<Substitution>) -> Phase {
        self.substitutions = Some(xs);
        self
    }
    pub fn return_true(mut self) -> Phase {
        self.return_true = Some(true);
        self
    }
    pub fn body(mut self, xs: Vec<Stmt>) -> Phase {
        self.body = Some(xs);
        self
    }
    fn to_json(&self) -> Json {
        let mut o = vec![
            ("position".into(), Json::Str(self.position.clone())),
            ("anchor".into(), Json::Str(self.anchor.clone())),
            ("name".into(), Json::Str(self.name.clone())),
        ];
        if let Some(la) = &self.lambda_args {
            o.push(("lambdaArgs".into(), arr(la)));
        }
        if let Some(subs) = &self.substitutions {
            o.push((
                "substitutions".into(),
                Json::Arr(subs.iter().map(|s| s.to_json()).collect()),
            ));
        }
        if let Some(rt) = self.return_true {
            o.push(("returnTrue".into(), Json::Bool(rt)));
        }
        if let Some(body) = &self.body {
            o.push((
                "body".into(),
                Json::Arr(body.iter().map(|s| s.to_json()).collect()),
            ));
        }
        Json::Obj(o)
    }
}

/// A package recipe — the coordinates that determine the build derivation
/// (`Recipe` in td-spec.d.ts). Built with the `gnu`/`rust`/`cmake` constructors
/// plus chained setters; an unset optional field is omitted from the JSON.
#[derive(Clone)]
pub struct Recipe {
    pub name: String,
    pub version: String,
    pub source: Option<Source>,
    /// The MAP KEY (in the `build-plan --auto` source map the runner interns)
    /// that resolves to this recipe's OWN `<name>-source` lock entry (#429) —
    /// distinct from `source` (an actual declared upstream fetch): a recipe's
    /// source may be a pinned tarball interned under another name (e.g.
    /// linux-x86-64 builds from the map key `linux-kernel-source`), so this names
    /// which interned entry to alias in. `None` means the recipe has no source
    /// of its own (e.g. a test that only RUNS a sibling's output) — the
    /// synthesizer then emits no `<name>-source` line at all.
    pub source_input: Option<String>,
    pub build_system: BuildSystem,
    pub inputs: Option<Vec<String>>,
    /// Staged builders (#378): inputs that are themselves td recipes and act as
    /// this rung's COMPILER/tools — the prior rung's output used to build this
    /// one (guix's native-inputs). `build-plan --auto` chains them like inputs.
    pub native_inputs: Option<Vec<String>>,
    /// DATA inputs (applications/packages.md#the-sandboxed-application-marker): declared to be
    /// copied or named rather than built with. `inputs`/`native_inputs` are the tool, compilation
    /// and execution channel; this is the other one, and the split exists because an edge carried
    /// no label saying WHY an input was there — so a check could see "image recipe → firefox" and
    /// not tell payload from compiler.
    ///
    /// It is a channel rather than a predicate over the existing list because
    /// the difference has to be enforceable, not merely readable. What is
    /// ENFORCED is exactly two things: a payload resolves only through its own
    /// `{payload:NAME}` template, which the expander for a step that runs a
    /// command has no name for, and its sandbox bind is `noexec` so it cannot
    /// be executed where it lies. Neither stops a step COPYING a payload and
    /// running or linking the copy; applications/packages.md#the-sandboxed-application-marker
    /// carries that concession and what closing it would cost, and this doc deliberately claims no
    /// more than the two properties above.
    pub payload_inputs: Option<Vec<String>>,
    /// Build inside the Debian build root (TRUST.md, "Debian build root"): the pinned
    /// root is the sandbox's read-only `/`, so steps may run its C tools.
    /// It is not an input: no `{in:...}` names it and no output may
    /// reference it or carry its interpreter.
    pub build_root: bool,
    /// Immutable application-package metadata. The declaration omits identity,
    /// version and provenance; the derivation assembler binds those from this
    /// final Recipe and materializes `{out}/manifest` for application-capable
    /// build systems; bootstrap trust-root systems refuse the declaration.
    pub application: Option<ApplicationDeclaration>,
    /// Authored launcher presentation. The derivation assembler binds the final
    /// recipe name and materializes the canonical export beside the manifest.
    pub application_launcher: Option<LauncherDeclaration>,
    /// Immutable permission defaults compiled into the jail spec. Kept beside,
    /// not inside, the package manifest because an operator override has a
    /// separate lifecycle and the manifest is not a mount plan.
    pub application_permissions: Option<PermissionPolicy>,
    /// The `mesboot` build system's typed step list (#378 slices 2+3).
    pub steps: Option<Vec<Step>>,
    pub configure_flags: Option<Vec<String>>,
    pub make_flags: Option<Vec<String>>,
    pub outputs: Option<Vec<String>>,
    pub phases: Option<Vec<Phase>>,
    pub tests: Option<bool>,
    pub bins: Option<Vec<String>>,
    /// Relative path from the materialized source root to a self-contained Cargo
    /// workspace. No ancestor below the source root may carry another Cargo.toml,
    /// because Cargo could select that ancestor's lock. Absent means the source root
    /// itself, preserving existing recipes.
    pub cargo_subdir: Option<String>,
    pub no_default_features: Option<bool>,
    pub features: Option<Vec<String>>,
    /// The exact number of C and assembly objects a Cargo recipe's build
    /// scripts compile, each header-checked; absent means none.
    pub c_objects: Option<u32>,
    /// Package-owned behavioral/reproducibility checks. The gate runner consumes
    /// these through `td-recipe-eval check-*`; the build path ignores them.
    pub checks: Option<Vec<RecipeCheck>>,
    /// Recipe-owned fixed-output source pins. The recipe/check/feed surfaces
    /// consume these; the build JSON deliberately omits them because `sourceInput`
    /// is the staged input key the builder already understands.
    pub source_pins: Option<Vec<SourcePin>>,
    /// Repo-relative path to the committed Cargo.lock that pins this rust recipe's
    /// crate closure. Under `build-plan --auto` the builder verifies every vendored
    /// `.crate` against this lock's checksums before admitting the closure — the
    /// committed-checksum ingress that lets a rust node build in the graph without
    /// reopening the #469 crate-provenance gate.
    pub cargo_lock: Option<String>,
    /// Link the named binaries as fully static executables: no program
    /// interpreter, no `DT_NEEDED`, no run-path, which is what an application
    /// package's static validator requires of a td-built entry. The runner
    /// then pins Cargo's explicit `--target` so `+crt-static` reaches only
    /// target artifacts, never a proc macro or a build script.
    pub static_link: Option<bool>,
    /// Repo-relative path to an IN-TREE source directory this recipe builds from
    /// (#469 local-source provenance). Set via `local_source`, which also points
    /// `source_input` at this recipe's own `<name>-source` key. The runner
    /// (`td-recipe-eval`) copies the committed tree into the store and interns it
    /// under that key, pinned by the compiled seed-digest table. Like `cargo_lock`
    /// and `source_pins` it is a runner-side concern and is deliberately omitted
    /// from the build JSON — the builder only needs `sourceInput`.
    pub local_source: Option<String>,
    /// Sibling in-tree directories staged beside `local_source` (#469): the
    /// interned seed then holds every tree, the main one included, under its
    /// own basename, and `cargo_subdir` names the main tree's, so a relative
    /// path between them resolves as it does in the checkout. For a crate
    /// whose manifest or sources reach a sibling of their directory, as
    /// td-net reaches `../engine` and `../../td-boot/src`.
    pub local_source_trees: Option<Vec<String>>,
}

#[derive(Clone)]
pub struct RecipeCheck {
    pub script: String,
    pub runner: Option<CheckRunner>,
}

#[derive(Clone, Copy, PartialEq, Eq)]
pub enum CheckRunner {
    BuildOnly,
    RustToolchain,
    Tzdata,
    SshInterop,
    TlsSuite,
}

impl CheckRunner {
    /// The recipes this runner builds beyond its owning recipe's closure.
    /// A check's verdict key and its reach take their closures as well, and
    /// a check run refuses to build any recipe outside the union, so a build
    /// a runner gains without declaring it fails rather than escaping both.
    pub fn extra_builds(self) -> &'static [&'static str] {
        match self {
            // The product proof `td shell`-builds the Rust userland with the
            // toolchain it just made, then runs it under td-sh with td-util's
            // mkdir and td-txt's grep, none of which a Cargo recipe's closure
            // holds (checks/rust_toolchain.rs).
            CheckRunner::RustToolchain => {
                &["ripgrep", "fd", "uutils", "td-sh", "td-util", "td-txt"]
            }
            // The shim, apart from the runner, whose build reads nothing of td.
            CheckRunner::TlsSuite => &["td-tls-peers"],
            CheckRunner::BuildOnly | CheckRunner::Tzdata | CheckRunner::SshInterop => &[],
        }
    }
}

impl RecipeCheck {
    pub fn new(script: &str) -> RecipeCheck {
        RecipeCheck {
            script: script.into(),
            runner: None,
        }
    }

    pub fn with_runner(mut self, runner: CheckRunner) -> RecipeCheck {
        self.runner = Some(runner);
        self
    }
}

impl Recipe {
    fn base(name: &str, version: &str, bs: BuildSystem) -> Recipe {
        Recipe {
            name: name.into(),
            version: version.into(),
            source: None,
            source_input: None,
            build_system: bs,
            inputs: None,
            native_inputs: None,
            payload_inputs: None,
            build_root: false,
            application: None,
            application_launcher: None,
            application_permissions: None,
            steps: None,
            configure_flags: None,
            make_flags: None,
            outputs: None,
            phases: None,
            tests: None,
            bins: None,
            cargo_subdir: None,
            no_default_features: None,
            features: None,
            c_objects: None,
            checks: None,
            source_pins: None,
            cargo_lock: None,
            static_link: None,
            local_source: None,
            local_source_trees: None,
        }
    }
    pub fn gnu(name: &str, version: &str) -> Recipe {
        Recipe::base(name, version, BuildSystem::Gnu)
    }
    pub fn rust(name: &str, version: &str) -> Recipe {
        Recipe::base(name, version, BuildSystem::Rust)
    }
    pub fn cmake(name: &str, version: &str) -> Recipe {
        Recipe::base(name, version, BuildSystem::Cmake)
    }
    /// A typed-step recipe (#378 slices 2+3): `steps` executed by the engine's
    /// build::run_mesboot; `native_inputs` name the recipes it builds on.
    pub fn mesboot(name: &str, version: &str) -> Recipe {
        Recipe::base(name, version, BuildSystem::Mesboot)
    }
    /// The upstream Rust dist transform (`BuildSystem::RustDist`).
    pub fn rust_dist(name: &str, version: &str) -> Recipe {
        Recipe::base(name, version, BuildSystem::RustDist)
    }

    /// Attaches source pins like `inputs` does, and that is not symmetry for its
    /// own sake: `check_runner` resolves pin keys out of `inputs`,
    /// `native_inputs` AND `payload_inputs`, staging each as a seed source — so
    /// a pin named here had its bytes fetched and interned while the recipe
    /// carried no record of it. applications/packages.md#the-sandboxed-application-marker's table
    /// names `nativeInputs` as one of the two channels a marked path must be REFUSED on, and a
    /// channel the recipe cannot see cannot refuse anything. No shipped recipe names a pin key here
    /// today, so this changes no emitted recipe.
    pub fn native_inputs(mut self, xs: &[&str]) -> Recipe {
        self.native_inputs = Some(vs(xs));
        self.add_source_pins_for_keys(xs.iter().copied());
        self
    }
    /// Declare DATA inputs — see `Recipe::payload_inputs`. A path named here is
    /// staged for `Unpack`, `CopyTree`, `CopyFile`, `StageRuntimeClosure`, or
    /// `CompileApplicationTables` to read and has no name in command-step
    /// template expansion.
    pub fn payload_inputs(mut self, xs: &[&str]) -> Recipe {
        self.payload_inputs = Some(vs(xs));
        self
    }
    pub fn build_root(mut self) -> Recipe {
        self.build_root = true;
        self
    }
    pub fn application(mut self, declaration: ApplicationDeclaration) -> Recipe {
        self.application = Some(declaration);
        self
    }
    pub fn application_launcher(mut self, launcher: LauncherDeclaration) -> Recipe {
        self.application_launcher = Some(launcher);
        self
    }
    pub fn application_permissions(mut self, permissions: PermissionPolicy) -> Recipe {
        self.application_permissions = Some(permissions);
        self
    }
    pub fn steps(mut self, xs: Vec<Step>) -> Recipe {
        self.steps = Some(xs);
        self
    }

    pub fn source(mut self, src: Source) -> Recipe {
        self.source = Some(src);
        self
    }
    /// Declare the tool/source MAP KEY this recipe's own `<name>-source` lock
    /// entry resolves from (see `source_input`'s doc comment). A recipe with no
    /// source of its own (a test) simply never calls this.
    pub fn source_input(mut self, key: &str) -> Recipe {
        self.source_input = Some(key.into());
        self.add_source_pin_for_key(key);
        self
    }
    pub fn inputs(mut self, xs: &[&str]) -> Recipe {
        self.inputs = Some(vs(xs));
        self.add_source_pins_for_keys(xs.iter().copied());
        self
    }
    /// Owned-string variant of `inputs`, for a list assembled at runtime.
    pub fn inputs_owned(mut self, xs: Vec<String>) -> Recipe {
        self.add_source_pins_for_keys(xs.iter().map(String::as_str));
        self.inputs = Some(xs);
        self
    }
    pub fn configure_flags(mut self, xs: &[&str]) -> Recipe {
        self.configure_flags = Some(vs(xs));
        self
    }
    pub fn make_flags(mut self, xs: &[&str]) -> Recipe {
        self.make_flags = Some(vs(xs));
        self
    }
    pub fn outputs(mut self, xs: &[&str]) -> Recipe {
        self.outputs = Some(vs(xs));
        self
    }
    pub fn phases(mut self, p: Vec<Phase>) -> Recipe {
        self.phases = Some(p);
        self
    }
    pub fn tests(mut self, t: bool) -> Recipe {
        self.tests = Some(t);
        self
    }
    pub fn bins(mut self, xs: &[&str]) -> Recipe {
        self.bins = Some(vs(xs));
        self
    }
    pub fn cargo_subdir(mut self, path: &str) -> Recipe {
        self.cargo_subdir = Some(path.into());
        self
    }
    pub fn no_default_features(mut self) -> Recipe {
        self.no_default_features = Some(true);
        self
    }
    pub fn c_objects(mut self, count: u32) -> Recipe {
        self.c_objects = Some(count);
        self
    }
    pub fn features(mut self, xs: &[&str]) -> Recipe {
        self.features = Some(vs(xs));
        self
    }
    pub fn checks(mut self, xs: Vec<RecipeCheck>) -> Recipe {
        self.checks = Some(xs);
        self
    }
    pub fn source_pin(mut self, pin: SourcePin) -> Recipe {
        self.push_source_pin(pin);
        self
    }
    /// Name the committed Cargo.lock (repo-relative) that pins this rust recipe's
    /// crate closure for the `--auto` committed-checksum vendor gate.
    pub fn cargo_lock(mut self, path: &str) -> Recipe {
        self.cargo_lock = Some(path.into());
        self
    }
    /// Link the named binaries fully static; see the `static_link` field.
    pub fn static_link(mut self) -> Recipe {
        self.static_link = Some(true);
        self
    }
    /// Build this recipe from an IN-TREE source directory (repo-relative `path`),
    /// interned as its own `<name>-source` seed input by the runner (#469
    /// local-source provenance). Unlike `source`/`source_input` this declares NO
    /// fixed-output fetch: the bytes are the committed tree, pinned by the compiled
    /// seed-digest table. Sets `source_input` directly (no fetch pin) so the build
    /// plan aliases in the interned tree under `<name>-source`.
    pub fn local_source(mut self, path: &str) -> Recipe {
        self.source_input = Some(format!("{}-source", self.name));
        self.local_source = Some(path.into());
        self
    }
    /// Stage these repo-relative directories beside the `local_source` crate;
    /// see `local_source_trees`. Every tree is hashed into the seed and into
    /// the build fingerprint exactly as the main one is.
    pub fn local_source_trees(mut self, trees: &[&str]) -> Recipe {
        self.local_source_trees = Some(trees.iter().map(|tree| (*tree).to_string()).collect());
        self
    }
    pub fn source_pins(mut self, pins: Vec<SourcePin>) -> Recipe {
        for pin in pins {
            self.push_source_pin(pin);
        }
        self
    }

    fn add_source_pins_for_keys<'a, I>(&mut self, keys: I)
    where
        I: IntoIterator<Item = &'a str>,
    {
        for key in keys {
            self.add_source_pin_for_key(key);
        }
    }

    fn add_source_pin_for_key(&mut self, key: &str) {
        if let Some(pin) = crate::source_pins::by_key(key) {
            self.push_source_pin(pin);
        }
    }

    fn push_source_pin(&mut self, pin: SourcePin) {
        let pins = self.source_pins.get_or_insert_with(Vec::new);
        if let Some(existing) = pins.iter_mut().find(|existing| existing.key == pin.key) {
            // Dedup by key is pre-existing; dropping the newcomer's MARK with it
            // would not be. Two pins under one key disagreeing about
            // applications/packages.md#the-sandboxed-application-marker's answer is a conflict
            // either order could hide, so the taint sticks to the pin that is kept.
            existing.foreign |= pin.foreign();
            return;
        }
        pins.push(pin);
    }

    /// Whether this recipe's own source is a
    /// applications/packages.md#the-sandboxed-application-marker foreign payload.
    ///
    /// COMPUTED from the pins rather than cached beside them: `source_pins` is
    /// public and consumers hold it, so a cache is a second answer that anything
    /// appending to the vector — or flipping a mark on a pin already in it —
    /// silently desyncs. There is one source of truth and this reads it.
    ///
    /// It has to exist at all because `to_json` deliberately DROPS `source_pins`
    /// (`source_pins_are_recipe_metadata_not_build_json`): a pin is how a recipe
    /// was authored, and emitting pins into the build JSON would change every
    /// derivation hash in the tree. So the mark crosses that wall on its own key,
    /// or the rule holds in only one of the two places a plan is built.
    pub fn is_foreign(&self) -> bool {
        self.source_pins
            .as_ref()
            .is_some_and(|pins| pins.iter().any(|pin| pin.foreign()))
            || self.flathub_runtime().is_some()
    }

    /// The Flathub runtime ref td-app fetches for this application
    /// (applications/updates.md#flathub-applications): its name is in td-engine's declaration table
    /// under the runtime policy it declares, and it stages no runtime. The
    /// builder applies the same rule. Such a package runs foreign bytes it
    /// does not carry, so it is foreign without a foreign pin.
    pub fn flathub_runtime(&self) -> Option<&'static str> {
        let declaration = self.application.as_ref()?;
        let source = td_engine::flathub_app::flathub_source(&self.name)
            .filter(|source| source.runtime.name == declaration.runtime())?;
        let staged = self
            .payload_inputs
            .as_ref()
            .is_some_and(|inputs| inputs.iter().any(|input| input == declaration.runtime()));
        (!staged).then_some(source.runtime.exact_ref)
    }

    /// Whether `source_input` itself resolves to a foreign pin. A recipe may be
    /// foreign because some other attached pin is foreign, so the aggregate mark
    /// cannot decide how its own source is staged.
    pub fn is_foreign_source(&self) -> bool {
        let Some(source) = &self.source_input else {
            return false;
        };
        let canonical = crate::source_pins::by_key(source)
            .map(|pin| pin.key)
            .unwrap_or_else(|| source.clone());
        self.source_pins
            .as_ref()
            .is_some_and(|pins| pins.iter().any(|pin| pin.key == canonical && pin.foreign()))
    }

    /// The build system as its JSON/lowering token ("gnu"/"rust"/"cmake"/"mesboot").
    pub fn build_system_name(&self) -> &'static str {
        self.build_system.as_str()
    }

    pub fn to_json(&self) -> Json {
        let mut o = vec![
            ("name".into(), Json::Str(self.name.clone())),
            ("version".into(), Json::Str(self.version.clone())),
        ];
        if let Some(src) = &self.source {
            o.push(("source".into(), src.to_json()));
        }
        if let Some(k) = &self.source_input {
            o.push(("sourceInput".into(), Json::Str(k.clone())));
        }
        o.push((
            "buildSystem".into(),
            Json::Str(self.build_system.as_str().into()),
        ));
        if let Some(x) = &self.inputs {
            o.push(("inputs".into(), arr(x)));
        }
        if let Some(x) = &self.native_inputs {
            o.push(("nativeInputs".into(), arr(x)));
        }
        // Emitted only when declared, so every recipe that has none hashes
        // exactly as it did — this key must not rebuild the world to land.
        if let Some(x) = &self.payload_inputs {
            o.push(("payloadInputs".into(), arr(x)));
        }
        // Emitted only when set, like `payloadInputs`.
        if self.build_root {
            o.push(("buildRoot".into(), Json::Str("debian".into())));
        }
        // Likewise emitted only when TRUE, and never as `false`: the mark must
        // cross into the build JSON (applications/packages.md#the-sandboxed-application-marker —
        // `build_plan_auto` sees nothing else), and a `"foreign":false` on every recipe would
        // change every derivation hash in the tree to say what their absence already says.
        if self.is_foreign() {
            o.push(("foreign".into(), Json::Bool(true)));
        }
        // Source-specific because the aggregate `foreign` mark can come from a
        // different attached pin. The builder uses this to withhold only the
        // prebuilt source from its command-visible map.
        if self.is_foreign_source() {
            o.push(("foreignSource".into(), Json::Bool(true)));
        }
        if let Some(application) = &self.application {
            o.push(("application".into(), application.to_json()));
        }
        if let Some(launcher) = &self.application_launcher {
            o.push(("applicationLauncher".into(), launcher.to_json()));
        }
        if let Some(permissions) = &self.application_permissions {
            o.push((
                "applicationPermissions".into(),
                Json::Str(permissions.to_keyfile()),
            ));
        }
        if let Some(x) = &self.steps {
            o.push((
                "steps".into(),
                Json::Arr(x.iter().map(|s| s.to_json()).collect()),
            ));
        }
        if let Some(x) = &self.configure_flags {
            o.push(("configureFlags".into(), arr(x)));
        }
        if let Some(x) = &self.make_flags {
            o.push(("makeFlags".into(), arr(x)));
        }
        if let Some(x) = &self.outputs {
            o.push(("outputs".into(), arr(x)));
        }
        if let Some(x) = &self.phases {
            o.push((
                "phases".into(),
                Json::Arr(x.iter().map(|p| p.to_json()).collect()),
            ));
        }
        if let Some(t) = self.tests {
            o.push(("tests".into(), Json::Bool(t)));
        }
        if let Some(x) = &self.bins {
            o.push(("bins".into(), arr(x)));
        }
        if let Some(path) = &self.cargo_subdir {
            o.push(("cargoSubdir".into(), Json::Str(path.clone())));
        }
        if let Some(b) = self.no_default_features {
            o.push(("noDefaultFeatures".into(), Json::Bool(b)));
        }
        if let Some(x) = &self.features {
            o.push(("features".into(), arr(x)));
        }
        if let Some(count) = self.c_objects {
            o.push(("cObjects".into(), Json::Num(count.to_string())));
        }
        if let Some(l) = &self.cargo_lock {
            o.push(("cargoLock".into(), Json::Str(l.clone())));
        }
        if let Some(static_link) = self.static_link {
            o.push(("staticLink".into(), Json::Bool(static_link)));
        }
        Json::Obj(o)
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn leaf_recipe_emits_expected_shape() {
        let r = Recipe::gnu("fixture", "1.0").source(Source::one(
            "mirror://gnu/fixture/fixture-1.0.tar.gz",
            "1aqq1379syjckf0wdn9vs6wfbapnj9zfikhiykf29k4jq9nrk6js",
        ));
        assert_eq!(
            r.to_json().to_canonical(),
            r#"{"buildSystem":"gnu","name":"fixture","source":{"sha256":"1aqq1379syjckf0wdn9vs6wfbapnj9zfikhiykf29k4jq9nrk6js","uri":"mirror://gnu/fixture/fixture-1.0.tar.gz"},"version":"1.0"}"#
        );
    }

    #[test]
    fn optional_fields_are_omitted_when_unset() {
        let r = Recipe::rust("cat", "0.9.0").bins(&["cat"]);
        // no source / inputs / tests keys
        assert_eq!(
            r.to_json().to_canonical(),
            r#"{"bins":["cat"],"buildSystem":"rust","name":"cat","version":"0.9.0"}"#
        );
    }

    #[test]
    fn cargo_lock_and_static_link_are_explicit_recipe_data() {
        let plain = Recipe::rust("tool", "1.0")
            .bins(&["tool"])
            .cargo_lock("recipes/locks/tool/Cargo.lock");
        assert_eq!(
            plain.to_json().to_canonical(),
            r#"{"bins":["tool"],"buildSystem":"rust","cargoLock":"recipes/locks/tool/Cargo.lock","name":"tool","version":"1.0"}"#
        );
        assert_eq!(
            plain.static_link().to_json().to_canonical(),
            r#"{"bins":["tool"],"buildSystem":"rust","cargoLock":"recipes/locks/tool/Cargo.lock","name":"tool","staticLink":true,"version":"1.0"}"#
        );
    }

    #[test]
    fn rust_workspace_selection_is_explicit_recipe_data() {
        let r = Recipe::rust("tool", "1.0")
            .bins(&["tool"])
            .cargo_subdir("nested");
        assert_eq!(
            r.to_json().to_canonical(),
            r#"{"bins":["tool"],"buildSystem":"rust","cargoSubdir":"nested","name":"tool","version":"1.0"}"#
        );
    }

    /// The payload channel is a SEPARATE key, and its absence is byte-identical
    /// to the shape that existed before it — otherwise landing
    /// applications/packages.md#the-sandboxed-application-marker's channel would change every
    /// derivation hash in the tree for a metadata reason, which is the same argument that keeps
    /// `source_pins` out of this JSON.
    #[test]
    fn the_payload_channel_is_its_own_key_and_costs_nothing_unset() {
        let plain = Recipe::gnu("fixture", "1.0").inputs(&["gcc"]);
        assert_eq!(
            plain.to_json().to_canonical(),
            r#"{"buildSystem":"gnu","inputs":["gcc"],"name":"fixture","version":"1.0"}"#,
            "a recipe declaring no payload must hash exactly as it did before"
        );
        // Declared, it is neither merged into `inputs` nor able to displace one:
        // the two lists travel side by side, which is the whole point of the
        // channel — an edge that says WHY it is there.
        let with = plain.clone().payload_inputs(&["firefox"]);
        assert_eq!(
            with.to_json().to_canonical(),
            r#"{"buildSystem":"gnu","inputs":["gcc"],"name":"fixture","payloadInputs":["firefox"],"version":"1.0"}"#
        );
    }

    /// Like the payload channel, the build root costs nothing unset.
    #[test]
    fn the_build_root_is_its_own_key_and_costs_nothing_unset() {
        let plain = Recipe::mesboot("fixture", "1.0");
        assert_eq!(
            plain.to_json().to_canonical(),
            r#"{"buildSystem":"mesboot","name":"fixture","version":"1.0"}"#
        );
        assert_eq!(
            plain.build_root().to_json().to_canonical(),
            r#"{"buildRoot":"debian","buildSystem":"mesboot","name":"fixture","version":"1.0"}"#
        );
    }

    #[test]
    fn an_application_declaration_carries_no_snapshot_of_final_recipe_answers() {
        let declaration = ApplicationDeclaration::new("runtime", "/app/bin/app").unwrap();
        let mut recipe = Recipe::gnu("before", "1")
            .application(declaration)
            .source_pin(SourcePin::new("app-source", "u", "s", "f").mark_foreign());
        recipe.name = "after".into();
        recipe.version = "2".into();
        let json = recipe.to_json();
        assert_eq!(
            json.to_canonical(),
            r#"{"application":{"entry":"/app/bin/app","runtime":"runtime"},"buildSystem":"gnu","foreign":true,"name":"after","version":"2"}"#
        );
        let application = json.get("application").unwrap();
        assert!(application.get("name").is_none());
        assert!(application.get("version").is_none());
        assert!(application.get("provenance").is_none());
    }

    /// applications/packages.md#the-sandboxed-application-marker's containment edge must attach NO
    /// pin, and that is what keeps the taint off it: `inputs`, `native_inputs` and `source_input`
    /// all attach, so an image naming a payload as DATA would otherwise be marked for the payload's
    /// own pin — making `root.erofs`, the deployment and td foreign outputs, which
    /// applications/packages.md#the-sandboxed-application-marker calls absurd and the end of the
    /// closure query.
    #[test]
    fn the_containment_edge_attaches_no_source_pin() {
        // A REAL pin key: with a made-up one nothing attaches on any channel and
        // the test cannot tell a channel that attaches from one that does not.
        const REAL: &str = "zlib-x86-64-source";
        assert!(crate::source_pins::by_key(REAL).is_some(), "fixture guard");
        let data = Recipe::gnu("image", "1").payload_inputs(&[REAL]);
        assert!(
            data.source_pins.is_none(),
            "the DATA channel must not attach a pin"
        );
        assert!(!data.is_foreign());
        let tool = Recipe::gnu("builder", "1").inputs(&[REAL]);
        assert_eq!(tool.source_pins.as_ref().map(Vec::len), Some(1));
    }

    #[test]
    fn recipe_checks_are_not_build_json() {
        let r = Recipe::gnu("fixture", "1.0").checks(vec![RecipeCheck::new("echo ok")]);
        assert_eq!(
            r.to_json().to_canonical(),
            r#"{"buildSystem":"gnu","name":"fixture","version":"1.0"}"#
        );
    }

    #[test]
    fn source_pins_are_recipe_metadata_not_build_json() {
        let r = Recipe::gnu("zlib", "1.3.1").source_input("zlib-x86-64-source");
        assert_eq!(r.source_pins.as_ref().unwrap().len(), 1);
        assert_eq!(
            r.to_json().to_canonical(),
            r#"{"buildSystem":"gnu","name":"zlib","sourceInput":"zlib-x86-64-source","version":"1.3.1"}"#
        );
    }

    /// applications/packages.md#the-sandboxed-application-marker's mark crosses the wall the test
    /// above keeps `source_pins` behind. The pin is the source of truth and stays out of the build
    /// JSON; the derived flag is what `build_plan_auto` — which sees the emitted JSON and nothing
    /// else — has to read, so a landing that marked the pin and stopped would enforce the rule in
    /// one of the two places a plan is built.
    #[test]
    fn a_foreign_pin_marks_the_recipe_and_the_mark_reaches_the_build_json() {
        let pin = SourcePin::new("app-source", "u", "s", "f").mark_foreign();
        let r = Recipe::gnu("app", "1.0").source_pin(pin);
        assert!(r.is_foreign());
        assert_eq!(
            r.to_json().to_canonical(),
            r#"{"buildSystem":"gnu","foreign":true,"name":"app","version":"1.0"}"#
        );
        // An ordinary pin attached afterwards describes ITSELF, not the recipe.
        let both = r.source_pin(SourcePin::new("zlib", "u", "s", "f"));
        assert!(both.is_foreign(), "an ordinary pin must not clear the mark");
        // ...and in the other order, since `inputs` attaches pins too.
        let ordinary_first = Recipe::gnu("app", "1.0")
            .source_pin(SourcePin::new("zlib", "u", "s", "f"))
            .source_pin(SourcePin::new("app-source", "u", "s", "f").mark_foreign());
        assert!(ordinary_first.is_foreign());
    }

    #[test]
    fn the_source_specific_mark_distinguishes_an_own_source_from_another_pin() {
        let seed = Recipe::mesboot("seed", "1").source_input("ripgrep-seed-source");
        assert!(seed.is_foreign());
        assert!(seed.is_foreign_source());
        assert_eq!(
            seed.to_json().to_canonical(),
            r#"{"buildSystem":"mesboot","foreign":true,"foreignSource":true,"name":"seed","sourceInput":"ripgrep-seed-source","version":"1"}"#
        );

        let other = Recipe::mesboot("other", "1")
            .source_input("zlib-x86-64-source")
            .inputs(&["ripgrep-seed-source"]);
        assert!(
            other.is_foreign(),
            "the aggregate mark still sees the other pin"
        );
        assert!(!other.is_foreign_source());
        assert!(other.to_json().get("foreignSource").is_none());
    }

    /// The taint is STICKY under dedup, both orders. `push_source_pin` drops a
    /// pin whose key it already holds — pre-existing and right — but dropping
    /// its MARK with it would let the answer depend on which of two pins under
    /// one key happened to arrive first.
    #[test]
    fn deduplicating_two_pins_under_one_key_keeps_the_mark() {
        let plain = SourcePin::new("k", "u", "s", "f");
        let marked = SourcePin::new("k", "u", "s", "f").mark_foreign();
        let marked_second = Recipe::gnu("app", "1.0")
            .source_pin(plain.clone())
            .source_pin(marked.clone());
        assert!(
            marked_second.is_foreign(),
            "a foreign pin discarded as a duplicate must still mark the recipe"
        );
        let marked_first = Recipe::gnu("app", "1.0")
            .source_pin(marked)
            .source_pin(plain);
        assert!(marked_first.is_foreign());
        // Still one pin: this is the dedup, not a second entry.
        assert_eq!(marked_second.source_pins.as_ref().map(Vec::len), Some(1));
    }

    /// `source_pins` is public and consumers hold it, so the answer must be
    /// READ from it rather than cached beside it — a cache is a second answer
    /// that appending to the vector, or flipping a mark on a pin already in it,
    /// silently desyncs.
    #[test]
    fn the_answer_is_read_from_the_pins_not_cached_beside_them() {
        let mut r = Recipe::gnu("app", "1.0").source_pin(SourcePin::new("k", "u", "s", "f"));
        assert!(!r.is_foreign());
        if let Some(pins) = r.source_pins.as_mut() {
            if let Some(pin) = pins.first_mut() {
                pin.foreign = true;
            }
        }
        assert!(
            r.is_foreign(),
            "mutating a held pin must change the recipe's answer"
        );
        assert!(r.to_json().to_canonical().contains(r#""foreign":true"#));
    }

    /// Landing the mark rebuilds nothing: the key is emitted only when TRUE, so
    /// every recipe in the tree hashes exactly as it did. `false` would be the
    /// same statement as the key's absence and would change every hash to make
    /// it.
    #[test]
    fn the_mark_costs_an_ordinary_recipe_nothing_in_the_build_json() {
        let plain = Recipe::gnu("fixture", "1.0").inputs(&["gcc"]);
        assert!(!plain.is_foreign());
        assert_eq!(
            plain.to_json().to_canonical(),
            r#"{"buildSystem":"gnu","inputs":["gcc"],"name":"fixture","version":"1.0"}"#
        );
        assert!(
            plain.to_json().get("foreign").is_none(),
            "no key at all, not `foreign:false'"
        );
        // The whole ordinary catalog, which is the claim that matters. Asked for
        // the KEY rather than matched as text: a check-script body containing the
        // word would otherwise false-red it.
        for (stem, recipe) in crate::catalog::all() {
            if stem == "ripgrep-seed" {
                assert!(recipe.to_json().get("foreign").is_some());
                assert!(recipe.to_json().get("foreignSource").is_some());
                continue;
            }
            // A Flathub application with no source of its own
            // (applications/updates.md#flathub-applications).
            if stem == "firefox" {
                assert!(recipe.flathub_runtime().is_some());
                assert!(recipe.to_json().get("foreign").is_some());
                assert!(recipe.to_json().get("foreignSource").is_none());
                continue;
            }
            assert!(
                recipe.to_json().get("foreign").is_none(),
                "ordinary recipe {stem} emits the mark"
            );
            assert!(recipe.to_json().get("foreignSource").is_none());
        }
    }

    /// Both input channels attach the pin a key resolves to. `native_inputs` did
    /// NOT before this commit, and `check_runner` resolves pin keys out of that
    /// list too — so a foreign pin named there would have had its bytes fetched
    /// and interned while the recipe carried no record of it, the funnel claim
    /// failing on one of the two channels
    /// applications/packages.md#the-sandboxed-application-marker's table names explicitly.
    ///
    /// `inputs` is asserted beside it because nothing asserted it either:
    /// deleting its attachment left the whole suite green, and thirty shipped
    /// recipes reach the fetch/warm surface through it.
    #[test]
    fn both_input_channels_attach_the_pin_a_key_resolves_to() {
        for r in [
            Recipe::gnu("x", "1").native_inputs(&["zlib-x86-64-source"]),
            Recipe::gnu("x", "1").inputs(&["zlib-x86-64-source"]),
        ] {
            assert_eq!(
                r.source_pins.as_ref().map(Vec::len),
                Some(1),
                "a pin key in an input list must attach its pin"
            );
        }
        // Not a pin key: no pin, and no error either — these lists are mostly
        // other recipes' outputs.
        assert!(Recipe::gnu("x", "1")
            .native_inputs(&["gcc"])
            .source_pins
            .is_none());
        assert!(Recipe::gnu("x", "1").inputs(&["gcc"]).source_pins.is_none());
    }

    #[test]
    fn deployment_steps_emit_the_engine_dispatch_shape() {
        let closure = Step::StageRuntimeClosure {
            roots: vec!["{in:uutils}".into()],
            dest: "{root}/real-root".into(),
        };
        assert_eq!(
            closure.to_json().to_canonical(),
            r#"{"stageRuntimeClosure":{"dest":"{root}/real-root","roots":["{in:uutils}"]}}"#
        );

        let pack = Step::PackErofs {
            root: "{root}/real-root".into(),
            output: "{out}/deployment/root.erofs".into(),
        };
        assert_eq!(
            pack.to_json().to_canonical(),
            r#"{"packErofs":{"format":"zstd-shared-extents-v2","output":"{out}/deployment/root.erofs","root":"{root}/real-root"}}"#
        );

        let tables = Step::CompileApplicationTables {
            names: vec!["firefox".into()],
            packages: vec!["{in:firefox}".into()],
            runtimes: vec!["{in:runtime}".into()],
            registry: "{root}/etc/td-applications.tsv".into(),
            launcher: "{root}/etc/td-launcher.tsv".into(),
        };
        assert_eq!(
            tables.to_json().to_canonical(),
            r#"{"compileApplicationTables":{"format":"launcher-app-id-v1","launcher":"{root}/etc/td-launcher.tsv","names":["firefox"],"packages":["{in:firefox}"],"registry":"{root}/etc/td-applications.tsv","runtimes":["{in:runtime}"]}}"#
        );

        let manifest = Step::Sha256Manifest {
            output: "{out}/deployment/manifest".into(),
            entries: vec![
                ("bzImage".into(), "{out}/deployment/bzImage".into()),
                (
                    "initramfs.cpio".into(),
                    "{out}/deployment/initramfs.cpio".into(),
                ),
            ],
        };
        assert_eq!(
            manifest.to_json().to_canonical(),
            r#"{"sha256Manifest":{"entries":[["bzImage","{out}/deployment/bzImage"],["initramfs.cpio","{out}/deployment/initramfs.cpio"]],"output":"{out}/deployment/manifest"}}"#
        );
    }

    #[test]
    fn split_debug_tree_emits_the_engine_dispatch_shape() {
        let split = Step::split_debug_tree("{out}", "{in:binutils}/bin/objcopy");
        assert_eq!(
            split.to_json().to_canonical(),
            r#"{"splitDebugTree":{"objcopy":"{in:binutils}/bin/objcopy","root":"{out}"}}"#
        );
        let size = Step::assert_debug_size("{out}", "{out}/debug-size", "toolchain", 4096);
        assert_eq!(
            size.to_json().to_canonical(),
            r#"{"assertDebugSize":{"ceiling":4096,"report":"{out}/debug-size","root":"{out}","scope":"toolchain"}}"#
        );
        let compare = Step::compare_files("{root}/one", "{root}/two");
        assert_eq!(
            compare.to_json().to_canonical(),
            r#"{"compareFiles":{"left":"{root}/one","right":"{root}/two"}}"#
        );
    }
}
