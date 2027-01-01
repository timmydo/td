//! What machines report of themselves, by the keys of a worker, a reviewer
//! and an agent.
use super::*;
use review::sessions::issues::{site, Site};
use std::process::{Output, Stdio};

const COMMIT: &str = "0123456789abcdef0123456789abcdef01234567";
/// The first bytes of a worker's report.
const STATE: &[u8] = b"td-forge state 1\n";
const SEND: &str = "machine-report td.git";

fn feed(mut cmd: Command, input: &[u8]) -> Output {
    use std::io::Write;
    let piped = cmd.stdin(Stdio::piped()).stdout(Stdio::piped());
    let mut child = piped.stderr(Stdio::piped()).spawn().unwrap();
    // One refused early closes its end.
    let _ = child.stdin.take().unwrap().write_all(input);
    child.wait_with_output().unwrap()
}

/// A builder's report, said to have `len` bytes.
fn build(f: &Fixture, name: &str, suite: u8, len: usize, text: &str) -> bool {
    let cmd = f.command(&[
        "serve-ready",
        "repo",
        name,
        "Scheduler <s@example.test>",
        SUITE,
    ]);
    let len = (len as u16).to_be_bytes();
    let input = [STATE, &[suite; 32], &len, text.as_bytes()].concat();
    feed(cmd, &input).status.success()
}

fn builder(f: &Fixture, name: &str, text: &str) -> bool {
    build(f, name, 0xaa, text.len(), text)
}

/// Runs `line` as the forced command of a key does.
fn over(f: &Fixture, role: &str, name: &str, line: &str, text: &str) -> Output {
    let mut cmd = f.command(&[role, "repo", "td.git", name]);
    cmd.env("SSH_ORIGINAL_COMMAND", line);
    feed(cmd, text.as_bytes())
}

fn reviewer(f: &Fixture, text: &str) -> bool {
    over(f, "ssh-reviewer", "critic", SEND, text)
        .status
        .success()
}

fn agent(f: &Fixture, name: &str, text: &str) -> bool {
    over(f, "ssh", name, SEND, text).status.success()
}

/// A forge with builder `box`, reviewer `critic` and agent `alpha`.
fn known() -> Fixture {
    let (f, _) = start("sha1", "candidate");
    f.run(&["set-builder", "repo", "box", "0", "10", "1"]);
    let asked = over(&f, "ssh-reviewer", "critic", "review-next td.git 0", "");
    assert!(asked.status.success(), "{asked:?}");
    f.run(&["set-agent", "repo", "alpha", "0", TOPIC, "trusted-sha1"]);
    f
}

fn told(f: &Fixture) -> String {
    let out = over(f, "ssh", "alpha", "machines td.git", "");
    assert!(out.status.success(), "{out:?}");
    let said = String::from_utf8(out.stdout).unwrap();
    assert_eq!(said, f.run(&["machines", "repo"]));
    // Without the times, which are now.
    let lines = said.lines().filter(|l| !l.starts_with("# "));
    let lines = lines.map(|l| {
        let words = l.split(' ');
        let words: Vec<_> = words
            .filter(|w| !(w.contains('T') && w.ends_with('Z')))
            .collect();
        words.join(" ")
    });
    lines.collect::<Vec<_>>().join("\n")
}

/// Makes the last report of a key `seconds` old.
fn age(f: &Fixture, key: &str, seconds: u64) {
    let old = std::time::SystemTime::now() - std::time::Duration::from_secs(seconds);
    let note = f.scratch.join(format!("repo/machine-{key}"));
    let note = fs::File::options().write(true).open(note).unwrap();
    note.set_modified(old).unwrap();
}

/// What the page says below the heading of a machine, up to the next one.
fn part<'a>(page: &'a str, heading: &str) -> &'a str {
    let heading = format!("<h2>{heading}</h2>");
    let mut parts = page.split(&heading);
    parts.next();
    let part = parts.next();
    assert!(
        part.is_some() && parts.next().is_none(),
        "{heading}: {page}"
    );
    part.unwrap().split("<h2>").next().unwrap()
}

fn devboxes(site: &Site) -> String {
    site.get("devboxes", 200)
}

#[test]
#[ignore = "requires host Git"]
fn machines_report_themselves_by_their_keys() {
    let f = known();
    let (_service, site) = site(&f);
    // The forge knows two of them without a report: an older worker, and an
    // older reviewer.
    assert_eq!(
        told(&f),
        "machine - -\nkey builder box away - 0\nmachine - -\nkey reviewer critic online 0"
    );
    let page = devboxes(&site);
    let old = part(&page, "Machine of builder <bdi>box</bdi>");
    assert!(old.contains("Never seen") && old.contains("It does not report its machine."));
    assert!(!page.contains("td-mux://"), "{page}");

    let whole = format!(
        "machine box2\nhost td-server\naccount alex\nsystem {COMMIT}\nload 1.25 32\n\
         memory 9216 65536\ndisk 90 900\nbuild-folders 5300 work/<big>\n\
         build-folders 40 small\nsessions 3\nsession checks detached\n\
         session work attached\nsession stuck unavailable\n"
    );
    assert!(builder(&f, "box", &whole));
    assert_eq!(
        told(&f),
        format!(
            "machine box2 --machine\nkey builder box online 0\n\
             report td-server alex {COMMIT} 1.25 32 9216 65536 90 900\n\
             build-folders 5300 work/<big>\nbuild-folders 40 small\n\
             session checks detached\nsession work attached\nsession stuck unavailable\n\
             machine - -\nkey reviewer critic online 0"
        )
    );
    let page = devboxes(&site);
    let row = part(&page, "<bdi>box2</bdi>");
    for said in [
        "Builder <bdi>box</bdi>",
        ">Online<",
        "0 checks running.",
        "Load 1.25 on 32 cores.",
        "9 of 64 GB memory free.",
        "90 of 900 GB disk free.",
        "<p>Largest build folders: <bdi>work/&lt;big&gt;</bdi> 5 GB, <bdi>small</bdi> 40 MB.</p>",
        "td <code>0123456789ab</code>.",
        "It calls itself <bdi>td-server</bdi>.",
        "td-mux sessions of <bdi>alex</bdi>.",
        r#"<a href="td-mux://box2/checks"><bdi>checks</bdi></a> <small>detached</small>"#,
        "<code>ssh -t box2 td-mux attach checks</code>",
        r#"<a href="td-mux://box2/work">"#,
        "<bdi>stuck</bdi> <small>unavailable</small>",
    ] {
        assert!(row.contains(said), "{said}: {row}");
    }
    assert!(!row.contains("td-mux://box2/stuck") && !row.contains("last report"));
    // The command comes whole with one click, where no program has the link.
    assert!(row.contains(r#"<article class="key">"#), "{row}");
    assert!(page.contains(".key code {") && page.contains("user-select:all"));
    assert!(row.contains("In td's browser a link opens its session, once you allow it."));
    assert!(!page.contains("Another row has this name"), "{page}");

    // Three reports did not come: what is shown is old, and says so.
    age(&f, "builder-box", 170);
    assert!(told(&f).contains("key builder box online"));
    age(&f, "builder-box", 190);
    assert!(told(&f).contains("key builder box away"));
    let page = devboxes(&site);
    let row = part(&page, "<bdi>box2</bdi>");
    assert!(
        row.contains("Last seen 20") && !row.contains(">Online<"),
        "{row}"
    );
    assert!(row.contains("What follows is from its last report."));

    // One without room for a check says so there, until its word is old.
    let note = f.scratch.join("repo/builder-full-box");
    fs::write(&note, "31 32\n").unwrap();
    let said = told(&f);
    assert!(
        said.contains("\nkey builder box away 0\nno-room 31 32\nreport ")
            && said.matches("no-room").count() == 1,
        "{said}"
    );
    let full = "It takes no checks: 31 GB free, 32 needed.";
    let page = devboxes(&site);
    assert!(part(&page, "<bdi>box2</bdi>").contains(full), "{page}");
    assert_eq!(page.matches("takes no checks").count(), 1);
    let old = std::time::SystemTime::now() - std::time::Duration::from_secs(100);
    let old_note = fs::File::options().write(true).open(&note).unwrap();
    old_note.set_modified(old).unwrap();
    assert!(!told(&f).contains("no-room") && !devboxes(&site).contains(full));

    // A report without td-mux is not one without sessions.
    assert!(builder(&f, "box", "machine box2\naccount alex\n"));
    let said = "The td-mux sessions of <bdi>alex</bdi> are not known.";
    assert!(devboxes(&site).contains(said));
    assert!(builder(
        &f,
        "box",
        "machine box2\naccount alex\nsessions 0\n"
    ));
    assert!(devboxes(&site).contains("<bdi>alex</bdi> has no td-mux session."));
}

/// A name is what a key says of itself: it takes nothing of another's.
#[test]
#[ignore = "requires host Git"]
fn one_name_keeps_the_figures_of_each_key() {
    let f = known();
    let (_service, site) = site(&f);
    let report = |name: &str, free: u32| {
        format!("{name}host td-server\naccount alex\ndisk {free} 900\nsessions 1\nsession work detached\n")
    };
    // Every td server calls itself td-server: that joins no two, and leads
    // nowhere.
    assert!(builder(&f, "box", &report("", 11)) && reviewer(&f, &report("", 12)));
    let page = devboxes(&site);
    for (key, free) in [("builder <bdi>box", 11), ("reviewer <bdi>critic", 12)] {
        let row = part(&page, &format!("Machine of {key}</bdi>"));
        assert!(
            row.contains(&format!("{free} of 900 GB disk free")),
            "{row}"
        );
        assert!(row.contains("<code>--machine NAME</code>"), "{row}");
        assert!(row.contains("<bdi>work</bdi>"), "{row}");
    }
    assert!(!page.contains("td-mux://") && !page.contains("ssh -t"));

    // The owner's label names a machine, and one label for both keys makes
    // them one row.
    for (n, role, name) in [(1, "builder", "box"), (2, "reviewer", "critic")] {
        f.run(&["add-key", "repo", role, name, &keys::key(n), "lab"]);
    }
    let said = told(&f);
    assert_eq!(said.matches("machine lab label\n").count(), 1, "{said}");
    let page = devboxes(&site);
    let row = part(&page, "<bdi>lab</bdi>");
    assert!(row.contains("11 of 900 GB") && row.contains("12 of 900 GB"));
    assert_eq!(row.matches("ssh -t lab td-mux attach work").count(), 1);
    // A key that claims the label as its name does not join them.
    assert!(agent(&f, "alpha", &report("machine lab\n", 13)));
    assert_eq!(told(&f).matches("machine lab ").count(), 2);
    let page = devboxes(&site);
    let rows: Vec<_> = page.split("<h2><bdi>lab</bdi></h2>").skip(1).collect();
    assert_eq!(rows.len(), 2, "{page}");
    let says = "<p>Another row has this name too. Here ";
    let who = ["it is the label that you", "a program gave it"];
    for (row, who) in rows.iter().zip(who) {
        assert!(row.starts_with(&format!("{says}{who}")), "{row}");
    }
    // Two keys of one name in two places, or a label that names none.
    f.run(&["add-key", "repo", "builder", "box", &keys::key(3), "den"]);
    f.run(&["add-key", "repo", "agent", "alpha", &keys::key(4), "me@den"]);
    assert!(agent(&f, "alpha", &report("", 13)));
    let said = told(&f);
    assert!(said.starts_with("machine - -\nkey builder box "), "{said}");
    assert!(
        said.contains("machine - -\nkey agent alpha online 0"),
        "{said}"
    );
    // Nor is another label then the only one.
    f.run(&["add-key", "repo", "agent", "alpha", &keys::key(5), "lab"]);
    assert!(
        told(&f).contains("machine - -\nkey agent alpha online 0"),
        "{said}"
    );

    // Started with one name, they are one row, each with its own figures.
    assert!(builder(&f, "box", &report("machine box2\n", 11)));
    assert!(reviewer(&f, &report("machine box2\n", 12)));
    let page = devboxes(&site);
    let row = part(&page, "<bdi>box2</bdi>");
    let at = |text: &str| {
        let at = row.find(text);
        assert!(at.is_some(), "{text}: {row}");
        at.unwrap()
    };
    let order = [
        "Builder <bdi>box</bdi>",
        "11 of 900 GB disk free",
        "ssh -t box2 td-mux attach work",
        "Reviewer <bdi>critic</bdi>",
        "12 of 900 GB disk free",
        "The same td-mux sessions of <bdi>alex</bdi> as above.",
    ];
    assert!(order.map(at).is_sorted(), "{row}");
    assert!(!row.contains("Agent"));
    // An agent that takes the name stands beside them under its own.
    let other = "machine box2\naccount eve\ndisk 1 2\nsessions 1\nsession trap detached\n";
    assert!(agent(&f, "alpha", other));
    let page = devboxes(&site);
    let row = part(&page, "<bdi>box2</bdi>");
    let (mine, eves) = row.split_once("Agent <bdi>alpha</bdi>").unwrap();
    assert!(mine.contains("11 of 900 GB") && mine.contains("12 of 900 GB"));
    assert!(!mine.contains("trap") && !mine.contains("eve"), "{mine}");
    assert!(eves.contains("An agent's key reports this machine."));
    assert!(eves.contains("1 of 2 GB disk free") && eves.contains("of <bdi>eve</bdi>"));
}

/// Sessions that two keys list are shown once, also below a key of the row
/// that lists none.
#[test]
#[ignore = "requires host Git"]
fn sessions_are_listed_once_below_a_key_without_any() {
    let f = known();
    let (_service, site) = site(&f);
    for (n, role, name) in [
        (1, "builder", "box"),
        (2, "reviewer", "critic"),
        (3, "agent", "alpha"),
    ] {
        f.run(&["add-key", "repo", role, name, &keys::key(n), "lab"]);
    }
    let report = "account alex\nsessions 1\nsession work detached\n";
    assert!(reviewer(&f, report) && agent(&f, "alpha", report));
    for silent in [None, Some("account alex\nsessions 0\n")] {
        assert!(silent.is_none_or(|text| builder(&f, "box", text)));
        let page = devboxes(&site);
        let row = part(&page, "<bdi>lab</bdi>");
        assert_eq!(row.matches("ssh -t lab td-mux attach work").count(), 1);
        let again = "The same td-mux sessions of <bdi>alex</bdi> as above.";
        assert_eq!(row.matches(again).count(), 1, "{row}");
    }
}

#[test]
#[ignore = "requires host Git"]
fn a_report_is_taken_only_from_its_key_and_whole() {
    let f = known();
    let good = "machine box2\nsessions 1\nsession work detached\n";
    // Another suite, nobody's name, and a length that is not the text's.
    assert!(!build(&f, "box", 0xab, good.len(), good));
    assert!(!builder(&f, "other", good));
    assert!(!build(&f, "box", 0xaa, good.len() + 1, good));
    assert!(!build(&f, "box", 0xaa, good.len() - 1, good));
    // An agent without a grant, and one whose grant is off.
    assert!(!agent(&f, "nobody", good));
    f.run(&["set-agent", "repo", "gone", "0", TOPIC, "trusted-sha1"]);
    f.run(&["set-agent", "repo", "gone", "1", TOPIC, "off"]);
    assert!(!agent(&f, "gone", good));
    for line in [
        "machine-report",
        "machine-report other.git",
        "machine-report td.git x",
    ] {
        for (role, name) in [("ssh", "alpha"), ("ssh-reviewer", "critic")] {
            assert!(!over(&f, role, name, line, good).status.success(), "{line}");
        }
    }
    // A reviewer's key does not read what agents read.
    let read = over(&f, "ssh-reviewer", "critic", "machines td.git", "");
    assert!(!read.status.success() && read.stdout.is_empty());
    let long = "x".repeat(17 << 10);
    for bad in [
        "machine <script>\n",
        "machine box2",
        "sessions 1\nsession \"><b> detached\n",
        "sessions 1\nsession a\x1b[2J detached\n",
        "sessions 2\nsession a detached\n",
        long.as_str(),
    ] {
        assert!(!builder(&f, "box", bad), "{bad:?}");
        assert!(!reviewer(&f, bad), "{bad:?}");
        assert!(!agent(&f, "alpha", bad), "{bad:?}");
    }
    let notes = |f: &Fixture| {
        let files = fs::read_dir(f.scratch.join("repo")).unwrap();
        let names = files.map(|e| e.unwrap().file_name().into_string().unwrap());
        names.filter(|n| n.starts_with("machine-")).count()
    };
    assert_eq!(notes(&f), 0);

    assert!(agent(&f, "alpha", good));
    assert!(told(&f).contains("key agent alpha online"));
    // Its last report goes with its grant.
    f.run(&["set-agent", "repo", "beta", "0", TOPIC, "trusted-sha1"]);
    f.run(&["set-agent", "repo", "alpha", "1", TOPIC, "off"]);
    let said = f.run(&["machines", "repo"]);
    assert!(!said.contains("alpha"), "{said}");
    assert_eq!(notes(&f), 1);
}

/// A note that was torn or changed by hand is as none.
#[test]
#[ignore = "requires host Git"]
fn a_broken_note_hides_no_machine() {
    let f = known();
    assert!(builder(&f, "box", "machine box2\n"));
    let note = f.scratch.join("repo/machine-builder-box");
    let agents = f.scratch.join("repo/machine-agent-alpha");
    for torn in [
        &b"machine <b>\n"[..],
        b"machine box2",
        b"\xff\n",
        b"\0\0",
        b"",
    ] {
        fs::write(&note, torn).unwrap();
        fs::write(&agents, torn).unwrap();
        assert_eq!(
            told(&f),
            "machine - -\nkey builder box away - 0\nmachine - -\nkey reviewer critic online 0",
            "{torn:?}"
        );
    }
}

/// The command for a machine with neither worker nor reviewer.
#[test]
#[ignore = "requires host Git"]
fn an_agent_sends_the_report_of_its_own_machine() {
    let f = known();
    let report = |words: &[&str]| {
        let mut cmd = f.command(&[&["machine", "report"], words].concat());
        cmd.env("HOME", f.scratch.path()).output().unwrap()
    };
    for bad in [
        &["--machine"][..],
        &["--machine", "a b"],
        &["--machine", "-a"],
        &[".", "."],
    ] {
        assert!(!report(bad).status.success(), "{bad:?}");
    }
    let out = report(&["--machine", "desk"]);
    assert!(out.status.success(), "{out:?}");
    let text = String::from_utf8(out.stdout).unwrap();
    assert!(
        text.starts_with("machine desk\n") && text.contains("\ndisk "),
        "{text}"
    );
    assert!(agent(&f, "alpha", &text));
    let said = told(&f);
    assert!(
        said.contains("machine desk --machine\nkey agent alpha online 0\nreport "),
        "{said}"
    );
    assert!(report(&[]).status.success());
}

/// The program `worker serve`, its td-mux standing for a real one, with a
/// forge that takes reports and one from before them.
#[test]
#[ignore = "requires host Git"]
fn a_worker_reports_and_works_on_where_it_cannot() {
    for old in [false, true] {
        let (f, _guard) = ready::enrolled();
        let bin = f.scratch.join("old");
        // An older forge refuses the magic it does not know.
        let script = format!(
            "#!/bin/sh\nIFS= read -r magic || exit 1\n\
             if [ \"$magic\" = 'td-forge state 1' ]; then echo >> {0}.asked; exit 1; fi\n\
             {{ printf '%s\\n' \"$magic\"; exec cat; }} | {SERVER} \"$@\"\n",
            bin.display()
        );
        executable(&bin, &script);
        if old {
            let profile = f.scratch.join(".td-forge-worker/enabled");
            let text = fs::read_to_string(&profile).unwrap();
            let to = format!("\n--connect\n{}\n", bin.display());
            let text = text.replace(&format!("\n--connect\n{SERVER}\n"), &to);
            assert!(text.contains(&to));
            fs::write(&profile, text).unwrap();
        }
        let mut cmd = ready::simulated_worker(&f);
        executable(
            &f.scratch.join("worker-bin/td-mux"),
            "#!/bin/sh\n[ \"$*\" = list ] && printf 'work\\tdetached\\n'\n",
        );
        let log = f.scratch.join("log");
        cmd.args(["--machine", "box2"]);
        cmd.stderr(fs::File::create(&log).unwrap());
        let worker = schedule::Service(cmd.spawn().unwrap());
        let note = f.scratch.join("repo/machine-builder-laptop");
        let said = || fs::read_to_string(&log).unwrap();
        if old {
            wait_for(|| said().contains("the forge does not take the report"));
            assert!(f.scratch.join("old.asked").exists() && !note.exists());
        } else {
            wait_for(|| note.exists());
            let text = fs::read_to_string(&note).unwrap();
            assert!(text.starts_with("machine box2\n"), "{text}");
            assert!(
                text.ends_with("\nsessions 1\nsession work detached\n"),
                "{text}"
            );
            // By `simulated_worker`'s `stat`.
            assert!(text.contains("\ndisk 64 64\n"), "{text}");
        }
        // Its slot is there for work in both cases.
        wait_for(|| f.run(&["builder-status", "repo"]) == "laptop 1 0\n");
        assert_eq!(
            said().matches("the report of this machine").count(),
            usize::from(old)
        );
        assert!(ready::managed(&f, "disable").status().unwrap().success());
        ready::expect_off(worker);
    }
}

/// Makes `text` the program at `path`. A child writes it: one open for writing
/// here is copied into each child that another test is starting, and until that
/// child runs its own program Linux refuses to run this one (ETXTBSY).
pub(super) fn executable(path: &Path, text: &str) {
    let written = Command::new("/bin/sh")
        .args(["-c", "printf %s \"$2\" > \"$1\" && chmod 755 \"$1\"", "sh"])
        .arg(path)
        .arg(text)
        .status()
        .unwrap();
    assert!(written.success());
}

/// The page is only for the owner, and says that the console is not set up.
#[test]
#[ignore = "requires host Git"]
fn the_page_is_the_owner_s_and_says_what_is_not_set_up() {
    let (f, _) = start("sha1", "candidate");
    let (_service, site) = site(&f);
    let page = devboxes(&site);
    assert!(
        page.contains("No check worker or reviewer is enrolled"),
        "{page}"
    );
    assert!(page.contains("It is not set up."), "{page}");
    assert!(!page.contains("<script"), "{page}");
    let asked = review::response(review::request(&f, "devboxes").output().unwrap(), 400);
    assert!(!asked.contains("Devboxes"), "{asked}");
}

/// A reviewer that takes no work says so on the page, for as long as that is
/// news. Another key cannot say it.
#[test]
#[ignore = "requires host Git"]
fn a_reviewer_that_paused_needs_the_owner() {
    let f = known();
    let (_service, site) = site(&f);
    let text = "machine box2\nreviews paused\nsessions 0\n";
    assert!(reviewer(&f, text) && builder(&f, "box", text));
    let said = told(&f);
    assert_eq!(said.matches("needs-you").count(), 1, "{said}");
    assert!(
        said.contains("key reviewer critic online 0\nneeds-you\n"),
        "{said}"
    );
    let page = devboxes(&site);
    assert_eq!(page.matches("Needs you").count(), 1, "{page}");
    assert!(page.contains("badge needs\">Needs you"), "{page}");
    assert!(page.contains("td-forge reviewer enable"), "{page}");
    age(&f, "reviewer-critic", 300);
    assert!(!told(&f).contains("needs-you"));
    assert!(!devboxes(&site).contains("Needs you"));
    assert!(reviewer(&f, "machine box2\nsessions 0\n"));
    assert!(!devboxes(&site).contains("Needs you"));
}
