#![allow(clippy::unwrap_used, clippy::indexing_slicing)]
use super::*;

fn budget() -> Budget {
    Budget::new(1 << 20).unwrap()
}

fn there<'a>(id: &'a str, parent: Option<&'a str>, role: Option<&'a str>) -> Folder<'a> {
    Folder {
        id,
        name: id,
        parent,
        role,
        order: 0,
        subscribed: true,
        less: Default::default(),
    }
}

/// The folders in their order, as they are to be here, and what is said.
fn arranged(mut list: Vec<Folder<'_>>) -> (Vec<String>, u64, String) {
    let budget = budget();
    let end = Instant::now() + std::time::Duration::from_secs(60);
    let mut ids = There::new(&budget).unwrap();
    for (at, one) in list.iter().enumerate() {
        ids.try_insert(one.id, at).unwrap();
    }
    let mut odd = Odd {
        report: Report::new(&budget).unwrap(),
        which: BudgetVec::filled(&budget, list.len(), false).unwrap(),
    };
    let order = order(&budget, &mut list, &ids, &mut odd).unwrap();
    let names = named(&budget, &list, &mut odd, end).unwrap();
    let all = order.iter().map(|at| {
        let one = &list[*at];
        let name = names[*at].as_deref().unwrap_or(one.name);
        assert!(allowed(name, end).unwrap(), "{name:?}");
        let role = one.role.unwrap_or("-");
        format!("{}/{name} {role}", one.parent.unwrap_or(""))
    });
    (all.collect(), odd.count(), odd.report.to_string())
}

fn here(id: u8, name: &str, role: Option<&str>, copied: bool) -> Here {
    let budget = budget();
    let text = |text| BudgetString::copy(&budget, text).unwrap();
    Here {
        id: [id; 16],
        name: text(name),
        parent: None,
        role: role.map(text),
        order: 0,
        subscribed: true,
        copied,
        gone: None,
    }
}

#[test]
fn a_folder_comes_behind_the_one_it_lies_in() {
    let list = vec![
        there("c", Some("b"), None),
        there("d", None, None),
        there("b", Some("a"), None),
        there("a", None, None),
    ];
    let (all, odd, said) = arranged(list);
    assert_eq!(all, ["/a -", "a/b -", "b/c -", "/d -"]);
    assert_eq!((odd, &*said), (0, ""));
}

#[test]
fn folders_that_cannot_be_are_changed_until_they_can() {
    let named = |id, name| Folder {
        name,
        ..there(id, None, None)
    };
    let long = "x".repeat(1025);
    let cut = format!("/{} -", "x".repeat(1024));
    let end = format!("/{} (2) -", "x".repeat(1000));
    for (list, expected) in [
        (vec![there("a", Some("a"), None)], vec!["/a -"]),
        (
            vec![there("a", Some("b"), None), there("b", Some("a"), None)],
            vec!["/b -", "b/a -"],
        ),
        (
            vec![
                there("a", Some("b"), None),
                there("b", Some("c"), None),
                there("c", Some("b"), None),
            ],
            vec!["/c -", "c/b -", "b/a -"],
        ),
        (vec![there("a", Some("gone"), None)], vec!["/a -"]),
        (
            vec![
                there("a", None, Some("sent")),
                there("b", None, Some("sent")),
            ],
            vec!["/a sent", "/b -"],
        ),
        (
            vec![named("a", "X"), named("b", "X"), named("c", "X (2)")],
            vec!["/X -", "/X (2) -", "/X (2) (2) -"],
        ),
        (
            vec![named("a", "X (2)"), named("b", "X"), named("c", "X")],
            vec!["/X (2) -", "/X -", "/X (3) -"],
        ),
        (
            vec![named("a", ""), named("b", "\n"), named("c", "a\0b")],
            vec!["/Folder -", "/Folder (2) -", "/ab -"],
        ),
        (vec![named("a", "Cafe\u{301}")], vec!["/Caf\u{e9} -"]),
        (vec![named("a", "\u{ffff}\u{301}")], vec!["/\u{301} -"]),
        (vec![named("a", "a/b")], vec!["/a/b -"]),
        (
            vec![named("a", &long), named("b", &long)],
            vec![&*cut, &*end],
        ),
    ] {
        let ids: Vec<_> = list.iter().map(|one| one.id).collect();
        let what = format!("{ids:?} {expected:?}");
        let (all, odd, said) = arranged(list);
        assert_eq!(all, expected);
        assert_eq!(said.lines().count() as u64, odd, "{what}: {said}");
        assert_eq!(odd == 0, all == ["/a/b -"], "{what}");
    }
}

#[test]
fn a_folder_goes_where_it_was_then_by_role_then_by_name() {
    let all = [
        here(1, "Inbox", Some("inbox"), false),
        here(2, "Junk", Some("junk"), false),
        here(3, "Work", None, false),
        here(4, "Old", Some("archive"), true),
    ];
    let junk = |role: &str| role == "junk" || role == "inbox";
    let put = |noted: Option<u8>, name, role| {
        place(&all, noted.map(|id| [id; 16]), (name, None, role), junk, 5)
    };
    let at = |id: Option<u8>, role, bared: Option<u8>| {
        Ok(Place {
            id: id.map(|id| [id; 16]),
            role,
            bared: bared.map(|id| [id; 16]),
        })
    };
    assert_eq!(
        put(None, "Eingang", Some("inbox")),
        at(Some(1), Some("inbox"), None)
    );
    assert_eq!(put(None, "Work", None), at(Some(3), None, None));
    assert_eq!(put(None, "New", None), at(None, None, None));
    // It takes the role from the folder that has it, and keeps its own only
    // if no folder there has it.
    assert_eq!(
        put(Some(4), "Old", Some("junk")),
        at(Some(4), Some("junk"), Some(2))
    );
    assert_eq!(
        put(Some(4), "Old", None),
        at(Some(4), Some("archive"), None)
    );
    assert_eq!(put(Some(2), "Junk", None), at(Some(2), None, None));
    // The folder of the role is not that of the name, which waits for it.
    assert_eq!(put(None, "Junk", None), at(None, None, None));
    // A name that is taken is not given twice, and there is an end.
    assert_eq!(put(Some(4), "Work", None), Err(Step::Kept));
    assert_eq!(put(None, "Old", None), at(None, None, None));
    let full = place(&all, None, ("New", None, None), junk, 4);
    assert_eq!(full, Err(Step::Full));
}

#[test]
fn a_name_is_one_that_a_folder_here_may_have() {
    let end = Instant::now() + std::time::Duration::from_secs(60);
    let long = "x".repeat(1024);
    for (name, good) in [
        ("Work", true),
        ("Caf\u{e9}", true),
        (long.as_str(), true),
        ("Cafe\u{301}", false),
        ("", false),
        ("a\nb", false),
        (&format!("{long}x"), false),
    ] {
        assert_eq!(allowed(name, end), Ok(good), "{name:?}");
    }
}
