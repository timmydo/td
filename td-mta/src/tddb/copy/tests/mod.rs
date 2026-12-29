#![allow(clippy::unwrap_used, clippy::indexing_slicing)]
use super::*;
use crate::{
    copying::tests::{mail, Fake, SESSION},
    tddb::MailSchema,
};
use td_alloc::Budget;

/// What is here counts as that, also if there is no memory to compare it or
/// to tell the store of it.
#[test]
fn a_message_that_is_here_needs_no_memory() {
    let own = Budget::new(16 << 20).unwrap();
    let schema = MailSchema::load(&own).unwrap();
    let budget = Budget::new(16 << 20).unwrap();
    let run = Run::new(Copy {
        store: Store {
            schema: &schema,
            run: std::path::Path::new("/nowhere"),
            budget: &budget,
        },
        epoch: StoreEpoch::from_bytes([1; 16]),
        account: AccountId::from_bytes([2; 16]),
        run: 1,
        wait: &|_| false,
    });
    let run = run.unwrap();
    run.inbox.set(Some([3; 16]));
    let fake = RefCell::new(Fake {
        mail: vec![mail("m1", 1)],
        most: 1,
        ..Fake::default()
    });
    let mut room = Room::new(&own).unwrap();
    let mut source = Source::open(&fake, SESSION, &mut room).unwrap();
    let (page, _) = source.page(Mark::default(), PAGE, &mut room).unwrap();
    // The report has room for a line already.
    let mut report = run.messages.borrow_mut();
    report.line(format_args!("{:1000}", ""));
    report.clear();
    drop(report);
    let _all = budget.charge(budget.limit() - budget.used()).unwrap();
    run.copied(&page[0], [0; 32]).unwrap();
    let expected = Count {
        there: 1,
        here: 1,
        less: 1,
        failed: 0,
        unseen: None,
    };
    assert_eq!(run.count(), expected);
    let text = run.messages.borrow().to_string();
    assert!(text.contains("there was no memory to compare"), "{text}");
    assert_eq!(run.tell(None, COPYING, true), Err(Error::Capacity));
    assert_eq!(run.moving(), Ok(()));
}
