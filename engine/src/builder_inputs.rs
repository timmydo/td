//! Repository paths compiled into td-builder. Stage zero fingerprints
//! these inputs and the forge names their changes on a failed check.

pub fn roots() -> impl Iterator<Item = &'static str> {
    include_str!("builder_inputs.txt").lines()
}
