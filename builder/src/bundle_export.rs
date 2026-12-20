//! `td-builder bundle NAME [--out DIR]` (SERVICES.md, "Building a bundle"):
//! build the service's bundle recipe, `NAME-bundle`, from this checkout,
//! add `provenance` to its tree, and write the tree's NAR as
//! `NAME-<sha256>.nar`. The digest is the bundle's identity, the one the
//! installer will verify. The catalog is td-recipe-eval's, so this builds
//! it with the host's cargo, as `install-fonts` does, and asks it for the
//! recipe, its closure query and its build.

use crate::bundle_tree::{at, check, owned, text, Expect, Stage};
use std::fs;
use std::os::unix::fs::PermissionsExt;
use std::path::{Path, PathBuf};
use std::process::{Command, ExitCode, Stdio};
use td_engine::allocation::Alloc;
use td_engine::service_bundle as bundle;

const USAGE: &str = "usage: td-builder bundle NAME [--out DIR]";

type Result<T> = std::result::Result<T, String>;

/// What `provenance` records beside the tree it is written into.
pub(crate) struct Record<'a> {
    pub(crate) service: &'a str,
    pub(crate) recipe: &'a str,
    pub(crate) version: &'a str,
    pub(crate) state_schema: Option<&'a str>,
    pub(crate) commit: &'a str,
    pub(crate) clean: bool,
    /// The closure query's report for the bundle recipe.
    pub(crate) claims: &'a str,
}

/// A written bundle: its digest and its file.
#[derive(Debug)]
pub(crate) struct Exported {
    pub(crate) digest: String,
    pub(crate) file: PathBuf,
}

pub(crate) fn run(args: &[String]) -> ExitCode {
    let admission = Alloc::UNLIMITED;
    match bundle_cli(&admission, args) {
        Ok(()) => ExitCode::SUCCESS,
        Err(error) => {
            eprintln!("td-builder: bundle: {error}");
            ExitCode::FAILURE
        }
    }
}

fn bundle_cli(admission: &Alloc, args: &[String]) -> Result<()> {
    let (service, out) = match args {
        [service] => (service.as_str(), None),
        [service, flag, out] if flag == "--out" => (service.as_str(), Some(out.as_str())),
        _ => return Err(USAGE.into()),
    };
    if !bundle::is_service_name(service) {
        return Err(text(
            admission,
            format_args!("{service:?} is not a service name: lowercase letters, digits and -, starting with a letter"),
        ));
    }
    let root = crate::repo::resolve_root();
    let out = match out {
        Some(out) => PathBuf::from(out),
        None => {
            std::env::current_dir().map_err(|e| text(admission, format_args!("getcwd: {e}")))?
        }
    };
    let stem = owned(
        admission,
        format_args!("{service}{}", bundle::RECIPE_SUFFIX),
    )?;
    let tools = crate::host_run::tools(&root)?;
    let eval = crate::host_run::build(&root, &tools, "recipes", "td-recipe-eval")?;
    let emitted = evaluate(admission, &eval, &root, &["emit", &stem], &stem)?;
    let recipe = crate::json::parse(&emitted)
        .map_err(|e| text(admission, format_args!("{stem}: emitted recipe: {e}")))?;
    let (name, version, state_schema) = bundle_recipe(admission, &recipe, &stem)?;
    let claims = evaluate(admission, &eval, &root, &["payload-closure", &stem], &stem)?;
    source_built(admission, &claims, &stem)?;
    let built = evaluate(admission, &eval, &root, &["build-run", &stem], &stem)?;
    let prefix = owned(admission, format_args!("TD_RECIPE_RUN_OUT {stem} "))?;
    let output = built
        .lines()
        .find_map(|line| line.strip_prefix(prefix.as_str()))
        .ok_or_else(|| {
            text(
                admission,
                format_args!("build-run {stem} reported no output"),
            )
        })?;
    let commit = git(admission, &root, &["rev-parse", "--verify", "HEAD"])?;
    let status = git(admission, &root, &["status", "--porcelain"])?;
    let exported = export(
        admission,
        Path::new(output),
        &Record {
            service,
            recipe: name,
            version,
            state_schema,
            commit: commit.trim(),
            clean: status.trim().is_empty(),
            claims: &claims,
        },
        &out,
    )?;
    println!("bundle {service}");
    println!("sha256 {}", exported.digest);
    println!(
        "commit {} {}",
        commit.trim(),
        if status.trim().is_empty() {
            "clean"
        } else {
            "dirty"
        }
    );
    println!("file {}", exported.file.display());
    Ok(())
}

/// One td-recipe-eval question's stdout; its stderr is the caller's.
fn evaluate(
    admission: &Alloc,
    eval: &Path,
    root: &Path,
    args: &[&str],
    stem: &str,
) -> Result<String> {
    let output = Command::new(eval)
        .args(args)
        .current_dir(root)
        .stdin(Stdio::null())
        .stderr(Stdio::inherit())
        .output()
        .map_err(|e| {
            text(
                admission,
                format_args!("cannot run {}: {e}", eval.display()),
            )
        })?;
    if !output.status.success() {
        return Err(text(
            admission,
            format_args!(
                "td-recipe-eval {} failed ({}){}",
                Words(args),
                output.status,
                if args.first() == Some(&"emit") {
                    text(admission, format_args!(": is there a {stem} recipe?"))
                } else {
                    String::new()
                }
            ),
        ));
    }
    String::from_utf8(output.stdout).map_err(|_| {
        text(
            admission,
            format_args!("td-recipe-eval {} wrote non-UTF-8 output", Words(args)),
        )
    })
}

struct Words<'a>(&'a [&'a str]);

impl std::fmt::Display for Words<'_> {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        for (index, word) in self.0.iter().enumerate() {
            if index != 0 {
                f.write_str(" ")?;
            }
            f.write_str(word)?;
        }
        Ok(())
    }
}

fn git(admission: &Alloc, root: &Path, args: &[&str]) -> Result<String> {
    let output = Command::new("git")
        .arg("-C")
        .arg(root)
        .args(args)
        .stdin(Stdio::null())
        .stderr(Stdio::inherit())
        .output()
        .map_err(|e| text(admission, format_args!("cannot run git: {e}")))?;
    if !output.status.success() {
        return Err(text(
            admission,
            format_args!("git {} failed ({})", Words(args), output.status),
        ));
    }
    String::from_utf8(output.stdout).map_err(|_| {
        text(
            admission,
            format_args!("git {} wrote non-UTF-8", Words(args)),
        )
    })
}

/// A bundle carries only source-built code: the closure report for its
/// recipe names no marked foreign payload.
fn source_built(admission: &Alloc, claims: &str, stem: &str) -> Result<()> {
    match claims.lines().find(|line| line.starts_with("payload\t")) {
        Some(payload) => Err(text(
            admission,
            format_args!(
                "{stem}'s closure holds a marked foreign payload ({payload}); a bundle \
                 carries only source-built code"
            ),
        )),
        None => Ok(()),
    }
}

/// The recipe's name and version, and the state schema its bundle step
/// names; a recipe without that step is no bundle recipe.
fn bundle_recipe<'j>(
    admission: &Alloc,
    recipe: &'j crate::json::Json,
    stem: &str,
) -> Result<(&'j str, &'j str, Option<&'j str>)> {
    let field = |key| {
        recipe
            .get(key)
            .and_then(crate::json::Json::as_str)
            .ok_or_else(|| text(admission, format_args!("{stem} has no {key}")))
    };
    let (name, version) = (field("name")?, field("version")?);
    if name != stem {
        return Err(text(
            admission,
            format_args!("{stem} emitted a recipe named {name}"),
        ));
    }
    let step = recipe
        .get("steps")
        .and_then(crate::json::Json::as_arr)
        .and_then(|steps| steps.last())
        .and_then(|step| step.get("validateServiceBundle"))
        .ok_or_else(|| {
            text(
                admission,
                format_args!("{stem} is not a service bundle recipe: its last step does not validate the bundle"),
            )
        })?;
    let state_schema = match step.get("stateSchema") {
        Some(schema) => Some(schema.as_str().ok_or_else(|| {
            text(
                admission,
                format_args!("{stem}: stateSchema is not a string"),
            )
        })?),
        None => None,
    };
    Ok((name, version, state_schema))
}

/// Copy the recipe output at `output` beside the NAR's place in `out`,
/// write `provenance` into it, hold it to the bundle rules and write its
/// NAR as `SERVICE-<sha256>.nar`. Only that file is left behind.
pub(crate) fn export(
    admission: &Alloc,
    output: &Path,
    record: &Record<'_>,
    out: &Path,
) -> Result<Exported> {
    let expect = Expect {
        service: record.service,
        state_schema: record.state_schema,
    };
    source_built(admission, record.claims, record.recipe)?;
    // The output holds the tree and nothing else.
    let mut entries = fs::read_dir(output)
        .map_err(|e| text(admission, format_args!("read {}: {e}", output.display())))?;
    let only = match (entries.next(), entries.next()) {
        (Some(Ok(entry)), None) => entry.file_name() == bundle::RECIPE_TREE,
        _ => false,
    };
    if !only {
        return Err(text(
            admission,
            format_args!(
                "{} is not a bundle recipe output: it must hold only {}/",
                output.display(),
                bundle::RECIPE_TREE
            ),
        ));
    }
    let source = at(admission, output, bundle::RECIPE_TREE)?;
    check(admission, &source, expect, Stage::Recipe)?;
    let output_nar = crate::sandbox::nar_hash_of(output)
        .map_err(|e| text(admission, format_args!("hash {}: {e}", output.display())))?;
    let output_nar = output_nar.strip_prefix("sha256:").unwrap_or(&output_nar);
    let staging = staging(admission, out, record.service)?;
    let written = (|| {
        let tree = at(admission, &staging, "tree")?;
        let partial = at(admission, &staging, "bundle.nar")?;
        copy_tree(admission, &source, &tree)?;
        let claims = owned(
            admission,
            format_args!("{}", bundle::ClaimLines(record.claims)),
        )?;
        let provenance = owned(
            admission,
            format_args!(
                "{}",
                bundle::Provenance {
                    service: record.service,
                    recipe: record.recipe,
                    version: record.version,
                    output: output_nar,
                    commit: record.commit,
                    clean: record.clean,
                    claims: &claims,
                }
            ),
        )?;
        let path = at(admission, &tree, bundle::PROVENANCE)?;
        fs::write(&path, provenance)
            .map_err(|e| text(admission, format_args!("write provenance: {e}")))?;
        fs::set_permissions(&path, fs::Permissions::from_mode(0o444))
            .map_err(|e| text(admission, format_args!("chmod provenance: {e}")))?;
        check(admission, &tree, expect, Stage::Export)?;
        let digest = crate::nar_dump(admission, &tree, &partial)
            .map_err(|e| text(admission, format_args!("write {}: {e}", partial.display())))?;
        let file = at(
            admission,
            out,
            &owned(admission, format_args!("{}-{digest}.nar", record.service))?,
        )?;
        fs::rename(&partial, &file)
            .map_err(|e| text(admission, format_args!("rename to {}: {e}", file.display())))?;
        Ok(Exported { digest, file })
    })();
    let removed = fs::remove_dir_all(&staging);
    match (written, removed) {
        (Ok(exported), Ok(())) => Ok(exported),
        (Ok(exported), Err(e)) => Err(text(
            admission,
            format_args!(
                "wrote {} but cannot remove {}: {e}",
                exported.file.display(),
                staging.display()
            ),
        )),
        (Err(error), _) => Err(error),
    }
}

/// A fresh directory in `out` that this export alone owns.
fn staging(admission: &Alloc, out: &Path, service: &str) -> Result<PathBuf> {
    let pid = std::process::id();
    for attempt in 0..64u32 {
        let path = at(
            admission,
            out,
            &owned(
                admission,
                format_args!(".{service}.partial-{pid}-{attempt}"),
            )?,
        )?;
        match fs::create_dir(&path) {
            Ok(()) => return Ok(path),
            Err(e) if e.kind() == std::io::ErrorKind::AlreadyExists => continue,
            Err(e) => {
                return Err(text(
                    admission,
                    format_args!("create {}: {e}", path.display()),
                ))
            }
        }
    }
    Err(text(
        admission,
        format_args!("no free staging name in {}", out.display()),
    ))
}

/// Copy directories and regular files, as a bundle holds; the NAR keeps
/// only whether a file is executable.
fn copy_tree(admission: &Alloc, from: &Path, to: &Path) -> Result<()> {
    let meta = fs::symlink_metadata(from)
        .map_err(|e| text(admission, format_args!("{}: {e}", from.display())))?;
    if meta.is_dir() {
        fs::create_dir(to)
            .map_err(|e| text(admission, format_args!("create {}: {e}", to.display())))?;
        for entry in fs::read_dir(from)
            .map_err(|e| text(admission, format_args!("read {}: {e}", from.display())))?
        {
            let entry =
                entry.map_err(|e| text(admission, format_args!("read {}: {e}", from.display())))?;
            let name = entry.file_name();
            let name = name.to_str().ok_or_else(|| {
                text(
                    admission,
                    format_args!("{}: a non-UTF-8 name", from.display()),
                )
            })?;
            copy_tree(admission, &entry.path(), &at(admission, to, name)?)?;
        }
        Ok(())
    } else if meta.is_file() {
        fs::copy(from, to)
            .map_err(|e| text(admission, format_args!("copy {}: {e}", from.display())))?;
        let mode = if meta.permissions().mode() & 0o111 != 0 {
            0o555
        } else {
            0o444
        };
        fs::set_permissions(to, fs::Permissions::from_mode(mode))
            .map_err(|e| text(admission, format_args!("chmod {}: {e}", to.display())))
    } else {
        Err(text(
            admission,
            format_args!("{} is a symlink or special file; a bundle holds only directories and regular files", from.display()),
        ))
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::bundle_tree::tests::{fixture, EXPECT, MANIFEST};

    const COMMIT: &str = "0123456789abcdef0123456789abcdef01234567";
    const CLAIMS: &str = "members\t4\nunmarked\t4\naudited-seeds\t9\n\
        upstream-rust\tdist\trust-toolchain\nupstream-runtime\tdebian\tglibc-x86-64\n";

    fn record(clean: bool) -> Record<'static> {
        Record {
            service: "demo",
            recipe: "demo-bundle",
            version: "0.1.0",
            state_schema: EXPECT.state_schema,
            commit: COMMIT,
            clean,
            claims: CLAIMS,
        }
    }

    fn entries(dir: &Path) -> Vec<String> {
        let mut names: Vec<String> = fs::read_dir(dir)
            .unwrap()
            .map(|entry| entry.unwrap().file_name().into_string().unwrap())
            .collect();
        names.sort();
        names
    }

    #[test]
    fn a_bundle_is_its_tree_s_nar_named_by_its_digest() {
        let dir = crate::test_temp::TempDir::new("bundle-export").unwrap();
        let output = dir.path().join("output");
        let out = dir.path().join("out");
        fixture(&output.join("bundle"));
        fs::create_dir(&out).unwrap();
        let exported = export(&Alloc::UNLIMITED, &output, &record(false), &out).unwrap();
        assert_eq!(entries(&out), [format!("demo-{}.nar", exported.digest)]);
        assert_eq!(
            exported.file,
            out.join(format!("demo-{}.nar", exported.digest))
        );
        assert_eq!(
            td_engine::sha256::sha256_file(&exported.file).unwrap(),
            exported.digest
        );
        // The tree it holds: the recipe output and provenance.
        let restored = dir.path().join("restored");
        crate::nar::read_nar(&mut fs::File::open(&exported.file).unwrap(), &restored).unwrap();
        assert_eq!(
            entries(&restored),
            ["bin", "lib", "manifest", "provenance", "share"]
        );
        check(&Alloc::UNLIMITED, &restored, EXPECT, Stage::Export).unwrap();
        let text = fs::read(restored.join("provenance")).unwrap();
        let provenance = bundle::parse_provenance(&text).unwrap();
        let output_nar = crate::sandbox::nar_hash_of(&output).unwrap();
        assert_eq!(
            (
                provenance.service,
                provenance.recipe,
                provenance.version,
                provenance.commit,
                provenance.clean
            ),
            ("demo", "demo-bundle", "0.1.0", COMMIT, false)
        );
        assert_eq!(Some(provenance.output), output_nar.strip_prefix("sha256:"));
        assert_eq!(
            provenance.claims().collect::<Vec<_>>(),
            [
                "members 4",
                "unmarked 4",
                "audited-seeds 9",
                "upstream-rust dist rust-toolchain",
                "upstream-runtime debian glibc-x86-64"
            ]
        );
        assert!(
            fs::metadata(restored.join("bin/demo-server"))
                .unwrap()
                .permissions()
                .mode()
                & 0o111
                != 0
        );
        // The same tree and record give the same bundle; the record is
        // inside the digest.
        let again = dir.path().join("again");
        fs::create_dir(&again).unwrap();
        let second = export(&Alloc::UNLIMITED, &output, &record(false), &again).unwrap();
        assert_eq!(second.digest, exported.digest);
        let clean = export(&Alloc::UNLIMITED, &output, &record(true), &again).unwrap();
        assert_ne!(clean.digest, exported.digest);
    }

    #[test]
    fn a_refused_tree_leaves_nothing_behind() {
        let dir = crate::test_temp::TempDir::new("bundle-export").unwrap();
        let output = dir.path().join("output");
        let out = dir.path().join("out");
        fixture(&output.join("bundle"));
        fs::create_dir(&out).unwrap();
        fs::remove_file(output.join("bundle/lib/debug/bin/demo-server.debug")).unwrap();
        let error = export(&Alloc::UNLIMITED, &output, &record(true), &out).unwrap_err();
        assert!(error.contains("has no debug companion"), "{error}");
        assert!(entries(&out).is_empty());
        // A claim the provenance cannot carry fails the exported tree's
        // check, after the copy, and still leaves nothing.
        fixture(&output.join("bundle"));
        let mut bad = record(true);
        bad.claims = "members\t\x01\n";
        let error = export(&Alloc::UNLIMITED, &output, &bad, &out).unwrap_err();
        assert!(error.contains("provenance line 0"), "{error}");
        assert!(entries(&out).is_empty());
        // The recipe output holds the tree and nothing beside it.
        fs::write(output.join("manifest"), MANIFEST).unwrap();
        let error = export(&Alloc::UNLIMITED, &output, &record(true), &out).unwrap_err();
        assert!(error.contains("is not a bundle recipe output"), "{error}");
        assert!(entries(&out).is_empty());
    }

    #[test]
    fn a_closure_with_a_foreign_payload_is_no_bundle() {
        let dir = crate::test_temp::TempDir::new("bundle-export").unwrap();
        let output = dir.path().join("output");
        let out = dir.path().join("out");
        fixture(&output.join("bundle"));
        fs::create_dir(&out).unwrap();
        let mut foreign = record(true);
        foreign.claims = "members\t2\npayload\tfirefox-seed\tsha256:00\n";
        let error = export(&Alloc::UNLIMITED, &output, &foreign, &out).unwrap_err();
        assert!(
            error.contains(
                "demo-bundle's closure holds a marked foreign payload (payload\tfirefox-seed"
            ),
            "{error}"
        );
        assert!(entries(&out).is_empty());
    }

    #[test]
    fn a_staging_name_in_use_is_left_alone() {
        let dir = crate::test_temp::TempDir::new("bundle-export").unwrap();
        let output = dir.path().join("output");
        let out = dir.path().join("out");
        fixture(&output.join("bundle"));
        let taken = format!(".demo.partial-{}-0", std::process::id());
        fs::create_dir_all(out.join(&taken)).unwrap();
        fs::write(out.join(&taken).join("keep"), b"x").unwrap();
        let exported = export(&Alloc::UNLIMITED, &output, &record(true), &out).unwrap();
        assert_eq!(
            entries(&out),
            [taken.clone(), format!("demo-{}.nar", exported.digest)]
        );
        assert_eq!(entries(&out.join(&taken)), ["keep"]);
        // An empty destination is refused, not read as the root.
        let error = export(&Alloc::UNLIMITED, &output, &record(true), Path::new("")).unwrap_err();
        assert!(error.contains("an empty path cannot hold"), "{error}");
    }

    #[test]
    fn only_a_bundle_recipe_is_exported() {
        let recipe = |text: &str| crate::json::parse(text).unwrap();
        let bundle = recipe(
            r#"{"name":"demo-bundle","version":"1","steps":[{"mkDir":{"path":"{out}/bundle"}},
            {"validateServiceBundle":{"root":"{out}/bundle","service":"demo","stateSchema":"share/demo.tdb"}}]}"#,
        );
        assert_eq!(
            bundle_recipe(&Alloc::UNLIMITED, &bundle, "demo-bundle").unwrap(),
            ("demo-bundle", "1", Some("share/demo.tdb"))
        );
        let refused = [
            (r#"{"version":"1"}"#, "demo-bundle has no name"),
            (
                r#"{"name":"other-bundle","version":"1"}"#,
                "demo-bundle emitted a recipe named other-bundle",
            ),
            (
                r#"{"name":"demo-bundle","version":"1","steps":[{"mkDir":{"path":"{out}"}}]}"#,
                "its last step does not validate the bundle",
            ),
            (
                r#"{"name":"demo-bundle","version":"1","steps":[{"validateServiceBundle":{"root":"{out}/bundle","service":"demo","stateSchema":1}}]}"#,
                "stateSchema is not a string",
            ),
        ];
        for (text, needle) in refused {
            let error = bundle_recipe(&Alloc::UNLIMITED, &recipe(text), "demo-bundle").unwrap_err();
            assert!(error.contains(needle), "{needle:?} not in {error:?}");
        }
    }
}
