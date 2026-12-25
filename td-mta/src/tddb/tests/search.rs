//! Searching the text of messages, with and without the index.
use super::{
    super::Pass,
    changes::{emails, set, TO},
    *,
};

/// Fill the index, and say what the pass did.
fn index(site: &Site) -> (u64, u64) {
    let mut entropy = SystemEntropy::try_new().unwrap();
    let job = Instant::now() + Duration::from_secs(300);
    let mut pass = Pass::default();
    while site
        .service()
        .index_next(&mut pass, job, &mut entropy)
        .unwrap()
    {}
    (pass.added, pass.skipped)
}

#[test]
fn each_text_is_added_to_the_index_once() {
    let site = Site::new();
    assert_eq!(index(&site), (0, 0));
    for _ in 0..3 {
        deliver(site.service(), TO, MESSAGE);
    }
    assert_eq!(index(&site), (3, 0));
    assert_eq!(index(&site), (0, 0));
    deliver(site.service(), TO, MESSAGE);
    let gone = json!({"destroy": [&emails(&site)[3]]});
    deliver(site.service(), TO, MESSAGE);
    set(&site, &site.password, gone);
    assert_eq!(index(&site), (1, 0));
}
