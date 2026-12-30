#![allow(clippy::unwrap_used, clippy::indexing_slicing, clippy::panic)]
use super::*;

/// A folder there: its id, name, the one it lies in, and its role.
type There<'a> = (&'a str, &'a str, Option<&'a str>, Option<&'a str>);

/// A folder here between two runs.
#[derive(Clone, Debug, PartialEq)]
struct Kept {
    id: Id,
    name: String,
    parent: Option<Id>,
    role: Option<String>,
    /// The id there that it is noted with, and the state.
    of: Option<(String, [u8; 32])>,
}

fn kept(id: u8, name: &str, role: Option<&str>) -> Kept {
    Kept {
        id: [id; 16],
        name: name.into(),
        parent: None,
        role: role.map(str::to_owned),
        of: None,
    }
}

/// What a run did.
struct Ran {
    here: Vec<Kept>,
    /// The folder here that each folder there is, if it is one.
    homes: Vec<Option<Id>>,
    /// Which of them are said not to be the same.
    odd: Vec<bool>,
    report: String,
    changes: usize,
}

/// No two folders may have one role, or one name in one place, and none may
/// lie in itself.
fn is_in_order(tree: &Tree<'_>) -> Result<(), String> {
    for (at, one) in tree.here.iter().enumerate() {
        for other in tree.here.iter().skip(at + 1) {
            if one.has_role(other.role.as_deref()) {
                return Err(format!("two folders are {:?}", other.role));
            }
            if (one.parent, &*one.name) == (other.parent, &*other.name) {
                return Err(format!("two folders are called {:?}", &*one.name));
            }
        }
        if one.parent.is_some_and(|parent| tree.is_in(parent, one.id)) {
            return Err(format!("{:?} lies in itself", &*one.name));
        }
    }
    Ok(())
}

/// Do in memory what a run does in the store.
fn run(there: &[There<'_>], here: &[Kept], most: usize) -> Result<Ran, String> {
    run_with(there, here, most, (0, ""))
}

/// The same, but the answer to every `lost`th change is lost, and for a new
/// folder that is called `left` there is no memory.
fn run_with(
    there: &[There<'_>],
    here: &[Kept],
    most: usize,
    (lost, left): (usize, &str),
) -> Result<Ran, String> {
    let budget = Budget::new(16 << 20).unwrap();
    let end = Instant::now() + std::time::Duration::from_secs(60);
    let said = there.iter().map(|&(id, name, parent, role)| Folder {
        id,
        name,
        parent,
        role,
        order: 0,
        subscribed: true,
        less: Default::default(),
    });
    let said: Vec<_> = said.collect();
    let names: Vec<_> = said
        .iter()
        .map(|one| match allowed(one.name, end).unwrap() {
            true => one.name.to_owned(),
            false => repaired(&budget, one.name, end).unwrap().to_string(),
        })
        .collect();
    let mut list: Vec<_> = said
        .iter()
        .zip(&names)
        .map(|(one, name)| Folder { name, ..*one })
        .collect();
    let mut ids = super::There::new(&budget).unwrap();
    for (at, one) in list.iter().enumerate() {
        ids.try_insert(one.id, at).unwrap();
    }
    let order = order(&budget, &mut list, &ids).unwrap();
    let mut tree = Tree::new(&budget, (&list, &ids), most).unwrap();
    let text = |text: &str| BudgetString::copy(&budget, text).unwrap();
    for one in here {
        let of = match &one.of {
            None => Of::Own,
            Some((id, state)) => match ids.get(&**id) {
                Some(at) => Of::There(*at, *state),
                None => Of::Gone(text(id), *state),
            },
        };
        let one = Here {
            id: one.id,
            name: text(&one.name),
            parent: one.parent,
            role: one.role.as_deref().map(text),
            order: 0,
            subscribed: true,
            of,
            edited: false,
        };
        tree.put(None, one).unwrap();
    }
    let mut changes = 0;
    let mut wrong = None;
    let inbox = |tree: &Tree<'_>| tree.here.iter().any(|one| one.has_role(Some("inbox")));
    let had_inbox = inbox(&tree);
    let mut next = here.iter().map(|one| one.id[0]).max().unwrap_or(0);
    let tree = settle(tree, &order, |tree, change| {
        // The one before this was made by now.
        wrong = wrong.take().or(is_in_order(tree).err());
        if had_inbox && !inbox(tree) {
            wrong = Some("there was no inbox for a while".into());
        }
        if change.at.is_none() && &*change.is.name == left {
            return Ok(Made::Left);
        }
        changes += 1;
        if change.at.is_none() {
            next += 1;
            change.is.id = [next; 16];
        }
        if lost == 0 || changes % lost != 0 {
            return Ok(Made::Done);
        }
        let mut new = Tree::new(tree.budget, (tree.list, tree.ids), tree.most)?;
        let bare = change.bare.as_ref();
        for (at, one) in tree.here.iter().enumerate() {
            let bare = bare.filter(|(bare, _)| *bare == at).map(|(_, bare)| bare);
            let is = (change.at == Some(at)).then_some(&change.is);
            new.put(None, tree.copy(is.or(bare).unwrap_or(one))?)?;
        }
        if change.at.is_none() {
            new.put(None, tree.copy(&change.is)?)?;
        }
        *tree = new;
        Ok(Made::Not)
    });
    let tree = tree.map_err(|halt| format!("{halt:?}"))?;
    if let Some(wrong) = wrong.or(is_in_order(&tree).err()) {
        return Err(wrong);
    }
    for (at, one) in said.iter().enumerate() {
        if left.is_empty() && tree.change(at).unwrap().is_some() {
            return Err(format!("{:?} is still to be changed", one.id));
        }
    }
    let mut report = Report::new(&budget).unwrap();
    let odd = said.iter().enumerate();
    let odd = odd.map(|(at, one)| tree.compare(at, one, &mut report));
    let odd = odd.collect();
    let here = tree.here.iter().map(|one| Kept {
        id: one.id,
        name: one.name.to_string(),
        parent: one.parent,
        role: one.role.as_deref().map(str::to_owned),
        of: match &one.of {
            Of::Own => None,
            Of::There(at, state) => Some((said[*at].id.to_owned(), *state)),
            Of::Gone(id, state) => Some((id.to_string(), *state)),
        },
    });
    Ok(Ran {
        here: here.collect(),
        homes: (0..said.len())
            .map(|at| tree.home(at).map(|one| one.id))
            .collect(),
        odd,
        report: report.to_string(),
        changes,
    })
}

/// The folders here as `outer/name role`, in the order of those there.
fn shown(ran: &Ran) -> Vec<String> {
    let find = |id: Id| ran.here.iter().find(|one| one.id == id).unwrap();
    let show = |home: &Option<Id>| {
        let Some(id) = home else {
            return "none".into();
        };
        let one = find(*id);
        let outer = one.parent.map_or("", |id| &find(id).name);
        format!(
            "{outer}/{} {}",
            one.name,
            one.role.as_deref().unwrap_or("-")
        )
    };
    ran.homes.iter().map(show).collect()
}

#[test]
fn folders_that_cannot_be_are_changed_until_they_can() {
    let long = "x".repeat(1025);
    let cut = format!("/{} -", "x".repeat(1024));
    let end = format!("/{} (2) -", "x".repeat(1000));
    let cases: Vec<(Vec<There<'_>>, Vec<&str>, usize)> = vec![
        (vec![("a", "A", Some("a"), None)], vec!["/A -"], 1),
        (
            vec![("a", "A", Some("b"), None), ("b", "B", Some("a"), None)],
            vec!["B/A -", "/B -"],
            1,
        ),
        (
            vec![
                ("a", "A", Some("b"), None),
                ("b", "B", Some("c"), None),
                ("c", "C", Some("b"), None),
            ],
            vec!["B/A -", "C/B -", "/C -"],
            1,
        ),
        (vec![("a", "A", Some("gone"), None)], vec!["/A -"], 1),
        (
            vec![
                ("a", "A", None, Some("sent")),
                ("b", "B", None, Some("sent")),
            ],
            vec!["/A sent", "/B -"],
            1,
        ),
        (
            vec![
                ("a", "X", None, None),
                ("b", "X", None, None),
                ("c", "X (2)", None, None),
            ],
            vec!["/X -", "/X (3) -", "/X (2) -"],
            1,
        ),
        (
            vec![
                ("a", "", None, None),
                ("b", "\n", None, None),
                ("c", "a\0b", None, None),
            ],
            vec!["/Folder -", "/Folder (2) -", "/ab -"],
            3,
        ),
        (
            vec![("a", "Cafe\u{301}", None, None)],
            vec!["/Caf\u{e9} -"],
            1,
        ),
        (
            vec![("a", "\u{ffff}\u{301}", None, None)],
            vec!["/\u{301} -"],
            1,
        ),
        (vec![("a", "a/b", None, None)], vec!["/a/b -"], 0),
        (
            vec![("a", &long, None, None), ("b", &long, None, None)],
            vec![&*cut, &*end],
            2,
        ),
    ];
    for (there, expected, odd) in cases {
        let ran = run(&there, &[], 9).unwrap();
        assert_eq!(shown(&ran), expected);
        assert_eq!(
            ran.odd.iter().filter(|odd| **odd).count(),
            odd,
            "{expected:?}"
        );
        assert_eq!(ran.report.lines().count(), odd, "{}", ran.report);
        // Another run finds nothing to do.
        assert_eq!(
            run(&there, &ran.here, 9).unwrap().changes,
            0,
            "{expected:?}"
        );
    }
}

#[test]
fn a_folder_goes_to_that_with_its_role_and_else_gets_a_name_of_its_own() {
    let here = [
        kept(1, "Inbox", Some("inbox")),
        kept(2, "Sent", Some("sent")),
        kept(3, "Work", None),
    ];
    let there = [
        ("a", "Eingang", None, Some("inbox")),
        // Its name is taken, and another folder lies in it.
        ("b", "Work", None, Some("sent")),
        ("c", "In it", Some("b"), None),
        ("d", "New", None, None),
        ("e", "Work", None, None),
    ];
    let ran = run(&there, &here, 9).unwrap();
    let expected = [
        "/Eingang inbox",
        "/Sent sent",
        "Sent/In it -",
        "/New -",
        "/Work (2) -",
    ];
    assert_eq!(shown(&ran), expected);
    assert_eq!(ran.odd, [false, true, false, false, true]);
    assert_eq!(
        ran.here[..3]
            .iter()
            .map(|one| one.id[0])
            .collect::<Vec<_>>(),
        [1, 2, 3]
    );
    assert_eq!(
        (&ran.here[2].name, &ran.here[2].of),
        (&"Work".to_owned(), &None)
    );
    // It gets the name as soon as that is free.
    let mut here = ran.here;
    here.remove(2);
    let ran = run(&there[..4], &here, 9).unwrap();
    assert_eq!(shown(&ran)[1..3], ["/Work sent", "Work/In it -"]);
    assert_eq!(ran.odd, [false; 4]);
    // No more than an account may have, and what lies in one that is not
    // here goes to the top.
    let there = [("a", "A", None, None), ("b", "B", Some("a"), None)];
    let ran = run(&there, &[kept(1, "Inbox", Some("inbox"))], 1).unwrap();
    assert_eq!(shown(&ran), ["none", "none"]);
    assert_eq!(ran.odd, [true, true]);
}

/// Two folders change places there, while a folder made here has the name
/// that one of them gets.
#[test]
fn folders_that_change_places_never_lie_in_themselves() {
    let before = [("a", "A", None, None), ("b", "B2", Some("a"), None)];
    let mut here = run(&before, &[], 9).unwrap().here;
    here.push(kept(9, "B", None));
    let after = [("a", "A", Some("b"), None), ("b", "B", None, None)];
    let ran = run(&after, &here, 9).unwrap();
    assert_eq!(shown(&ran), ["B2/A -", "/B2 -"]);
    // Names in a ring.
    let before = [
        ("a", "A", None, None),
        ("b", "B", None, None),
        ("c", "C", None, None),
    ];
    let here = run(&before, &[], 9).unwrap().here;
    let after = [
        ("a", "B", None, None),
        ("b", "C", None, None),
        ("c", "A", None, None),
    ];
    let ran = run(&after, &here, 9).unwrap();
    assert_eq!(shown(&ran), ["/B -", "/C -", "/A -"]);
    assert_eq!(ran.odd, [false; 3]);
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

/// What happens to the folders of one account, there and here. Each number
/// is taken as far as there is something for it, so that a case without some
/// of its steps is a case too.
#[derive(Clone, Copy, Debug)]
enum Do {
    Make(usize, usize, usize),
    Rename(usize, usize),
    Move(usize, usize),
    Role(usize, usize),
    Delete(usize),
    /// Under another id, and what lies in it with it.
    MakeAnew(usize),
    MakeHere(usize, usize),
    RenameHere(usize, usize),
    MoveHere(usize, usize),
    /// The one with that role loses it, but no inbox does.
    RoleHere(usize, usize),
    DeleteHere(usize),
    Run,
}

const NAMES: &[&str] = &["A", "B", "Sent", "A (2)", "a\n"];
const ROLES: &[Option<&str>] = &[None, None, Some("inbox"), Some("sent"), Some("junk")];
/// The most folders on each side that a case makes.
const FEW: usize = 5;

#[derive(Clone)]
struct ThereOwn {
    id: String,
    name: &'static str,
    parent: Option<String>,
    role: Option<&'static str>,
}

struct Account {
    there: Vec<ThereOwn>,
    here: Vec<Kept>,
    next: u32,
    /// Those that somebody changed here at some time.
    edited: Vec<Id>,
    /// How those are that were copied, as the copy left them.
    copied: Vec<Kept>,
    /// Every how many changes an answer is lost, or never.
    lost: usize,
}

impl Account {
    fn is_free(&self, id: Option<Id>, name: &str, parent: Option<Id>) -> bool {
        let is = |one: &Kept| Some(one.id) != id && one.name == name && one.parent == parent;
        !self.here.iter().any(is)
    }

    fn step(&mut self, step: Do) -> Result<(), String> {
        let (ours, theirs) = (self.here.len(), self.there.len());
        let there = |at: usize| (theirs > 0).then(|| at % theirs);
        // One more than there are is none.
        let outer = |at: usize| self.there.get(at % (theirs + 1)).map(|one| one.id.clone());
        let outer_here = |at: usize| self.here.get(at % (ours + 1)).map(|one| one.id);
        match step {
            Do::Make(at, name, role) if theirs < FEW => {
                self.next += 1;
                let new = ThereOwn {
                    id: format!("f{}", self.next),
                    name: NAMES[name % NAMES.len()],
                    parent: outer(at),
                    role: ROLES[role % ROLES.len()],
                };
                self.there.push(new);
            }
            Do::Rename(at, name) => {
                if let Some(at) = there(at) {
                    self.there[at].name = NAMES[name % NAMES.len()];
                }
            }
            Do::Move(at, to) => {
                if let Some(at) = there(at) {
                    let to = outer(to);
                    self.there[at].parent = to;
                }
            }
            Do::Role(at, role) => {
                if let Some(at) = there(at) {
                    self.there[at].role = ROLES[role % ROLES.len()];
                }
            }
            Do::Delete(at) => {
                if let Some(at) = there(at) {
                    self.there.remove(at);
                }
            }
            Do::MakeAnew(at) => {
                if let Some(at) = there(at) {
                    self.next += 1;
                    let new = format!("f{}", self.next);
                    let old = std::mem::replace(&mut self.there[at].id, new.clone());
                    for one in &mut self.there {
                        if one.parent.as_ref() == Some(&old) {
                            one.parent = Some(new.clone());
                        }
                    }
                }
            }
            Do::MakeHere(at, name) if ours < FEW => {
                let (parent, name) = (outer_here(at), NAMES[name % 4]);
                if self.is_free(None, name, parent) {
                    let id = self.here.iter().map(|one| one.id[0]).max().unwrap_or(0) + 1;
                    let mut new = kept(id, name, None);
                    new.parent = parent;
                    self.here.push(new);
                }
            }
            Do::RenameHere(at, name) => {
                let (id, parent) = (self.here[at % ours].id, self.here[at % ours].parent);
                let name = NAMES[name % 4];
                if self.is_free(Some(id), name, parent) {
                    self.here[at % ours].name = name.into();
                    self.edited.push(id);
                }
            }
            Do::MoveHere(at, to) => {
                let (id, to) = (self.here[at % ours].id, outer_here(to));
                let mut next = to;
                while let Some(one) = next.filter(|one| *one != id) {
                    let one = self.here.iter().find(|here| here.id == one).unwrap();
                    next = one.parent;
                }
                let name = self.here[at % ours].name.clone();
                if next.is_none() && self.is_free(Some(id), &name, to) {
                    self.here[at % ours].parent = to;
                    self.edited.push(id);
                }
            }
            Do::RoleHere(at, role) => {
                let role = [None, Some("sent"), Some("junk")][role % 3];
                let at = at % ours;
                let is_free = |one: &Kept| role.is_none() || one.role.as_deref() != role;
                if self.here[at].role.as_deref() != Some("inbox") && self.here.iter().all(is_free) {
                    self.here[at].role = role.map(str::to_owned);
                    self.edited.push(self.here[at].id);
                }
            }
            Do::DeleteHere(at) => {
                let one = &self.here[at % ours];
                let is_empty = self.here.iter().all(|other| other.parent != Some(one.id));
                if is_empty && one.role.is_none() {
                    // The next one made here may get its id.
                    let id = self.here.remove(at % ours).id;
                    self.copied.retain(|one| one.id != id);
                    self.edited.retain(|one| *one != id);
                }
            }
            Do::Run => return self.run(),
            Do::Make(..) | Do::MakeHere(..) => {}
        }
        Ok(())
    }

    fn run(&mut self) -> Result<(), String> {
        self.there.sort_by(|a, b| a.id.cmp(&b.id));
        let there: Vec<There<'_>> = self
            .there
            .iter()
            .map(|one| (&*one.id, one.name, one.parent.as_deref(), one.role))
            .collect();
        let ran = run_with(&there, &self.here, 99, (self.lost, ""))?;
        let find = |id: Id| ran.here.iter().find(|one| one.id == id);
        let mut homes = ran.homes.clone();
        homes.sort();
        homes.dedup();
        if homes.len() != there.len() || homes.contains(&None) {
            return Err(format!("not one folder each: {:?}", ran.homes));
        }
        for old in &self.here {
            let new = find(old.id).ok_or(format!("{old:?} is gone"))?;
            let is = |one: &Kept| (one.name.clone(), one.parent, one.role.clone());
            if old.of.is_none() && new.of.is_none() && is(new) != is(old) {
                return Err(format!("{old:?} became {new:?}"));
            }
            // What somebody did to it here stays, whatever happens there.
            let was = self.copied.iter().find(|one| one.id == old.id);
            if was.is_some_and(|was| is(was) != is(old)) && is(new) != is(old) {
                return Err(format!("{old:?} was changed here and became {new:?}"));
            }
            // Only a role makes a folder of this side one of the other.
            if old.of.is_none() && new.of.is_some() && old.role.is_none() {
                return Err(format!("{old:?} was taken for {new:?}"));
            }
        }
        let inbox = |one: &&Kept| one.role.as_deref() == Some("inbox");
        if ran.here.iter().filter(inbox).count() != 1 {
            return Err("there is no inbox".into());
        }
        for (at, one) in there.iter().enumerate() {
            let (id, name, parent, role) = *one;
            let home = find(ran.homes[at].unwrap()).unwrap();
            let outer = parent.map(|id| there.iter().position(|one| one.0 == id));
            let outer = outer.map(|at| at.and_then(|at| ran.homes[at]));
            let placed = match outer {
                None => home.parent.is_none(),
                Some(outer) => outer.is_some() && home.parent == outer,
            };
            let same = placed && home.name == name && home.role.as_deref() == role;
            if ran.odd[at] == same {
                return Err(format!("{id} is {home:?}, and said is {:?}", ran.report));
            }
            if self.edited.contains(&home.id) {
                continue;
            }
            // What is another way here has a reason.
            let other = |is: &dyn Fn(&Kept) -> bool| {
                ran.here.iter().any(|one| one.id != home.id && is(one))
            };
            let wished = if name == "a\n" { "a" } else { name };
            if home.name != wished && !other(&|o| o.parent == home.parent && o.name == wished) {
                return Err(format!("{id} is called {:?} for nothing", home.name));
            }
            let is_inbox = home.role.as_deref() == Some("inbox");
            let has_role = role.is_none() || is_inbox || home.role.as_deref() == role;
            // Of two with one role there, the first one has it.
            let is_first = there[..at].iter().all(|one| one.3 != role);
            if !has_role && is_first && !other(&|one| one.role.as_deref() == role) {
                return Err(format!("{id} has no role for nothing"));
            }
            let mut around = parent;
            for _ in 0..there.len() {
                let next = there.iter().find(|one| Some(one.0) == around);
                around = next.and_then(|one| one.2);
            }
            // Somebody may have put the other into this one here.
            if !placed && around.is_none() && outer != Some(None) && self.edited.is_empty() {
                return Err(format!("{id} is at the top for nothing"));
            }
        }
        // Nothing changed since, so nothing is to be done.
        let again = run(&there, &ran.here, 99)?;
        if (again.changes, &again.report) != (0, &ran.report) {
            return Err(format!("another run changed something: {:?}", again.report));
        }
        // One that was changed here stays that for ever.
        for new in ran.here.iter().filter(|one| one.of.is_some()) {
            let old = self.copied.iter().find(|one| one.id == new.id);
            let now = self.here.iter().find(|one| one.id == new.id);
            let is = |one: &Kept| (one.name.clone(), one.parent, one.role.clone());
            let is_edited = old.zip(now).is_some_and(|(old, now)| is(old) != is(now));
            if !is_edited {
                self.copied.retain(|one| one.id != new.id);
                self.copied.push(new.clone());
            }
        }
        self.here = ran.here;
        Ok(())
    }
}

#[test]
fn a_folder_without_memory_for_it_does_not_stop_the_others() {
    let there = [
        ("a", "A", None, None),
        ("b", "B", None, None),
        ("c", "C", Some("b"), None),
        ("d", "D", Some("a"), None),
    ];
    let ran = run_with(&there, &[], 9, (0, "B")).unwrap();
    assert_eq!(shown(&ran), ["/A -", "none", "/C -", "A/D -"]);
    assert_eq!(ran.odd, [false, true, true, false]);
    let line = "the folder \"B\" is not here: there was no memory for it\n";
    assert!(ran.report.contains(line), "{}", ran.report);
    // The next run finds all of it.
    let ran = run(&there, &ran.here, 9).unwrap();
    assert_eq!(shown(&ran), ["/A -", "/B -", "B/C -", "A/D -"]);
}

/// Without memory to find what is to be done, nothing is, and that is no
/// fault of the run.
#[test]
fn folders_are_left_when_there_is_no_memory_at_all() {
    let budget = Budget::new(16 << 20).unwrap();
    let mut ids = super::There::new(&budget).unwrap();
    let long = "B".repeat(1000);
    let list = ["A", &long].map(|name| Folder {
        id: name.get(..1).unwrap(),
        name,
        parent: None,
        role: None,
        order: 0,
        subscribed: true,
        less: Default::default(),
    });
    for (at, one) in list.iter().enumerate() {
        ids.try_insert(one.id, at).unwrap();
    }
    let tree = Tree::new(&budget, (&list, &ids), 9).unwrap();
    let mut held = Vec::new();
    let tree = settle(tree, &[0, 1], |_, _| {
        let free = budget.limit() - budget.used();
        held.push(budget.charge(free).unwrap());
        Ok(Made::Left)
    });
    assert!(tree.is_ok_and(|tree| tree.here.is_empty()));
    assert_eq!(held.len(), 1);
}

/// An answer that is lost says nothing of the folders: the next look does.
#[test]
fn folders_get_their_names_whichever_answers_are_lost() {
    let before = [
        ("a", "A", None, None),
        ("b", "B", None, None),
        ("c", "C", None, None),
    ];
    let after = [
        ("a", "B", None, None),
        ("b", "C", None, None),
        ("c", "A", None, None),
    ];
    let here = run(&before, &[], 9).unwrap().here;
    for lost in 0..6 {
        let ran = run_with(&after, &here, 9, (lost, "")).unwrap();
        assert_eq!(shown(&ran), ["/B -", "/C -", "/A -"], "{lost}");
    }
}

fn play(steps: &[Do]) -> Result<(), String> {
    let mut account = Account {
        there: Vec::new(),
        here: vec![
            kept(1, "Inbox", Some("inbox")),
            kept(2, "Sent", Some("sent")),
        ],
        next: 0,
        edited: Vec::new(),
        copied: Vec::new(),
        lost: steps.len() % 4,
    };
    for step in steps.iter().copied().chain([Do::Run]) {
        account.step(step)?;
    }
    Ok(())
}

/// Every way in which folders are made, renamed, moved and deleted on both
/// sides between one to three runs, a few steps at a time.
#[test]
fn whatever_happens_to_folders_each_there_is_one_here() {
    let mut seed = 0x7464_6d61_696c_u64;
    let mut draw = |most: usize| {
        seed ^= seed << 13;
        seed ^= seed >> 7;
        seed ^= seed << 17;
        usize::try_from(seed % most as u64).unwrap()
    };
    for case in 0..CASES {
        let steps: Vec<_> = (0..2 + case * 18 / CASES)
            .map(|_| {
                let (a, b, c) = (draw(60), draw(60), draw(60));
                match draw(17) {
                    0..4 => Do::Make(a, b, c),
                    4 => Do::Rename(a, b),
                    5 | 6 => Do::Move(a, b),
                    7 => Do::Role(a, b),
                    8 => Do::Delete(a),
                    9 => Do::MakeAnew(a),
                    10 => Do::MakeHere(a, b),
                    11 => Do::RenameHere(a, b),
                    12 => Do::MoveHere(a, b),
                    13 => Do::DeleteHere(a),
                    14 => Do::RoleHere(a, b),
                    _ => Do::Run,
                }
            })
            .collect();
        if let Err(first) = play(&steps) {
            // Leave out every step without which it still goes wrong.
            let (mut steps, mut why, mut at) = (steps, first, 0);
            while at < steps.len() {
                let mut less = steps.clone();
                less.remove(at);
                match play(&less) {
                    Err(still) => (steps, why, at) = (less, still, 0),
                    Ok(()) => at += 1,
                }
            }
            panic!("case {case}: {why}\n{steps:?}");
        }
    }
}

const CASES: usize = 2000;
