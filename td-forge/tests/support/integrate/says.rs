//! What the site and an agent's list say an approved PR still waits for,
//! and what landing another by hand costs it.
use super::*;
use group::{Line, THIRD};
use line::act;

const GRANT: &str = "refs/heads/work/";
const HAND: &str = "Approve and land on main";

fn page(line: &Line, topic: &str) -> String {
    view(&line.f, &format!("pr={}", line.plan(topic).ticket))
}

/// Three pushed and prepared branches, and a key that may write them.
pub(super) fn three(scope: &str) -> Line {
    let line = Line::on(world(scope, RULES));
    for (topic, file) in [(TOPIC, "c/one"), (OTHER, "c/two"), (THIRD, "c/three")] {
        line.push(topic, file, "new\n");
    }
    line.f.run(PREPARE);
    let grant = ["set-agent", "repo", "beta", "0", GRANT, "trusted-sha1"];
    line.f.run(&grant);
    line
}

/// The PLACE of a branch in `checks`, and what its approval waits for.
fn told(line: &Line, topic: &str) -> [String; 2] {
    let mut ask = line.f.command(&["ssh", "repo", "td.git", "beta"]);
    let out = ask.env("SSH_ORIGINAL_COMMAND", "checks td.git").output();
    let said = String::from_utf8(out.unwrap().stdout).unwrap();
    let mut lines = said.lines().skip_while(|l| !l.starts_with(topic));
    let fields: Vec<_> = lines.next().unwrap().split(' ').collect();
    assert_eq!(fields.len(), 9, "{said}");
    let mut notes = lines.take_while(|l| l.starts_with("    "));
    let waits = notes.find_map(|l| l.strip_prefix("    approved: "));
    let place = *fields.get(7).unwrap();
    [place, waits.unwrap_or_default()].map(str::to_owned)
}

/// The owner's day: each PR passed on its own, one landed by hand, and the
/// others said "Checks passed" while each needed a full check more.
#[test]
#[ignore = "requires host Git"]
fn an_older_pass_is_no_pass_for_the_current_main() {
    let line = three("branch");
    for _ in 0..3 {
        line.check("pass");
    }
    // Nobody else is approved, so landing one costs nothing.
    assert!(!page(&line, TOPIC).contains("id=\"after\""));
    line.approve(OTHER);
    line.approve(THIRD);
    let first = page(&line, TOPIC);
    let says = visible(&first);
    let cost = "Landing this one moves main: 2 other approved PRs then need the full check on the new main.";
    assert!(says.contains(cost) && says.contains(HAND), "{says}");
    done(&line.f, &form(&first, "approve-land"));
    line.f.run(PREPARE);
    line.f.run(LAND);
    let wants = "Waiting for the full check on the current main: its checks passed on an older one";
    for (topic, place) in [(OTHER, "1"), (THIRD, "2")] {
        let queue = view(&line.f, "");
        let nth = if place == "1" { "1st" } else { "2nd" };
        let place_too = format!("{nth} in line. {wants}");
        for html in [page(&line, topic), row(&queue, topic).to_owned()] {
            assert!(html.contains(&place_too), "{html}");
            assert!(html.contains("class=\"badge\">Check on the current main waiting</a>"));
            let with = "Waiting for a builder: it is next. Checked together with up to 1 other approved PR";
            assert!(html.contains(with), "{html}");
            assert!(!html.contains("Checks passed"), "{html}");
        }
        assert!(page(&line, topic).contains("may keep its result.</p>"));
        let ticket = line.plan(topic).ticket;
        for query in [format!("history={ticket}"), format!("pr={ticket}&commit=1")] {
            let html = view(&line.f, &query);
            assert!(
                html.contains(">Check on the current main waiting</a>"),
                "{html}"
            );
            assert!(!html.contains("Checks passed"), "{html}");
        }
        assert_eq!(told(&line, topic), [place, wants]);
    }
    // By hand it still may land, and the other needs its check anyway.
    let says = visible(&page(&line, OTHER));
    let none = "1 other approved PR then needs the full check on the new main.";
    assert!(says.contains(none), "{says}");
    // A hold leaves the older pass, and nothing waits.
    act(&line.f, "hold-landing", THIRD);
    assert!(page(&line, THIRD).contains(">Passed on an older main</a>"));
    assert_eq!(
        told(&line, THIRD),
        ["held", "On hold until the owner releases it"]
    );
    // Alone now, its check runs.
    assert!(page(&line, OTHER).contains("it is next. It is checked by itself."));
    line.start();
    let html = page(&line, OTHER);
    assert!(
        html.contains(">Check running on the current main</a>"),
        "{html}"
    );
    assert!(html.contains("Its full check on the current main runs now"));
}

#[test]
#[ignore = "requires host Git"]
fn the_check_after_the_result_check_is_named() {
    let line = three("split");
    // Its full check only.
    line.check("pass");
    line.approve(TOPIC);
    line.approve(OTHER);
    let plan = line.plan(TOPIC);
    assert!(plan.status(&line.f).starts_with("await-record "));
    let result = "Lands when checks pass";
    assert!(page(&line, TOPIC).contains(result));
    let p = line.plan(THIRD);
    line.f
        .run(&["override-checks", "repo", &p.ticket, &p.tip, "why"]);
    line.f
        .run(&["approve", "repo", &p.ticket, &p.tip, "0", "-"]);
    line.f.run(&p.land());
    line.f.run(PREPARE);
    line.f.run(LAND);
    let wants =
        "Waiting for its result check. After that it needs the full check on the current main";
    assert!(page(&line, TOPIC).contains(wants), "{}", page(&line, TOPIC));
    assert!(row(&view(&line.f, ""), TOPIC).contains(wants));
    assert_eq!(told(&line, TOPIC), ["1", wants]);
}

#[test]
#[ignore = "requires host Git"]
fn an_agent_is_told_what_an_approval_waits_for() {
    let line = three("branch");
    assert_eq!(told(&line, TOPIC), ["-", ""]);
    stand(&line.f, &line.plan(TOPIC));
    let both = "Lands when checks pass and an agent's review allows it";
    assert_eq!(told(&line, TOPIC), ["review", both]);
    line.check("pass");
    assert_eq!(
        told(&line, TOPIC),
        ["review", "Waiting for an agent's review"]
    );
    opinion::review_on(&line.f, TOPIC, "approve", "");
    assert_eq!(
        told(&line, TOPIC),
        ["1", "Checks passed: lands in its turn"]
    );
    opinion::review_on(&line.f, TOPIC, "wait", "No.");
    let fix = "Waiting for a fix: a review asks for one";
    assert_eq!(told(&line, TOPIC), ["out", fix]);
    line.f.run(&["pause-landing", "repo"]);
    assert_eq!(told(&line, TOPIC), ["out", "Automatic landing is paused"]);
    // A key that writes one branch reads of no other.
    line.f.run(&["resume-landing", "repo"]);
    opinion::review_on(&line.f, TOPIC, "approve", "");
    line.approve(OTHER);
    line.approve(THIRD);
    line.f.run(LAND);
    line.f.run(PREPARE);
    line.f.run(LAND);
    line.start();
    assert_eq!(
        told(&line, OTHER),
        ["1", "Checked together with 1 other approved PR"]
    );
    // The rest of the group goes on once its next one lands.
    assert!(!page(&line, OTHER).contains("id=\"after\""));
    let says = visible(&page(&line, THIRD));
    let cost = "1 other approved PR then needs the full check on the new main.";
    assert!(says.contains(cost), "{says}");
}

#[test]
#[ignore = "requires host Git"]
fn a_page_without_the_button_says_why() {
    let line = three("branch");
    let missing = "There is no \"Approve and land on main\"";
    let says = visible(&page(&line, TOPIC));
    let once = format!("{missing} yet: it comes once the checks have passed.");
    assert!(says.contains(&once), "{says}");
    line.check("fail");
    let says = visible(&page(&line, TOPIC));
    let failed =
        format!("{missing} yet: a check failed, so a new push or a retry has to pass first.");
    assert!(says.contains(&failed), "{says}");
    line.check("pass");
    let html = page(&line, OTHER);
    assert!(html.contains("name=\"approve-land\"") && !html.contains(missing));
}

/// It names the files that main changed too, the first ones of many.
#[test]
#[ignore = "requires host Git"]
fn a_page_names_the_files_merged_by_lines() {
    let files = ["a/key", "a/x.rs", "a/Cargo.toml", "b/y.rs"];
    for (count, names) in [
        (1, "a/key too."),
        (2, "a/key and a/x.rs too."),
        (4, "a/Cargo.toml, a/key, a/x.rs and 1 more file too."),
    ] {
        let line = Line::on(world("branch", RULES));
        for (topic, at) in [(TOPIC, "last"), (OTHER, "first")] {
            for file in files.iter().take(count) {
                let nine = lines(file, 9);
                let text = match at {
                    "last" => format!("{nine}last\n"),
                    _ => format!("first\n{nine}"),
                };
                line.push(topic, file, &text);
            }
        }
        line.f.run(PREPARE);
        line.check("pass");
        let p = line.plan(OTHER);
        line.f
            .run(&["override-checks", "repo", &p.ticket, &p.tip, "why"]);
        line.f
            .run(&["approve", "repo", &p.ticket, &p.tip, "0", "-"]);
        line.f.run(&p.land());
        line.f.run(PREPARE);
        let html = page(&line, TOPIC);
        let says = visible(&html);
        assert!(says.contains(&format!("Main changed {names}")), "{says}");
        let why = "There is no \"Approve and land on main\" here: its checks passed before that, so they run again on this result before it lands.";
        assert!(
            says.contains(why) && !html.contains("name=\"approve-land\""),
            "{says}"
        );
    }
}

/// A restart is why none of these checks starts.
#[test]
#[ignore = "requires host Git"]
fn a_check_held_back_by_a_restart_says_so() {
    let line = three("branch");
    line.check("pass");
    line.approve(TOPIC);
    line.approve(OTHER);
    let p = line.plan(THIRD);
    line.f
        .run(&["override-checks", "repo", &p.ticket, &p.tip, "why"]);
    line.f
        .run(&["approve", "repo", &p.ticket, &p.tip, "0", "-"]);
    line.f.run(&p.land());
    line.f.run(PREPARE);
    fs::create_dir(line.f.scratch.path().join("td-restart")).unwrap();
    let state = line.f.scratch.path().join("td-restart/state");
    let now = fs::read_to_string("/proc/uptime").unwrap();
    let now: u64 = now.split('.').next().unwrap().parse().unwrap();
    fs::write(&state, format!("waiting 7 {}\n", now + 7200)).unwrap();
    let wants = "Waiting for the full check on the current main: its checks passed on an older one";
    let why = "Waiting for the forge to restart";
    let queue = view(&line.f, "");
    for html in [page(&line, TOPIC), row(&queue, TOPIC).to_owned()] {
        assert!(html.contains(wants) && html.contains(why), "{html}");
        // Which checks go together then is not known yet.
        assert!(!html.contains(". Checked together"), "{html}");
        assert!(!html.contains(". It is checked by itself"), "{html}");
    }
    let mut ask = line.f.command(&["ssh", "repo", "td.git", "beta"]);
    let out = ask.env("SSH_ORIGINAL_COMMAND", "checks td.git").output();
    let said = String::from_utf8(out.unwrap().stdout).unwrap();
    assert!(said.starts_with("Update installed, restarts after "));
    let reason = format!("\n    {why}\n    approved: {wants}\n");
    assert!(said.contains(&reason), "{said}");
}

#[test]
#[ignore = "requires host Git"]
fn an_older_pass_with_no_landing_in_sight_leads_to_its_log() {
    let line = three("branch");
    for _ in 0..3 {
        line.check("pass");
    }
    line.approve(OTHER);
    let first = page(&line, TOPIC);
    done(&line.f, &form(&first, "approve-land"));
    line.f.run(PREPARE);
    line.f.run(LAND);
    let ticket = line.plan(OTHER).ticket;
    // It leads to the check that passed.
    let older = |html: &str| {
        let badge = "\" class=\"badge\">Passed on an older main</a>";
        let link = html.split_once(badge).map(|(before, _)| before);
        let link = link.and_then(|before| before.rsplit_once("<a href=\""));
        link.is_some_and(|(_, to)| to.starts_with("?log="))
    };
    let pages = || {
        let queue = view(&line.f, "");
        [
            page(&line, OTHER),
            view(&line.f, &format!("pr={ticket}&commit=1")),
            view(&line.f, &format!("history={ticket}")),
            row(&queue, OTHER).to_owned(),
        ]
    };
    assert!(pages().iter().all(|html| !older(html)));
    line.f.run(&["pause-landing", "repo"]);
    for html in pages() {
        assert!(older(&html), "{html}");
    }
    line.f.run(&["resume-landing", "repo"]);
    act(&line.f, "hold-landing", OTHER);
    assert!(older(&page(&line, OTHER)));
    // One that is too large runs no check, so none can be shorter.
    act(&line.f, "release-landing", OTHER);
    let shorter = "It can be shorter than the first check";
    assert!(page(&line, OTHER).contains(shorter));
    let note = format!("repo/too-large-{ticket}");
    fs::write(line.f.scratch.path().join(note), "").unwrap();
    let html = page(&line, OTHER);
    assert!(
        html.contains("Too large to check") && !html.contains(shorter),
        "{html}"
    );
}

/// A landing pass on a machine too small for what main would then hold.
#[cfg(debug_assertions)]
fn land_without_room(line: &Line) {
    let mut pass = line.f.command(LAND);
    let r = pass.env("TD_FORGE_TEST_MEMORY", "1").output().unwrap();
    assert!(r.status.success() && r.stdout.is_empty(), "{r:?}");
}

// Only a debug build takes the allowed memory from the environment.
#[cfg(debug_assertions)]
#[test]
#[ignore = "requires host Git"]
fn a_full_repository_is_named_where_an_approved_pr_waits_for_room() {
    const FULL: &str = "but the repository is full: ";
    const DO: &str = "once the operator makes room with repack-main or more memory";
    let line = three("branch");
    let notes = || {
        let names = fs::read_dir(line.f.scratch.join("repo")).unwrap();
        let names = names.map(|e| e.unwrap().file_name().into_string().unwrap());
        names.filter(|n| n.starts_with("no-room-")).count()
    };
    line.check("pass");
    line.approve(TOPIC);
    line.approve(OTHER);
    let own = format!("Checks passed, {FULL}lands {DO}");
    let behind = format!("Waiting for approved PRs that passed, {FULL}they land {DO}");
    let says = |topic: &str| {
        let row = row(&view(&line.f, ""), topic).to_owned();
        [visible(&page(&line, topic)), row]
    };
    assert_eq!(told(&line, TOPIC)[1], "Checks passed: lands in its turn");
    assert!(order::said(&line.f, OTHER)
        .starts_with("Waiting for approved PRs that are checked or land"));
    for _ in 0..2 {
        land_without_room(&line);
        assert_eq!(notes(), 1);
        assert_eq!(told(&line, TOPIC), ["1", &own]);
        assert!(order::said(&line.f, OTHER).starts_with(&behind));
        for text in says(TOPIC) {
            assert!(text.contains(&own), "{text}");
        }
        for text in says(OTHER) {
            assert!(text.contains(&behind), "{text}");
        }
    }
    // What keeps it back before that is told first.
    line.f.run(&["pause-landing", "repo"]);
    assert_eq!(told(&line, TOPIC)[1], "Automatic landing is paused");
    line.f.run(&["resume-landing", "repo"]);
    act(&line.f, "hold-landing", TOPIC);
    assert!(!order::said(&line.f, OTHER).contains(FULL));
    act(&line.f, "release-landing", TOPIC);
    // Once there is room it lands, and nothing is left behind.
    assert_eq!(line.land(), [TOPIC]);
    assert_eq!(notes(), 0);
    line.approve(THIRD);
    line.check("pass");
    land_without_room(&line);
    for (topic, place, with) in [(OTHER, "1", "third"), (THIRD, "2", "other")] {
        let own = format!("Passed together with 1 other approved PR, {FULL}lands {DO}");
        assert_eq!(told(&line, topic), [place, &own]);
        let own = format!("{FULL}lands {DO}");
        let [page, row] = says(topic);
        let whole = format!("Passed together with work/{with}, {own}");
        assert!(page.contains(&whole), "{page}");
        assert!(row.contains(&own), "{row}");
    }
    assert_eq!(line.land(), [OTHER, THIRD]);
    assert_eq!(notes(), 0);
}

/// The group's check goes on, but nothing of it lands, so no other check of
/// the line starts.
#[test]
#[ignore = "requires host Git"]
fn a_pause_with_an_open_group_promises_no_builder() {
    const LATE: &str = "refs/heads/work/late";
    let line = three("branch");
    // Its own check comes after theirs, so none has run.
    line.push(LATE, "c/late", "new\n");
    for _ in 0..3 {
        line.check("pass");
    }
    line.approve(OTHER);
    line.approve(THIRD);
    done(&line.f, &form(&page(&line, TOPIC), "approve-land"));
    line.f.run(PREPARE);
    line.start();
    line.f.run(PREPARE);
    line.approve(LATE);
    assert_eq!(told(&line, LATE)[0], "3");
    let running = "Waiting for approved PRs that are checked or land now";
    assert!(order::said(&line.f, LATE).starts_with(running));
    line.f.run(&["pause-landing", "repo"]);
    let paused =
        "Waiting for approved PRs that are checked together, and automatic landing is paused";
    assert!(order::said(&line.f, LATE).starts_with(paused));
    assert!(row(&view(&line.f, ""), LATE).contains(paused));
    assert!(line.begin().is_empty());
}

#[test]
#[ignore = "requires host Git"]
fn a_full_disk_is_named_where_an_approved_pr_waits_for_it() {
    let line = three("branch");
    line.check("pass");
    line.approve(TOPIC);
    line.approve(OTHER);
    let note = format!("repo/no-disk-{}", line.plan(TOPIC).ticket);
    let note = line.f.scratch.join(note);
    fs::write(&note, "").unwrap();
    let own =
        "Checks passed, but the forge's disk is full: lands once the operator frees space on it";
    assert_eq!(told(&line, TOPIC), ["1", own]);
    assert!(visible(&page(&line, TOPIC)).contains(own));
    let behind = "Waiting for approved PRs that passed, but the forge's disk is full: ";
    assert!(order::said(&line.f, OTHER).starts_with(behind));
    // The operator's list has the same words, after the row of each.
    let list = line.f.run(&["standing-approvals", "repo"]);
    let rows: Vec<_> = list.lines().skip(1).collect();
    let [first, waits, second, lands]: [&str; 4] = rows.try_into().unwrap();
    assert!(first.contains(TOPIC) && second.contains(OTHER), "{list}");
    assert_eq!(waits, format!("waits {own}"));
    assert_eq!(lands, "waits Lands when checks pass");
    // The next try that ends otherwise takes it back.
    assert_eq!(line.land(), [TOPIC]);
    assert!(!note.exists());
}
