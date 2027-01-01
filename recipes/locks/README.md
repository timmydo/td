# Cargo locks for recipes

Every Cargo recipe uses its local crate's `Cargo.lock`. The
[crate policy](../../DEVELOPMENT.md#crate-manifests-and-locks) rejects
any Cargo lock or manifest tracked here.

Keep this directory in Git. `td-net feed outdated cargo` scans it and
`auto-land.policy` reserves changes here for the owner.
