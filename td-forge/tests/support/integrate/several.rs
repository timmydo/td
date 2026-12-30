//! "Land all when ready", and the same by name.
use super::*;
use crate::inbox::integrate::review::{get, request, sessions, HOST};
use sessions::{issues, visit};

const LATE: &str = "refs/heads/work/late";
const SHUT: &str = "refs/heads/work/shut";
const STOOD: &str = "refs/heads/work/stood";
const LONE: &str = "refs/heads/draft/lone";

/// One PR on another, whose own last push is the newer one, and one apart.
fn pile() -> Pile {
    let pile = Pile::two("branch");
    pile.start(TOP, &pile.base);
    pile.push(TOP, "a/top.rs", "top\n");
    pile.amend(LOWER, "a/lower.rs", "again\n");
    pile.prepare();
    pile
}

fn alone(pile: &Pile, topic: &str) {
    let file = format!("a/{}.rs", topic.rsplit('/').next().unwrap());
    pile.start(topic, &pile.base);
    pile.push(topic, &file, "alone\n");
}

/// The branches with an approval, by name.
fn approved(pile: &Pile) -> Vec<String> {
    let mut topics: Vec<_> = approvals(pile)
        .into_iter()
        .map(|[topic, ..]| topic)
        .collect();
    topics.sort_unstable();
    topics
}

/// Post the form of the whole list and read what came of it.
fn send(site: &issues::Site, form: &str) -> (String, String) {
    let answer = site.post(form, 303);
    let (_, to) = answer.split_once("\r\nLocation: /?").unwrap();
    let to = to.split_once("\r\n").unwrap().0.to_owned();
    (site.get(&to, 200), to)
}

/// What the page says of one branch.
fn of(page: &str, topic: &str) -> String {
    let row = row(page, topic);
    visible(&format!("<main>{}", row.split_once('>').unwrap().1))
}

#[test]
#[ignore = "requires host Git"]
fn one_click_approves_every_pr_the_queue_showed() {
    let pile = pile();
    let f = &pile.f;
    for topic in [SHUT, STOOD, LONE] {
        alone(&pile, topic);
    }
    pile.prepare();
    done(f, &form(&pile.page(SHUT), "deferred"));
    stands(&pile, STOOD);
    let (_service, site) = issues::site(f);
    let queue = site.get("", 200);
    assert!(queue.contains(">Land all when ready (3)<"), "{queue}");
    let all = form(&queue, "stand-all");
    // The lower PR comes before the one on it, though it was pushed later.
    let shown = [TOP, LOWER, UPPER].map(|t| format!("{}.{}", pile.ticket(t), pile.result(t)));
    assert_eq!(all, format!("stand-all={}", shown.join(".")));

    // One is pushed again after the page was drawn, and one is new.
    pile.amend(TOP, "a/top.rs", "newer\n");
    alone(&pile, LATE);
    pile.prepare();
    let (page, to) = send(&site, &all);
    let says = visible(&page);
    assert!(says.contains("3 of 3 approved"), "{says}");
    let newer = "It was pushed again since the queue showed it, and that is covered too.";
    for topic in [TOP, LOWER, UPPER] {
        let says = of(&page, topic);
        assert!(says.contains("Approved to land when ready."), "{says}");
        assert_eq!(says.contains(newer), topic == TOP, "{says}");
    }
    assert!(!page.contains("work/late"), "{page}");
    assert_eq!(approved(&pile), [LOWER, STOOD, TOP, UPPER]);
    assert!(f.run(&["standing-approvals", "repo"]).contains(" alex "));
    // One alone has its own button only.
    let queue = site.get("", 200);
    assert!(!queue.contains("stand-all"), "{queue}");
    assert_eq!(queue.matches("name=\"stand\"").count(), 1);

    // The same click again changes nothing, and each can be withdrawn.
    let (again, _) = send(&site, &all);
    assert!(of(&again, UPPER).contains("It was approved to land when ready before."));
    let cancel = form(row(&page, UPPER), "cancel");
    visit(&site.fd, "", &site.token, &cancel, HOST, 303);
    assert_eq!(approved(&pile), [LOWER, STOOD, TOP]);
    let page = site.get(&to, 200);
    let says = of(&page, UPPER);
    assert!(says.contains("That approval has ended since."), "{says}");
    assert!(!row(&page, UPPER).contains("<button"), "{page}");
}

#[test]
#[ignore = "requires host Git"]
fn one_that_takes_no_approval_stops_no_other() {
    let pile = pile();
    let f = &pile.f;
    alone(&pile, SHUT);
    alone(&pile, LATE);
    pile.prepare();
    let (_service, site) = issues::site(f);
    let all = form(&site.get("", 200), "stand-all");
    let unknown = "1".repeat(64);
    let all = format!("{all}.{unknown}.{}", pile.base);
    done(f, &form(&pile.page(SHUT), "deferred"));
    pile.land(TOP);
    ssh::git_ssh(f, &["push", "-q", "host:td.git", &format!(":{LATE}")], true);
    let (page, _) = send(&site, &all);
    let says = visible(&page);
    assert!(says.contains("2 of 6 approved"), "{says}");
    for (topic, why) in [
        (TOP, "branch has landed"),
        (SHUT, "closed until its next push"),
        (LATE, "was deleted or replaced"),
        (LOWER, "Approved to land when ready."),
        (UPPER, "Approved to land when ready."),
    ] {
        let says = of(&page, topic);
        assert!(says.contains(why), "{says}");
        let cancels = matches!(topic, LOWER | UPPER);
        assert_eq!(row(&page, topic).contains("name=\"cancel\""), cancels);
    }
    let gone = "Not approved: the forge no longer has it as the queue showed it.";
    assert!(page.contains(&unknown) && page.contains(gone), "{page}");
    assert_eq!(approved(&pile), [LOWER, UPPER]);
}

/// The click is answered while the gateway still waits, says of each PR that
/// the store had no room, and the next click does the rest.
#[test]
#[ignore = "requires host Git"]
fn a_store_without_room_is_waited_for_once_a_click() {
    let pile = pile();
    let gate = stalled::Gate::new(&pile.f);
    let (_service, site) = issues::site_over(&pile.f, gate.run.path());
    let all = form(&site.get("", 200), "stand-all");
    gate.always(stalled::Says::Room);
    let html = stalled::all_at_once(&site, 303, &[&all]).remove(0);
    assert_eq!(gate.refused(), 1);
    let (_, to) = html.split_once("\r\nLocation: /?").unwrap();
    let page = site.get(to.split_once("\r\n").unwrap().0, 200);
    for topic in [TOP, LOWER, UPPER] {
        let says = of(&page, topic);
        let why = "Not approved yet: the forge's store has no room now.";
        assert!(says.contains(why), "{says}");
    }
    assert!(page.contains(">Try the others again (3)<"), "{page}");
    assert_eq!(approved(&pile), [""; 0]);
    // The command waits for the first only, too.
    gate.always(stalled::Says::Room);
    let mut cmd = pile.f.command(&["land-when-ready", "repo", "--all"]);
    let out = cmd.env("TD_FORGE_RUN", gate.run.path()).output().unwrap();
    let said = String::from_utf8(out.stdout).unwrap();
    assert!(!out.status.success());
    assert_eq!(gate.refused(), 1);
    let why = "the forge's store has no room now";
    let not = format!("not approved: {why}, and nothing was changed by this");
    assert_eq!(said.matches(&not).count(), 1, "{said}");
    let not = format!("not tried: {why}\n");
    assert_eq!(said.matches(&not).count(), 2, "{said}");
    gate.next(&[]);
    let (page, _) = send(&site, &form(&page, "stand-all"));
    assert!(visible(&page).contains("3 of 3 approved"), "{page}");
}

#[test]
#[ignore = "requires host Git"]
fn only_the_paired_owner_s_own_form_is_taken() {
    let pile = pile();
    let f = &pile.f;
    let (_service, site) = issues::site(f);
    // A page that nobody is signed in to has no button.
    assert!(!view(f, "").contains("stand-all"));
    let all = form(&site.get("", 200), "stand-all");
    let value = all.strip_prefix("stand-all=").unwrap();
    let (ticket, _) = value.split_once('.').unwrap();
    for bad in [
        "stand-all=".to_owned(),
        format!("stand-all={ticket}"),
        format!("{all}.{ticket}"),
        format!("{all}&on=queue"),
        format!("stand-all={}", value.replace(ticket, "x")),
    ] {
        site.post(&bad, 400);
    }
    // The other path takes only its own forms.
    visit(&site.fd, "", &site.token, &all, HOST, 400);
    let head = |cookie: &str, origin: &str| {
        format!("CONTENT_LENGTH\0{}\0SCGI\x001\0REQUEST_METHOD\0POST\0PATH_INFO\0/issue\0QUERY_STRING\0\0HTTPS\0on\0HTTP_HOST\0{HOST}\0HTTP_COOKIE\0{cookie}\0CONTENT_TYPE\0application/x-www-form-urlencoded\0HTTP_ORIGIN\0https://{origin}\0HTTP_SEC_FETCH_SITE\0same-origin\0", all.len())
    };
    for (cookie, origin, status) in [
        ("", HOST, "401"),
        (&*site.token, "elsewhere.example.test", "403"),
    ] {
        let head = head(cookie, origin);
        let text = sessions::exchange(&site.fd, &head, all.as_bytes());
        assert!(text.starts_with(&format!("Status: {status} ")), "{text}");
    }
    assert_eq!(approved(&pile), [""; 0]);

    // A list that is gone says where to look, and a wrong name none.
    let gone = site.get(&format!("approved={}", "2".repeat(64)), 200);
    assert!(gone.contains("no longer kept"), "{gone}");
    site.get("approved=../x", 400);

    // What was left when the time was over has a button of its own.
    let list = [("later", TOP), ("failed", UPPER), ("landed", LOWER)]
        .map(|(came, t)| format!("{came} {} {}\n", pile.ticket(t), pile.result(t)));
    let id = "3".repeat(64);
    fs::write(f.scratch.join(format!("repo/approved-{id}")), list.concat()).unwrap();
    let page = site.get(&format!("approved={id}"), 200);
    assert!(visible(&page).contains("0 of 3 approved"), "{page}");
    assert!(page.contains(">Try the others again (2)<"), "{page}");
    assert!(of(&page, TOP).contains("too many for one answer"));
    let (page, _) = send(&site, &form(&page, "stand-all"));
    assert!(visible(&page).contains("2 of 2 approved"), "{page}");
    assert_eq!(approved(&pile), [TOP, UPPER]);
}

#[test]
#[ignore = "requires host Git"]
fn several_names_or_all_are_approved_with_one_command() {
    let pile = pile();
    let f = &pile.f;
    alone(&pile, SHUT);
    pile.prepare();
    done(f, &form(&pile.page(SHUT), "deferred"));
    let run = |names: &[&str]| {
        let mut args = vec!["land-when-ready", "repo"];
        args.extend(names);
        let out = f.command(&args).output().unwrap();
        let [said, err] = [out.stdout, out.stderr].map(|b| String::from_utf8(b).unwrap());
        (out.status.success(), said, err)
    };
    for bad in [
        &["--all", "work/top"][..],
        &["work/top", "--all"],
        &["work/top", "a:x"],
        &["work/top", ""],
    ] {
        let (ok, said, _) = run(bad);
        assert!(!ok && said.is_empty(), "{bad:?} {said}");
    }
    // No agent has the command.
    for request in ["land-when-ready --all", "land-when-ready td.git --all"] {
        let mut ask = f.command(&["ssh", "repo", "td.git", "alpha"]);
        let out = ask.env("SSH_ORIGINAL_COMMAND", request).output().unwrap();
        assert!(!out.status.success() && out.stdout.is_empty(), "{request}");
    }
    assert_eq!(approved(&pile), [""; 0]);

    let [lower, upper, top] = [LOWER, UPPER, TOP].map(|t| pile.tip(t));
    let digits = |tip: &str| tip.get(..12).unwrap().to_owned();
    let [lower, upper] = [&lower, &upper].map(|t| digits(t));
    let named = format!("work/lower:{lower}");
    let stale = format!("work/top:{upper}");
    let (ok, said, err) = run(&["work/upper", "work/none", &stale, &named, "work/upper"]);
    assert!(!ok);
    assert_eq!(err, "td-forge: not all were approved\n");
    let done = "approved to land when ready";
    assert_eq!(
        said,
        format!(
            "work/none: not approved: branch not found\n\
             {stale}: not approved: it was pushed again, its newest push is {top}\n\
             work/lower: {done}, {lower}\nwork/upper: {done}, {upper}\n"
        )
    );
    assert_eq!(approved(&pile), [LOWER, UPPER]);

    // The list is what is left, shown before anything is approved.
    let top = digits(&top);
    let (ok, said, _) = run(&["--all"]);
    assert!(ok);
    assert_eq!(
        said,
        format!("work/top: to approve, {top}\nwork/top: {done}, {top}\n")
    );
    assert_eq!(approved(&pile), [LOWER, TOP, UPPER]);
    assert_eq!(run(&["--all"]).1, "no PR needs an approval\n");
    let (ok, said, _) = run(&["work/top", "work/lower"]);
    assert!(ok);
    let before = "was approved before";
    assert_eq!(
        said,
        format!("work/top: {before}, {top}\nwork/lower: {before}, {lower}\n")
    );
}

#[test]
#[ignore = "requires host Git"]
fn another_branch_of_the_same_name_is_none_of_the_click_s() {
    let pile = pile();
    let f = &pile.f;
    let (_service, site) = issues::site(f);
    let (_, to) = send(&site, &form(&site.get("", 200), "stand-all"));
    pile.land(TOP);
    pile.start(TOP, &pile.main());
    pile.push(TOP, "a/anew.rs", "anew\n");
    pile.prepare();
    stands(&pile, TOP);
    assert_eq!(approved(&pile), [LOWER, TOP, UPPER]);
    let page = site.get(&to, 200);
    let says = of(&page, TOP);
    assert!(says.contains("That approval has ended since."), "{says}");
    assert!(!says.contains("pushed again"), "{says}");
    assert!(!row(&page, TOP).contains("name=\"cancel\""), "{page}");
    assert!(row(&page, LOWER).contains("name=\"cancel\""), "{page}");
    // Nobody is signed in to the other page, which could not take its forms.
    get(&mut request(f, &to), 400);
}

/// Main moved and nothing is prepared on it yet.
#[test]
#[ignore = "requires host Git"]
fn a_stack_keeps_its_order_while_it_waits_to_be_prepared() {
    let pile = pile();
    let (_service, site) = issues::site(&pile.f);
    pile.land(TOP);
    let all = form(&site.get("", 200), "stand-all");
    let shown = [LOWER, UPPER].map(|t| format!("{}.{}", pile.ticket(t), pile.result(t)));
    assert_eq!(all, format!("stand-all={}", shown.join(".")));
    let said = pile.f.run(&["land-when-ready", "repo", "--all"]);
    let names: Vec<_> = said.lines().map(|l| l.split(':').next().unwrap()).collect();
    let [lower, upper] = ["work/lower", "work/upper"];
    assert_eq!(names, [lower, upper, lower, upper]);
}
