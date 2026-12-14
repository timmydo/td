//! The td-db tools a td-mta host builds beside td-mta for the storage
//! migration's measurements (td-mta/PRODUCTION.md, "td-db
//! measurements"): td-db-server and td-db-bench, td-mta-pg2db, and
//! td-mta-schema's schema text. They serve no mail and nothing runs them
//! but the deployment controller's td-db jobs.
use super::{absolute, directory, write_new, Result};
use std::ffi::OsString;
use std::fs;
use std::os::unix::ffi::{OsStrExt, OsStringExt};
use std::os::unix::fs::PermissionsExt;
use std::path::{Path, PathBuf};
use std::process::{Command, ExitCode, Stdio};
use td_engine::allocation::{self, Alloc};

const HELP: &str = "Usage: ./install-td-mta --td-db-tools [--prefix PATH]

Builds td-db-server, td-db-bench and td-mta-pg2db for this host, in release,
with td-mta-schema's schema text, into PREFIX/lib/td-db/releases, and links
each program into PREFIX/bin. Default prefix: $HOME/.local. They serve no
mail; td-mta/PRODUCTION.md says which deployment jobs use them.
";

/// The programs a release holds, beside its schema and build record.
const PROGRAMS: &[&str] = &["td-db-server", "td-db-bench", "td-mta-pg2db"];
/// td-mta-schema's SCHEMA, in its order, as one file `create` reads.
const SCHEMA_PARTS: &[&str] = &["td-mta-schema/mail.tdb", "td-mta-schema/statements.tdb"];
/// Each crate's manifest and the programs it builds.
const BUILDS: &[(&str, &[&str])] = &[
    ("td-db-server/Cargo.toml", &["td-db-server", "td-db-bench"]),
    ("td-mta-pg2db/Cargo.toml", &["td-mta-pg2db"]),
];

/// A message; an allocation refused while making it leaves it empty.
fn text(admission: &Alloc, args: std::fmt::Arguments<'_>) -> String {
    allocation::format_in(admission, args).unwrap_or_default()
}

fn path_text(admission: &Alloc, args: std::fmt::Arguments<'_>) -> Result<String> {
    allocation::format_in(admission, args).map_err(|_| String::new())
}

fn build_path(admission: &Alloc, rust: &str, cc: &str, ambient: &str) -> Result<String> {
    let separator = if ambient.is_empty() { "" } else { ":" };
    path_text(admission, format_args!("{rust}:{cc}{separator}{ambient}"))
}

/// `base`/`name`, in admitted storage.
fn at(admission: &Alloc, base: &Path, name: &str) -> Result<PathBuf> {
    let mut bytes =
        allocation::copy_vec(admission, base.as_os_str().as_bytes()).map_err(|_| String::new())?;
    allocation::push_in(admission, &mut bytes, b'/').map_err(|_| String::new())?;
    allocation::extend_from_slice_in(admission, &mut bytes, name.as_bytes())
        .map_err(|_| String::new())?;
    Ok(PathBuf::from(OsString::from_vec(bytes)))
}

pub(crate) fn run(admission: &Alloc, args: &[String]) -> ExitCode {
    if args == ["--help"] || args == ["-h"] {
        print!("{HELP}");
        return ExitCode::SUCCESS;
    }
    let result = (|| {
        let home = std::env::var("HOME").map_err(|_| "HOME must be an absolute UTF-8 path")?;
        let prefix = prefix(admission, args, &home)?;
        let root = std::env::current_dir().map_err(|e| text(admission, format_args!("{e}")))?;
        install(admission, &root, &prefix)
    })();
    match result {
        Ok(()) => ExitCode::SUCCESS,
        Err(e) => {
            eprintln!("install-td-mta --td-db-tools: {}", super::error_text(&e));
            ExitCode::FAILURE
        }
    }
}

fn prefix(admission: &Alloc, args: &[String], home: &str) -> Result<PathBuf> {
    match args {
        [] => at(admission, &absolute(home)?, ".local"),
        [flag, value] if flag == "--prefix" => absolute(value),
        _ => Err("--td-db-tools takes only --prefix PATH".into()),
    }
}

fn install(admission: &Alloc, root: &Path, prefix: &Path) -> Result<()> {
    let penv = crate::stage0::ProvisionEnv::from_env(root);
    let rustpath =
        crate::stage0::provision_rust(&penv).map_err(|e| text(admission, format_args!("{e}")))?;
    let ccpath =
        crate::stage0::provision_cc(&penv).map_err(|e| text(admission, format_args!("{e}")))?;
    let cargo = crate::stage0::find_in_path(&rustpath, "cargo")
        .ok_or("the td-db tools need cargo in the provisioned toolchain")?;
    let rustc = crate::stage0::find_in_path(&rustpath, "rustc")
        .ok_or("the td-db tools need rustc in the provisioned toolchain")?;
    let cc =
        crate::stage0::host_cc(&ccpath).ok_or("the td-db tools need a cc or gcc linker driver")?;
    let host = crate::stage0::rustc_host_triple(&rustc)?;
    let path = build_path(admission, &rustpath, &ccpath, &penv.search_path)?;
    let target = at(admission, root, ".td-build-cache/td-db-tools-target")?;
    // Cargo's own home, empty of any configuration but what this sets:
    // no ambient ~/.cargo/config.toml reaches the build.
    let cargo_home = at(admission, &target, "cargo-home")?;
    if cargo_home.exists() {
        fs::remove_dir_all(&cargo_home)
            .map_err(|e| text(admission, format_args!("cargo home: {e}")))?;
    }
    fs::create_dir_all(&cargo_home)
        .map_err(|e| text(admission, format_args!("cargo home: {e}")))?;
    let mut receipt = allocation::string_in(
        admission,
        "td-db tools native host release, for td-mta's storage migration only\n\
         Not portable or a td target-graph artifact; no external crate.\n",
    )
    .map_err(|_| String::new())?;
    for (manifest, programs) in BUILDS {
        let mut cmd = Command::new(&cargo);
        cmd.current_dir(root)
            .args(["build", "--frozen", "--release", "--manifest-path"])
            .arg(manifest)
            .args(["--target", &host]);
        for program in programs.iter() {
            cmd.args(["--bin", program]);
        }
        cmd.env("CARGO_TARGET_DIR", &target)
            .env("CARGO_HOME", &cargo_home)
            .env("PATH", &path)
            .env("RUSTC", &rustc)
            .env("RUSTC_WRAPPER", "")
            .env("RUSTC_WORKSPACE_WRAPPER", "")
            .env("CARGO_ENCODED_RUSTFLAGS", "")
            .env(crate::stage0::target_linker_var(&host), &cc)
            .stdin(Stdio::null());
        allocation::write_fmt_in(admission, &mut receipt, format_args!("command {cmd:?}\n"))
            .map_err(|_| String::new())?;
        let status = cmd
            .status()
            .map_err(|e| text(admission, format_args!("cargo build {manifest}: {e}")))?;
        if !status.success() {
            return Err(text(
                admission,
                format_args!("cargo build {manifest} failed: {status}"),
            ));
        }
    }
    let releases = at(admission, prefix, "lib/td-db/releases")?;
    directory(&releases, 0o755)?;
    let stamp = std::time::SystemTime::now()
        .duration_since(std::time::UNIX_EPOCH)
        .map_err(|e| text(admission, format_args!("{e}")))?
        .as_nanos();
    let release = at(
        admission,
        &releases,
        &path_text(
            admission,
            format_args!("host-{stamp}-{}", std::process::id()),
        )?,
    )?;
    fs::create_dir(&release).map_err(|e| text(admission, format_args!("create release: {e}")))?;
    let built = at(admission, &at(admission, &target, &host)?, "release")?;
    for program in PROGRAMS {
        let installed = at(admission, &release, program)?;
        fs::copy(at(admission, &built, program)?, &installed)
            .map_err(|e| text(admission, format_args!("install {program}: {e}")))?;
        fs::set_permissions(&installed, fs::Permissions::from_mode(0o755))
            .map_err(|e| text(admission, format_args!("{e}")))?;
    }
    let mut schema = Vec::new();
    for part in SCHEMA_PARTS {
        let bytes = fs::read(at(admission, root, part)?)
            .map_err(|e| text(admission, format_args!("read {part}: {e}")))?;
        allocation::extend_from_slice_in(admission, &mut schema, &bytes)
            .map_err(|_| String::new())?;
    }
    write_new(&at(admission, &release, "schema.tdb")?, &schema)?;
    write_new(
        &at(admission, &release, "BUILD-INPUTS")?,
        receipt.as_bytes(),
    )?;
    let bin = at(admission, prefix, "bin")?;
    directory(&bin, 0o755)?;
    for program in PROGRAMS {
        let staged = at(
            admission,
            &bin,
            &path_text(admission, format_args!(".{program}-{}", std::process::id()))?,
        )?;
        let destination = at(admission, &bin, program)?;
        std::os::unix::fs::symlink(at(admission, &release, program)?, &staged)
            .map_err(|e| text(admission, format_args!("stage {program} link: {e}")))?;
        if let Err(e) = fs::rename(&staged, &destination) {
            let _ = fs::remove_file(&staged);
            return Err(text(admission, format_args!("publish {program}: {e}")));
        }
    }
    println!("Installed the td-db tools in {}", release.display());
    Ok(())
}

#[cfg(test)]
mod tests {
    use super::*;

    fn check_refusals<T: std::fmt::Debug + PartialEq>(
        expected: T,
        make: impl Fn(&Alloc) -> Result<T>,
    ) {
        for attempts in 0..32 {
            match make(&Alloc::new(attempts)) {
                Ok(value) => {
                    assert!(attempts > 0);
                    assert_eq!(value, expected);
                    assert_eq!(make(&Alloc::UNLIMITED).unwrap(), expected);
                    return;
                }
                Err(err) => {
                    assert_eq!(err.capacity(), 0);
                    assert_eq!(super::super::error_text(&err), "buffer allocation refused");
                }
            }
        }
        panic!("path never admitted");
    }

    #[test]
    fn refused_path_formatting_never_supplies_an_empty_component() {
        let id = std::process::id();
        check_refusals(format!("host-{id}"), |a| {
            path_text(a, format_args!("host-{id}"))
        });
        check_refusals("/rust:/cc:/bin".to_owned(), |a| {
            build_path(a, "/rust", "/cc", "/bin")
        });
        check_refusals(PathBuf::from("/bin/td-db-server"), |a| {
            at(a, Path::new("/bin"), "td-db-server")
        });
    }

    #[test]
    fn an_absent_search_path_adds_no_current_directory() {
        assert_eq!(
            build_path(&Alloc::UNLIMITED, "/rust", "/cc", "").unwrap(),
            "/rust:/cc"
        );
        assert_eq!(
            build_path(&Alloc::UNLIMITED, "/rust", "/cc", "/bin").unwrap(),
            "/rust:/cc:/bin"
        );
    }

    #[test]
    fn the_prefix_is_the_only_option() {
        assert_eq!(
            prefix(&Alloc::UNLIMITED, &[], "/home/b").unwrap(),
            Path::new("/home/b/.local")
        );
        let given = ["--prefix".to_string(), "/srv/x".to_string()];
        assert_eq!(
            prefix(&Alloc::UNLIMITED, &given, "/home/b").unwrap(),
            Path::new("/srv/x")
        );
        let twice = [given.clone(), given.clone()].concat();
        for bad in [
            &["--prefix".to_string()][..],
            &["--prefix".to_string(), "rel".to_string()],
            &["--prefix".to_string(), "/a/../b".to_string()],
            &["--profile".to_string(), "x".to_string()],
            &twice,
        ] {
            assert!(
                prefix(&Alloc::UNLIMITED, bad, "/home/b").is_err(),
                "{bad:?}"
            );
        }
    }

    #[test]
    fn the_schema_is_td_mta_schemas_two_files_in_order() {
        let root = Path::new(env!("CARGO_MANIFEST_DIR")).join("..");
        let lib = fs::read_to_string(root.join("td-mta-schema/src/lib.rs")).unwrap();
        let mail = lib.find("include_str!(\"../mail.tdb\")").unwrap();
        let statements = lib.find("include_str!(\"../statements.tdb\")").unwrap();
        assert!(mail < statements);
        assert_eq!(
            SCHEMA_PARTS,
            &["td-mta-schema/mail.tdb", "td-mta-schema/statements.tdb"]
        );
        // The controller imports exactly these programs as executables.
        assert_eq!(PROGRAMS, &["td-db-server", "td-db-bench", "td-mta-pg2db"]);
    }
}
