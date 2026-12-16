use crate::types::Recipe;

// The standalone server and its offline store tools share one binary.
pub fn recipe() -> Recipe {
    Recipe::rust("td-db-server", "0.1.0")
        .local_source("td-db-server")
        .local_source_trees(&[
            "td-alloc",
            "td-db",
            "td-db-client",
            "td-db-plan",
            "td-db-types",
            "td-fs",
            "td-primitives",
            "td-std",
        ])
        .build_root()
        .native_inputs(&["rust-toolchain", "td-link", "glibc-x86-64"])
        .cargo_subdir("td-db-server")
        .cargo_lock("td-db-server/Cargo.lock")
        .static_link()
        .bins(&["td-db-server"])
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn server_stages_its_source_closure() {
        let (mut trees, _) = crate::source_closure::cargo_trees_named(&["td-db-server"]);
        trees.remove("td-db-server");
        let staged: std::collections::BTreeSet<_> = recipe()
            .local_source_trees
            .unwrap_or_default()
            .into_iter()
            .collect();
        assert_eq!(trees, staged);
    }
}
