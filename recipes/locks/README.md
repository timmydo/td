# Upstream Cargo locks

Keep this directory in Git even when no recipe uses an upstream crate.
`td-net feed outdated cargo` scans it, and `auto-land.policy` reserves
changes here for the owner.

See [Crate pins](../../UPDATING.md#crate-pins) for the lock format and
[Rust dependency closures](../../UPDATING.md#rust-dependency-closures)
for the approval rules.
