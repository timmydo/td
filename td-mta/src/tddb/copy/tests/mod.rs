#![allow(clippy::unwrap_used, clippy::indexing_slicing)]
use super::*;
use crate::{
    copying::{
        tests::{mail, Fake, Mail, SESSION},
        PAGE,
    },
    tddb::MailSchema,
};

thread_local! {
    /// What the store said last instead of an answer, until somebody took it.
    static STORE: Cell<Option<Error>> = const { Cell::new(None) };
}

pub(super) fn store_said(error: Error) {
    STORE.set(Some(error));
}

/// How long a run waits for a store that has no time: longer than any load
/// takes, so that only one that hangs ends the run.
const PATIENCE: Duration = Duration::from_secs(600);

/// Waits as the service does while the store has no time, but a fiftieth as
/// long at a time. For the other server it waits only `waits` times, and not
/// in fact.
pub(in crate::tddb) fn patient(waits: usize) -> impl Fn(Duration) -> bool {
    // What a run before was told is not this one's.
    STORE.set(None);
    let end = Instant::now() + PATIENCE;
    let left = Cell::new(waits);
    move |pause| {
        let Some(error) = STORE.take() else {
            let go_on = left.get() > 0;
            left.set(left.get().saturating_sub(1));
            return go_on;
        };
        if Instant::now() >= end {
            eprintln!("the store has no time for so long, and said last: {error:?}");
            return false;
        }
        std::thread::sleep((pause / 50).min(PAUSE));
        true
    }
}

/// Whatever a name there is, the report takes no more memory than its text
/// may have, also while it grows, and has room for a shorter line then.
#[test]
fn a_long_name_takes_no_memory_of_the_report() {
    const MOST: usize = 8 << 20;
    let budget = Budget::new(64 << 20).unwrap();
    let mut report = Report::new(&budget).unwrap();
    // The budget counts itself as well.
    let empty = budget.used();
    let is_within = |_: &Report| {
        let used = budget.used() - empty;
        assert!(used <= MOST, "{used}");
    };
    let long = "\n".repeat(MOST - 8);
    report.line(format_args!("folder {long:?}"));
    is_within(&report);
    report.line(format_args!("a line"));
    assert_eq!(
        report.to_string(),
        "a line\n1 more lines have no room here\n"
    );
    let some = "x".repeat(100_003);
    for _ in 0..100 {
        report.line(format_args!("folder {some:?}"));
        is_within(&report);
    }
    report.line(format_args!("the last"));
    let text = report.to_string();
    assert!(text.len() > MOST - 100_100 && text.len() < MOST + 100);
    let end = "\"\nthe last\n18 more lines have no room here\n";
    assert!(text.ends_with(end), "{}", &text[text.len() - 100..]);
}

/// The command reads no more of a report than `WHOLE`, so all its parts have
/// to be in that, however full they are.
#[test]
fn all_parts_of_a_full_report_are_read() {
    let budget = Budget::new(32 << 20).unwrap();
    let mut part = Report::new(&budget).unwrap();
    let line = "x".repeat(1_023);
    for _ in 0..(9 << 10) {
        part.line(format_args!("{line}"));
    }
    let text = part.to_string();
    assert!(text.ends_with("more lines have no room here\n"));
    // Of deletions, of folders and of messages, and the numbers before that.
    assert!(3 * text.len() + (32 << 10) < report::WHOLE);
}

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
        space: Space::ANY,
        only_new: false,
        usable: &|| true,
        wait: &|_| false,
    });
    let run = run.unwrap();
    run.present.borrow_mut().inbox = Some([3; 16]);
    // For one of its folders there was none either. It is not taken for one
    // that is in none.
    let later = Home {
        is: Is::Later,
        name: BudgetString::copy(&budget, "Late").unwrap(),
        outer: None,
        held: Cell::default(),
    };
    let late = BudgetString::copy(&budget, "late").unwrap();
    run.homes.borrow_mut().try_insert(late, later).unwrap();
    let fake = RefCell::new(Fake {
        mail: vec![
            mail("m1", 1),
            Mail {
                folders: vec!["late".into(), "in".into()],
                ..mail("m2", 2)
            },
        ],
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
    let noted = Noted {
        object: [4; 16],
        state: [0; 32],
    };
    let late = page.iter().find(|one| one.id == "m2").unwrap();
    assert_eq!(run.follow(late, noted, true), Ok(Here::Unsure));
    let _all = budget.charge(budget.limit() - budget.used()).unwrap();
    let is = run.follow(&page[0], noted, true).unwrap();
    assert_eq!(is, Here::Unsure);
    run.copied(&page[0], is).unwrap();
    let expected = Count {
        there: 1,
        here: 1,
        less: 1,
        failed: 0,
        deleted: 0,
        unseen: None,
    };
    assert_eq!(run.count(), expected);
    let text = run.messages.borrow().to_string();
    assert!(text.contains("there was no memory to see to"), "{text}");
    assert_eq!(run.tell(None, COPYING, true), Err(Error::Capacity));
    assert_eq!(run.moving(), Ok(()));
}
