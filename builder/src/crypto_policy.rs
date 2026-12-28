//! Named dependency admission for td-crypto, its TLS engine and consumers.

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
    "td-postgres",
    "td-primitives",
    "td-source-scan",
    "td-std",
    "td-tls",
    "td-tls-provider",
    "td-transport",
    "td-unicode",
    "td-x509",
];

/// The TLS engine under td-crypto. Its manifest names one of the two, and
/// every admitted crate of that tree is judged by that one.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub(crate) enum Engine {
    /// Rustls through td-tls-provider, each manifest and lock at its digest.
    Rustls,
    /// td-tls and td-x509: nothing from outside the repository.
    Td,
}

/// td-crypto's dependency lines on td-tls, all of them, as Cargo sorts them.
const TD_DEPENDENCIES: &[&str] = &[
    "td-primitives = { path = \"../td-primitives\" }",
    "td-tls = { path = \"../td-tls\" }",
    "td-x509 = { path = \"../td-x509\" }",
];

/// SHA-256 of td-crypto's manifest without its blank and comment lines and
/// those under `[dependencies]`. The same for both engines, so neither changes
/// a lint, profile, feature or script.
const CRYPTO_FRAME: &str = "9082c3dcdedcc5d441011fab6754d00df15ff809b127aff59895c9e0bd8f1dbc";

fn on_td_tls(manifest: &str) -> bool {
    let mut frame = crate::sha256::Sha256::new();
    let mut dependencies = TD_DEPENDENCIES.iter().copied();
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

fn manifest_engine(text: &str) -> Result<Engine, String> {
    if on_td_tls(text) {
        return Ok(Engine::Td);
    }
    check_pin("td-crypto", "Cargo.toml", text, CRYPTO_MANIFEST).map(|()| Engine::Rustls)
}

/// The engine of a tree. The change from one to the other is whole: a tree on
/// td-tls has no td-tls-provider left.
pub(crate) fn engine(root: &Path) -> Result<Engine, String> {
    let [manifest, provider] =
        ["td-crypto/Cargo.toml", "td-tls-provider"].map(|path| root.join(path));
    let text =
        std::fs::read_to_string(manifest).map_err(|e| format!("read td-crypto/Cargo.toml: {e}"))?;
    let engine = manifest_engine(&text)?;
    match std::fs::symlink_metadata(provider).map_err(|e| e.kind()) {
        Err(std::io::ErrorKind::NotFound) => Ok(engine),
        _ if engine == Engine::Rustls => Ok(engine),
        _ => Err("td-crypto is on td-tls, but td-tls-provider remains".into()),
    }
}

/// td-crypto's external lines: td-tls-provider's rustls line exactly, so the
/// two share one engine with no built-in backend, and Mozilla's roots.
pub(crate) const DEPENDENCIES: &[&str] = &[
    "rustls = { version = \"=0.23.49\", default-features = false, features = [\"custom-provider\", \"std\", \"tls12\"] }",
    "webpki-roots = \"=1.0.12\"",
];

pub(crate) fn admitted(name: &str) -> bool {
    ADMITTED.contains(&name)
}

const CRYPTO_MANIFEST: &str = "01b37aefb57370515abaa10ac5626ab02b14833f37b78451a985e604e536a54a";

pub(crate) fn manifest_pin(name: &str, text: &str) -> Result<(), String> {
    let expected = match name {
        "td-crypto" => return manifest_engine(text).map(drop),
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
        "td-mta" => "21197e9da69c79fbb271ddad81dabb7f0fed59a6b29753849c57ebe95a40a86b",
        "td-mta-schema" => "ff5a962cc8961193980d856d0b01406226d4dcb885509fae3091980387aa28c5",
        "td-nfc" => "39d752d381e239345e4ba213ea2ce2fb4efb723a4ea9f16f1d8aa1f1173359cf",
        "td-postgres" => "8a328fc8505ddebeda0abca7654013cf3e40228117d91c2abd919333a0a5d0dd",
        "td-primitives" => "0f4961da97adcf372ebebfd6e57e6411d6d5fe4d69cbb62d0b213aad8e4c16d0",
        "td-source-scan" => "a380afb246633ec088b69078cd005c4d86fbccc442fac738bce8aa2519abd3c1",
        "td-std" => "5ef0e6428f3d5e6a27cef75a95509a0ec190bec1aae97758e5e3fdc6bf3d4c01",
        "td-tls" => "03b4c39b4c4fc63eef875ca16e63b30ff438c0188a7bd54462db768b93add2d6",
        "td-tls-provider" => "69033785243106884cc969350619d0446113f4b8fe16a702160026764152ba29",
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

/// Rustls's locks are held to their digests. An admitted crate's on td-tls is
/// held to its exact local graph, no package with a source; its siblings'
/// keep their digests.
pub(crate) fn lock_pin(engine: Engine, name: &str, text: &str) -> Result<(), String> {
    if engine == Engine::Td && admitted(name) {
        return local_lock(name, text);
    }
    let expected = match name {
        "td-acme" => "128971672175cff9c51cf1b2e8f612cf3f6b6ab87d5be5829e261ad6bae64eba",
        "td-alloc" => "57ca82966628b4967d2feda6313331020e1e33a3ec0726ba7d5f16277bf2320d",
        "td-calendar" => "2ff3499968dbcd6f344b770b95966f79ed4e049ec312fe3285bcc72365f85293",
        "td-civil" => "ec02ec2070400317abe5992803e9497f5cefe3e8337ccd566b04ad4fb6a6fae4",
        "td-crypto" => "6be57fd720ca49ac5b19c82f4cc919b62484499f72c4ffe3f5b71a3f71292654",
        "td-db-client" => "b5a4890eca6daf61c72bc7844e8f8b4853ddc0213a366faaf789f4d713f2398e",
        "td-db-types" => "c1ca2ca0842862124825fe233c47c99370f9fd383bb3684b79030d96ef7f729b",
        "td-encoding" => "ff47e0242e7ae8412bec4945e512f34af71dae371b5e2a75925f9aaa6f05e9cb",
        "td-fs" => "d907e7d97198344c058b8403d2a07c08174081bcd8af0f4d9e276c0131766fe2",
        "td-h1" => "9be647d645d38a4637d7243832409656b420bd7308e365e24461d905249d4473",
        "td-header" => "2862fd9186d5cdef3d645af0b43dee9f77ba51beee5d98219e5aae30db11eabc",
        "td-html" => "6b7524012354ff41ee5c6df66a33f0ac359dc93ec87b29cfe75c3658cc36a081",
        "td-http" => "e74038d37094eb76f5ca2a8bd00dba8b1b527ebaab0aff23ae077e633f8638bd",
        "td-https" => "c2b3d599ea6dc86f5bbaa946ca1ab00329e4ec8e1963ee22f07efebf775be7aa",
        "td-json" => "6ac5a50e09d493979e6b7c43a4553489537e428e001be5b44e99942425a0a9d2",
        "td-mime" => "959581604be8f7342e98c1356b80e32bc43527173c5f0fd3e5b9365f6421c614",
        "td-mta" => "f520d6704d46baa826d337ac2bb7758721d8c88203a01ec64968f99f448247d0",
        "td-mta-schema" => "46926dac0b8db67b1c92ae58206bae933023f9ea696b6dd1301138fef8e534a5",
        "td-nfc" => "6b447fb42d5b4e2aa2a02da0817647db6f178d445f8dc3861c7c9a011cce4695",
        "td-postgres" => "855684a250346447ed532fb41d929cafccb26d191ba43d11c11aab9bcab68a0b",
        "td-primitives" => "388616b0ea8bc440730c90424f57a66dd8921b6c6b08ab2518d51d6da561fd13",
        "td-source-scan" => "1b14eed16717e72e43ad4e8bbc33976a11fc3039bff763852ca1cb1a23010542",
        "td-std" => "dcbb42c1e823d334a50812344127347b8cd6e4aef4aee86fc61347a497c984e7",
        "td-tls" => "88ef79d1cfafdb8f26d6fe8e86ce902b6f0b7f29e3732558f57f0ac886d5c40b",
        "td-tls-provider" => "c262a972677fabd882179883e41b22f1da2745f42e2d48681fbb0372fb8a171b",
        "td-transport" => "d28cd81ceb5882def88311ef73ca94cef2963b47b50fb19252eea7af7b4cc773",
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
    if names.len() != active_local(Engine::Td, name).count()
        || !active_local(Engine::Td, name).all(|local| names.iter().any(|found| found == local))
    {
        return Err(format!(
            "{name}/Cargo.lock is not the reviewed local graph on td-tls: {names:?}"
        ));
    }
    Ok(())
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
const ACTIVE: &str = "webpki-roots v1.0.12|
";

/// td-tls-provider's selected graph: rustls with no built-in backend, its
/// cryptography all td-primitives, which is std only.
const TLS_PROVIDER_ACTIVE: &str = "once_cell v1.21.4|alloc,race,std
rustls v0.23.49|custom-provider,std,tls12
rustls-pki-types v1.16.0|alloc,default,std
rustls-webpki v0.103.17|alloc,std
subtle v2.6.1|
untrusted v0.9.0|
zeroize v1.9.2|alloc,default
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
fn active_local(engine: Engine, name: &str) -> impl Iterator<Item = &'static str> + '_ {
    let tls: &[&str] = match engine {
        Engine::Rustls => &["td-primitives", "td-tls-provider"],
        Engine::Td => &["td-primitives", "td-tls", "td-x509"],
    };
    const CRYPTO: &[&str] = &["td-crypto"];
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
        "td-postgres",
        "td-unicode",
    ];
    let layers: Option<&[&[&str]]> = match name {
        "td-tls-provider" if engine == Engine::Rustls => Some(&[]),
        "td-crypto" => Some(&[CRYPTO]),
        "td-transport" => Some(&[CRYPTO, TRANSPORT]),
        "td-http" => Some(&[CRYPTO, TRANSPORT, HTTP]),
        "td-acme" => Some(&[CRYPTO, TRANSPORT, HTTP, ACME]),
        "td-https" => Some(&[CRYPTO, TRANSPORT, HTTP, ACME, HTTPS]),
        "td-mta" => Some(&[CRYPTO, TRANSPORT, HTTP, ACME, MAIL]),
        _ => None,
    };
    layers.into_iter().flat_map(move |layers| {
        std::iter::once(tls)
            .chain(layers.iter().copied())
            .flat_map(|layer| layer.iter().copied())
    })
}

/// The host always extracts the shared vendor from td-crypto's lock.
/// Portable mail also builds td-primitives' tests with td-source-scan.
pub(crate) fn sources(engine: Engine, name: &str) -> impl Iterator<Item = &'static str> + '_ {
    active_local(engine, name)
        .chain((name == "td-tls-provider").then_some("td-crypto"))
        .chain((name == "td-mta").then_some("td-source-scan"))
}

/// Refuses a crate that a tree on this engine has no graph for.
pub(crate) fn on(engine: Engine, name: &str) -> Result<(), String> {
    match active_local(engine, name).next() {
        Some(_) => Ok(()),
        None => Err(format!(
            "{name} has no external crypto dependency admission"
        )),
    }
}

pub(crate) fn active_graph(root: &Path, name: &str, output: &str) -> Result<(), String> {
    active_graph_in(engine(root)?, root, name, output)
}

/// `active_graph` where Cargo ran in `view`, for a tree on `engine`.
pub(crate) fn active_graph_in(
    engine: Engine,
    view: &Path,
    name: &str,
    output: &str,
) -> Result<(), String> {
    on(engine, name)?;
    let (provider, crypto) = match engine {
        Engine::Rustls if name == "td-tls-provider" => (TLS_PROVIDER_ACTIVE, ""),
        Engine::Rustls => (TLS_PROVIDER_ACTIVE, ACTIVE),
        Engine::Td => ("", ""),
    };
    let mut expected = BTreeSet::new();
    expected.extend(provider.lines().chain(crypto.lines()).map(str::to_owned));
    for package in active_local(engine, name) {
        let path = view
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
    "rustls = { version = \"=0.23.49\", default-features = false, features = [\"custom-provider\", \"std\", \"tls12\"] }",
];

#[cfg(test)]
pub(crate) mod tests {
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
            for engine in [Engine::Rustls, Engine::Td] {
                assert!(lock_pin(engine, name, &lock).is_ok());
                assert!(lock_pin(engine, name, &foreign).is_err());
            }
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
            assert!(lock_pin(Engine::Rustls, name, &lock).is_ok());
            assert!(lock_pin(Engine::Td, name, &lock).is_err());
            for bad in [
                format!("{manifest}\n[build-dependencies]\ncc = \"1\"\n"),
                manifest.replace("[dependencies]", "[target.'cfg(unix)'.dependencies]"),
                manifest.replace("[dependencies]", "[dependencies]\nring = \"0.17\""),
            ] {
                assert!(manifest_pin(name, &bad).is_err());
            }
            for bad in [
                lock.replace("version = \"0.23.49\"", "version = \"0.23.45\""),
                lock.replace("checksum = \"", "checksum = \"0"),
                format!("{lock}\n[[package]]\nname = \"unapproved\"\nversion = \"1.0.0\"\n"),
            ] {
                assert!(lock_pin(Engine::Rustls, name, &bad).is_err());
            }
            assert!(manifest_pin("td-other", &manifest).is_err());
            assert!(lock_pin(Engine::Rustls, "td-other", &lock).is_err());
        }
        let manifest = std::fs::read_to_string(root.join("td-tls-provider/Cargo.toml")).unwrap();
        let lock = std::fs::read_to_string(root.join("td-tls-provider/Cargo.lock")).unwrap();
        assert!(manifest_pin("td-tls-provider", &manifest).is_ok());
        assert!(lock_pin(Engine::Rustls, "td-tls-provider", &lock).is_ok());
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
            lock.replace("version = \"0.23.49\"", "version = \"0.23.45\""),
            lock.replace("checksum = \"", "checksum = \"0"),
            format!("{lock}\n[[package]]\nname = \"unapproved\"\nversion = \"1.0.0\"\n"),
        ] {
            assert!(lock_pin(Engine::Rustls, "td-tls-provider", &bad).is_err());
        }
    }

    fn lock_of<'a>(names: impl IntoIterator<Item = &'a str>) -> String {
        names
            .into_iter()
            .fold(String::from("version = 4\n"), |lock, name| {
                format!("{lock}\n[[package]]\nname = \"{name}\"\nversion = \"0.1.0\"\n")
            })
    }

    /// td-crypto's manifest and an admitted lock as the change to td-tls
    /// leaves them, made from the ones on Rustls.
    pub(crate) fn moved(manifest: &str) -> String {
        let (before, rest) = manifest.split_once("[dependencies]\n").unwrap();
        let (_, after) = rest.split_once("\n\n").unwrap();
        format!(
            "{before}[dependencies]\n{}\n\n{after}",
            TD_DEPENDENCIES.join("\n")
        )
    }

    fn locals_on_td_tls(lock: &str) -> Vec<&str> {
        lock.lines()
            .filter_map(|line| line.strip_prefix("name = \"")?.strip_suffix('"'))
            .filter(|name| name.starts_with("td-") && *name != "td-tls-provider")
            .chain(["td-tls", "td-x509"])
            .collect()
    }

    #[test]
    fn the_manifest_on_td_tls_changes_nothing_but_its_dependencies() {
        let Ok(manifest) = std::fs::read_to_string(root().join("td-crypto/Cargo.toml")) else {
            return;
        };
        assert_eq!(manifest_engine(&manifest), Ok(Engine::Rustls));
        let next = moved(&manifest);
        assert_eq!(manifest_engine(&next), Ok(Engine::Td));
        assert_eq!(
            manifest_engine(&format!("# another word\n{next}")),
            Ok(Engine::Td)
        );
        let first = TD_DEPENDENCIES[0];
        for bad in [
            format!("{next}\n[build-dependencies]\ncc = \"1\"\n"),
            format!("{next}\n[dev-dependencies]\nrustls = \"0.23\"\n"),
            format!("{next}\n[features]\ndefault = []\n"),
            format!("{next}\n[profile.release]\ndebug-assertions = true\n"),
            format!("{next}\n[patch.crates-io]\n"),
            format!("{next}\n[dependencies.ring]\nversion = \"0.17\"\n"),
            next.replace("[workspace]", "[workspace]\ndependencies = {}"),
            next.replace("[package]", "[package]\nbuild = \"custom-build.rs\""),
            next.replace("[package]", "[package]\n links = \"crypto\""),
            next.replace("unwrap_used = \"deny\"", "unwrap_used = \"allow\""),
            next.replace(first, &format!("{first}\n{}", DEPENDENCIES[1])),
            next.replace(first, DEPENDENCIES[0]),
            next.replace(first, "td-primitives = { path = \"../elsewhere\" }"),
            next.replace(&format!("{first}\n"), ""),
            next.replace(
                first,
                &format!("{first}\ntd-tls-provider = {{ path = \"../td-tls-provider\" }}"),
            ),
            // The right line, spelled otherwise.
            next.replace(first, &format!("{first} # ring = \"0.17\"")),
            next.replace(first, &format!(" {first}")),
        ] {
            assert!(manifest_engine(&bad).is_err(), "{bad}");
        }
    }

    #[test]
    fn a_tree_on_td_tls_is_judged_whole_and_by_names() {
        let source = root();
        if !source.join("td-crypto/Cargo.toml").exists() {
            return;
        }
        let _cleanup = crate::test_temp::TempDir::new("td-crypto-on-td-tls").unwrap();
        let tree = _cleanup.join("fixture");
        std::fs::create_dir_all(tree.join(".cargo")).unwrap();
        std::fs::copy(
            source.join(".cargo/config.toml"),
            tree.join(".cargo/config.toml"),
        )
        .unwrap();
        std::fs::write(
            tree.join("Cargo.toml"),
            "[workspace]\nmembers = [\"builder\"]\n",
        )
        .unwrap();
        // Dev siblings too: the roster wants every name it reads.
        let mut pending: Vec<String> = LOCAL_SOURCES.iter().map(|name| (*name).into()).collect();
        while let Some(name) = pending.pop() {
            let to = tree.join(&name);
            if to.exists() {
                continue;
            }
            std::fs::create_dir(&to).unwrap();
            for file in ["Cargo.toml", "Cargo.lock"] {
                std::fs::copy(source.join(&name).join(file), to.join(file)).unwrap();
            }
            let manifest = std::fs::read_to_string(to.join("Cargo.toml")).unwrap();
            pending.extend(manifest.lines().filter_map(|line| {
                let (name, _) = line.split_once(" = { path = \"../td-")?;
                (!name.starts_with('#')).then(|| name.to_string())
            }));
        }
        let judge = || -> Result<(), String> {
            for (lock, members) in crate::crate_policy::dependency_free_locks(&tree)? {
                if lock != "Cargo.lock" {
                    crate::crate_policy::assert_dependency_free(&tree, &lock, &members)?;
                }
            }
            for name in ADMITTED.iter().filter(|name| tree.join(name).exists()) {
                crate::crypto_build::validate(&tree, name)?;
            }
            Ok(())
        };
        judge().unwrap();
        assert_eq!(engine(&tree), Ok(Engine::Rustls));
        let reader = tree.join("td-reader");
        let add_reader = || {
            std::fs::create_dir(&reader).unwrap();
            std::fs::write(
                reader.join("Cargo.toml"),
                "[package]\nname = \"td-reader\"\nversion = \"0.1.0\"\n[dependencies]\ntd-crypto = { path = \"../td-crypto\" }\n",
            )
            .unwrap();
        };
        add_reader();
        assert!(judge().unwrap_err().contains("may not inherit"));
        std::fs::remove_dir_all(&reader).unwrap();

        let manifest = tree.join("td-crypto/Cargo.toml");
        let rustls = std::fs::read_to_string(&manifest).unwrap();
        std::fs::write(&manifest, moved(&rustls)).unwrap();
        assert!(judge().unwrap_err().contains("td-tls-provider remains"));
        std::fs::remove_dir_all(tree.join("td-tls-provider")).unwrap();
        assert!(judge().unwrap_err().contains("external `source = `"));
        let consumers: Vec<&str> = ADMITTED
            .iter()
            .copied()
            .filter(|name| *name != "td-tls-provider")
            .collect();
        for name in &consumers {
            let lock = tree.join(name).join("Cargo.lock");
            let old = std::fs::read_to_string(&lock).unwrap();
            assert!(judge().is_err(), "{name} is still on Rustls");
            std::fs::write(&lock, lock_of(locals_on_td_tls(&old))).unwrap();
        }
        assert_eq!(engine(&tree), Ok(Engine::Td));
        judge().unwrap();
        for judged in [
            active_graph(&tree, "td-tls-provider", ""),
            crate::crypto_build::validate_sources(&tree, "td-tls-provider"),
        ] {
            assert!(judged.unwrap_err().contains("no external crypto"));
        }
        // Nothing external is left to inherit: any crate may read these.
        add_reader();
        let four = ["td-crypto", "td-primitives", "td-tls", "td-x509"];
        let lock = lock_of(four.into_iter().chain(["td-reader"]));
        std::fs::write(reader.join("Cargo.lock"), &lock).unwrap();
        judge().unwrap();
        let ring = "\n[[package]]\nname = \"ring\"\nversion = \"0.17.14\"\n";
        std::fs::write(reader.join("Cargo.lock"), format!("{lock}{ring}")).unwrap();
        assert!(judge().unwrap_err().contains("`ring`"));
        std::fs::remove_dir_all(&reader).unwrap();

        for name in &consumers {
            let path = tree.join(name).join("Cargo.lock");
            let good = std::fs::read_to_string(&path).unwrap();
            let entry = "name = \"td-x509\"\nversion = \"0.1.0\"\n";
            for bad in [
                format!("{good}\n[[package]]\nname = \"ring\"\nversion = \"0.17.14\"\n"),
                good.replace(
                    entry,
                    &format!("{entry}source = \"registry+https://example.org\"\n"),
                ),
                good.replace("name = \"td-x509\"", "name = \"td-tls-provider\""),
                good.replace(&format!("\n[[package]]\n{entry}"), ""),
                format!("{good}\n[[package]]\nname = \"td-ssh\"\nversion = \"0.1.0\"\n"),
                format!("{good}\n[metadata]\n"),
                "version = 4\n".into(),
            ] {
                assert_ne!(bad, good);
                assert!(lock_pin(Engine::Td, name, &bad).is_err(), "{name}: {bad}");
            }
        }

        let row = |package: &str| {
            let path = tree.join(package).canonicalize().unwrap();
            format!("{package} v0.1.0 ({})|\n", path.display())
        };
        for name in consumers {
            let lock = std::fs::read_to_string(tree.join(name).join("Cargo.lock")).unwrap();
            let names = crate::crate_policy::lock_package_names(name, &lock).unwrap();
            let graph: String = names.iter().map(|package| row(package)).collect();
            active_graph(&tree, name, &graph).unwrap();
            for bad in [
                format!("{graph}rustls v0.23.49|custom-provider,std,tls12\n"),
                format!("{graph}{ACTIVE}"),
                graph.replace(&row("td-tls"), ""),
                graph.replace(&row("td-x509"), &row("td-x509").replace("|", "|oracle")),
            ] {
                assert!(active_graph(&tree, name, &bad).is_err(), "{name}");
            }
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
        assert!(dirs.contains("webpki-roots-1.0.12"));
        assert!(!dirs.contains("aws-lc-rs-1.19.0"));
        assert!(!dirs.contains("cc-1.15.0"));
        assert!(dirs.contains("rustls-0.23.49"));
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
            format!("{graph}cc v1.15.0|parallel\n"),
            graph.replace(
                "rustls v0.23.49|custom-provider,std,tls12",
                "rustls v0.23.49|aws-lc-rs,aws_lc_rs,custom-provider,std,tls12",
            ),
            graph.replace(
                "rustls-webpki v0.103.17|alloc,std",
                "rustls-webpki v0.103.17|alloc,ring,std",
            ),
            graph.replace("webpki-roots v1.0.12|\n", ""),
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
            for engine in [Engine::Rustls, Engine::Td] {
                staged.extend(sources(engine, name));
            }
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
        for engine in [Engine::Rustls, Engine::Td] {
            for name in ["td-db-client", "td-db-types", "td-mta-schema"] {
                assert!(sources(engine, "td-mta").any(|source| source == name));
                assert!(!sources(engine, "td-https").any(|source| source == name));
            }
        }
        assert!(active_graph(&root, "td-tls-provider", &tls).is_ok());
        assert!(active_graph(&root, "td-crypto", &tls).is_err());
        assert!(active_graph(&root, "td-tls-provider", &graph).is_err());
        for bad in [
            format!("{tls}ring v0.17.14|alloc\n"),
            format!("{tls}aws-lc-rs v1.19.0|alloc,aws-lc-sys,non-fips,prebuilt-nasm\n"),
            format!("{tls}log v0.4.35|\n"),
            tls.replace(
                "rustls v0.23.49|custom-provider,std,tls12",
                "rustls v0.23.49|custom-provider,logging,std,tls12",
            ),
            tls.replace(
                "rustls-webpki v0.103.17|alloc,std",
                "rustls-webpki v0.103.17|alloc,ring,std",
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
