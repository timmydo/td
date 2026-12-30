//! What td-crypto, its TLS and its consumers are built from.

use std::collections::BTreeSet;
use std::io::Read;
use std::path::Path;

pub(crate) const ADMITTED: &[&str] = &[
    "td-acme",
    "td-crypto",
    "td-http",
    "td-https",
    "td-mta",
    "td-transport",
];

pub(crate) const LOCAL_SOURCES: &[&str] = &[
    "td-acme",
    "td-alloc",
    "td-calendar",
    "td-civil",
    "td-crypto",
    "td-db-client",
    "td-db-types",
    "td-encoding",
    "td-fs",
    "td-h1",
    "td-header",
    "td-html",
    "td-http",
    "td-https",
    "td-json",
    "td-mime",
    "td-mta",
    "td-mta-schema",
    "td-nfc",
    "td-primitives",
    "td-source-scan",
    "td-std",
    "td-tls",
    "td-transport",
    "td-unicode",
    "td-x509",
];

/// td-crypto's dependency lines, all of them, as Cargo sorts them.
pub(crate) const CRYPTO_DEPENDENCIES: &[&str] = &[
    "td-primitives = { path = \"../td-primitives\" }",
    "td-tls = { path = \"../td-tls\" }",
    "td-x509 = { path = \"../td-x509\" }",
];

/// SHA-256 of td-crypto's manifest without its blank and comment lines and
/// those under `[dependencies]`: its lints and profiles, and that it has no
/// feature or script.
const CRYPTO_FRAME: &str = "9082c3dcdedcc5d441011fab6754d00df15ff809b127aff59895c9e0bd8f1dbc";

fn crypto_manifest(manifest: &str) -> bool {
    let mut frame = crate::sha256::Sha256::new();
    let mut dependencies = CRYPTO_DEPENDENCIES.iter().copied();
    let mut inside = false;
    for line in manifest.lines() {
        if line.is_empty() || line.starts_with('#') {
            continue;
        }
        if line.starts_with('[') {
            inside = line == "[dependencies]";
        } else if inside {
            if dependencies.next() != Some(line) {
                return false;
            }
            continue;
        }
        frame.update(line.as_bytes());
        frame.update(b"\n");
    }
    dependencies.next().is_none() && crate::sha256::to_base16(&frame.finalize()) == CRYPTO_FRAME
}

pub(crate) fn admitted(name: &str) -> bool {
    ADMITTED.contains(&name)
}

pub(crate) fn manifest_pin(name: &str, text: &str) -> Result<(), String> {
    let expected = match name {
        "td-crypto" if crypto_manifest(text) => return Ok(()),
        "td-crypto" => return Err(changed(name, "Cargo.toml")),
        "td-acme" => "d94b1d6fa63add84ac840448337383a905c26edee34cc7903da1237493e107f4",
        "td-alloc" => "c648e55769cba00f7ca1fb07dad9151bdbedb442c926c5746005b8303aef0655",
        "td-calendar" => "8cf37d19085214d0c2d1203ed037db144b301fed5aa81a5d474613db9036736b",
        "td-civil" => "61ca8f5e5908a5d51e2f909d3047891c569955bcb376cff900f8d24f649f5581",
        "td-db-client" => "6cae472bb8ec52e221cf4ef45331fd087e9d236e5581680230baa64f4b91a81e",
        "td-db-types" => "a0a1e6fcc3012a5e4fd220e808313efd0fe99f9d765a6db082252c0f1f291990",
        "td-encoding" => "0f387a589f5bfb80f165f5a86b4f1045777b4a614e2c6012b472ef5e57b981a8",
        "td-fs" => "cabc6f5579b582907e83c200991f733a561363594f703aa3cb0a2e03f6694f42",
        "td-h1" => "59b1b81ebfbe33a8514906a849a0ba8da4291a0c3d3182b97833fb327a7b48f6",
        "td-header" => "4e8dd9a6be096e9ffa65cbb26e71a8f3ec8a9c32c9d83211a1c490a43508aac9",
        "td-html" => "d892e3371345b68f8a95602c76bc80098b3933648bdf0c17e82619be6ace9063",
        "td-http" => "76268f4fa92e112b6cab9c655afbba53561d36145daea77e23c7f828a5e924b5",
        "td-https" => "05cf497c6ca462c6962e50d89114d4abab9f03e84f88d2457a94d9243a5318fe",
        "td-json" => "fe4375787cdad48840095c4ca776fc3d761170e5115a339d4dc6379129f0e120",
        "td-mime" => "fbd6ada3d4a91a6ca8a9958a404f055a9254bd0020a3b3f72abcd24cfb409762",
        "td-mta" => "416ea5ba50c5a6d4ecade4f08be1a6984c30e1ff39346133e450458bbc8d5381",
        "td-mta-schema" => "ff5a962cc8961193980d856d0b01406226d4dcb885509fae3091980387aa28c5",
        "td-nfc" => "39d752d381e239345e4ba213ea2ce2fb4efb723a4ea9f16f1d8aa1f1173359cf",
        "td-primitives" => "0f4961da97adcf372ebebfd6e57e6411d6d5fe4d69cbb62d0b213aad8e4c16d0",
        "td-source-scan" => "a380afb246633ec088b69078cd005c4d86fbccc442fac738bce8aa2519abd3c1",
        "td-std" => "5ef0e6428f3d5e6a27cef75a95509a0ec190bec1aae97758e5e3fdc6bf3d4c01",
        "td-tls" => "03b4c39b4c4fc63eef875ca16e63b30ff438c0188a7bd54462db768b93add2d6",
        "td-transport" => "20674c7d7b515becb89146ba3d4b1655eebbc570fedba721d5a11612535141c5",
        "td-unicode" => "35c8e540aaed88a68ee67bb2a9a602955a4099e40dcafd0f67b2864dc76e4dcd",
        "td-x509" => "3fd95002213ccf482e7981c505e0d5c217714cbe474d1122aed017da5fecc610",
        _ => {
            return Err(format!(
                "{name} has no external crypto dependency admission"
            ))
        }
    };
    check_pin(name, "Cargo.toml", text, expected)
}

/// An admitted crate's lock is held to its exact local graph, no package with
/// a source; its siblings' to their digests.
pub(crate) fn lock_pin(name: &str, text: &str) -> Result<(), String> {
    let expected = match name {
        _ if admitted(name) => return local_lock(name, text),
        "td-alloc" => "57ca82966628b4967d2feda6313331020e1e33a3ec0726ba7d5f16277bf2320d",
        "td-calendar" => "2ff3499968dbcd6f344b770b95966f79ed4e049ec312fe3285bcc72365f85293",
        "td-civil" => "ec02ec2070400317abe5992803e9497f5cefe3e8337ccd566b04ad4fb6a6fae4",
        "td-db-client" => "b5a4890eca6daf61c72bc7844e8f8b4853ddc0213a366faaf789f4d713f2398e",
        "td-db-types" => "c1ca2ca0842862124825fe233c47c99370f9fd383bb3684b79030d96ef7f729b",
        "td-encoding" => "ff47e0242e7ae8412bec4945e512f34af71dae371b5e2a75925f9aaa6f05e9cb",
        "td-fs" => "d907e7d97198344c058b8403d2a07c08174081bcd8af0f4d9e276c0131766fe2",
        "td-h1" => "9be647d645d38a4637d7243832409656b420bd7308e365e24461d905249d4473",
        "td-header" => "2862fd9186d5cdef3d645af0b43dee9f77ba51beee5d98219e5aae30db11eabc",
        "td-html" => "6b7524012354ff41ee5c6df66a33f0ac359dc93ec87b29cfe75c3658cc36a081",
        "td-json" => "6ac5a50e09d493979e6b7c43a4553489537e428e001be5b44e99942425a0a9d2",
        "td-mime" => "959581604be8f7342e98c1356b80e32bc43527173c5f0fd3e5b9365f6421c614",
        "td-mta-schema" => "46926dac0b8db67b1c92ae58206bae933023f9ea696b6dd1301138fef8e534a5",
        "td-nfc" => "6b447fb42d5b4e2aa2a02da0817647db6f178d445f8dc3861c7c9a011cce4695",
        "td-primitives" => "388616b0ea8bc440730c90424f57a66dd8921b6c6b08ab2518d51d6da561fd13",
        "td-source-scan" => "1b14eed16717e72e43ad4e8bbc33976a11fc3039bff763852ca1cb1a23010542",
        "td-std" => "dcbb42c1e823d334a50812344127347b8cd6e4aef4aee86fc61347a497c984e7",
        "td-tls" => "88ef79d1cfafdb8f26d6fe8e86ce902b6f0b7f29e3732558f57f0ac886d5c40b",
        "td-unicode" => "9aebff351c846be240eada06183b3efd5d2b7d501c22f707e21d050b02c32b1b",
        "td-x509" => "905ab7f7f236cac8c943f191109cabc6ba3eb06e97030ab2f157b984a2b9b287",
        _ => {
            return Err(format!(
                "{name} has no external crypto dependency admission"
            ))
        }
    };
    check_pin(name, "Cargo.lock", text, expected)
}

fn local_lock(name: &str, text: &str) -> Result<(), String> {
    // No name is twice in either list.
    let names = crate::crate_policy::lock_package_names(name, text)?;
    if names.len() != active_local(name).count()
        || !active_local(name).all(|local| names.iter().any(|found| found == local))
    {
        return Err(format!(
            "{name}/Cargo.lock is not the reviewed local graph: {names:?}"
        ));
    }
    Ok(())
}

fn check_pin(name: &str, file: &str, text: &str, expected: &str) -> Result<(), String> {
    let actual = crate::sha256::hex_digest(text.as_bytes());
    if actual != expected {
        return Err(changed(name, file));
    }
    Ok(())
}

fn changed(name: &str, file: &str) -> String {
    format!("{name}/{file} differs from the reviewed crypto source pin; review the manifest, lock and feature closure before updating this policy")
}

/// Cargo can inject environment controls and replace a native `links` build
/// script without changing its package graph. Ancestor configs must carry the
/// same reviewed pin; a private CARGO_HOME alone does not hide parent configs.
pub(crate) fn cargo_config(root: &Path) -> Result<(), String> {
    let root = root
        .canonicalize()
        .map_err(|e| format!("crypto repo root: {e}"))?;
    for directory in root.ancestors() {
        for name in ["config", "config.toml"] {
            let path = directory.join(".cargo").join(name);
            match std::fs::symlink_metadata(&path) {
                Ok(_) if directory == root && name == "config.toml" => {}
                Ok(_) if name == "config.toml" => check_cargo_config(&path)?,
                Ok(_) => {
                    return Err(format!(
                        "crypto build refuses additional Cargo config: {}",
                        path.display()
                    ))
                }
                Err(e) if e.kind() == std::io::ErrorKind::NotFound => continue,
                Err(e) => {
                    return Err(format!(
                        "inspect crypto Cargo config {}: {e}",
                        path.display()
                    ))
                }
            }
        }
    }
    // An ancestor must not substitute for the checkout's own runner config.
    check_cargo_config(&root.join(".cargo/config.toml"))
}

fn check_cargo_config(path: &Path) -> Result<(), String> {
    const MAX_CONFIG_BYTES: u64 = 4096;
    let metadata = std::fs::metadata(path)
        .map_err(|e| format!("read crypto Cargo config {}: {e}", path.display()))?;
    if !metadata.is_file() || metadata.len() > MAX_CONFIG_BYTES {
        return Err(format!(
            "crypto Cargo config must be a regular file of at most {MAX_CONFIG_BYTES} bytes: {}",
            path.display()
        ));
    }
    let mut text = String::new();
    std::fs::File::open(path)
        .and_then(|file| file.take(MAX_CONFIG_BYTES + 1).read_to_string(&mut text))
        .map_err(|e| format!("read crypto Cargo config {}: {e}", path.display()))?;
    check_pin(
        "repository",
        ".cargo/config.toml",
        &text,
        "6328f2aeb929deef4faff8e6108c0b6b07eac36ae98dbde30a5f37ac3b6ed225",
    )
    .map_err(|e| format!("{}: {e}", path.display()))
}

pub(crate) fn no_build_script(root: &Path, name: &str) -> Result<(), String> {
    match std::fs::symlink_metadata(root.join(name).join("build.rs")) {
        Ok(_) => Err(format!("{name} has no admitted build.rs")),
        Err(e) if e.kind() == std::io::ErrorKind::NotFound => Ok(()),
        Err(e) => Err(format!("inspect {name} build.rs: {e}")),
    }
}

/// Each admitted crate has its own exact local graph. The layers are
/// cumulative until the split between the gateway and mail.
fn active_local(name: &str) -> impl Iterator<Item = &'static str> + '_ {
    const CRYPTO: &[&str] = &["td-crypto", "td-primitives", "td-tls", "td-x509"];
    const TRANSPORT: &[&str] = &["td-calendar", "td-transport"];
    const HTTP: &[&str] = &["td-alloc", "td-h1", "td-http", "td-std"];
    const ACME: &[&str] = &["td-acme", "td-civil", "td-json"];
    const HTTPS: &[&str] = &["td-fs", "td-https"];
    const MAIL: &[&str] = &[
        "td-db-client",
        "td-db-types",
        "td-encoding",
        "td-fs",
        "td-header",
        "td-html",
        "td-mime",
        "td-mta",
        "td-mta-schema",
        "td-nfc",
        "td-unicode",
    ];
    let layers: Option<&[&[&str]]> = match name {
        "td-crypto" => Some(&[CRYPTO]),
        "td-transport" => Some(&[CRYPTO, TRANSPORT]),
        "td-http" => Some(&[CRYPTO, TRANSPORT, HTTP]),
        "td-acme" => Some(&[CRYPTO, TRANSPORT, HTTP, ACME]),
        "td-https" => Some(&[CRYPTO, TRANSPORT, HTTP, ACME, HTTPS]),
        "td-mta" => Some(&[CRYPTO, TRANSPORT, HTTP, ACME, MAIL]),
        _ => None,
    };
    layers
        .into_iter()
        .flatten()
        .flat_map(|layer| layer.iter().copied())
}

/// Portable mail also builds td-primitives' tests with td-source-scan.
pub(crate) fn sources(name: &str) -> impl Iterator<Item = &'static str> + '_ {
    active_local(name).chain((name == "td-mta").then_some("td-source-scan"))
}

/// Cargo tree's selected normal and build graph, held to the same names.
pub(crate) fn active_graph(root: &Path, name: &str, output: &str) -> Result<(), String> {
    if !admitted(name) {
        return Err(format!(
            "{name} has no external crypto dependency admission"
        ));
    }
    let mut expected = BTreeSet::new();
    for package in active_local(name) {
        let path = root
            .join(package)
            .canonicalize()
            .map_err(|e| format!("resolve {package} source: {e}"))?;
        let path = path.to_str().ok_or("crypto source path is not UTF-8")?;
        expected.insert(format!("{package} v0.1.0 ({path})|"));
    }
    let actual: BTreeSet<String> = output.lines().map(str::to_owned).collect();
    if actual != expected {
        let unexpected: Vec<_> = actual.difference(&expected).collect();
        let missing: Vec<_> = expected.difference(&actual).collect();
        return Err(format!(
            "{name} active crypto graph differs: unexpected {unexpected:?}; missing {missing:?}"
        ));
    }
    Ok(())
}

#[cfg(test)]
mod tests {
    use super::*;
    fn root() -> std::path::PathBuf {
        Path::new(env!("CARGO_MANIFEST_DIR"))
            .parent()
            .unwrap()
            .to_path_buf()
    }

    #[test]
    fn cargo_config_and_automatic_build_scripts_are_closed_inputs() {
        let root = root();
        let Ok(config) = std::fs::read_to_string(root.join(".cargo/config.toml")) else {
            return;
        };
        let _base_cleanup = crate::test_temp::TempDir::new("td-crypto-config").unwrap();
        let base = _base_cleanup.join("fixture");
        std::fs::create_dir(&base).unwrap();
        let base = base.canonicalize().unwrap();
        let checkout = base.join("checkout");
        std::fs::create_dir_all(checkout.join(".cargo")).unwrap();
        let path = checkout.join(".cargo/config.toml");
        std::fs::write(&path, &config).unwrap();
        assert!(cargo_config(&checkout).is_ok());
        for extra in [
            "[env]\nRUSTC_BOOTSTRAP = \"1\"\n",
            "[env]\nCARGO_ENCODED_RUSTFLAGS = \"-Clinker=cc\"\n",
            "[env]\nCC = { value = \"/unapproved/cc\", force = true }\n",
            "[target.x86_64-unknown-linux-gnu.ring_core_0_17_14_]\nrustc-link-lib = [\"crypto\"]\n",
        ] {
            std::fs::write(&path, format!("{config}\n{extra}")).unwrap();
            assert!(cargo_config(&checkout).is_err());
        }
        std::fs::write(&path, &config).unwrap();
        for directory in [&checkout, &base] {
            std::fs::create_dir_all(directory.join(".cargo")).unwrap();
            let extra = directory.join(".cargo/config");
            std::fs::write(&extra, "[env]\nRUSTC_BOOTSTRAP = \"1\"\n").unwrap();
            assert!(cargo_config(&checkout).is_err());
            std::fs::remove_file(extra).unwrap();
        }
        let parent = base.join(".cargo/config.toml");
        std::fs::write(&parent, "[env]\nRUSTC_BOOTSTRAP = \"1\"\n").unwrap();
        assert!(cargo_config(&checkout).is_err());
        std::fs::remove_file(&parent).unwrap();
        assert!(cargo_config(&checkout).is_ok());

        let nested = checkout.join(".claude/worktrees/nested");
        std::fs::create_dir_all(nested.join(".cargo")).unwrap();
        let nested_config = nested.join(".cargo/config.toml");
        std::fs::write(&nested_config, &config).unwrap();
        assert!(cargo_config(&nested).is_ok(), "identical parent config");
        std::fs::write(&parent, &config).unwrap();
        assert!(
            cargo_config(&nested).is_ok(),
            "multiple identical ancestors"
        );
        for ancestor in [&parent, &path, &nested_config] {
            std::fs::write(ancestor, format!("{config}\n[env]\nCC = \"unapproved\"\n")).unwrap();
            let error = cargo_config(&nested).unwrap_err();
            assert!(error.contains("reviewed crypto source pin"), "{error}");
            assert!(error.contains(&ancestor.display().to_string()), "{error}");
            std::fs::remove_file(ancestor).unwrap();
            std::fs::create_dir(ancestor).unwrap();
            assert!(
                cargo_config(&nested).is_err(),
                "unreadable config directory"
            );
            std::fs::remove_dir(ancestor).unwrap();
            std::os::unix::fs::symlink("absent", ancestor).unwrap();
            assert!(cargo_config(&nested).is_err(), "dangling config symlink");
            std::fs::remove_file(ancestor).unwrap();
            std::os::unix::fs::symlink("/dev/zero", ancestor).unwrap();
            let error = cargo_config(&nested).unwrap_err();
            assert!(error.contains("must be a regular file"), "{error}");
            std::fs::remove_file(ancestor).unwrap();
            std::fs::write(ancestor, vec![b'x'; 4097]).unwrap();
            let error = cargo_config(&nested).unwrap_err();
            assert!(error.contains("at most 4096 bytes"), "{error}");
            std::fs::write(ancestor, &config).unwrap();
        }
        for directory in [&base, &checkout, &nested] {
            let legacy = directory.join(".cargo/config");
            std::fs::write(&legacy, &config).unwrap();
            let error = cargo_config(&nested).unwrap_err();
            assert!(error.contains("refuses additional Cargo config"), "{error}");
            assert!(error.contains(&legacy.display().to_string()), "{error}");
            std::fs::remove_file(legacy).unwrap();
        }
        std::fs::remove_file(&nested_config).unwrap();
        let error = cargo_config(&nested).unwrap_err();
        assert!(error.contains("read crypto Cargo config"), "{error}");
        assert!(
            error.contains(&nested_config.display().to_string()),
            "{error}"
        );
        std::fs::write(&nested_config, &config).unwrap();
        assert!(cargo_config(&nested).is_ok());
        for name in LOCAL_SOURCES {
            std::fs::create_dir(checkout.join(name)).unwrap();
            assert!(no_build_script(&checkout, name).is_ok());
            let script = checkout.join(name).join("build.rs");
            std::fs::write(&script, "fn main() {}\n").unwrap();
            assert!(no_build_script(&checkout, name).is_err());
            std::fs::remove_file(&script).unwrap();
            std::os::unix::fs::symlink("absent", &script).unwrap();
            assert!(no_build_script(&checkout, name).is_err());
        }
    }

    #[test]
    fn std_source_pins_refuse_dependency_changes() {
        let root = root();
        for &name in LOCAL_SOURCES.iter().filter(|name| !admitted(name)) {
            if !root.join(name).join("Cargo.toml").exists() {
                continue;
            }
            let manifest = std::fs::read_to_string(root.join(name).join("Cargo.toml")).unwrap();
            let lock = std::fs::read_to_string(root.join(name).join("Cargo.lock")).unwrap();
            assert!(manifest_pin(name, &manifest).is_ok());
            assert!(manifest_pin(
                name,
                &format!("{manifest}\n[dependencies]\nforeign = \"1\"\n")
            )
            .is_err());
            let foreign = format!("{lock}\n[[package]]\nname = \"foreign\"\nversion = \"1.0.0\"\n");
            assert!(lock_pin(name, &lock).is_ok());
            assert!(lock_pin(name, &foreign).is_err());
            assert!(!admitted(name));
        }
    }

    #[test]
    fn exact_admission_rejects_manifest_and_lock_mutations() {
        let root = root();
        if !root.join("td-crypto/Cargo.toml").exists() {
            eprintln!("SKIP: builder-only source tree has no crypto admission inputs");
            return;
        }
        for name in ADMITTED {
            let manifest = std::fs::read_to_string(root.join(name).join("Cargo.toml")).unwrap();
            let lock = std::fs::read_to_string(root.join(name).join("Cargo.lock")).unwrap();
            assert!(manifest_pin(name, &manifest).is_ok());
            assert!(lock_pin(name, &lock).is_ok());
            for bad in [
                format!("{manifest}\n[build-dependencies]\ncc = \"1\"\n"),
                manifest.replace("[dependencies]", "[target.'cfg(unix)'.dependencies]"),
                manifest.replace("[dependencies]", "[dependencies]\nring = \"0.17\""),
            ] {
                assert!(manifest_pin(name, &bad).is_err());
            }
            let entry = "name = \"td-x509\"\nversion = \"0.1.0\"\n";
            for bad in [
                format!("{lock}\n[[package]]\nname = \"ring\"\nversion = \"0.17.14\"\n"),
                lock.replace(
                    entry,
                    &format!("{entry}source = \"registry+https://example.org\"\n"),
                ),
                lock.replace("name = \"td-x509\"", "name = \"rustls\""),
                format!("{lock}\n[[package]]\nname = \"td-ssh\"\nversion = \"0.1.0\"\n"),
                format!("{lock}\n[metadata]\n"),
                "version = 4\n".into(),
            ] {
                assert_ne!(bad, lock);
                assert!(lock_pin(name, &bad).is_err(), "{name}: {bad}");
            }
            assert!(manifest_pin("td-other", &manifest).is_err());
            assert!(lock_pin("td-other", &lock).is_err());
        }
    }

    #[test]
    fn the_crypto_manifest_is_its_frame_and_its_dependency_lines() {
        let Ok(manifest) = std::fs::read_to_string(root().join("td-crypto/Cargo.toml")) else {
            return;
        };
        assert!(crypto_manifest(&manifest));
        assert!(crypto_manifest(&format!("# another word\n{manifest}")));
        let first = CRYPTO_DEPENDENCIES[0];
        for bad in [
            format!("{manifest}\n[dev-dependencies]\nrustls = \"0.23\"\n"),
            format!("{manifest}\n[features]\ndefault = []\n"),
            format!("{manifest}\n[profile.release]\ndebug-assertions = true\n"),
            format!("{manifest}\n[patch.crates-io]\n"),
            format!("{manifest}\n[dependencies.ring]\nversion = \"0.17\"\n"),
            manifest.replace("[workspace]", "[workspace]\ndependencies = {}"),
            manifest.replace("[package]", "[package]\nbuild = \"custom-build.rs\""),
            manifest.replace("[package]", "[package]\n links = \"crypto\""),
            manifest.replace("unwrap_used = \"deny\"", "unwrap_used = \"allow\""),
            manifest.replace(first, "rustls = \"=0.23.49\""),
            manifest.replace(first, "td-primitives = { path = \"../elsewhere\" }"),
            manifest.replace(&format!("{first}\n"), ""),
            // The right line, spelled otherwise.
            manifest.replace(first, &format!("{first} # ring = \"0.17\"")),
            manifest.replace(first, &format!(" {first}")),
        ] {
            assert_ne!(bad, manifest);
            assert!(!crypto_manifest(&bad), "{bad}");
        }
    }

    #[test]
    fn active_graph_is_the_exact_local_one() {
        let root = root();
        if !root.join("td-crypto").is_dir() {
            return;
        }
        let row = |package: &str| {
            let path = root.join(package).canonicalize().unwrap();
            format!("{package} v0.1.0 ({})|\n", path.display())
        };
        // The local names come from the locks.
        // The only dev edges of admitted roots also occur as normal edges.
        let mut staged = BTreeSet::new();
        for &name in ADMITTED {
            staged.extend(sources(name));
            let lock = std::fs::read_to_string(root.join(name).join("Cargo.lock")).unwrap();
            let names = crate::crate_policy::lock_package_names(name, &lock).unwrap();
            let graph: String = names.iter().map(|package| row(package)).collect();
            active_graph(&root, name, &graph).unwrap();
            for package in &names {
                let row = row(package);
                for changed in [
                    graph.replace(&row, ""),
                    graph.replace(&row, &row.replace("v0.1.0", "v0.2.0")),
                    graph.replace(&row, &row.replace(" (", " (/wrong")),
                    graph.replace(&row, &row.replace('|', "|oracle")),
                ] {
                    assert!(
                        active_graph(&root, name, &changed).is_err(),
                        "{name}: {row}"
                    );
                }
            }
            for bad in [
                format!("{graph}sha2 v0.11.3|default\n"),
                format!("{graph}webpki-roots v1.0.12|\n"),
                format!("{graph}cc v1.15.0|parallel\n"),
                format!("{graph}ring v0.17.14|alloc\n"),
                format!("{graph}rustls v0.23.49|custom-provider,std,tls12\n"),
                format!("{graph}{}", row("td-ssh")),
            ] {
                assert!(active_graph(&root, name, &bad).is_err(), "{name}");
            }
            assert!(active_graph(&root, "td-other", &graph).is_err());
        }
        assert_eq!(staged, LOCAL_SOURCES.iter().copied().collect());
        for name in ["td-db-client", "td-db-types", "td-mta-schema"] {
            assert!(sources("td-mta").any(|source| source == name));
            assert!(!sources("td-https").any(|source| source == name));
        }
    }
}
