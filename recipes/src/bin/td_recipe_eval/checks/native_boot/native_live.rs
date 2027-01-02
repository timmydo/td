//! Firmware boots of the graphical installer and its detached target.
use super::*;
use native_console::error;
use native_server::{child, Guest};
use std::os::unix::net::UnixDatagram;
use td_engine::allocation::Alloc;

/// td-vmm's exit status when it cuts power at its `--cut-at` line
/// (td-vmm/DESIGN.md).
const VMM_CUT_EXIT: i32 = 3;
/// How long td-vmm may take to exit once the host has seen the cut line:
/// it exits on the line's newline, so only scheduling delays it.
const CUT_EXIT_GRACE: Duration = Duration::from_secs(10);

/// The td-vmm arguments that make a cut plan's power cut land at its
/// marker line.
fn cut_args<'a>(cut: bool, marker: &'a str) -> Option<[&'a str; 2]> {
    cut.then_some(["--cut-at", marker])
}

/// Whether td-vmm's exit is the cut a cut plan asked for: status 3 once
/// the marker's line is on the console.
fn cut_landed(cut: bool, marker_seen: bool, code: Option<i32>) -> bool {
    cut && marker_seen && code == Some(VMM_CUT_EXIT)
}

#[derive(Clone, Copy)]
pub(super) enum Monitor<'a> {
    Native(&'a Path),
}

impl Monitor<'_> {
    pub(super) fn boot(
        self,
        admission: &Alloc,
        source: BootSource<'_>,
        plan: BootPlan<'_>,
        timeout: Duration,
    ) -> Result<BootResult, String> {
        match self {
            Self::Native(vmm) => boot(admission, vmm, source, plan, timeout, Machine::default()),
        }
    }
}

/// What a direct boot adds beyond its plan: the private network link and
/// td's TPM over a state file.
#[derive(Default)]
pub(super) struct Machine<'a> {
    pub(super) link: Option<UnixDatagram>,
    pub(super) tpm: Option<&'a Path>,
}

/// The sound arguments of a direct boot that switches outputs, and ACPI for
/// every one td-vmm allows it (td-vmm/DESIGN.md, "UEFI boot"): without the
/// tables Linux ticks from the PIT and can stop.
fn platform_args(hotplug: bool, extra_append: &str) -> &'static [&'static str] {
    if hotplug {
        &["--sound-hotplug", "pci-slot"]
    } else if extra_append
        .split_ascii_whitespace()
        .any(|token| token == VGEM_DMABUF_CMDLINE_TOKEN)
    {
        // The dmabuf client also exercises progress on a busy SMP guest.
        &["--acpi", "--cpus", "2"]
    } else {
        &["--acpi"]
    }
}

/// td's own TPM over a state file, from the machine or the plan, never
/// both: a missing state file is a new one.
fn tpm_state<'a>(
    machine: Option<&'a Path>,
    plan: Option<&'a Path>,
) -> Result<Option<&'a Path>, String> {
    match (machine, plan) {
        (Some(_), Some(_)) => Err("a boot names two TPM state files".into()),
        (machine, plan) => Ok(machine.or(plan)),
    }
}

/// The plan's own consistency, refused before anything is created: what a
/// source requires, the live setup boot's contract, the audio captures,
/// and the serial line and input that guest screens own.
fn validate_plan(
    admission: &Alloc,
    source: &BootSource<'_>,
    plan: &BootPlan<'_>,
) -> Result<(), String> {
    let refuse = |why: &str| Err(error(admission, "boot plan", why));
    if matches!(source, BootSource::Firmware { .. })
        && (!plan.extra_append.is_empty() || plan.disk.is_none())
    {
        return refuse("a firmware boot needs a disk and takes no command line");
    }
    if !matches!(
        source,
        BootSource::Direct { .. } | BootSource::DirectReordered { .. }
    ) && (plan.capture_firefox_audio
        || plan.audio_switch.is_some()
        || plan.screens.is_some_and(|steps| steps.wake.is_some()))
    {
        return refuse("audio capture and suspend need a direct boot");
    }
    if matches!(source, BootSource::DirectReordered { .. }) && plan.disk.is_none() {
        return refuse("a reordered direct boot needs its destination disk");
    }
    let live = matches!(source, BootSource::LiveSetup { .. });
    let setup_input = plan
        .extra_append
        .split_ascii_whitespace()
        .any(|token| token == td_recipe::shared::SETUP_INPUT_CMDLINE_TOKEN);
    if setup_input != live {
        return refuse("the setup input token belongs to exactly the live setup boot");
    }
    if live
        && (plan.physical_input.is_some()
            || plan.shell.is_some()
            || plan.kill_on_marker
            || !plan.disk.as_ref().is_some_and(|disk| disk.read_only))
    {
        return refuse(
            "the live setup boot needs its read-only medium, no Firefox input or serial \
             shell (its greeter logs nobody in), and its script's restart, not its \
             marker, to end it",
        );
    }
    if plan.capture_firefox_audio && (!plan.audio || plan.physical_input.is_none()) {
        return refuse("Firefox audio capture needs system audio and physical input");
    }
    if plan.audio_switch.is_some() && (!plan.audio || plan.capture_firefox_audio) {
        return refuse("the two-output audio capture needs system audio and no Firefox capture");
    }
    if plan.screens.is_some()
        && (live
            || plan.physical_input.is_some()
            || plan.screen.is_some()
            || plan.shell.is_some()
            || plan.answers.is_some())
    {
        return refuse("guest screens share the serial line and input with no other controller");
    }
    Ok(())
}

/// The direct boot's network flag: the private feed link or td-vmm's user
/// network to the host's own sockets (td-vmm/DESIGN.md, "User network"),
/// never both. Only a direct boot takes the user network.
fn network(
    admission: &Alloc,
    direct: bool,
    link: bool,
    user_net: bool,
) -> Result<Option<&'static str>, String> {
    match (link, user_net) {
        (true, true) => Err(error(
            admission,
            "boot network",
            "a boot takes the feed link or the user network",
        )),
        (_, true) if !direct => Err(error(
            admission,
            "boot network",
            "only a direct boot takes the user network",
        )),
        // Only a direct boot names the feed link to td-vmm.
        (true, false) => Ok(direct.then_some("feed-guest")),
        (false, true) => Ok(Some("user")),
        (false, false) => Ok(None),
    }
}

pub(super) fn boot(
    admission: &Alloc,
    vmm: &Path,
    source: BootSource<'_>,
    plan: BootPlan<'_>,
    timeout: Duration,
    machine: Machine<'_>,
) -> Result<BootResult, String> {
    let Machine { link, tpm } = machine;
    let tpm = tpm_state(tpm, plan.tpm_socket)?;
    // PDF open evidence never shares a boot with Firefox's keyboard input.
    validate_boot_plan_tokens(plan.extra_append)?;
    validate_plan(admission, &source, &plan)?;
    let direct = matches!(
        source,
        BootSource::Direct { .. } | BootSource::DirectReordered { .. }
    );
    let net = network(admission, direct, link.is_some(), plan.user_net)?;
    let endpoints = native_console::Endpoints::new(admission, "td-live")?;
    let root = endpoints.files();
    let mut directory = [0; native_console::FD_PATH_BYTES];
    let sockets = endpoints.sockets(&mut directory)?;
    let mut command = Command::new(vmm);
    // Only a direct boot runs without a disk.
    let disk = plan.disk.as_ref();
    let required = || disk.ok_or("native desktop requires a disk");
    let screen = child(admission, sockets, "screen")?;
    let keyboard = child(admission, sockets, "keyboard")?;
    let serial = child(admission, sockets, "serial")?;
    let slot = child(admission, sockets, "pci-slot")?;
    // A guest the host suspends and wakes needs ACPI's `\_S3`, which
    // td-vmm offers only with a control socket to wake it through, and
    // td-vmm's own report of the suspension on standard error.
    let wakes = plan.screens.is_some_and(|steps| steps.wake.is_some());
    let audio_path = plan
        .capture_firefox_audio
        .then(|| child(admission, root, "firefox.wav"))
        .transpose()?;
    let ceiling = audio_path
        .as_ref()
        .map(|_| firefox_audio_capture_ceiling(timeout))
        .transpose()?;
    let mut setup = match source {
        BootSource::LiveSetup {
            code,
            vars,
            target,
            script,
            beside,
        } => {
            let copy = child(admission, root, "vars.fd")?;
            efi::copy_input(vars, &copy)?;
            efi::boot_entry(&copy, LIVE_ENTRY, &firmware_options(plan.extra_append))?;
            command
                .arg("--ovmf")
                .arg(code)
                .arg(copy)
                .arg(match beside {
                    Some(_) => "--usb-ro",
                    None => "--cdrom-ro",
                })
                .arg(required()?.path)
                .arg("--install-target")
                .arg(&target.path);
            for disk in beside.into_iter().flatten() {
                command.arg("--sata-disk-rw").arg(disk);
            }
            let file = OpenOptions::new()
                .write(true)
                .open(&target.path)
                .map_err(|e| error(admission, "open private installer disk", e))?;
            Some(setup_input::SetupInputController::native(
                admission, &keyboard, &screen, file, script,
            )?)
        }
        BootSource::Firmware {
            code,
            vars,
            attachment,
            installation_target,
        } => {
            command.arg("--ovmf").arg(code).arg(vars);
            match (attachment, installation_target) {
                (FirmwareAttachment::InstalledFixture, None) => (),
                (FirmwareAttachment::InstalledFixtureReordered, Some(decoy)) => {
                    command.arg("--disk-ro").arg(&decoy.path);
                }
                _ => {
                    return Err(error(
                        admission,
                        "native cold boot",
                        "unsupported disk arrangement",
                    ))
                }
            }
            command.arg("--install-target").arg(required()?.path);
            None
        }
        BootSource::Direct { kernel, initramfs }
        | BootSource::DirectReordered { kernel, initramfs } => {
            command
                .arg(kernel)
                .arg(initramfs)
                .arg(kernel_append(plan.extra_append));
            if matches!(source, BootSource::DirectReordered { .. }) {
                let decoy = child(admission, root, "preceding.raw")?;
                File::create_new(&decoy)
                    .and_then(|f| f.set_len(1024 * 1024))
                    .map_err(|e| error(admission, "create preceding disk", e))?;
                command
                    .arg("--disk-ro")
                    .arg(decoy)
                    .arg("--install-target")
                    .arg(required()?.path);
            } else if let Some(disk) = disk {
                command
                    .arg(if disk.read_only {
                        "--disk-ro"
                    } else {
                        "--disk-rw"
                    })
                    .arg(disk.path);
            }
            if let Some(audio) = &plan.audio_switch {
                command
                    .arg("--sound")
                    .arg(audio.primary)
                    .arg("--sound")
                    .arg(audio.secondary);
            } else if let Some(wav) = &audio_path {
                command.arg("--sound").arg(wav);
            } else if plan.audio {
                command.args(["--sound", "silent"]);
            }
            if let Some(net) = net {
                command.args(["--net", net]);
            }
            let hotplug = plan
                .audio_switch
                .as_ref()
                .is_some_and(|audio| audio.hotplug);
            command.args(platform_args(hotplug, plan.extra_append));
            if wakes {
                command.args(["--control", "control"]);
            }
            None
        }
    };
    let log = child(admission, root, "console")?;
    let output =
        File::create_new(&log).map_err(|e| error(admission, "create native console", e))?;
    let tx =
        UnixDatagram::unbound().map_err(|e| error(admission, "create native serial sender", e))?;
    endpoints.grant(admission, &mut command)?;
    command.args([
        "--memory-mib",
        plan.mem,
        "--screen",
        "screen",
        "--keyboard",
        "keyboard",
        "--serial-input",
        "serial",
    ]);
    if plan.devices.display && plan.devices.keyboard {
        command.args(["--pointer", "pointer"]);
    }
    if let Some(state) = tpm {
        command.arg("--tpm").arg(state);
    }
    // A power cut on a commit line lands in td-vmm itself, at the line's
    // newline, before the guest runs on: no host poll can race it.
    if let Some(args) = cut_args(plan.cut, plan.target_marker) {
        command.args(args);
    }
    let mut cut_seen_at: Option<Instant> = None;
    let start = Instant::now();
    let end = start
        .checked_add(timeout)
        .ok_or("native desktop deadline overflow")?;
    let mut evidence = ConsoleEvidence::for_input(plan.physical_input);
    let mut physical = if plan.physical_input.is_some() {
        let mut ctl = PhysicalInputController::new(admission, child(admission, sockets, "screen")?);
        ctl.boot_deadline = Some(end);
        ctl.seat = Some(PhysicalSeat {
            admission,
            seat: native_input::Seat::new(admission, sockets)?,
            frame: native_console::reserve_frame(admission)?,
        });
        Some(ctl)
    } else {
        None
    };
    let mut bytes = Vec::new();
    let mut file = None;
    let mut restart = None;
    // Owed once each, and only to a plan that asked for the card's evidence.
    let mut pdf_card_owed = plan
        .extra_append
        .split_ascii_whitespace()
        .any(|token| token == PDF_OPEN_CMDLINE_TOKEN);
    let mut session_card_owed = pdf_card_owed;
    let mut shell = plan.shell.map(serial_shell::SerialShell::new);
    let mut screens = match plan.screens {
        Some(steps) => Some(guest_screens::ScreenSteps::new(
            steps,
            guest_screens::Display {
                admission,
                screen: child(admission, sockets, "screen")?,
                control: child(admission, sockets, "control")?,
                report: guest_screens::Report::new(child(admission, root, "td-vmm.stderr")?),
                frame: native_console::reserve_frame(admission)?,
            },
            CAP,
        )),
        None => None,
    };
    let mut responder = plan
        .answers
        .map(|answers| serial_shell::ConsoleResponder::new(answers, CAP));
    let mut display = match plan.screen {
        Some(expect) => {
            let mut watch = ScreenWatch::native(expect, child(admission, sockets, "screen")?);
            watch.frame = native_console::reserve_frame(admission)?;
            Some(watch)
        }
        None => None,
    };
    // td-vmm's standard error becomes the report a suspending plan reads.
    if let Some(report) = screens.as_ref().map(|s| s.report()).filter(|_| wakes) {
        let file = File::create_new(report.path())
            .map_err(|e| error(admission, "create native monitor report", e))?;
        command.stderr(file);
    }
    let mut guest = Guest(
        command
            .stdin(
                link.map(|socket| Stdio::from(std::os::fd::OwnedFd::from(socket)))
                    .unwrap_or_else(Stdio::null),
            )
            .stdout(output)
            .spawn()
            .map_err(|e| error(admission, "boot native desktop", e))?,
    );
    let check_log = || {
        let size = fs::metadata(&log)
            .map_err(|e| error(admission, "stat native UART log", e))?
            .len();
        if let Some((path, limit)) = audio_path.as_ref().zip(ceiling) {
            match fs::metadata(path) {
                Ok(meta) if meta.len() > limit => {
                    return Err(error(
                        admission,
                        "native audio exceeded on-disk byte limit",
                        limit,
                    ))
                }
                Err(e) if e.kind() != std::io::ErrorKind::NotFound => {
                    return Err(error(admission, "stat native audio", e))
                }
                _ => (),
            }
        }
        if size > MAX_CONSOLE_BYTES {
            return Err(error(
                admission,
                "native UART exceeded on-disk byte limit",
                size,
            ));
        }
        Ok(())
    };
    let result = (|| loop {
        check_log()?;
        let marker = plan.target_marker.as_bytes();
        drain_console(&log, &mut file, &mut bytes, marker, false, &mut evidence)?;
        if evidence.kernel_panic {
            return Err(error(admission, "native desktop", "guest kernel panic"));
        }
        if let Some(input) = &mut physical {
            input.progress(&mut evidence)?;
        }
        // The PDF open evidence's card reported settled: its first row,
        // td-pdf-view, is picked with the one key a person would press.
        if evidence.td_pdf_card_ready && pdf_card_owed {
            native_input::key(admission, &tx, &keyboard, &["1"], end)?;
            pdf_card_owed = false;
        }
        // And the question a session's link raises after it, agreed to.
        if evidence.td_session_card_ready && session_card_owed {
            native_input::key(admission, &tx, &keyboard, &["1"], end)?;
            session_card_owed = false;
        }
        if let Some(asked) = restart {
            setup_input::restart_progress(&evidence, asked, Instant::now())?;
        } else if let Some(controller) = &mut setup {
            if controller.progress(admission, &evidence)? {
                evidence.td_setup_script_complete = true;
                restart = Some(Instant::now());
            }
        }
        if let Some(shell) = &mut shell {
            shell.poll_with(
                &mut |line| native_input::line(admission, &tx, &serial, line, end),
                &mut |operation| {
                    let record: &[u8] = match operation {
                        SlotAction::Attach => b"attach",
                        SlotAction::Detach => b"detach",
                    };
                    tx.send_to(record, &slot)
                        .map_err(|e| error(admission, "signal PCIe slot", e))?;
                    Ok(())
                },
                evidence.target,
                evidence.greeter,
                &bytes,
            )?;
        }
        // Typed on the VT through the PS/2 keyboard when the plan says so,
        // else on the serial line; prompts are read from the console.
        if let (Some(responder), Some(answers)) = (&mut responder, plan.answers) {
            responder.poll(
                &mut |reply| match answers.line {
                    serial_shell::AnswerLine::Serial => {
                        let reply = std::str::from_utf8(reply)
                            .map_err(|e| error(admission, "native serial answer", e))?;
                        native_input::line(admission, &tx, &serial, reply, end)
                    }
                    serial_shell::AnswerLine::Vt => {
                        for byte in reply.iter().chain(b"\n") {
                            let key = match byte {
                                b'\n' => Some("ret"),
                                byte => setup_input::console_key(*byte),
                            }
                            .ok_or_else(|| {
                                error(admission, "native VT answer", "a byte it cannot type")
                            })?;
                            native_input::key(admission, &tx, &keyboard, &[key], end)?;
                            std::thread::sleep(VT_KEY_PACE);
                        }
                        Ok(())
                    }
                },
                &bytes,
            )?;
        }
        if let Some(display) = &mut display {
            if evidence.target && display.until.is_none() {
                display.until = Some(
                    Instant::now()
                        .checked_add(SCREEN_TIMEOUT)
                        .unwrap_or(end)
                        .min(end),
                );
            }
            display.poll(admission, evidence.target)?;
        }
        if let Some(steps) = &mut screens {
            if wakes {
                steps
                    .report()
                    .bounded()
                    .map_err(|e| error(admission, "native monitor report", e))?;
            }
            let answered = steps.poll(
                &mut |line| native_input::line(admission, &tx, &serial, line, end),
                &bytes,
            );
            if let Err(reason) = answered {
                // A capture lost after the guest's last request is the
                // monitor's own exit, at once or, once the guest's
                // persistent shutdown marker is on the console, within the
                // grace; the exit is judged below like any other.
                let grace = if evidence.shutdown {
                    SCREEN_EXIT_GRACE
                } else {
                    Duration::ZERO
                };
                if !(steps.lost_after_last() && exits_within(&mut guest.0, grace)) {
                    return Err(reason);
                }
            }
        }
        if Instant::now() >= end {
            return Err(error(
                admission,
                "native desktop timed out",
                plan.target_marker,
            ));
        }
        if let Some(status) = guest
            .0
            .try_wait()
            .map_err(|e| error(admission, "wait for native desktop", e))?
        {
            check_log()?;
            drain_console_to_eof(&log, &mut file, &mut bytes, marker, &mut evidence)?;
            if status.success() && !plan.kill_on_marker {
                return Ok(true);
            }
            // td-vmm's own power cut, once the marker's line is whole.
            if cut_landed(plan.cut, evidence.target, status.code()) {
                return Ok(false);
            }
            return Err(error(admission, "native desktop exited early", status));
        }
        // A cut plan's td-vmm exits on its own at the marker; the exit
        // above judges it, and one that does not come soon fails.
        if plan.cut && evidence.target {
            let seen = *cut_seen_at.get_or_insert_with(Instant::now);
            if seen.elapsed() > CUT_EXIT_GRACE {
                return Err(error(
                    admission,
                    "td-vmm did not cut power at its line",
                    plan.target_marker,
                ));
            }
        }
        if plan.kill_on_marker
            && !plan.cut
            && evidence.target
            && display.as_ref().is_none_or(|d| d.seen)
            && shell.as_ref().is_none_or(|s| s.done())
            && screens.as_ref().is_none_or(|s| s.done())
            && responder.as_ref().is_none_or(|r| r.done())
        {
            guest
                .stop()
                .map_err(|e| error(admission, "stop installed desktop", e))?;
            check_log()?;
            drain_console_to_eof(&log, &mut file, &mut bytes, marker, &mut evidence)?;
            return Ok(false);
        }
        std::thread::sleep(Duration::from_millis(40));
    })();
    if result.as_ref().is_err_and(String::is_empty) {
        return Err(String::new());
    }
    // Kept on every outcome but a refused allocation, created exclusively
    // and private, and best-effort, so a failed copy never replaces the
    // boot's own error.
    if let Some(keep) = plan.keep_console {
        let kept = File::open(&log).and_then(|mut from| {
            let mut to = OpenOptions::new()
                .write(true)
                .create_new(true)
                .mode(0o600)
                .open(keep)?;
            std::io::copy(&mut from, &mut to)
        });
        if let Err(e) = kept {
            eprintln!("keep native console {}: {e}", keep.display());
        }
    }
    let report = match screens.as_ref().map(|s| s.report()).filter(|_| wakes) {
        Some(report) => guest_screens::report_text(report.path())
            .map_err(|e| error(admission, "read native monitor report", e)),
        None => Ok(String::new()),
    };
    // The final drain's lines too: a request after the last answer, or one
    // the display can no longer be checked for, fails.
    let result = result.and_then(|reset| match screens.as_mut() {
        Some(steps) => steps.finish(&bytes).map(|()| reset),
        None => Ok(reset),
    });
    let console = match String::from_utf8(bytes) {
        Ok(text) => text,
        Err(error) => {
            // Either edge of the retained UART window can split a scalar.
            let mut text = String::new();
            if let Err(refused) =
                native_console::append_console(admission, &mut text, "", error.as_bytes(), "�")
            {
                return Err(result.err().unwrap_or(refused));
            }
            text
        }
    };
    let reset = result.map_err(|mut reason| {
        let _ = td_engine::allocation::write_fmt_in(
            admission,
            &mut reason,
            format_args!(": {}", failure_lines(&console, 100)),
        );
        // td-vmm's own report, on every failure path.
        if let Ok(text) = report.as_deref().map(|text| last_lines(text, 20)) {
            if !text.is_empty() {
                let _ = td_engine::allocation::write_fmt_in(
                    admission,
                    &mut reason,
                    format_args!("\ntd-vmm: {}", ConsoleLines(text)),
                );
            }
        }
        reason
    })?;
    if let Some(shell) = &shell {
        shell.verify(&console)?;
    }
    let reason = report?;
    Ok(BootResult {
        evidence,
        exited_clean: reset,
        marker_killed: !reset,
        reason,
        console,
        elapsed: start.elapsed(),
        firefox_audio: match audio_path.zip(ceiling) {
            Some((p, limit)) => match verify_firefox_audio(&p, limit) {
                Ok(proof) => FirefoxAudioCapture::Verified(proof),
                Err(e) => FirefoxAudioCapture::Invalid(e),
            },
            None => FirefoxAudioCapture::NotRequested,
        },
    })
}

#[cfg(test)]
mod tests {
    use super::*;

    /// A boot takes its TPM state from the machine or the plan, so td-vmm
    /// gets `--tpm` once; naming it in both is refused before any spawn.
    #[test]
    fn a_boot_takes_one_tpm_state_file() {
        let machine = Path::new("/scratch/machine.tpm");
        let plan = Path::new("/scratch/plan.tpm");
        assert_eq!(tpm_state(None, None), Ok(None));
        assert_eq!(tpm_state(Some(machine), None), Ok(Some(machine)));
        assert_eq!(tpm_state(None, Some(plan)), Ok(Some(plan)));
        assert!(tpm_state(Some(machine), Some(plan)).is_err());
    }

    #[test]
    fn every_direct_boot_but_a_sound_hotplug_has_acpi() {
        assert_eq!(platform_args(false, AUTOTEST_CMDLINE_TOKEN), ["--acpi"]);
        assert_eq!(platform_args(true, ""), ["--sound-hotplug", "pci-slot"]);
        assert_eq!(
            platform_args(false, "td.autotest=1 td.vgem-dmabuf=1"),
            ["--acpi", "--cpus", "2"]
        );
    }

    /// A direct boot takes the feed link or the user network, not both;
    /// no other boot takes the user network.
    #[test]
    fn a_boot_takes_one_network() {
        let admission = Alloc::UNLIMITED;
        assert_eq!(network(&admission, true, false, false), Ok(None));
        assert_eq!(
            network(&admission, true, true, false),
            Ok(Some("feed-guest"))
        );
        assert_eq!(network(&admission, true, false, true), Ok(Some("user")));
        assert!(network(&admission, true, true, true).is_err());
        assert!(network(&admission, false, false, true).is_err());
        assert!(network(&admission, false, true, true).is_err());
        assert_eq!(network(&admission, false, true, false), Ok(None));
        assert_eq!(network(&admission, false, false, false), Ok(None));
    }

    #[test]
    fn inconsistent_plans_are_refused_before_any_spawn() {
        let admission = Alloc::UNLIMITED;
        let dir =
            super::super::release_delivery::fixture_temp::TempDir::new("td-native-plan").unwrap();
        let target = install::TargetDisk::with_capacity(dir.path(), "target.raw", 4096).unwrap();
        let medium = dir.path().join("medium.iso");
        let script = [];
        let kernel = Path::new("/nonexistent/bzImage");
        let check = |_: &[u8]| Ok(true);
        let steps = guest_screens::GuestScreens {
            prompt: "ASK",
            answer: "SEEN",
            screens: &[],
            order: &[],
            keep: None,
            wake: None,
        };
        let shell: [serial_shell::ShellStep; 0] = [];
        let plan = || BootPlan {
            disk: Some(BootDisk::new(&medium, true)),
            mem: "64",
            target_marker: "never",
            kill_on_marker: false,
            extra_append: "",
            user_net: false,
            audio: false,
            physical_input: None,
            capture_firefox_audio: false,
            audio_switch: None,
            tpm_socket: None,
            answers: None,
            cut: false,
            keep_console: None,
            screens: None,
            devices: Devices::ALL,
            screen: None,
            shell: None,
        };
        let direct = BootSource::Direct {
            kernel,
            initramfs: kernel,
        };
        let live = BootSource::LiveSetup {
            code: kernel,
            vars: kernel,
            target: &target,
            script: &script,
            beside: None,
        };
        let token = td_recipe::shared::SETUP_INPUT_CMDLINE_TOKEN;
        assert!(validate_plan(&admission, &direct, &plan()).is_ok());
        assert!(validate_plan(
            &admission,
            &live,
            &BootPlan {
                extra_append: token,
                ..plan()
            }
        )
        .is_ok());
        // The setup token belongs to exactly the live setup boot.
        assert!(validate_plan(&admission, &live, &plan()).is_err());
        let tokened = || BootPlan {
            extra_append: token,
            ..plan()
        };
        assert!(validate_plan(&admission, &direct, &tokened()).is_err());
        // The live boot keeps its medium read-only, takes no Firefox
        // input, and ends on its script's restart.
        for bad in [
            BootPlan {
                disk: Some(BootDisk::new(&medium, false)),
                ..tokened()
            },
            BootPlan {
                physical_input: Some(VolumeFrom::Unity),
                ..tokened()
            },
            BootPlan {
                kill_on_marker: true,
                ..tokened()
            },
            BootPlan {
                shell: Some(&shell[..]),
                ..tokened()
            },
            BootPlan {
                screens: Some(&steps),
                ..tokened()
            },
        ] {
            assert!(validate_plan(&admission, &live, &bad).is_err());
        }
        // A firmware boot needs a disk and takes no command line.
        let firmware = BootSource::Firmware {
            code: kernel,
            vars: kernel,
            attachment: FirmwareAttachment::InstalledFixture,
            installation_target: None,
        };
        assert!(validate_plan(&admission, &firmware, &plan()).is_ok());
        let appended = BootPlan {
            extra_append: "audit=1",
            ..plan()
        };
        assert!(validate_plan(&admission, &firmware, &appended).is_err());
        let diskless = BootPlan {
            disk: None,
            ..plan()
        };
        assert!(validate_plan(&admission, &firmware, &diskless).is_err());
        let reordered = BootSource::DirectReordered {
            kernel,
            initramfs: kernel,
        };
        assert!(validate_plan(&admission, &reordered, &diskless).is_err());
        // The audio captures' prerequisites.
        let capture = BootPlan {
            capture_firefox_audio: true,
            audio: true,
            ..plan()
        };
        assert!(validate_plan(&admission, &direct, &capture).is_err());
        let silent_capture = BootPlan {
            capture_firefox_audio: true,
            physical_input: Some(VolumeFrom::Unity),
            ..plan()
        };
        assert!(validate_plan(&admission, &direct, &silent_capture).is_err());
        let full_capture = BootPlan {
            capture_firefox_audio: true,
            audio: true,
            physical_input: Some(VolumeFrom::Unity),
            ..plan()
        };
        assert!(validate_plan(&admission, &direct, &full_capture).is_ok());
        assert!(validate_plan(&admission, &firmware, &full_capture).is_err());
        let suspended = guest_screens::GuestScreens {
            wake: Some(guest_screens::Wake {
                after: "lock",
                holds: &|_| Ok(true),
                settling: &|_| Ok(true),
            }),
            ..steps
        };
        let waking = BootPlan {
            screens: Some(&suspended),
            ..plan()
        };
        assert!(validate_plan(&admission, &direct, &waking).is_ok());
        assert!(validate_plan(&admission, &firmware, &waking).is_err());
        let both = AudioSwitch {
            primary: &medium,
            secondary: &medium,
            hotplug: false,
        };
        assert!(validate_plan(
            &admission,
            &direct,
            &BootPlan {
                audio_switch: Some(both),
                ..full_capture
            }
        )
        .is_err());
        let switch = AudioSwitch {
            primary: &medium,
            secondary: &medium,
            hotplug: false,
        };
        let switched = BootPlan {
            audio_switch: Some(switch),
            ..plan()
        };
        assert!(validate_plan(&admission, &direct, &switched).is_err());
        let audible = BootPlan {
            audio: true,
            ..switched
        };
        assert!(validate_plan(&admission, &direct, &audible).is_ok());
        assert!(validate_plan(&admission, &firmware, &audible).is_err());
        let live_audio = BootPlan {
            extra_append: token,
            ..audible
        };
        assert!(validate_plan(&admission, &live, &live_audio).is_err());
        // Guest screens own the serial line and the input.
        let answers = serial_shell::ConsoleAnswers {
            answers: &[],
            refusal: "never",
            line: serial_shell::AnswerLine::Serial,
        };
        let screened = || BootPlan {
            screens: Some(&steps),
            ..plan()
        };
        assert!(validate_plan(&admission, &direct, &screened()).is_ok());
        for other in [
            BootPlan {
                screen: Some(ScreenExpect {
                    what: "anything",
                    check: &check,
                }),
                ..screened()
            },
            BootPlan {
                shell: Some(&shell[..]),
                ..screened()
            },
            BootPlan {
                answers: Some(&answers),
                ..screened()
            },
            BootPlan {
                physical_input: Some(VolumeFrom::Unity),
                ..screened()
            },
        ] {
            assert!(validate_plan(&admission, &direct, &other).is_err());
        }
    }

    #[test]
    fn a_cut_plan_hands_td_vmm_its_marker_and_takes_status_3_as_the_cut() {
        assert_eq!(
            cut_args(true, "td-boot: transition step 2/6"),
            Some(["--cut-at", "td-boot: transition step 2/6"])
        );
        assert_eq!(cut_args(false, "marker"), None);
        assert!(cut_landed(true, true, Some(VMM_CUT_EXIT)));
        // Not before the marker, not another status, not without a cut.
        assert!(!cut_landed(true, false, Some(VMM_CUT_EXIT)));
        assert!(!cut_landed(true, true, Some(0)));
        assert!(!cut_landed(true, true, None));
        assert!(!cut_landed(false, true, Some(VMM_CUT_EXIT)));
    }
}
