#![forbid(unsafe_code)]
#![allow(clippy::unwrap_used)]

use td_alloc::Alloc;
use td_widgets::finder::{self, Candidate, Entry, Error, Kind};

fn row(name: &str, kind: Kind, (): ()) -> Result<Entry, Error> {
    Entry::new(name, "", kind, true)
}

fn named(name: String, kind: Kind) -> Candidate<()> {
    Candidate {
        kind,
        folded: name.to_lowercase(),
        name,
        details: (),
    }
}

#[test]
fn a_late_folder_and_tied_keys_outrank_earlier_files() {
    let admission = Alloc::UNLIMITED;
    let count = 5 * finder::ENTRIES;
    let items = (0..count)
        .rev()
        .map(|i| named(format!("file-{i:05}"), Kind::File))
        .chain(["z", "Z", "Ä", "ä"].map(|name| named(name.into(), Kind::Folder)));
    let (entries, cut) = finder::scan_in(items, Some, row, &admission).unwrap();
    assert!(cut);
    assert_eq!(entries.len(), finder::ENTRIES);
    let names: Vec<_> = entries.iter().take(5).map(Entry::name).collect();
    assert_eq!(names, ["Z", "z", "Ä", "ä", "file-00000"]);
    assert_eq!(
        entries.last().unwrap().name(),
        format!("file-{:05}", finder::ENTRIES - 5)
    );
}

#[test]
fn skipped_items_consume_the_scan_bound() {
    let admission = Alloc::UNLIMITED;
    for extra in [0, 1] {
        let mut seen = 0;
        let (entries, cut) = finder::scan_in(
            0..finder::EXAMINED + extra,
            |_| {
                seen += 1;
                None
            },
            row,
            &admission,
        )
        .unwrap();
        assert!(entries.is_empty());
        assert_eq!(seen, finder::EXAMINED);
        assert_eq!(cut, extra == 1);
    }
}

#[test]
fn a_listing_stops_labeling_as_soon_as_the_text_budget_is_full() {
    let admission = Alloc::UNLIMITED;
    let name = "a".repeat(finder::NAME_BYTES);
    let count = finder::LISTING_BYTES / name.len();
    for extra in [0, 1] {
        let mut labeled = 0;
        let (entries, cut) = finder::scan_in(
            0..count + extra,
            |_| Some(named(name.clone(), Kind::Folder)),
            |name, kind, details| {
                labeled += 1;
                row(name, kind, details)
            },
            &admission,
        )
        .unwrap();
        assert_eq!(labeled, count);
        assert_eq!(entries.len(), count);
        assert_eq!(cut, extra == 1);
    }
    assert!(finder::listed_name(&name, true));
    assert!(!finder::listed_name(&(name + "z"), true));
    assert!(!finder::listed_name("", true));
    assert!(finder::listed_name(".hidden", true));
    assert!(!finder::listed_name(".hidden", false));
    assert!(!finder::listed_name("a\tb", true));
}

#[test]
fn the_last_batch_retains_the_first_entries_with_details_breaking_ties() {
    for extra in [0, 1] {
        let (entries, cut) = finder::scan_in(
            (0..finder::ENTRIES + extra).rev(),
            |details| {
                Some(Candidate {
                    name: "same".into(),
                    folded: "same".into(),
                    kind: Kind::File,
                    details,
                })
            },
            |name, kind, number| Entry::new(name, &number.to_string(), kind, true),
            &Alloc::UNLIMITED,
        )
        .unwrap();
        assert_eq!(entries.len(), finder::ENTRIES);
        assert_eq!(
            entries.last().unwrap().meta(),
            (finder::ENTRIES - 1).to_string()
        );
        assert_eq!(cut, extra == 1);
    }
}

#[test]
fn every_refusal_including_row_storage_reaches_the_caller() {
    let run = |admission: &Alloc| {
        finder::scan_in(
            ["one"],
            |name| Some(named(name.into(), Kind::File)),
            |name, kind, ()| Entry::new_in(name, "meta", kind, true, admission),
            admission,
        )
    };
    // One reservation each for candidates, entries, name and metadata.
    for attempts in 0..4 {
        assert_eq!(run(&Alloc::new(attempts)).unwrap_err(), Error::Allocation);
    }
    for admission in [Alloc::new(4), Alloc::UNLIMITED] {
        let (entries, cut) = run(&admission).unwrap();
        assert!(!cut);
        assert_eq!(entries.first().unwrap().meta(), "meta");
    }
}
