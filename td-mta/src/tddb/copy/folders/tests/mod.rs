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
    }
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
    let list = [
        there("c", Some("b"), None),
        there("d", None, None),
        there("b", Some("a"), None),
        there("a", None, None),
    ];
    let order = order(&budget(), &list).unwrap();
    let names: Vec<_> = order.iter().map(|at| list[*at].id).collect();
    assert_eq!(names, ["a", "b", "c", "d"]);
}

#[test]
fn folders_that_cannot_be_are_refused() {
    let twins = |name| Folder {
        name,
        ..there("b", None, None)
    };
    for list in [
        vec![there("a", Some("a"), None)],
        vec![there("a", Some("b"), None), there("b", Some("a"), None)],
        vec![there("a", Some("b"), None)],
        vec![there("a", None, None), there("a", None, None)],
        vec![there("a", None, None), twins("a")],
        vec![
            there("a", None, Some("sent")),
            there("b", None, Some("sent")),
        ],
    ] {
        let refused = order(&budget(), &list).err();
        assert_eq!(refused, Some(Halt::There(Other::Answer("folders"))));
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
    assert_eq!(put(Some(4), "Work", None), Err(Unfit::Taken));
    assert_eq!(put(None, "Old", None), at(None, None, None));
    let full = place(&all, None, ("New", None, None), junk, 4);
    assert_eq!(full, Err(Unfit::Full));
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
