//! `native-login-system` (td-secret/DESIGN.md, "Login system guest"): the
//! TPM-free full-system login guest. The test-only system image boots
//! once per phase under td-vmm on one disposable volume whose files are
//! guest root's, its ACPI offering suspend to RAM, its one ignored test
//! asking for the display checks below over ttyS0, the guest approving
//! each login disclosure with Enter once the host has seen it, and the
//! host cuts the power of the phase that asks for a cut.

use super::super::guest_screens::{Check, GuestScreens, Holds, Screen, Wake, RESUMED};
use super::*;

/// The lock surface's and the attention screen's rows for each cause the
/// guest shows (td-login/TOKEN-LOGIN.md, "The login record").
const RECORD: &[&str] = &["LOGIN KEY STATE UNAVAILABLE:", "RECORD DAMAGED"];
const UNREADABLE: &[&str] = &["LOGIN KEY STATE UNAVAILABLE:", "STATE COULD NOT BE READ"];
/// The attention menu, as the update oracle reads it from 276: its
/// selections 36 apart. No credential write waits on this guest, so `W`
/// is not drawn; `I` is while an update the guest queued waits
/// (`INSTALL`), and `B` where the selectors name a previous system
/// (`ROLLBACK`).
const MENU: &[&str] = &[
    "TD SECURE ATTENTION",
    "U: UPDATE FROM TRUSTED MAIN",
    "V: CREDENTIAL STORE",
    "K: LOGIN KEYS",
    "L: LOCK SCREEN  D: DISPLAY OFF",
    "S: DISK ENCRYPTION",
    "R: REBOOT  P: POWER OFF  Z: SLEEP",
    "ESC TO RETURN",
];
/// `B`, below `L`, when a previous system exists.
const ROLLBACK: &str = "B: ROLL BACK TO THE PREVIOUS SYSTEM";
/// `I`, below `V`, while an installation waits.
const INSTALL: &str = "I: REVIEW PENDING SYSTEM INSTALLATION";
/// Every phase boots within this, its locked phase's steps included.
const PHASE_TIMEOUT: Duration = Duration::from_secs(1800);

fn system_lock(pixels: &[u8], state: &[&str]) -> Result<bool, String> {
    chrome(pixels, &lock_surface_on(fixture::LOGIN_SYSTEM_HOST, state))
}

fn locked(pixels: &[u8], arguments: &[&str]) -> Result<bool, String> {
    bare(arguments)?;
    system_lock(pixels, &["PRESS CTRL+ALT+ESC TO UNLOCK"])
}

fn locked_damaged(pixels: &[u8], arguments: &[&str]) -> Result<bool, String> {
    bare(arguments)?;
    system_lock(pixels, DAMAGED)
}

fn locked_record(pixels: &[u8], arguments: &[&str]) -> Result<bool, String> {
    bare(arguments)?;
    system_lock(pixels, RECORD)
}

fn locked_unreadable(pixels: &[u8], arguments: &[&str]) -> Result<bool, String> {
    bare(arguments)?;
    system_lock(pixels, UNREADABLE)
}

fn record(pixels: &[u8], arguments: &[&str]) -> Result<bool, String> {
    bare(arguments)?;
    chrome(pixels, &attention(RECORD))
}

fn unreadable(pixels: &[u8], arguments: &[&str]) -> Result<bool, String> {
    bare(arguments)?;
    chrome(pixels, &attention(UNREADABLE))
}

fn menu_rows(rollback: bool, install: bool) -> Vec<(usize, String)> {
    let (title, rest) = MENU.split_at(3);
    let (above, below) = rest.split_at(2);
    title
        .iter()
        .copied()
        .chain(install.then_some(INSTALL))
        .chain(above.iter().copied())
        .chain(rollback.then_some(ROLLBACK))
        .chain(below.iter().copied())
        .enumerate()
        .map(|(index, row)| (CHROME_TOP + index * CHROME_PITCH, row.to_string()))
        .collect()
}

/// `menu [waiting]`: exactly the menu's rows on the ground, `B` among them
/// or not, and `I` exactly when the guest says an installation it queued
/// waits.
fn menu(pixels: &[u8], arguments: &[&str]) -> Result<bool, String> {
    let install = match arguments {
        [] => false,
        ["waiting"] => true,
        _ => return Err("menu takes only `waiting`".into()),
    };
    Ok(menu_drawn(pixels, &menu_rows(false, install))?
        || menu_drawn(pixels, &menu_rows(true, install))?)
}

fn menu_drawn(pixels: &[u8], rows: &[(usize, String)]) -> Result<bool, String> {
    for (y, row) in rows_of(pixels)?.enumerate() {
        if rows
            .iter()
            .any(|(top, _)| (*top..top + CHROME_HEIGHT).contains(&y))
        {
            continue;
        }
        if !row.chunks_exact(3).all(|pixel| pixel == GROUND) {
            return Ok(false);
        }
    }
    for (top, text) in rows {
        if !super::super::update::menu_row_matches(pixels, *top, text)? {
            return Ok(false);
        }
    }
    Ok(true)
}

fn update_refused(pixels: &[u8], arguments: &[&str]) -> Result<bool, String> {
    bare(arguments)?;
    chrome(pixels, &attention(&["UPDATE CANNOT READ LOGIN KEYS"]))
}

/// `install ID`: the trusted installation prompt for the booted
/// deployment, `booted` being its manifest's ID as the host computed it.
fn install(booted: &str, pixels: &[u8], arguments: &[&str]) -> Result<bool, String> {
    let [id] = arguments else {
        return Err("install takes a deployment ID".into());
    };
    if *id != booted {
        return Err(format!(
            "install names {id}, not the booted deployment {booted}"
        ));
    }
    super::super::update::prompt_pixels_match(pixels, id)
}

/// `killed`: the killed compositor's frame gone, its successor's not yet
/// anything but the lock. td-vmm's display is simpledrm's one framebuffer
/// in guest RAM, which keeps the last frame drawn into it: there is no
/// scanout to lose and no monitor frame of its own between two
/// compositors, so what shows is the guest's and must be lock pixels.
fn killed(pixels: &[u8], arguments: &[&str]) -> Result<bool, String> {
    bare(arguments)?;
    blank_or_lock(pixels)
}

/// The key-management screen the attention menu's `K` opens.
const KEYS: &[&str] = &[
    "LOGIN KEYS",
    "1: ENROLL ONE KEY",
    "2: ENROLL TWO KEYS",
    "A: ADD A KEY",
    "D: REMOVE KEYS",
];

/// An attention screen showing exactly `notice`.
fn notice(pixels: &[u8], arguments: &[&str], notice: &[&str]) -> Result<bool, String> {
    bare(arguments)?;
    chrome(pixels, &attention(notice))
}

/// `removing COUNT [POSITION...]`: `D`'s screen for a list of COUNT keys
/// with those positions chosen.
fn removing(pixels: &[u8], arguments: &[&str]) -> Result<bool, String> {
    let Some((count, chosen)) = arguments.split_first() else {
        return Err("removing takes a key count and the positions chosen".into());
    };
    let count = count
        .parse::<u8>()
        .ok()
        .filter(|count| (1..=8).contains(count))
        .ok_or("invalid key count")?;
    let mut last = 0;
    for position in chosen {
        let position = position.parse::<u8>().map_err(|_| "invalid position")?;
        if position <= last || position > count {
            return Err("positions are increasing within the count".into());
        }
        last = position;
    }
    let selected = if chosen.is_empty() {
        "SELECTED: NONE".to_string()
    } else {
        format!("SELECTED: {}", chosen.join(" "))
    };
    chrome(
        pixels,
        &attention(&[&format!("REMOVE: PRESS 1 TO {count} THEN ENTER"), &selected]),
    )
}

/// A prompt's rows as the guest names them, from consent's own lines for
/// the step it expects: each space written `_`, so a row is one word.
fn named_rows(arguments: &[&str]) -> Result<Vec<String>, String> {
    if arguments.is_empty() || arguments.len() > 18 {
        return Err("a prompt names 1 to 18 rows".into());
    }
    arguments
        .iter()
        .map(|row| {
            if row.is_empty() || row.len() > 77 || !row.bytes().all(|byte| byte.is_ascii_graphic())
            {
                Err(format!("invalid prompt row {row:?}"))
            } else {
                Ok(row.replace('_', " "))
            }
        })
        .collect()
}

/// `step ROW...`: a login step's prompt that takes no PIN, every pixel.
fn step(pixels: &[u8], arguments: &[&str]) -> Result<bool, String> {
    prompt_matches(pixels, &named_rows(arguments)?, None)
}

/// `step-pin MASKS ROW...`: a login PIN step's prompt with its field open
/// and that many masks.
fn step_pin(pixels: &[u8], arguments: &[&str]) -> Result<bool, String> {
    let Some((masks, rows)) = arguments.split_first() else {
        return Err("step-pin takes a mask count and rows".into());
    };
    let masks = masks
        .parse::<usize>()
        .map_err(|_| "invalid mask count".to_string())?;
    prompt_matches(
        pixels,
        &named_rows(rows)?,
        Some(("ENTER THE PIN FOR THIS KEY", masks)),
    )
}

/// `step-touch ROW...`: a login PIN step's prompt, its PIN sent and its
/// touch asked for.
fn step_touch(pixels: &[u8], arguments: &[&str]) -> Result<bool, String> {
    prompt_matches(pixels, &named_rows(arguments)?, Some(("TOUCH YOUR KEY", 0)))
}

/// `disclosure ROW...`: a disclosure step's prompt, every pixel, its
/// last rows Enter's and Escape's, which the guest then presses Enter on.
fn disclosure(pixels: &[u8], arguments: &[&str]) -> Result<bool, String> {
    let lines = named_rows(arguments)?;
    let tail: Vec<&str> = lines.iter().rev().take(2).map(String::as_str).collect();
    if tail != ["ESC: CANCEL", super::super::update::APPROVE_ROW] {
        return Err("a disclosure ends with Enter's row and Escape's".into());
    }
    prompt_matches(pixels, &lines, None)
}

/// Each screen's check and hold: while locked, only what may show while
/// locked, through both touch requests to `release`, after which the
/// guest completes the touch; after an unlock no lock pixel until the
/// desktop. The menu holds the lock palette until the screen it leads to;
/// a refusal, the prompt and the desktop hold nothing, since Escape
/// returns to the desktop. `killed` holds from the old compositor's
/// frame's end to its successor's lock. `asleep` is the desktop the guest
/// suspends from, and its wake holds what may show while locked (`run`).
/// A key-management operation holds the attention screen's pixels from
/// its `K` screen to its end, across the cutover that follows a write,
/// and its notice, which Escape leaves, holds nothing.
fn login_system_checks(install: Check<'_>) -> Vec<Screen<'_>> {
    let lock: Option<Holds<'static>> = Some(&blank_or_lock);
    vec![
        Screen {
            name: "blank",
            check: &blank,
            then: lock,
        },
        Screen {
            name: "blank-unlocked",
            check: &blank,
            then: Some(&never_locked),
        },
        Screen {
            name: "locked",
            check: &locked,
            then: lock,
        },
        Screen {
            name: "locked-damaged",
            check: &locked_damaged,
            then: lock,
        },
        Screen {
            name: "locked-record",
            check: &locked_record,
            then: lock,
        },
        Screen {
            name: "locked-unreadable",
            check: &locked_unreadable,
            then: lock,
        },
        Screen {
            name: "damaged",
            check: &damaged,
            then: lock,
        },
        Screen {
            name: "record",
            check: &record,
            then: lock,
        },
        Screen {
            name: "unreadable",
            check: &unreadable,
            then: lock,
        },
        Screen {
            name: "pin",
            check: &pin,
            then: lock,
        },
        Screen {
            name: "touch",
            check: &touch,
            then: lock,
        },
        Screen {
            name: "release",
            check: &touch,
            then: None,
        },
        Screen {
            name: "killed",
            check: &killed,
            then: lock,
        },
        Screen {
            name: "unlocked",
            check: &unlocked,
            then: Some(&never_locked),
        },
        Screen {
            name: "desktop",
            check: &desktop,
            then: None,
        },
        Screen {
            name: "menu",
            check: &menu,
            then: lock,
        },
        Screen {
            name: "update-refused",
            check: &update_refused,
            then: None,
        },
        Screen {
            name: "install",
            check: install,
            then: None,
        },
        Screen {
            name: "asleep",
            check: &desktop,
            then: None,
        },
        Screen {
            name: "keys",
            check: &|pixels, arguments| notice(pixels, arguments, KEYS),
            then: lock,
        },
        Screen {
            name: "version-refused",
            check: &|pixels, arguments| {
                notice(pixels, arguments, &["A RETAINED SYSTEM CANNOT READ KEYS"])
            },
            then: None,
        },
        Screen {
            name: "eight",
            check: &|pixels, arguments| notice(pixels, arguments, &["EIGHT KEYS ALREADY ENROLLED"]),
            then: None,
        },
        Screen {
            name: "enrolled",
            check: &|pixels, arguments| notice(pixels, arguments, &["LOGIN KEYS ENROLLED"]),
            then: None,
        },
        Screen {
            name: "added",
            check: &|pixels, arguments| notice(pixels, arguments, &["LOGIN KEY ADDED"]),
            then: None,
        },
        Screen {
            name: "removed",
            check: &|pixels, arguments| notice(pixels, arguments, &["LOGIN KEYS REMOVED"]),
            then: None,
        },
        Screen {
            name: "removing",
            check: &removing,
            then: lock,
        },
        Screen {
            name: "disclosure",
            check: &disclosure,
            then: lock,
        },
        Screen {
            name: "step",
            check: &step,
            then: lock,
        },
        Screen {
            name: "step-pin",
            check: &step_pin,
            then: lock,
        },
        Screen {
            name: "step-touch",
            check: &step_touch,
            then: lock,
        },
    ]
}

/// Whether a phase's serial greeter logs in: on the unenrolled boots and
/// after a cutover back to the unenrolled state. Every phase prints the
/// greeter's refusal exactly once: at an enrolled boot, or after the
/// enrollment's cutover on `seed` and `unlocked`; `cut` is cut before its
/// enrollment's cutover restarts the greeter.
fn logs_in(phase: &str) -> bool {
    matches!(phase, "seed" | "removed" | "unlocked" | "cut")
}

/// What one phase's console must show beside its screens: its pass line
/// and td-vmm's clean exit, or on the cut phase its cut word once, the kill
/// and no pass or shutdown; boot health behind the lock; the serial
/// greeter's one refusal line, and a login exactly where it logs in; and
/// rootcheck's login directory marker on every boot but a damaged
/// directory's.
fn phase_result(result: &BootResult, phase: &str) -> Result<(), String> {
    let lines = |wanted: &str| {
        result
            .console
            .lines()
            .filter(|line| super::super::reports_marker(line, wanted))
            .count()
    };
    let failed = result
        .console
        .lines()
        .any(|line| line.starts_with(&format!("secret-fixture: {}", fixture::FAIL)));
    let cut = phase == fixture::LOGIN_SYSTEM_CUT_PHASE;
    let ended = if cut {
        result.marker_killed
            && !result.exited_clean
            && !result.evidence.kernel_panic
            && lines(&format!("{} {phase}", fixture::LOGIN_SYSTEM_CUT)) == 1
            && !result.evidence.shutdown
            && !result.console.lines().any(|line| {
                line.contains(fixture::LOGIN_SYSTEM_PASS) || line.contains("test result:")
            })
    } else {
        result.exited_clean && !result.marker_killed && !result.evidence.kernel_panic
    };
    let refusals = lines(fixture::CONSOLE_REFUSED);
    let greeted = lines(GREETER_MARKER) > 0;
    let directory = !phase.starts_with("damaged-directory-");
    let why = if !result.evidence.target || failed {
        "the guest's test did not reach its end".to_string()
    } else if !ended {
        if cut {
            "td-vmm was not cut once on the guest's word, before any shutdown".into()
        } else {
            "td-vmm did not exit cleanly after the guest's reboot".into()
        }
    } else if !result.evidence.boot_success {
        format!("boot health did not complete ({SYSTEM_BOOT_SUCCESS_MARKER:?} absent)")
    } else if refusals != 1 || greeted != logs_in(phase) {
        format!(
            "the serial greeter printed its refusal {refusals} times and greeted {greeted}, \
             not once and {}",
            logs_in(phase)
        )
    } else if result.evidence.login_directory != directory {
        format!(
            "rootcheck's login directory marker was {}, not {directory}",
            result.evidence.login_directory
        )
    } else {
        return Ok(());
    };
    Err(format!(
        "login system {phase}: {why}: {}\n{}",
        result.reason,
        failure_lines(&result.console, 160)
    ))
}

/// After the wake and until the lock first shows: any desktop frame, for
/// the one the guest composed before it slept, whose queued flip may
/// complete after the wake (td-compositor/DESIGN.md). Pixels do not say
/// when it was composed; the guest's `locked` request then requires the
/// lock surface before any input, and its `resume-state` check no client
/// frame submitted before the lock.
fn settling_desktop(pixels: &[u8]) -> Result<bool, String> {
    desktop(pixels, &[])
}

/// A phase that suspends must have been woken by td-vmm, which reports the
/// vector it resumed at; a phase that does not must not have slept.
fn woken_as_asked(
    admission: &td_engine::allocation::Alloc,
    result: &BootResult,
    order: &[&str],
    phase: &str,
) -> Result<(), String> {
    let asked = usize::from(order.contains(&"asleep"));
    let resumed = result
        .reason
        .lines()
        .filter(|line| line.starts_with(RESUMED))
        .count();
    if resumed == asked {
        return Ok(());
    }
    Err(td_engine::allocation::format_in(
        admission,
        format_args!(
            "login system {phase}: td-vmm resumed the guest {resumed} times where the \
             phase suspends {asked} times: {}",
            ConsoleLines(last_lines(&result.reason, 20))
        ),
    )
    .unwrap_or_default())
}

pub(crate) fn run(runner: &RecipeCheckRunner, vmm: &Path) -> Result<(), String> {
    let system = output(runner, "system-secret-vm-test")?;
    let deployment = system.join("deployment");
    let (kernel, _, _) = verify_deployment(&deployment)?;
    let selector = verify_selector(&system.join("boot"))?;
    let builder = PathBuf::from(runner.builder_command().get_program());
    let identity = RunVolume::generate_root_owned(builder)?;
    let initramfs =
        provision_selector(runner.admission, &selector, runner.scratch_dir(), &identity)?;
    let (mkfs, btrfs) = build_btrfs_tools(runner)?;
    let volume = runner.scratch_dir().join("login-system.btrfs");
    create_persistent_volume(
        &deployment,
        &mkfs,
        &btrfs,
        &volume,
        &identity,
        VolumePurpose::Fixture,
    )?;
    let id = crate::sha256::sha256_file(&deployment.join("manifest"))
        .map_err(|e| format!("hash login system manifest: {e}"))?;
    let keep = runner.scratch_dir().join("login-system-screens");
    fs::create_dir_all(&keep).map_err(|e| format!("create {}: {e}", keep.display()))?;
    let booted = |pixels: &[u8], arguments: &[&str]| install(&id, pixels, arguments);
    let checks = login_system_checks(&booted);
    for phase in fixture::LOGIN_SYSTEM_PHASES {
        let order = fixture::login_system_screens(phase);
        let plan = GuestScreens {
            prompt: fixture::LOGIN_SCREEN,
            answer: fixture::LOGIN_SHOWN,
            screens: &checks,
            order: &order,
            keep: Some(&keep),
            wake: Some(Wake {
                after: "asleep",
                holds: &blank_or_lock,
                settling: &settling_desktop,
            }),
        };
        let tokens = format!("td.hid-fixture=1 td.login-system={phase}");
        let cut = *phase == fixture::LOGIN_SYSTEM_CUT_PHASE;
        let marker = if cut {
            format!("{} {phase}", fixture::LOGIN_SYSTEM_CUT)
        } else {
            format!("secret-fixture: {} {phase}", fixture::LOGIN_SYSTEM_PASS)
        };
        println!("[native-login-system] {phase}");
        // Kept whether or not the phase passes.
        let console = runner
            .scratch_dir()
            .join(format!("login-system-{phase}.log"));
        let result = native_live::boot(
            runner.admission,
            vmm,
            BootSource::Direct {
                kernel: &kernel,
                initramfs: &initramfs,
            },
            BootPlan {
                disk: Some(BootDisk::new(&volume, false)),
                mem: SYSTEM_GUEST_MEMORY_MIB,
                target_marker: &marker,
                kill_on_marker: cut,
                extra_append: &tokens,
                user_net: false,
                audio: true,
                physical_input: None,
                capture_firefox_audio: false,
                audio_switch: None,
                tpm_socket: None,
                answers: None,
                cut: false,
                keep_console: Some(&console),
                screens: (!order.is_empty()).then_some(&plan),
                devices: Devices::ALL,
                screen: None,
                shell: None,
            },
            PHASE_TIMEOUT,
            native_live::Machine::default(),
        )?;
        phase_result(&result, phase)?;
        woken_as_asked(runner.admission, &result, &order, phase)?;
        require_selected_deployment(
            &result,
            td_boot_protocol::SELECTED_CURRENT_MARKER,
            &id,
            phase,
        )?;
        // The cut ends with no shutdown, its volume as the power cut left
        // it for the next boot.
        if !cut {
            validate_persistent_shutdown(&result, phase)?;
            check_persistent_volume(&btrfs, &volume)?;
        }
        println!(
            "[native-login-system] {phase} passed in {:.2}s",
            result.elapsed.as_secs_f64()
        );
    }
    println!(
        "PASS: a full TPM-free system refused a first enrollment while previous lacked the tier \
         marker, enrolled two keys through the attention screen, its disclosure approved by \
         Enter once seen, and the cutover ended a held serial session with a process \
         ignoring TERM while the existing SSH command survived, the \
         greeter refusing; root SSH refused before and after; booted locked behind its client \
         with the serial greeter refused, owner SSH working, admin access refused for that key and boot health complete, \
         unlocked with each key, relocked by Super+l, L and a killed compositor, refused \
         unmarked and wrong-version updates and admitted its own, showed each unavailable \
         cause and recovered; added keys to eight and refused a ninth; removed seven and then \
         the last behind their disclosures, the serial greeter logging in at once and the next \
         boot unlocked; completed a one-key enrollment's revocation in the generation after \
         its authority was killed between publication and restart; and after a power cut \
         right after an enrollment's publication booted with firstboot's enforced form; after \
         td-vmm's S3 the session was locked when the first post-wake input was routed, in the same \
         generation, and after the wake the display showed the lock surface before any input \
         and, once it first showed lock pixels, nothing else; UHID keys and keyboard, \
         scripted presence, no \
         physical-presence, \
         USB, lid, hardware suspend or YubiKey claim"
    );
    Ok(())
}

#[cfg(test)]
mod tests {
    use super::*;

    /// td-vmm resumes the guest once on the phase that suspends and never
    /// on another; the refusal quotes the monitor's report.
    #[test]
    fn only_the_suspending_phase_is_woken_once() {
        let admission = td_engine::allocation::Alloc::new(4096);
        let report = |reason: String| BootResult {
            evidence: ConsoleEvidence::default(),
            exited_clean: true,
            marker_killed: false,
            reason,
            console: String::new(),
            elapsed: Duration::from_secs(1),
            firefox_audio: FirefoxAudioCapture::NotRequested,
        };
        let woken = report(format!("td-vmm: suspended to RAM\n{RESUMED} 0x9a000\n"));
        let twice = report(format!("{RESUMED} 0x9a000\n{RESUMED} 0x9a000\n"));
        let unwoken = report("td-vmm: suspended to RAM\n".into());
        let sleeps = ["desktop", "asleep"];
        let stays = ["desktop"];
        assert_eq!(
            woken_as_asked(&admission, &woken, &sleeps, "locked"),
            Ok(())
        );
        assert_eq!(woken_as_asked(&admission, &unwoken, &stays, "seed"), Ok(()));
        assert!(woken_as_asked(&admission, &unwoken, &sleeps, "locked")
            .unwrap_err()
            .contains("resumed the guest 0 times"));
        assert!(woken_as_asked(&admission, &woken, &stays, "seed").is_err());
        assert!(woken_as_asked(&admission, &twice, &sleeps, "locked").is_err());
        // The real guest asks for `asleep` on `locked` alone.
        for phase in fixture::LOGIN_SYSTEM_PHASES {
            assert_eq!(
                fixture::login_system_screens(phase).contains(&"asleep"),
                *phase == "locked",
                "{phase}"
            );
        }
    }

    /// The cut phase passes only on its own word once, the kill, no clean
    /// exit, panic, pass or shutdown, and the boot's other evidence.
    #[test]
    fn the_cut_phase_requires_its_word_and_the_kill_alone() {
        let cut = || BootResult {
            evidence: ConsoleEvidence {
                target: true,
                boot_success: true,
                login_directory: true,
                ..ConsoleEvidence::default()
            },
            exited_clean: false,
            marker_killed: true,
            reason: String::new(),
            console: format!(
                "{}\n{GREETER_MARKER}\n{} cut\n",
                fixture::CONSOLE_REFUSED,
                fixture::LOGIN_SYSTEM_CUT
            ),
            elapsed: Duration::from_secs(1),
            firefox_audio: FirefoxAudioCapture::NotRequested,
        };
        let phase = fixture::LOGIN_SYSTEM_CUT_PHASE;
        assert_eq!(phase_result(&cut(), phase), Ok(()));
        for case in 0..9 {
            let mut result = cut();
            match case {
                0 => result.marker_killed = false,
                1 => result.exited_clean = true,
                2 => result.evidence.kernel_panic = true,
                3 => result.evidence.shutdown = true,
                4 => result
                    .console
                    .push_str(&format!("{} cut\n", fixture::LOGIN_SYSTEM_CUT)),
                5 => result.console.push_str(&format!(
                    "secret-fixture: {} cut\n",
                    fixture::LOGIN_SYSTEM_PASS
                )),
                6 => result
                    .console
                    .push_str(&format!("{}\n", fixture::CONSOLE_REFUSED)),
                7 => result.evidence.boot_success = false,
                _ => result.evidence.target = false,
            }
            assert!(phase_result(&result, phase).is_err(), "case {case}");
        }
    }

    /// The guest's phases are the host's, in order, and every screen name
    /// it asks for has exactly one check.
    #[test]
    fn the_guest_asks_for_the_phases_and_screens_the_host_checks() {
        let source = include_str!("../../../../../../../td-secret/src/login_system_vm.rs");
        let phases = source
            .split("const PHASES: &[&str] = &[")
            .nth(1)
            .and_then(|rest| rest.split("];").next())
            .unwrap();
        let phases: Vec<&str> = phases.split('"').skip(1).step_by(2).collect();
        assert_eq!(phases, fixture::LOGIN_SYSTEM_PHASES);
        let booted = |pixels: &[u8], arguments: &[&str]| install("id", pixels, arguments);
        let checks = login_system_checks(&booted);
        let names: std::collections::BTreeSet<_> =
            checks.iter().map(|screen| screen.name).collect();
        assert_eq!(names.len(), checks.len());
        let mut asked = std::collections::BTreeSet::new();
        for phase in fixture::LOGIN_SYSTEM_PHASES {
            for name in fixture::login_system_screens(phase) {
                assert!(names.contains(name), "{name}");
                asked.insert(name);
            }
        }
        assert_eq!(asked, names);
        for name in &names {
            assert!(
                source.contains(&format!("\"{name}\"")),
                "the guest never asks for {name}"
            );
        }
        assert_eq!(
            fixture::login_system_screens("unlocked"),
            [
                "blank-unlocked",
                "desktop",
                "menu",
                "keys",
                "disclosure",
                "step-pin",
                "step-touch",
                "step-pin",
                "step-touch",
                "step-pin",
                "step-touch",
                "step",
                "locked"
            ]
        );
        // No answer carries a word: the guest reads nothing off the host.
        assert_eq!(source.matches("host.read(").count(), 0);
        let cut = format!("const CUT: &str = \"{}\";", fixture::LOGIN_SYSTEM_CUT);
        assert_eq!(source.matches(&cut).count(), 1, "{cut}");
        assert!(fixture::LOGIN_SYSTEM_PHASES.contains(&fixture::LOGIN_SYSTEM_CUT_PHASE));
        let test = fixture::LOGIN_SYSTEM_TEST
            .strip_prefix("login_operation::tests::vm::system::")
            .unwrap();
        let body = source.split(&format!("fn {test}() {{")).nth(1).unwrap();
        assert!(body.trim_start().starts_with("guard(\"fido-system\");"));
        let pin = format!("const HOSTNAME: &str = \"{}\";", fixture::LOGIN_SYSTEM_HOST);
        assert_eq!(source.matches(&pin).count(), 1, "{pin}");
        for phase in fixture::LOGIN_SYSTEM_PHASES {
            assert_eq!(
                fixture::login_system_phase(&format!("console=ttyS0 td.login-system={phase}")),
                Ok(*phase)
            );
        }
        for cmdline in [
            "",
            "td.login-system=damaged",
            "td.login-system=seed td.login-system=seed",
            "td.login-system=",
        ] {
            assert!(fixture::login_system_phase(cmdline).is_err(), "{cmdline}");
        }
    }

    fn prompt_frame(lines: &[String], seconds: usize, field: Option<(&str, usize)>) -> Vec<u8> {
        super::super::tests::login_prompt_frame(lines, seconds, field)
    }

    fn frame(rows: &[(usize, String)]) -> Vec<u8> {
        let rows: Vec<(usize, &str)> = rows
            .iter()
            .map(|(top, text)| (*top, text.as_str()))
            .collect();
        super::super::tests::chrome_frame(&rows)
    }

    /// Between two compositors, and while locked, only the lock palette may
    /// show: simpledrm has no frame of its own, so a console's grey text
    /// or any other pixel refuses, as a partial capture does.
    #[test]
    fn a_killed_compositor_admits_the_lock_palette_alone() {
        let at = |x: usize, y: usize| (y * 1280 + x) * 3;
        let black = vec![0; 1280 * 800 * 3];
        assert_eq!(killed(&black, &[]), Ok(true));
        let lock = frame(&lock_surface_on("td", &[]));
        assert_eq!(killed(&lock, &[]), Ok(true));
        for colour in [[0xaa, 0xaa, 0xaa], [0x12, 0x34, 0x56]] {
            let mut other = black.clone();
            other[at(640, 390)..at(640, 390) + 3].copy_from_slice(&colour);
            assert_eq!(killed(&other, &[]), Ok(false), "{colour:?}");
        }
        assert!(killed(&black, &["extra"]).is_err());
        assert!(killed(&black[3..], &[]).is_err());
    }

    /// From the first touch request to `release`, and from a killed
    /// compositor to its successor's lock, only lock pixels may show;
    /// `release` ends the hold, since the guest
    /// completes the touch only after it.
    #[test]
    fn the_touch_and_kill_windows_hold_lock_pixels() {
        let booted = |pixels: &[u8], arguments: &[&str]| install("id", pixels, arguments);
        let checks = login_system_checks(&booted);
        let hold = |name: &str| {
            checks
                .iter()
                .find(|screen| screen.name == name)
                .unwrap()
                .then
        };
        let lock = frame(&lock_surface_on("td", &[]));
        let mut client = lock.clone();
        client[..3].copy_from_slice(&[0x12, 0x34, 0x56]);
        for name in ["touch", "killed", "pin", "locked"] {
            let holds = hold(name).unwrap_or_else(|| panic!("{name} holds nothing"));
            assert_eq!(holds(&lock), Ok(true), "{name}");
            assert_eq!(holds(&client), Ok(false), "{name}");
        }
        assert!(hold("release").is_none());
        // The guest asks for `release` after the touch requests and before
        // the client's window, in every unlock.
        let source = include_str!("../../../../../../../td-secret/src/login_system_vm.rs");
        let unlock = source.split("\nfn unlock(").nth(1).unwrap();
        let unlock = unlock.split("\n}\n").next().unwrap();
        let at = |needle: &str| unlock.find(needle).unwrap();
        assert!(at("host.screen(\"touch\"") < at("host.screen(\"release\""));
        assert!(at("host.screen(\"release\"") < at("key.release_touch()"));
        assert!(at("key.release_touch()") < at("host.screen(\"unlocked\""));
        assert!(unlock.contains("Presence::Held"));
        // The chord's first report is the first input after the wake.
        let suspend = source.split("\nfn suspend(").nth(1).unwrap();
        let after = suspend
            .split("fs::write(\"/sys/power/state\", b\"mem\").unwrap();")
            .nth(1)
            .unwrap();
        assert!(after
            .trim_start()
            .lines()
            .find(|line| line.contains("keyboard."))
            .unwrap()
            .contains("keyboard.report(5, ESCAPE);"));
        // The lock surface is asked for after the wake, before any input,
        // so a resume that leaves the desktop unlocked fails.
        let asked = after.find("host.screen(\"locked\", &[]);").unwrap();
        assert!(asked < after.find("keyboard.").unwrap());
        // Once the lock shows, and before any input, the compositor's
        // count: this suspend, and no client frame before its lock.
        let counted = after
            .find("assert_eq!(\n        resume_state(),\n        (resumes + 1, 0),")
            .unwrap();
        assert!(asked < counted && counted < after.find("keyboard.").unwrap());
        assert!(suspend
            .split("fs::write(\"/sys/power/state\", b\"mem\").unwrap();")
            .next()
            .unwrap()
            .contains("let (resumes, _) = resume_state();"));
        let order = fixture::login_system_screens("locked");
        assert_eq!(
            order.get(order.len() - 2..),
            Some(&["asleep", "locked"][..])
        );
    }

    #[test]
    fn the_system_screens_are_whole_frames() {
        let enrolled = frame(&lock_surface_on("td", &["PRESS CTRL+ALT+ESC TO UNLOCK"]));
        assert_eq!(locked(&enrolled, &[]), Ok(true));
        assert_eq!(locked_record(&enrolled, &[]), Ok(false));
        let desktop_host = frame(&lock_surface(&["PRESS CTRL+ALT+ESC TO UNLOCK"]));
        assert_eq!(locked(&desktop_host, &[]), Ok(false));
        for (surface, notice, own, own_notice) in [
            (
                frame(&lock_surface_on("td", RECORD)),
                frame(&attention(RECORD)),
                &locked_record as &dyn Fn(&[u8], &[&str]) -> Result<bool, String>,
                &record as &dyn Fn(&[u8], &[&str]) -> Result<bool, String>,
            ),
            (
                frame(&lock_surface_on("td", UNREADABLE)),
                frame(&attention(UNREADABLE)),
                &locked_unreadable,
                &unreadable,
            ),
            (
                frame(&lock_surface_on("td", DAMAGED)),
                frame(&attention(DAMAGED)),
                &locked_damaged,
                &damaged,
            ),
        ] {
            assert_eq!(own(&surface, &[]), Ok(true));
            assert_eq!(own(&notice, &[]), Ok(false));
            assert_eq!(own_notice(&notice, &[]), Ok(true));
            assert_eq!(locked(&surface, &[]), Ok(false));
            assert!(blank_or_lock(&surface).unwrap() && blank_or_lock(&notice).unwrap());
        }
        let drawable = menu_rows(false, false);
        let menu_frame = frame(&drawable);
        assert_eq!(menu(&menu_frame, &[]), Ok(true));
        assert_eq!(menu(&menu_frame, &["waiting"]), Ok(false));
        // `B` below `L`, the rows under it one lower.
        let rollback = menu_rows(true, false);
        assert_eq!(rollback.len(), drawable.len() + 1);
        assert_eq!(menu(&frame(&rollback), &[]), Ok(true));
        // `I` below `V`, exactly when the guest says one waits.
        let waiting = menu_rows(false, true);
        assert_eq!(waiting[3], (CHROME_TOP + 3 * CHROME_PITCH, INSTALL.into()));
        assert_eq!(waiting[4].1, "K: LOGIN KEYS");
        assert_eq!(menu(&frame(&waiting), &["waiting"]), Ok(true));
        assert_eq!(menu(&frame(&waiting), &[]), Ok(false));
        assert_eq!(menu(&frame(&menu_rows(true, true)), &["waiting"]), Ok(true));
        let mut without_l = drawable.clone();
        without_l.retain(|(_, text)| !text.starts_with("L:"));
        assert_eq!(menu(&frame(&without_l), &[]), Ok(false));
        // `B` drawn where `S` belongs, in neither layout.
        let mut misplaced = drawable.clone();
        if let Some(row) = misplaced
            .iter_mut()
            .find(|(_, text)| text.starts_with("S:"))
        {
            row.1 = ROLLBACK.into();
        }
        assert_eq!(menu(&frame(&misplaced), &[]), Ok(false));
        assert_eq!(menu(&enrolled, &[]), Ok(false));
        assert!(menu(&menu_frame, &["extra"]).is_err());
        let refused = frame(&attention(&["UPDATE CANNOT READ LOGIN KEYS"]));
        assert_eq!(update_refused(&refused, &[]), Ok(true));
        assert_eq!(update_refused(&menu_frame, &[]), Ok(false));
        let booted = "a".repeat(64);
        assert!(install(&booted, &refused, &[]).is_err());
        assert!(install(&booted, &refused, &["not-an-id"]).is_err());
        assert_eq!(install(&booted, &refused, &[&booted]), Ok(false));
        // The guest's ID must be the host's.
        assert!(install(&booted, &refused, &[&"b".repeat(64)])
            .unwrap_err()
            .contains("not the booted deployment"));
        assert_eq!(killed(&refused, &[]), Ok(true));
        let mut client = refused.clone();
        client[..3].copy_from_slice(&[0x12, 0x34, 0x56]);
        assert_eq!(killed(&client, &[]), Ok(false));
        assert!(killed(&refused, &["extra"]).is_err());
    }

    /// The key-management screens: each notice matches its own screen,
    /// `removing` its count and choice, and a prompt its rows, its time
    /// line and its field; a disclosure ends with Enter's and Escape's
    /// rows, and one asking for a typed key is no disclosure.
    #[test]
    fn key_management_screens_match_their_rows_and_read_the_key() {
        let keys = frame(&attention(KEYS));
        assert_eq!(notice(&keys, &[], KEYS), Ok(true));
        assert_eq!(notice(&keys, &[], &["LOGIN KEYS ENROLLED"]), Ok(false));
        assert!(notice(&keys, &["extra"], KEYS).is_err());
        let chosen = frame(&attention(&[
            "REMOVE: PRESS 1 TO 8 THEN ENTER",
            "SELECTED: 2 5",
        ]));
        assert_eq!(removing(&chosen, &["8", "2", "5"]), Ok(true));
        assert_eq!(removing(&chosen, &["8"]), Ok(false));
        assert_eq!(removing(&chosen, &["7", "2", "5"]), Ok(false));
        let none = frame(&attention(&[
            "REMOVE: PRESS 1 TO 1 THEN ENTER",
            "SELECTED: NONE",
        ]));
        assert_eq!(removing(&none, &["1"]), Ok(true));
        for bad in [
            &[][..],
            &["0"],
            &["9"],
            &["8", "5", "2"],
            &["8", "9"],
            &["2", "2", "2"],
        ] {
            assert!(removing(&none, bad).is_err(), "{bad:?}");
        }
        let rows = [
            "TD_SECURE_ATTENTION",
            "SESSION_USER_1000",
            "REMOVE_A_LOGIN_KEY_(1_->_0_KEYS)",
            "ACCOUNT_UID_1000",
            "REMOVE:_1:3fa2c1d0",
            "CONNECT_ONLY_ONE_ENROLLED_KEY",
            "LOGIN_WILL_NOT_NEED_A_KEY",
            "CONSOLE_LOGIN_AND_THE_ORDINARY",
            "SSH_POLICY_RETURN",
            "OPEN_SSH_SESSIONS_END_NOW",
            "ENTER:_APPROVE",
            "ESC:_CANCEL",
        ];
        let shown: Vec<String> = rows.iter().map(|row| row.replace('_', " ")).collect();
        let screen = prompt_frame(&shown, 233, None);
        assert_eq!(disclosure(&screen, &rows), Ok(true));
        // Another row is not this screen.
        let mut other = rows.to_vec();
        other[2] = "REMOVE_A_LOGIN_KEY_(2_->_1_KEY)";
        assert_eq!(disclosure(&screen, &other), Ok(false));
        // A prompt asking for a typed key is not a disclosure.
        let mut keyed = shown.clone();
        keyed[10] = "APPROVE: TYPE 4 THEN 7".into();
        assert_eq!(
            disclosure(&prompt_frame(&keyed, 233, None), &rows),
            Ok(false)
        );
        // Rows that do not end with Enter's and Escape's are refused.
        assert!(disclosure(&screen, &rows[..10]).is_err());
        let swapped = [&rows[..10], &["ESC:_CANCEL", "ENTER:_APPROVE"][..]].concat();
        assert!(disclosure(&screen, &swapped).is_err());
        // A step's rows, its field's masks and its touch request.
        let plain = &rows[..6];
        let lines: Vec<String> = plain.iter().map(|row| row.replace('_', " ")).collect();
        let shown = prompt_frame(&lines, 120, None);
        assert_eq!(step(&shown, plain), Ok(true));
        assert_eq!(step_touch(&shown, plain), Ok(false));
        let field = prompt_frame(&lines, 1, Some(("ENTER THE PIN FOR THIS KEY", 3)));
        let mut masked = vec!["3"];
        masked.extend(plain);
        assert_eq!(step_pin(&field, &masked), Ok(true));
        masked[0] = "2";
        assert_eq!(step_pin(&field, &masked), Ok(false));
        assert_eq!(step(&field, plain), Ok(false));
        let touch = prompt_frame(&lines, 360, Some(("TOUCH YOUR KEY", 0)));
        assert_eq!(step_touch(&touch, plain), Ok(true));
        assert!(step(&touch, &[]).is_err());
        assert!(step(&touch, &["TWO WORDS"]).is_err());
    }
}
