use crate::types::Recipe;

// Only the gateway and its own locked dependency closure enter the target.
pub fn recipe() -> Recipe {
    Recipe::rust("td-https", "0.1.0")
        .local_source("td-https")
        .local_source_trees(&[
            "td-acme",
            "td-alloc",
            "td-calendar",
            "td-civil",
            "td-crypto",
            "td-fs",
            "td-h1",
            "td-http",
            "td-json",
            "td-primitives",
            "td-std",
            "td-tls",
            "td-transport",
            "td-x509",
        ])
        .build_root()
        .native_inputs(&["rust-toolchain", "td-link", "glibc-x86-64"])
        .cargo_subdir("td-https")
        .cargo_lock("td-https/Cargo.lock")
        .static_link()
        .bins(&["td-https"])
}

#[cfg(test)]
mod tests {
    #[test]
    fn the_gateway_stages_its_own_locked_sources() {
        let r = super::recipe();
        let names: Vec<_> = include_str!("../../../td-https/Cargo.lock")
            .split("[[package]]")
            .skip(1)
            .filter(|block| !block.lines().any(|s| s.starts_with("source = ")))
            .map(|block| {
                block
                    .lines()
                    .find_map(|line| line.strip_prefix("name = \"")?.strip_suffix('"'))
                    .unwrap()
            })
            .filter(|name| *name != "td-https")
            .collect();
        assert_eq!(r.local_source.as_deref(), Some("td-https"));
        assert_eq!(r.local_source_trees.unwrap(), names);
        assert_eq!(r.cargo_lock.as_deref(), Some("td-https/Cargo.lock"));
        assert_eq!(r.static_link, Some(true));
        assert_eq!(r.bins.unwrap(), ["td-https"]);
    }
}
