use super::*;

/// What is short shares a connection, whatever could come. What took too
/// long gets the time of the longest.
#[test]
fn a_request_has_the_time_that_its_answer_should_take() {
    let ask = |likely| Ask {
        url: "",
        body: None,
        most: 64 << 20,
        likely,
        refusals: 0,
    };
    let time = |likely, late| alone(&ask(likely), late).map(|time| time.as_secs());
    assert_eq!(time(0, false), None);
    assert_eq!(time(128 << 10, false), None);
    assert_eq!(time(1 << 20, false), Some(60 + 64));
    for likely in [0, 1 << 20, 64 << 20] {
        assert_eq!(time(likely, true), Some(60 + 4_096));
    }
}
