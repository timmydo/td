//! Named dependency admission for td-crypto, its Rustls provider and consumers.

use std::collections::BTreeSet;
use std::io::Read;
use std::path::Path;

pub(crate) const ADMITTED: &[&str] = &[
    "td-acme",
    "td-crypto",
    "td-http",
    "td-https",
    "td-mta",
    "td-tls-provider",
    "td-transport",
];

pub(crate) const LOCAL_SOURCES: &[&str] = &[
    "td-acme",
    "td-alloc",
    "td-calendar",
    "td-civil",
    "td-crypto",
    "td-encoding",
    "td-fs",
    "td-header",
    "td-html",
    "td-http",
    "td-https",
    "td-json",
    "td-mime",
    "td-mta",
    "td-nfc",
    "td-postgres",
    "td-primitives",
    "td-source-scan",
    "td-std",
    "td-tls-provider",
    "td-transport",
    "td-unicode",
];

/// td-crypto's external lines: td-tls-provider's rustls line exactly, so the
/// two share one engine with no built-in backend, and Mozilla's roots.
pub(crate) const DEPENDENCIES: &[&str] = &[
    "rustls = { version = \"=0.23.46\", default-features = false, features = [\"custom-provider\", \"std\", \"tls12\"] }",
    "webpki-roots = \"=1.0.11\"",
];

pub(crate) fn admitted(name: &str) -> bool {
    ADMITTED.contains(&name)
}

pub(crate) fn manifest_pin(name: &str, text: &str) -> Result<(), String> {
    let expected = match name {
        "td-acme" => "d94b1d6fa63add84ac840448337383a905c26edee34cc7903da1237493e107f4",
        "td-alloc" => "c648e55769cba00f7ca1fb07dad9151bdbedb442c926c5746005b8303aef0655",
        "td-calendar" => "8cf37d19085214d0c2d1203ed037db144b301fed5aa81a5d474613db9036736b",
        "td-civil" => "61ca8f5e5908a5d51e2f909d3047891c569955bcb376cff900f8d24f649f5581",
        "td-crypto" => "720198b066801724a9d45a0cdc85d9c61f20033a6610795bb7cd897fe165b443",
        "td-encoding" => "0f387a589f5bfb80f165f5a86b4f1045777b4a614e2c6012b472ef5e57b981a8",
        "td-fs" => "cabc6f5579b582907e83c200991f733a561363594f703aa3cb0a2e03f6694f42",
        "td-header" => "4e8dd9a6be096e9ffa65cbb26e71a8f3ec8a9c32c9d83211a1c490a43508aac9",
        "td-html" => "d892e3371345b68f8a95602c76bc80098b3933648bdf0c17e82619be6ace9063",
        "td-http" => "52ae97344642f92c66d3b49e763d2bb1dcb3bbd061b3e21a5d1416b29facc7bb",
        "td-https" => "05cf497c6ca462c6962e50d89114d4abab9f03e84f88d2457a94d9243a5318fe",
        "td-json" => "fe4375787cdad48840095c4ca776fc3d761170e5115a339d4dc6379129f0e120",
        "td-mime" => "fbd6ada3d4a91a6ca8a9958a404f055a9254bd0020a3b3f72abcd24cfb409762",
        "td-mta" => "71ef9d6bf132207dd1116e67bbd65c08f2c81b59f47999d2d6ac36afe4bc9322",
        "td-nfc" => "39d752d381e239345e4ba213ea2ce2fb4efb723a4ea9f16f1d8aa1f1173359cf",
        "td-postgres" => "8a328fc8505ddebeda0abca7654013cf3e40228117d91c2abd919333a0a5d0dd",
        "td-primitives" => "0f4961da97adcf372ebebfd6e57e6411d6d5fe4d69cbb62d0b213aad8e4c16d0",
        "td-source-scan" => "a380afb246633ec088b69078cd005c4d86fbccc442fac738bce8aa2519abd3c1",
        "td-std" => "5ef0e6428f3d5e6a27cef75a95509a0ec190bec1aae97758e5e3fdc6bf3d4c01",
        "td-tls-provider" => "b6c4742d6c92c053f6d1595dbb29ff11a8396775e23e30e0317bb6ee72f10298",
        "td-transport" => "20674c7d7b515becb89146ba3d4b1655eebbc570fedba721d5a11612535141c5",
        "td-unicode" => "35c8e540aaed88a68ee67bb2a9a602955a4099e40dcafd0f67b2864dc76e4dcd",
        _ => {
            return Err(format!(
                "{name} has no external crypto dependency admission"
            ))
        }
    };
    check_pin(name, "Cargo.toml", text, expected)
}

pub(crate) fn lock_pin(name: &str, text: &str) -> Result<(), String> {
    let expected = match name {
        "td-acme" => "c90f97b396744284d57507299aea51238f5c64fc33ce1b83b4208ca5e74367b4",
        "td-alloc" => "57ca82966628b4967d2feda6313331020e1e33a3ec0726ba7d5f16277bf2320d",
        "td-calendar" => "2ff3499968dbcd6f344b770b95966f79ed4e049ec312fe3285bcc72365f85293",
        "td-civil" => "ec02ec2070400317abe5992803e9497f5cefe3e8337ccd566b04ad4fb6a6fae4",
        "td-crypto" => "63993ee6fdf15482e7a8493c2509e078aade1fe064bc65f46245999b368f66f2",
        "td-encoding" => "ff47e0242e7ae8412bec4945e512f34af71dae371b5e2a75925f9aaa6f05e9cb",
        "td-fs" => "d907e7d97198344c058b8403d2a07c08174081bcd8af0f4d9e276c0131766fe2",
        "td-header" => "2862fd9186d5cdef3d645af0b43dee9f77ba51beee5d98219e5aae30db11eabc",
        "td-html" => "6b7524012354ff41ee5c6df66a33f0ac359dc93ec87b29cfe75c3658cc36a081",
        "td-http" => "cd4677dd8739e10a601e224570c1c9ea62a1354ea597212fc52d42cd1d01e696",
        "td-https" => "9e97ed32eea257591e43786b55897cca8f493a13edd8b31f5eef3e6459788b07",
        "td-json" => "6ac5a50e09d493979e6b7c43a4553489537e428e001be5b44e99942425a0a9d2",
        "td-mime" => "959581604be8f7342e98c1356b80e32bc43527173c5f0fd3e5b9365f6421c614",
        "td-mta" => "4eeb3690c1b37f26aa92e810c5115d3f13e07b0f0a8cb55db63e937f683b479c",
        "td-nfc" => "6b447fb42d5b4e2aa2a02da0817647db6f178d445f8dc3861c7c9a011cce4695",
        "td-postgres" => "855684a250346447ed532fb41d929cafccb26d191ba43d11c11aab9bcab68a0b",
        "td-primitives" => "388616b0ea8bc440730c90424f57a66dd8921b6c6b08ab2518d51d6da561fd13",
        "td-source-scan" => "1b14eed16717e72e43ad4e8bbc33976a11fc3039bff763852ca1cb1a23010542",
        "td-std" => "dcbb42c1e823d334a50812344127347b8cd6e4aef4aee86fc61347a497c984e7",
        "td-tls-provider" => "46e710a0aaab04b17090c56ce3c7dcb46de35c18b4016ef2091f9969328cb389",
        "td-transport" => "a01dd790db7e3b4488b5f4d9c72dab5ebdc42157b13d56d83b52f77de964fc1d",
        "td-unicode" => "9aebff351c846be240eada06183b3efd5d2b7d501c22f707e21d050b02c32b1b",
        _ => {
            return Err(format!(
                "{name} has no external crypto dependency admission"
            ))
        }
    };
    check_pin(name, "Cargo.lock", text, expected)
}

fn check_pin(name: &str, file: &str, text: &str, expected: &str) -> Result<(), String> {
    let actual = crate::sha256::hex_digest(text.as_bytes());
    if actual != expected {
        return Err(format!(
            "{name}/{file} differs from the reviewed crypto source pin; review the manifest, lock and feature closure before updating this policy"
        ));
    }
    Ok(())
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

// Cargo metadata can include inactive optional edges. Cargo tree's selected
// normal/build graph is checked separately from the complete locked sources.
// td-crypto's graph is td-tls-provider's and Mozilla's roots: no package in it
// has a build script that compiles C. Consumers add only local crates.
const ACTIVE: &str = "webpki-roots v1.0.11|
";

/// td-tls-provider's selected graph: rustls with no built-in backend, its
/// cryptography all td-primitives, which is std only.
const TLS_PROVIDER_ACTIVE: &str = "once_cell v1.21.4|alloc,race,std
rustls v0.23.46|custom-provider,std,tls12
rustls-pki-types v1.15.1|alloc,default,std
rustls-webpki v0.103.16|alloc,std
subtle v2.6.1|
untrusted v0.9.0|
zeroize v1.9.1|alloc,default
";

/// Vendored directory names (`name-version`) of the packages the admitted
/// graphs compile. Locked-only packages contribute no code to an artifact.
pub(crate) fn active_vendor_dirs() -> BTreeSet<String> {
    ACTIVE
        .lines()
        .chain(TLS_PROVIDER_ACTIVE.lines())
        .filter_map(|line| {
            let (name, rest) = line.split_once(" v")?;
            let version = rest.split(['|', ' ']).next()?;
            Some(format!("{name}-{version}"))
        })
        .collect()
}

/// Each admitted consumer has its own exact local graph. The layers are
/// cumulative until the split between the gateway and mail.
fn active_local(name: &str) -> impl Iterator<Item = &'static str> + '_ {
    const TLS: &[&str] = &["td-primitives", "td-tls-provider"];
    const CRYPTO: &[&str] = &["td-crypto"];
    const TRANSPORT: &[&str] = &["td-calendar", "td-transport"];
    const HTTP: &[&str] = &["td-alloc", "td-http", "td-std"];
    const ACME: &[&str] = &["td-acme", "td-civil", "td-json"];
    const HTTPS: &[&str] = &["td-fs", "td-https"];
    const MAIL: &[&str] = &[
        "td-encoding",
        "td-fs",
        "td-header",
        "td-html",
        "td-mime",
        "td-mta",
        "td-nfc",
        "td-postgres",
        "td-unicode",
    ];
    let layers: &[&[&str]] = match name {
        "td-tls-provider" => &[TLS],
        "td-crypto" => &[TLS, CRYPTO],
        "td-transport" => &[TLS, CRYPTO, TRANSPORT],
        "td-http" => &[TLS, CRYPTO, TRANSPORT, HTTP],
        "td-acme" => &[TLS, CRYPTO, TRANSPORT, HTTP, ACME],
        "td-https" => &[TLS, CRYPTO, TRANSPORT, HTTP, ACME, HTTPS],
        "td-mta" => &[TLS, CRYPTO, TRANSPORT, HTTP, ACME, MAIL],
        _ => &[],
    };
    layers.iter().flat_map(|layer| layer.iter().copied())
}

/// The host always extracts the shared vendor from td-crypto's lock.
/// Portable mail also builds td-primitives' tests with td-source-scan.
pub(crate) fn sources(name: &str) -> impl Iterator<Item = &'static str> + '_ {
    active_local(name)
        .chain((name == "td-tls-provider").then_some("td-crypto"))
        .chain((name == "td-mta").then_some("td-source-scan"))
}

pub(crate) fn active_graph(root: &Path, name: &str, output: &str) -> Result<(), String> {
    if !admitted(name) {
        return Err(format!(
            "{name} has no external crypto dependency admission"
        ));
    }
    let mut expected: BTreeSet<String> = TLS_PROVIDER_ACTIVE.lines().map(str::to_owned).collect();
    if name != "td-tls-provider" {
        expected.extend(ACTIVE.lines().map(str::to_owned));
    }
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

/// td-tls-provider's one external line: rustls's engine and nothing else, its
/// built-in backends off.
pub(crate) const TLS_PROVIDER_DEPENDENCIES: &[&str] = &[
    "rustls = { version = \"=0.23.46\", default-features = false, features = [\"custom-provider\", \"std\", \"tls12\"] }",
];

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
        for name in [
            "td-alloc",
            "td-calendar",
            "td-civil",
            "td-encoding",
            "td-fs",
            "td-header",
            "td-html",
            "td-json",
            "td-mime",
            "td-nfc",
            "td-unicode",
            "td-postgres",
            "td-primitives",
            "td-source-scan",
            "td-std",
        ] {
            if !root.join(name).join("Cargo.toml").exists() {
                continue;
            }
            let manifest = std::fs::read_to_string(root.join(name).join("Cargo.toml")).unwrap();
            let lock = std::fs::read_to_string(root.join(name).join("Cargo.lock")).unwrap();
            assert!(manifest_pin(name, &manifest).is_ok());
            assert!(lock_pin(name, &lock).is_ok());
            assert!(manifest_pin(
                name,
                &format!("{manifest}\n[dependencies]\nforeign = \"1\"\n")
            )
            .is_err());
            assert!(lock_pin(
                name,
                &format!("{lock}\n[[package]]\nname = \"foreign\"\nversion = \"1.0.0\"\n")
            )
            .is_err());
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
            for bad in [
                lock.replace("version = \"0.23.46\"", "version = \"0.23.45\""),
                lock.replace("checksum = \"", "checksum = \"0"),
                format!("{lock}\n[[package]]\nname = \"unapproved\"\nversion = \"1.0.0\"\n"),
            ] {
                assert!(lock_pin(name, &bad).is_err());
            }
            assert!(manifest_pin("td-other", &manifest).is_err());
            assert!(lock_pin("td-other", &lock).is_err());
        }
        let manifest = std::fs::read_to_string(root.join("td-tls-provider/Cargo.toml")).unwrap();
        let lock = std::fs::read_to_string(root.join("td-tls-provider/Cargo.lock")).unwrap();
        assert!(manifest_pin("td-tls-provider", &manifest).is_ok());
        assert!(lock_pin("td-tls-provider", &lock).is_ok());
        for line in TLS_PROVIDER_DEPENDENCIES {
            assert!(manifest.lines().any(|candidate| candidate == *line));
        }
        // The hash pins are what refuse these: any byte changed reds, a
        // backend feature or extra dependency among them.
        for bad in [
            format!("{manifest}\n[build-dependencies]\ncc = \"1\"\n"),
            manifest.replace("\"custom-provider\", ", ""),
            manifest.replace("\"tls12\"]", "\"tls12\", \"ring\"]"),
            manifest.replace("[dependencies]", "[dependencies]\nlog = \"0.4\""),
        ] {
            assert!(manifest_pin("td-tls-provider", &bad).is_err());
        }
        for bad in [
            lock.replace("version = \"0.23.46\"", "version = \"0.23.45\""),
            lock.replace("checksum = \"", "checksum = \"0"),
            format!("{lock}\n[[package]]\nname = \"unapproved\"\nversion = \"1.0.0\"\n"),
        ] {
            assert!(lock_pin("td-tls-provider", &bad).is_err());
        }
    }

    #[test]
    fn active_vendor_dirs_name_every_active_package_and_no_locked_only_one() {
        let dirs = active_vendor_dirs();
        // The graphs share packages: td-tls-provider's rustls closure is the
        // crypto graph's under other features.
        let packages: BTreeSet<&str> = ACTIVE
            .lines()
            .chain(TLS_PROVIDER_ACTIVE.lines())
            .filter_map(|line| line.split_once('|').map(|(package, _)| package))
            .collect();
        assert_eq!(dirs.len(), packages.len());
        assert!(dirs.contains("webpki-roots-1.0.11"));
        assert!(!dirs.contains("aws-lc-rs-1.19.0"));
        assert!(!dirs.contains("cc-1.11.0"));
        assert!(dirs.contains("rustls-0.23.46"));
        // The mail graph compiles no PostgreSQL closure, and no runtime.
        assert!(!dirs.iter().any(|dir| dir.starts_with("tokio")));
        assert!(!dirs.iter().any(|dir| dir.starts_with("postgres-")));
        assert!(!dirs.contains("ring-0.17.14"));
        // A name or version that drifted from the lock would match no vendored
        // directory, and its notice would silently stop being required.
        let lock = std::fs::read_to_string(root().join("td-crypto/Cargo.lock")).unwrap();
        let mut locked = BTreeSet::new();
        let mut name = None;
        for line in lock.lines() {
            if let Some(value) = line.strip_prefix("name = ") {
                name = Some(value.trim_matches('"').to_string());
            } else if let (Some(value), Some(name)) = (line.strip_prefix("version = "), &name) {
                locked.insert(format!("{name}-{}", value.trim_matches('"')));
            }
        }
        let missing: Vec<_> = dirs.difference(&locked).collect();
        assert!(
            missing.is_empty(),
            "not in td-crypto/Cargo.lock: {missing:?}"
        );
    }

    /// Every registry package (name, version, checksum) of a lock.
    fn registry_packages(lock: &str) -> BTreeSet<(String, String, String)> {
        lock.split("[[package]]")
            .filter_map(|entry| {
                let field = |key: &str| {
                    entry.lines().find_map(|line| {
                        line.strip_prefix(key)
                            .map(|value| value.trim_matches('"').to_string())
                    })
                };
                Some((
                    field("name = ")?,
                    field("version = ")?,
                    field("checksum = ")?,
                ))
            })
            .collect()
    }

    #[test]
    fn every_admitted_lock_is_served_by_the_crypto_vendor() {
        let root = root();
        let Ok(lock) = std::fs::read_to_string(root.join("td-crypto/Cargo.lock")) else {
            eprintln!("SKIP: builder-only source tree has no td-crypto lock");
            return;
        };
        let vendor = registry_packages(&lock);
        assert!(vendor.iter().any(|(name, ..)| name == "rustls"));
        for name in ADMITTED {
            let lock = std::fs::read_to_string(root.join(name).join("Cargo.lock")).unwrap();
            let packages = registry_packages(&lock);
            if *name == "td-tls-provider" {
                assert!(packages.is_subset(&vendor));
            } else {
                assert_eq!(packages, vendor, "{name}");
            }
            let mut drifted = packages;
            let (pkg, version, checksum) = drifted.pop_first().unwrap();
            drifted.insert((pkg, version, format!("0{checksum}")));
            assert!(!drifted.is_subset(&vendor));
        }
    }

    #[test]
    fn active_graph_rejects_inactive_backend_and_feature_drift() {
        let root = root();
        if !root.join("td-crypto").is_dir() {
            return;
        }
        let crypto = root.join("td-crypto").canonicalize().unwrap();
        let provider = root.join("td-tls-provider").canonicalize().unwrap();
        let primitives = root.join("td-primitives").canonicalize().unwrap();
        let tls = format!(
            "{TLS_PROVIDER_ACTIVE}td-tls-provider v0.1.0 ({})|\ntd-primitives v0.1.0 ({})|\n",
            provider.display(),
            primitives.display()
        );
        let graph = format!("{tls}{ACTIVE}td-crypto v0.1.0 ({})|\n", crypto.display());
        assert!(active_graph(&root, "td-crypto", &graph).is_ok());
        for bad in [
            // A built-in backend, or a C build, back in the selected graph.
            format!("{graph}ring v0.17.14|alloc\n"),
            format!("{graph}aws-lc-rs v1.19.0|alloc,aws-lc-sys,non-fips,prebuilt-nasm\n"),
            format!("{graph}cc v1.11.0|parallel\n"),
            graph.replace(
                "rustls v0.23.46|custom-provider,std,tls12",
                "rustls v0.23.46|aws-lc-rs,aws_lc_rs,custom-provider,std,tls12",
            ),
            graph.replace(
                "rustls-webpki v0.103.16|alloc,std",
                "rustls-webpki v0.103.16|alloc,ring,std",
            ),
            graph.replace("webpki-roots v1.0.11|\n", ""),
            graph.replace(&crypto.display().to_string(), "/wrong/source"),
            graph.replace(
                &format!("td-tls-provider v0.1.0 ({})|\n", provider.display()),
                "",
            ),
            graph.replace(
                &format!("td-primitives v0.1.0 ({})|\n", primitives.display()),
                "",
            ),
        ] {
            assert!(active_graph(&root, "td-crypto", &bad).is_err());
        }
        // The local names come from the independently pinned locks.
        // The only dev edges of admitted roots also occur as normal edges.
        let mut staged = BTreeSet::new();
        for &name in ADMITTED {
            staged.extend(sources(name));
            if matches!(name, "td-crypto" | "td-tls-provider") {
                continue;
            }
            let lock = std::fs::read_to_string(root.join(name).join("Cargo.lock")).unwrap();
            let mut consumer = format!("{TLS_PROVIDER_ACTIVE}{ACTIVE}");
            let mut locals = Vec::new();
            for package in lock.lines().filter_map(|line| {
                line.strip_prefix("name = \"")?
                    .strip_suffix('"')
                    .filter(|pkg| pkg.starts_with("td-"))
            }) {
                let path = root.join(package).canonicalize().unwrap();
                let row = format!("{package} v0.1.0 ({})|\n", path.display());
                consumer.push_str(&row);
                locals.push(row);
            }
            active_graph(&root, name, &consumer).unwrap();
            for row in locals {
                for changed in [
                    consumer.replace(&row, ""),
                    consumer.replace(&row, &row.replace("v0.1.0", "v0.2.0")),
                    consumer.replace(&row, &row.replace(" (", " (/wrong")),
                ] {
                    assert!(
                        active_graph(&root, name, &changed).is_err(),
                        "{name}: {row}"
                    );
                }
            }
            for bad in [
                format!("{consumer}postgres-protocol v0.6.12|default\n"),
                format!("{consumer}ring v0.17.14|alloc\n"),
                consumer.replace("tls12", "tls12,ring"),
            ] {
                assert!(active_graph(&root, name, &bad).is_err());
            }
            assert!(active_graph(&root, "td-other", &consumer).is_err());
            assert!(active_graph(&root, name, &graph).is_err());
        }
        assert_eq!(staged, LOCAL_SOURCES.iter().copied().collect());
        assert!(active_graph(&root, "td-tls-provider", &tls).is_ok());
        assert!(active_graph(&root, "td-crypto", &tls).is_err());
        assert!(active_graph(&root, "td-tls-provider", &graph).is_err());
        for bad in [
            format!("{tls}ring v0.17.14|alloc\n"),
            format!("{tls}aws-lc-rs v1.19.0|alloc,aws-lc-sys,non-fips,prebuilt-nasm\n"),
            format!("{tls}log v0.4.35|\n"),
            tls.replace(
                "rustls v0.23.46|custom-provider,std,tls12",
                "rustls v0.23.46|custom-provider,logging,std,tls12",
            ),
            tls.replace(
                "rustls-webpki v0.103.16|alloc,std",
                "rustls-webpki v0.103.16|alloc,ring,std",
            ),
            tls.replace(
                &format!("td-primitives v0.1.0 ({})|\n", primitives.display()),
                "",
            ),
            tls.replace(&primitives.display().to_string(), "/wrong/primitives"),
            format!("{tls}td-crypto v0.1.0 ({})|\n", crypto.display()),
        ] {
            assert!(active_graph(&root, "td-tls-provider", &bad).is_err());
        }
    }
}
