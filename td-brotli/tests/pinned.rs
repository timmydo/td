#![allow(clippy::unwrap_used, clippy::panic, clippy::indexing_slicing)]
#[path = "../../engine/src/sha256.rs"]
#[allow(dead_code)]
mod sha256;
#[test]
fn rfc_dictionary() {
    let data = include_bytes!("../data/dictionary.bin");
    assert_eq!(data.len(), 122784);
    assert_eq!(
        sha256::hex_digest(data),
        "20e42eb1b511c21806d4d227d07e5dd06877d8ce7b3a817f378f313653f35c70"
    );
}
