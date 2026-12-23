//! `exec-as` — run one named program as another user, with no shell anywhere.
//!
//! td-svc has no `user=` field. Its unprivileged units use `exec-primary` or
//! `exec-service-as`, sharing the literal `exec-as` grammar, and so do the
//! root-run boot-health probes. There is no shell between the caller and the
//! program unless the caller names one: the words the unit writes are the
//! words the program receives.
//!
//! Resolve the account, refuse a locked one, build the session, and hand it to
//! `session::enter`, which is the crate's ONE credential switch and carries the
//! `/proc/self/status` readback with it. So this adds no syscall and no second
//! way to become somebody — `main.rs`'s confinement test asserts
//! `session::enter` stays the only caller of `creds::apply`, and this file is a
//! caller of `enter`, not of `apply`.

use crate::creds::Credentials;
use crate::db;
use crate::login;
use crate::session::{self, Env, Session};
use crate::workload_accounts::{self, Kind, Ledger, BROWSER_KEY_GID, RENDER_GID};

/// What an `exec-as` argv asked for.
#[derive(Debug, PartialEq, Eq)]
pub struct Options {
    pub user: String,
    /// Absolute path to exec. No `PATH` search happens, as in `login`.
    pub program: String,
    pub args: Vec<String>,
}

/// `exec-as USER -- PROGRAM [ARG…]`.
///
/// The `--` is REQUIRED rather than optional, and that is the whole of the
/// parser. This form has no options at all, so a separator that must be there
/// removes the only ambiguity available — whether a leading-dash word after the
/// user is an option for `exec-as` or the first argument of the program. It is
/// also what keeps this parser from growing: an option added later cannot be
/// confused with an argument that already works.
pub fn parse(args: &[String]) -> Result<Options, String> {
    let Some(user) = args.first() else {
        return Err("no user named".into());
    };
    if user.starts_with('-') {
        // `exec-as` has no options, so a leading dash is a mistyped invocation
        // rather than a user named `-l`. Refusing beats resolving an account
        // nobody meant.
        return Err(format!(
            "{user:?} is not a user name; exec-as takes no options"
        ));
    }
    match args.get(1).map(String::as_str) {
        Some("--") => {}
        Some(other) => return Err(format!("expected `--` after the user name, got {other:?}")),
        None => return Err("expected `--` after the user name".into()),
    }
    let Some(program) = args.get(2) else {
        return Err("no program named after `--`".into());
    };
    if !program.starts_with('/') {
        return Err(format!("{program:?} is not an absolute path"));
    }
    if program.ends_with('/') {
        // Its basename is `""`, and every program these units start dispatches
        // ON argv[0]. The exec fails anyway; this says why.
        return Err(format!(
            "{program:?} ends in a slash, so it names no program"
        ));
    }
    Ok(Options {
        user: user.clone(),
        program: program.clone(),
        args: args.get(3..).unwrap_or(&[]).to_vec(),
    })
}

/// Build the session `run` will enter. Pure — every input is passed in — so the
/// four decisions this front end makes are assertable without an `exec`: the
/// environment mode, what `SHELL` names, `argv[0]`, and the working directory.
/// `run` is then only the database lookups and the switch.
fn session_for(
    account: &db::Account,
    groups: &[u32],
    opts: Options,
    inherited: &[(String, String)],
) -> Session {
    // `SHELL` is the ACCOUNT's shell, not the program: a daemon is no
    // interpreter, and `SHELL=/bin/td-busd` would re-exec the daemon for
    // anything that spawns $SHELL.
    let env = session::environment(account, Env::Service, inherited);
    Session {
        creds: Credentials::new(account.uid, account.gid, groups),
        // Plain basename: a leading `-` is what makes a shell source a login
        // profile, and this is a service.
        arg0: crate::basename(&opts.program).to_string(),
        program: opts.program,
        args: opts.args,
        env,
        // `/`, not the caller's. A daemon holding the supervisor's directory
        // pins that mount for as long as it runs.
        cwd: session::ROOTDIR.to_string(),
        service: false,
    }
}

fn desktop_grant(session: &mut Session) -> Result<(), &'static str> {
    // The fixed wrapper validates the generation, handle and program before exec.
    if session.program == "/bin/td-authd"
        && matches!(session.args.as_slice(), [verb, owner, _, _, tail @ ..]
            if verb == "terminal-exec" && owner == "1000" && tail.len() <= 2)
    {
        session.creds.grant_desktop_render()?;
    }
    Ok(())
}

pub fn run(args: &[String]) -> Result<u8, String> {
    let opts = parse(args).map_err(|e| format!("{e}\nusage: exec-as USER -- PROGRAM [ARG…]"))?;
    // FORCED, as `login -f` is. What needs root is a switch that CHANGES
    // something, and `creds::may_switch` refuses that over all four uid
    // columns; `creds::apply` returns early when the credentials already
    // match, so an account naming itself just runs the program as itself, and
    // root targeting root stops at root's lock. td-login/THREAT-MODEL.md#authentication-policy.
    let account = login::authorize(&opts.user, true)?;
    let groups = db::supplementary(&opts.user)?;
    let mut session = session_for(&account, &groups, opts, &session::inherited());
    if let Err(message) = desktop_grant(&mut session) {
        crate::emit_err(message);
        return Ok(1);
    }
    session::enter(&session)
}

// The compositor and the post-admission browser wrappers have separate
// grants. Neither a probe nor an arbitrary command as either user qualifies.
fn service_groups(
    opts: &Options,
    account: &db::Account,
    load: impl FnOnce() -> Result<Ledger, String>,
) -> Result<&'static [u32], String> {
    if opts.program == "/bin/td-compositor" {
        return Ok(
            if opts.user == "tdc1000"
                && account.name == opts.user
                && (account.uid, account.gid) == (993, 993)
                && matches!(opts.args.as_slice(), [verb, flag, card, rest @ ..]
                if verb == "run" && flag == "--card" && card == "/run/td-seat-card"
                    && rest.as_chunks::<2>().0.iter().any(|pair| pair == &["--terminal-authority", "stdin"]))
            {
                &[RENDER_GID]
            } else {
                &[]
            },
        );
    }
    let [verb, uid, owner, app, probe, separator, ..] = opts.args.as_slice() else {
        return Ok(&[]);
    };
    Ok(
        if opts.program == "/bin/td-authd"
            && verb == "application-exec"
            && account.uid == account.gid
            && workload_accounts::application_account_uid(&opts.user) == Some(account.uid)
            && opts
                .user
                .strip_prefix(workload_accounts::APPLICATION_ACCOUNT_PREFIX)
                == Some(uid.as_str())
            && owner == "1000"
            && workload_accounts::browser_keys(app, account.uid)
            && (probe == "direct"
                || (app == "firefox" && workload_accounts::valid_render_probe(probe.as_bytes())))
            && separator == "--"
            && load()?.name(Kind::Application, account.uid) == Some(app.as_str())
        {
            if app == "web" || probe != "direct" {
                &[BROWSER_KEY_GID, RENDER_GID]
            } else {
                &[BROWSER_KEY_GID]
            }
        } else {
            &[]
        },
    )
}

/// The service-only sibling of `run`.
///
/// The argv grammar and credential switch are shared. Service authorization
/// and the service render grants are specific to this path.
pub fn run_service(args: &[String]) -> Result<u8, String> {
    let opts =
        parse(args).map_err(|e| format!("{e}\nusage: exec-service-as USER -- PROGRAM [ARG…]"))?;
    let account = login::authorize_service(&opts.user)?;
    let groups = db::supplementary(&opts.user)?;
    let groups = if groups.is_empty() {
        service_groups(&opts, &account, workload_accounts::load)?
    } else {
        groups.as_slice()
    };
    let mut session = session_for(&account, groups, opts, &session::inherited());
    session.service = true;
    session::enter(&session)
}

#[cfg(test)]
mod tests {
    #![allow(clippy::unwrap_used, clippy::indexing_slicing)]
    use super::*;

    fn argv(xs: &[&str]) -> Vec<String> {
        xs.iter().map(|s| (*s).to_string()).collect()
    }

    #[test]
    fn desktop_grant_preserves_memberships_for_terminal_and_direct_editor() {
        let human = account();
        let command = |account: &db::Account, program: &str, args: &[&str]| {
            let opts = Options {
                user: account.name.clone(),
                program: program.into(),
                args: argv(args),
            };
            let mut session = session_for(account, &[10], opts, &[]);
            desktop_grant(&mut session).unwrap();
            session.creds
        };
        let wrapper = "/bin/td-authd";
        let generation = "abcdabcdabcdabcdabcdabcdabcdabcd";
        let terminal = ["terminal-exec", "1000", generation, "1"];
        let editor = ["terminal-exec", "1000", generation, "2", "editor"];
        let software = [
            "terminal-exec",
            "1000",
            generation,
            "3",
            "software",
            "firefox",
        ];
        let desktop = Credentials::new(1000, 1000, &[10, 983]);
        for args in [terminal.as_slice(), editor.as_slice(), software.as_slice()] {
            assert_eq!(command(&human, wrapper, args), desktop);
        }
        let ordinary = Credentials::new(1000, 1000, &[10]);
        assert_eq!(command(&human, "/bin/td-term", &terminal), ordinary);
        for args in [
            &["notebook-ui", "1000"][..],
            &["terminal-exec", "1000"],
            &["terminal-exec", "1001", generation, "1"],
            &[
                "terminal-exec",
                "1000",
                generation,
                "1",
                "software",
                "mail",
                "extra",
            ],
            &["application-exec", "1000", generation, "1"],
        ] {
            assert_eq!(command(&human, wrapper, args), ordinary);
        }
        for (uid, gid) in [(1000, 1001), (1001, 1000), (1001, 1001)] {
            let other = db::Account {
                uid,
                gid,
                ..account()
            };
            assert_eq!(
                command(&other, wrapper, &terminal),
                Credentials::new(uid, gid, &[10])
            );
        }
    }

    #[test]
    fn only_the_paired_compositor_service_gets_its_render_grant() {
        let mut service = account();
        service.name = "tdc1000".into();
        service.uid = 993;
        service.gid = 993;
        let mut opts = parse(&argv(&[
            "tdc1000",
            "--",
            "/bin/td-compositor",
            "run",
            "--card",
            "/run/td-seat-card",
            "--framebuffer",
            "/dev/fb0",
            "--input",
            "/dev/input",
            "--socket",
            "/run/td-compositor/1000/wayland-0",
            "--portal-socket",
            "/run/td-compositor/1000/td-portal-wayland-0",
            "--control-socket",
            "/run/td-compositor/1000/td-control",
            "--terminal-authority",
            "stdin",
        ]))
        .unwrap();
        let grant = |o: &Options, a: &db::Account| {
            service_groups(o, a, || Err("unexpected ledger lookup".into())).unwrap()
        };
        assert_eq!(grant(&opts, &service), [983]);
        for i in [0, 1, 2, 13, 14] {
            let saved = std::mem::replace(&mut opts.args[i], "other".into());
            assert!(grant(&opts, &service).is_empty());
            opts.args[i] = saved;
        }
        let flag = opts.args.remove(3);
        assert!(grant(&opts, &service).is_empty());
        opts.args.insert(3, flag);
        for (uid, gid) in [(993, 992), (992, 993), (1000, 1000)] {
            service.uid = uid;
            service.gid = gid;
            assert!(grant(&opts, &service).is_empty());
        }
        service.uid = 993;
        service.gid = 993;
        service.name = "other".into();
        assert!(grant(&opts, &service).is_empty());
        service.name = "tdc1000".into();
        opts.program = "/bin/td-ctl".into();
        assert!(grant(&opts, &service).is_empty());
    }

    #[test]
    fn only_the_web_ledger_account_gets_direct_render_access() {
        let mut account = account();
        account.uid = 65540;
        account.gid = 65540;
        let web = || Ledger::parse("td-accounts-v1\napplication\tweb\t65540\n");
        let direct = |name, mode| {
            parse(&argv(&[
                "tda65540",
                "--",
                "/bin/td-authd",
                "application-exec",
                "65540",
                "1000",
                name,
                mode,
                "--",
            ]))
            .unwrap()
        };
        let opts = direct("web", "direct");
        assert_eq!(service_groups(&opts, &account, web).unwrap(), [978, 983]);
        assert!(service_groups(&opts, &account, || Ledger::parse(
            "td-accounts-v1\napplication\tmail\t65540\n"
        ))
        .unwrap()
        .is_empty());
        let probe = "a".repeat(176);
        assert!(service_groups(&direct("web", &probe), &account, web)
            .unwrap()
            .is_empty());
        for other in ["firefox", "mail", "news"] {
            assert!(service_groups(&direct(other, "direct"), &account, web)
                .unwrap()
                .is_empty());
        }
    }

    #[test]
    fn render_group_requires_the_literal_firefox_wrapper_and_its_own_uid() {
        let probe = "a".repeat(176);
        let args = argv(&[
            "tda65536",
            "--",
            "/bin/td-authd",
            "application-exec",
            "65536",
            "1000",
            "firefox",
            &probe,
            "--",
            "--literal",
        ]);
        let mut account = account();
        account.uid = 65536;
        account.gid = 65536;
        let firefox = || Ledger::parse("td-accounts-v1\napplication\tfirefox\t65536\n");
        let mail = || Ledger::parse("td-accounts-v1\napplication\tmail\t65536\n");
        let opts = parse(&args).unwrap();
        assert_eq!(
            service_groups(&opts, &account, firefox).unwrap(),
            [978, 983]
        );
        let mut direct = args.clone();
        direct[7] = "direct".into();
        assert_eq!(
            service_groups(&parse(&direct).unwrap(), &account, firefox).unwrap(),
            [978]
        );
        let mut bare = parse(&args).unwrap();
        let _ = bare.args.pop();
        assert_eq!(
            service_groups(&bare, &account, firefox).unwrap(),
            [978, 983]
        );
        account.gid = 983;
        assert!(service_groups(&opts, &account, firefox).unwrap().is_empty());
        account.gid = account.uid;
        assert!(service_groups(&opts, &account, mail).unwrap().is_empty());
        assert!(service_groups(&opts, &account, || Err("missing".into())).is_err());
        for (i, word) in [
            (0, "tda65537"),
            (2, "/bin/td-jail"),
            (3, "application-start"),
            (4, "065536"),
            (5, "1001"),
            (6, "mail"),
            (7, "bad"),
            (7, &"A".repeat(176)),
            (7, &"a".repeat(175)),
            (8, "-"),
        ] {
            let mut altered = args.clone();
            altered[i] = word.into();
            assert!(service_groups(&parse(&altered).unwrap(), &account, firefox)
                .unwrap()
                .is_empty());
        }
        let check = parse(&argv(&[
            "tda65536",
            "--",
            "/bin/td-jail",
            "--probe-firefox-gl",
        ]))
        .unwrap();
        assert!(
            service_groups(&check, &account, || Err("unexpected lookup".into()))
                .unwrap()
                .is_empty()
        );
    }

    /// The shared argv grammar for the service units of
    /// applications/architecture.md#supervision.
    /// The service-only account gate is tested by `authorize_service`.
    #[test]
    fn the_designs_own_unit_line_parses() {
        let o = parse(&argv(&["tdb1000", "--", "/bin/td-busd", "run-session"])).unwrap();
        assert_eq!(o.user, "tdb1000");
        assert_eq!(o.program, "/bin/td-busd");
        assert_eq!(o.args, argv(&["run-session"]));
    }

    /// A program with NO arguments is the ordinary case, not an edge one.
    #[test]
    fn a_bare_program_parses() {
        let o = parse(&argv(&["tester", "--", "/bin/true"])).unwrap();
        assert!(o.args.is_empty());
    }

    /// Everything after `--` belongs to the program, INCLUDING words that look
    /// like options for exec-as itself. This is the property the mandatory `--`
    /// exists to give, so it is asserted rather than assumed: without it, a
    /// daemon whose first argument is `-l` could not be spelled at all.
    #[test]
    fn the_programs_own_options_are_not_read_as_ours() {
        let o = parse(&argv(&["tester", "--", "/bin/td-busd", "-l", "--", "-c"])).unwrap();
        assert_eq!(o.args, argv(&["-l", "--", "-c"]));
    }

    fn account() -> db::Account {
        db::Account {
            name: "tester".into(),
            uid: 1000,
            gid: 1000,
            gecos: "Test User".into(),
            home: "/home/tester".into(),
            shell: "/bin/sh".into(),
        }
    }

    fn value<'a>(env: &'a [(String, String)], key: &str) -> Option<&'a str> {
        for (k, v) in env {
            if k == key {
                return Some(v.as_str());
            }
        }
        None
    }

    /// The four decisions this front end makes, pinned together because each
    /// is a silent failure rather than a loud one.
    #[test]
    fn the_session_a_daemon_gets() {
        let opts = parse(&argv(&["tester", "--", "/bin/td-busd", "run"])).unwrap();
        // A POPULATED caller environment, so "nothing survives" is a property
        // this test can observe rather than one an empty list would fake.
        let caller = vec![
            ("TERM".to_string(), "vt100".to_string()),
            ("XDG_RUNTIME_DIR".to_string(), "/run/user/0".to_string()),
            ("PATH".to_string(), "/tmp/evil".to_string()),
        ];
        let s = session_for(&account(), &[1000, 27], opts, &caller);

        // argv[0] is the plain basename: a dashed one would make a shell source
        // a login profile, and nothing here is a login.
        assert_eq!(s.arg0, "td-busd");
        assert_eq!(s.program, "/bin/td-busd");
        assert_eq!(s.args, argv(&["run"]));

        // SHELL is the account's, NOT the program: a daemon pointed at itself
        // re-execs the daemon for anything that spawns $SHELL.
        assert_eq!(value(&s.env, "SHELL"), Some("/bin/sh"));

        // NOTHING of the caller's environment reaches the daemon, so what it
        // sees is not a function of the boot path. `TERM` is the one this has
        // to state rather than assume: `Env::Fresh` alone would keep it, which
        // is right for a login session and wrong for a process with no
        // terminal — and it is exactly the sort of value that changes a
        // program's output between one boot and the next.
        assert_eq!(value(&s.env, "TERM"), None);
        assert_eq!(value(&s.env, "XDG_RUNTIME_DIR"), None);
        assert_eq!(value(&s.env, "PATH"), Some(session::PATH));
        assert_eq!(value(&s.env, "HOME"), Some("/home/tester"));
        assert_eq!(value(&s.env, "USER"), Some("tester"));
        assert_eq!(value(&s.env, "LOGNAME"), Some("tester"));
        // Exactly the five identity variables and nothing else.
        assert_eq!(s.env.len(), 5, "unexpected environment: {:?}", s.env);

        // `/`, not the caller's directory: the supervisor's cwd is the one
        // piece of its state that would otherwise reach the daemon.
        assert_eq!(s.cwd, session::ROOTDIR);
    }

    #[test]
    fn ambiguous_or_unknown_argv_is_refused() {
        assert!(parse(&argv(&[])).is_err(), "no user");
        assert!(parse(&argv(&["tester"])).is_err(), "no --");
        assert!(parse(&argv(&["tester", "--"])).is_err(), "no program");
        assert!(
            parse(&argv(&["tester", "/bin/true"])).is_err(),
            "the -- is required, so a missing one is refused rather than guessed"
        );
        assert!(
            parse(&argv(&["-l", "--", "/bin/true"])).is_err(),
            "exec-as has no options, so a leading dash is a mistake"
        );
        assert!(
            parse(&argv(&["tester", "--", "td-busd"])).is_err(),
            "no PATH search, so a relative program is refused rather than resolved"
        );
        assert!(
            parse(&argv(&["tester", "--", "/bin/td-busd/"])).is_err(),
            "a trailing slash leaves an empty basename, so argv[0] would be empty \
             — and every program these units start dispatches on argv[0]"
        );
    }
}
