use crate::types::Recipe;

#[cfg(test)]
use crate::shared::TD_JAIL_FIXTURE_DOWNLOAD_TARGET;
#[cfg(test)]
const SYSTEM_X86_64_RS: &str = include_str!("system-x86-64.rs");
#[cfg(test)]
const MAIN_RS: &str = include_str!("../../../td-portal/src/main.rs");

/// td-portal, the supervised desktop portal service, built as a TARGET recipe
/// from the checkout's own trees. Its `main.rs` reaches the broker codec, the
/// token-protected secret store, and the compositor's wire and keyboard
/// modules by relative `#[path]`, and the engine's sha256 through td-secret;
/// the file chooser depends on the shared UI toolkit `td-ui` by path, which
/// uses the compositor's font through td-widgets and mounts its wire codec, and td-secret's sealed-store
/// module runs over the TPM client crate `td-tpm`, also by path; its FIDO2
/// codecs and HMAC-SHA256 are td-fido's files, by path. Those sibling
/// trees are staged beside td-portal so cargo compiles exactly what the crate
/// names. td-portal's dependencies are the roster siblings `td-ui` and
/// `td-tpm`, so its lock lists only those, td-tpm's td-fido, td-ui's
/// td-alloc, td-draw, td-keyboard, td-widgets, td-encoding, td-coverage, td-pixels, td-font, td-math and td-std, and itself
/// (with its test-only compositor harness, and td-vtpm and its td-primitives,
/// the TPM td-secret's `#[path]` oracles run against in its tests). Cargo
/// resolves the root package's dev-dependencies even to build, so those
/// trees are staged too, with td-fs, whose fixture guard its tests mount by
/// `#[path]`; the binary is linked
/// fully static, as every td-owned program on the image, so the system tree's
/// `/bin/td-portal` needs no loader.
///
/// The former hand-rolled rustc recipe vendored those modules file by file
/// with `include_str!`; this stages the sibling trees whole, the same shape
/// td-net uses. 7(c) added `td-ui` to the roster and moved the file chooser's
/// render onto its raster and chrome bands, retiring td-portal's own font
/// mount and second rasterizer. The shipped binary's static-shape assertion
/// and target-side selftest, which the hand-rolled recipe ran inline, moved to
/// the td-portal-test companion, the same split td-ui-test makes for the
/// compositor.
pub fn recipe() -> Recipe {
    Recipe::rust("td-portal", "0.1.0")
        .local_source("td-portal")
        .local_source_trees(&[
            "td-secret",
            "td-busd",
            "td-compositor",
            "engine",
            "td-alloc",
            "td-draw",
            "td-widgets",
            "td-keyboard",
            "td-encoding",
            "td-ui",
            "td-font",
            "td-coverage",
            "td-pixels",
            "td-math",
            "td-std",
            "td-tpm",
            "td-fido",
            "td-test-compositor",
            "td-vtpm",
            "td-primitives",
            "td-fs",
        ])
        .build_root()
        .native_inputs(&["rust-toolchain", "td-link", "glibc-x86-64"])
        .cargo_subdir("td-portal")
        .cargo_lock("td-portal/Cargo.lock")
        .static_link()
        .bins(&["td-portal"])
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::shared::{
        TD_PORTAL_REQUEST_RUNTIME_MARKER, TD_PORTAL_RUNTIME_MARKER,
        TD_PORTAL_UNAVAILABLE_RUNTIME_MARKER,
    };

    #[test]
    fn td_portal_is_built_from_the_checkout_with_its_siblings_staged() {
        let recipe = recipe();
        assert_eq!(recipe.source_input.as_deref(), Some("td-portal-source"));
        assert_eq!(recipe.local_source.as_deref(), Some("td-portal"));
        assert_eq!(
            recipe.local_source_trees,
            Some(vec![
                "td-secret".to_string(),
                "td-busd".to_string(),
                "td-compositor".to_string(),
                "engine".to_string(),
                "td-alloc".to_string(),
                "td-draw".to_string(),
                "td-widgets".to_string(),
                "td-keyboard".to_string(),
                "td-encoding".to_string(),
                "td-ui".to_string(),
                "td-font".to_string(),
                "td-coverage".to_string(),
                "td-pixels".to_string(),
                "td-math".to_string(),
                "td-std".to_string(),
                "td-tpm".to_string(),
                "td-fido".to_string(),
                "td-test-compositor".to_string(),
                "td-vtpm".to_string(),
                "td-primitives".to_string(),
                "td-fs".to_string(),
            ])
        );
        assert_eq!(recipe.cargo_subdir.as_deref(), Some("td-portal"));
        assert_eq!(recipe.cargo_lock.as_deref(), Some("td-portal/Cargo.lock"));
        assert_eq!(recipe.bins, Some(vec!["td-portal".to_string()]));
        assert_eq!(recipe.static_link, Some(true));
        // No fetch pin: the bytes are the committed trees, pinned by the
        // compiled seed-digest table.
        assert!(crate::source_pins::by_key("td-portal-source").is_none());
    }

    /// The trees td-portal's build reads are exactly the ones staged:
    /// Cargo resolves td-portal's own dev-dependencies, though no
    /// dependency's, even for `cargo build`, and every file the compiled crates
    /// name by a literal `#[path]` or `include` macro, test code included,
    /// lies in td-portal or a staged tree, and every staged tree is reached.
    #[test]
    fn the_staged_trees_are_the_closure_its_files_name() {
        let (mut trees, mounts) = crate::source_closure::cargo_trees_named(&["td-portal"]);
        assert!(mounts > 10, "{mounts}");
        trees.remove("td-portal");
        let staged: std::collections::BTreeSet<String> = recipe()
            .local_source_trees
            .unwrap_or_default()
            .into_iter()
            .collect();
        assert_eq!(trees, staged);
    }

    #[test]
    fn the_shipped_binary_prints_the_runtime_evidence_the_qemu_scanner_greps() {
        assert!(
            MAIN_RS.contains(&format!(
                "pub const READY_MARKER: &str = \"{TD_PORTAL_RUNTIME_MARKER}\";"
            )),
            "the target probe and QEMU scanner must share one exact evidence line"
        );
        assert!(MAIN_RS.contains(&format!(
            "pub const REQUEST_READY_MARKER: &str = \"{TD_PORTAL_REQUEST_RUNTIME_MARKER}\";"
        )));
        assert!(MAIN_RS.contains(&format!(
            "pub const UNAVAILABLE_READY_MARKER: &str =\n    \
             \"{TD_PORTAL_UNAVAILABLE_RUNTIME_MARKER}\";"
        )));
        assert!(MAIN_RS.contains("println!(\"{READY_MARKER}\");"));
        assert!(MAIN_RS.contains("println!(\"{REQUEST_READY_MARKER}\");"));
        assert!(MAIN_RS.contains("println!(\"{UNAVAILABLE_READY_MARKER}\");"));
    }

    #[test]
    fn shared_download_view_is_outside_private_reserved_mount_trees() {
        let view = MAIN_RS
            .split_once("const FIREFOX_HOST_DOWNLOADS: &str = \"")
            .unwrap()
            .1
            .split('"')
            .next()
            .unwrap();
        let view = std::path::Path::new(view);
        for reserved in crate::permissions::RESERVED_FILESYSTEM_TREES {
            let reserved = std::path::Path::new(reserved);
            assert!(
                !view.starts_with(reserved) && !reserved.starts_with(view),
                "shared Downloads view {} would reserve the original grant through {}",
                view.display(),
                reserved.display()
            );
        }
    }

    /// OpenFile's copies land where td-authd publishes the portal's view of
    /// Firefox's `~/Opened`, and the URL names the path Firefox's read-only
    /// grant shows it.
    #[test]
    fn portal_authd_and_firefox_share_the_exact_handoff_pair() {
        let handoff = include_str!("../../../td-portal/src/handoff.rs");
        assert!(handoff.contains("const HOST: &str = \"/var/td-portal-files/1000/Opened\";"));
        assert!(handoff.contains("const GUEST: &str = \"/home/td/Opened\";"));
        assert_eq!(TD_JAIL_FIXTURE_DOWNLOAD_TARGET, "/home/td/Downloads");
        let authd = include_str!("../../../td-authd/src/portal_files.rs");
        assert!(authd.contains("const HANDOFF: &str = \"Opened\";"));
        assert!(authd.contains(r#"("firefox", "Opened", "/var/td-portal-files/1000/Opened"),"#));
        // The PDF viewer's view: root's row and the portal's path agree.
        assert!(
            handoff.contains("const PDF_HOST: &str = \"/var/td-portal-files/1000/Opened-pdf\";")
        );
        assert!(authd.contains(r#"("pdf", "Opened-pdf", "/var/td-portal-files/1000/Opened-pdf"),"#));
        let firefox = include_str!("firefox.rs");
        assert!(
            firefox.contains("with_filesystem(\"~/Opened\", FilesystemAccess::ReadOnly, false)")
        );
    }

    #[test]
    fn portal_and_firefox_share_the_exact_download_grant_pair() {
        assert_eq!(TD_JAIL_FIXTURE_DOWNLOAD_TARGET, "/home/td/Downloads");
        assert!(MAIN_RS.contains(
            "const FIREFOX_HOST_DOWNLOADS: &str = \"/var/td-portal-files/1000/Downloads\";"
        ));
        assert!(MAIN_RS.contains("const FIREFOX_GUEST_DOWNLOADS: &str = \"/home/td/Downloads\";"));
        let grant = include_str!("../../../td-authd/src/portal_files.rs");
        assert!(grant.contains("const VIEW: &str = \"/var/td-portal-files/1000/Downloads\";"));
        for step in [
            "let root = directory(Path::new(\"/\"), 0, true)?;",
            "let var = child(&root, \"var\", 0, true)?;",
            "let home = child(&var, \"home\", 0, true)?;",
            "let account = crate::primary_account::load().map_err(|error| error.to_string())?;",
            "let human = child(&home, account.name(), HUMAN, true)?;",
            "grant_views::human_directory(&human, FILE_CHOOSER_DIRECTORY, (HUMAN, HUMAN))?",
            "const FILE_CHOOSER_DIRECTORY: &str = \"Downloads\";",
            "pub(crate) const FILE_CHOOSER_APPLICATION: &str = \"firefox\";",
        ] {
            assert!(grant.contains(step), "{step}");
        }
        // Firefox's side of the pair is its seeded grant row, not a policy
        // permission.
        let seed = include_str!("../../../engine/src/workload_grants.rs");
        assert!(seed.contains("name: \"firefox\".into(),"));
        assert!(seed.contains("path: \"Downloads\".into(),"));
        let init = super::super::system_x86_64::deployment_init_fixture();
        assert!(init.contains(
            "primary_home=$(/bin/td-firstboot prepare-primary-profile /sysroot) || exit 1"
        ));
        assert!(init.contains("downloads=\"$primary_home/Downloads\""));
        assert!(SYSTEM_X86_64_RS
            .contains(r#"user_pref(\\\"browser.download.dir\\\", \\\"/home/td/Downloads\\\");"#));
    }
}
