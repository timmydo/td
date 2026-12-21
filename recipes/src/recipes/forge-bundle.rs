//! The forge's service bundle (SERVICES.md, "The generic server image"):
//! the static td-forge, td-db-server and td-https, the committed manifest,
//! and the forge's td-db schema and server configuration as share files.
//! `td-builder bundle forge` exports it.
use crate::service_bundle::{Program, ServiceBundle};
use crate::types::Recipe;

/// The forge's td-db configuration, as the forge image writes it to
/// `/etc/forge-db.conf`; group 980 is td-git's carried account. The
/// growth limit is sized in td-forge/DESIGN.md, "td server profile".
const FORGE_DB_CONF: &str =
    "connections 16\ncache-frames 2048\nmax-size 8G\nrole forge group 980 quota 16\n";

pub const BUNDLE: ServiceBundle = ServiceBundle {
    service: "forge",
    version: "0.1.0",
    programs: &[
        Program {
            recipe: "td-forge",
            name: "td-forge",
        },
        Program {
            recipe: "td-db-server",
            name: "td-db-server",
        },
        Program {
            recipe: "td-https",
            name: "td-https",
        },
    ],
    manifest: include_str!("forge-bundle.manifest"),
    share: &[
        ("forge.tdb", include_str!("../../../td-forge/forge.tdb")),
        ("forge-db.conf", FORGE_DB_CONF),
    ],
    state_schema: Some("forge.tdb"),
};

pub fn recipe() -> Recipe {
    BUNDLE.recipe()
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::types::{CheckRunner, Step};
    use td_engine::allocation::Alloc;
    use td_engine::service_bundle as bundle;

    #[test]
    fn the_committed_manifest_is_the_forge_s_and_names_its_schema_version() {
        let mut storage = bundle::Storage::new();
        let manifest = bundle::parse(BUNDLE.manifest.as_bytes(), &mut storage).unwrap();
        let service = manifest.service();
        assert_eq!(service.name, BUNDLE.service);
        assert_eq!(
            Some(service.state_version),
            bundle::schema_version(include_bytes!("../../../td-forge/forge.tdb"))
        );
        assert_eq!(manifest.units().len(), 8);
        assert!(manifest.programs().all(|program| program == "bin/td-forge"));
    }

    #[test]
    fn the_bundle_copies_three_static_programs_and_validates_last() {
        let recipe = recipe();
        assert_eq!(recipe.name, "forge-bundle");
        assert_eq!(
            recipe.inputs.as_deref(),
            Some(
                &[
                    "td-forge".to_string(),
                    "td-db-server".into(),
                    "td-https".into()
                ][..]
            )
        );
        for program in BUNDLE.programs {
            let static_program = crate::catalog::lookup(program.recipe).unwrap();
            assert_eq!(static_program.static_link, Some(true), "{}", program.recipe);
            assert_eq!(
                static_program.bins.as_deref(),
                Some(&[program.name.to_string()][..])
            );
        }
        let steps = recipe.steps.unwrap();
        let copied: Vec<(&[String], &str)> = steps
            .iter()
            .filter_map(|step| match step {
                Step::CopyFiles { files, dest } => Some((files.as_slice(), dest.as_str())),
                _ => None,
            })
            .collect();
        assert_eq!(copied.len(), 6);
        assert_eq!(copied[0].0, ["{in:td-forge}/bin/td-forge"]);
        assert_eq!(copied[0].1, "{out}/bundle/bin");
        assert_eq!(copied[1].0, ["{in:td-forge}/lib/debug/bin/td-forge.debug"]);
        assert_eq!(copied[1].1, "{out}/bundle/lib/debug/bin");
        let written = |path: &str| {
            steps.iter().find_map(|step| match step {
                Step::WriteFile {
                    path: p,
                    content,
                    exec: false,
                } if p == path => Some(content.as_str()),
                _ => None,
            })
        };
        assert_eq!(written("{out}/bundle/manifest"), Some(BUNDLE.manifest));
        assert_eq!(
            written("{out}/bundle/share/forge.tdb"),
            Some(include_str!("../../../td-forge/forge.tdb"))
        );
        assert_eq!(
            written("{out}/bundle/share/forge-db.conf"),
            Some(FORGE_DB_CONF)
        );
        let marker = written("{out}/bundle/lib/debug/.td-assembly-exception").unwrap();
        assert!(marker.starts_with("format=1\noutput=forge-bundle\nexception.0.source="));
        for source in ["glibc-x86-64", "gcc-runtime", "rust-toolchain"] {
            assert!(marker.contains(source), "{marker}");
        }
        assert!(matches!(
            steps.last(),
            Some(Step::ValidateServiceBundle { root, service, state_schema })
                if root == "{out}/bundle" && service == "forge"
                    && state_schema.as_deref() == Some("share/forge.tdb")
        ));
        let checks = recipe.checks.unwrap();
        assert_eq!(checks.len(), 1);
        assert!(checks[0].runner == Some(CheckRunner::BuildOnly));
        assert!(checks[0].script.contains("check-run forge-bundle 1"));
        assert!(BUNDLE.plan(&Alloc::new(0)).is_err());
    }

    /// The forge image writes the same configuration until the cutover
    /// deletes its copy (SERVICES.md, "Increments").
    #[test]
    fn the_share_configuration_is_the_forge_image_s() {
        let image = super::super::system_x86_64::forge_recipe();
        let steps = image.steps.unwrap();
        assert!(steps.iter().any(|step| matches!(
            step,
            Step::WriteFile { path, content, .. }
                if path == "{root}/real-root/etc/forge-db.conf" && content == FORGE_DB_CONF
        )));
    }
}
