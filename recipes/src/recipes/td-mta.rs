use crate::types::Recipe;

// Only the mail server and its own locked dependency closure enter the target.
pub fn recipe() -> Recipe {
    Recipe::rust("td-mta", "0.1.0")
        .local_source("td-mta")
        .local_source_trees(&[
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
            "td-json",
            "td-mime",
            "td-mta-schema",
            "td-nfc",
            "td-postgres",
            "td-primitives",
            "td-std",
            "td-tls-provider",
            "td-transport",
            "td-unicode",
        ])
        .build_root()
        .native_inputs(&["rust-toolchain", "td-link", "glibc-x86-64"])
        .cargo_subdir("td-mta")
        .cargo_lock("td-mta/Cargo.lock")
        .static_link()
        .bins(&["td-mta"])
}

#[cfg(test)]
mod tests {
    #[test]
    fn the_mail_server_stages_its_own_locked_sources() {
        let r = super::recipe();
        let names: Vec<_> = include_str!("../../../td-mta/Cargo.lock")
            .split("[[package]]")
            .skip(1)
            .filter(|block| !block.lines().any(|s| s.starts_with("source = ")))
            .map(|block| {
                block
                    .lines()
                    .find_map(|line| line.strip_prefix("name = \"")?.strip_suffix('"'))
                    .unwrap()
            })
            .filter(|name| *name != "td-mta")
            .collect();
        assert_eq!(r.local_source_trees.unwrap(), names);
    }
}
