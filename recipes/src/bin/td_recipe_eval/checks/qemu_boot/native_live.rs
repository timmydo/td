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

/// What a direct boot adds beyond its plan: the private network link,
/// td's TPM over a state file, and ACPI for a guest that powers off. A
/// suspending plan or a TPM brings ACPI by itself.
#[derive(Default)]
pub(super) struct Machine<'a> {
    pub(super) link: Option<UnixDatagram>,
    pub(super) tpm: Option<&'a Path>,
    pub(super) acpi: bool,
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

pub(super) fn boot(
    admission: &Alloc,
    vmm: &Path,
    source: BootSource<'_>,
    plan: BootPlan<'_>,
    timeout: Duration,
    machine: Machine<'_>,
) -> Result<BootResult, String> {
    let Machine { link, tpm, acpi } = machine;
    let tpm = tpm_state(tpm, plan.tpm_socket)?;
    // The same closed token plans the QEMU path keeps: among them, the PDF
    // open evidence never shares a boot with Firefox's keyboard input.
    validate_boot_plan_tokens(plan.extra_append)?;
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
        } => {
            let copy = child(admission, root, "vars.fd")?;
            efi::copy_input(vars, &copy)?;
            efi::boot_entry(&copy, LIVE_ENTRY, &firmware_options(plan.extra_append))?;
            command
                .arg("--ovmf")
                .arg(code)
                .arg(copy)
                .arg("--cdrom-ro")
                .arg(required()?.path)
                .arg("--install-target")
                .arg(&target.path);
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
                if audio.hotplug {
                    command.args(["--sound-hotplug", "pci-slot"]);
                }
            } else if let Some(wav) = &audio_path {
                command.arg("--sound").arg(wav);
            } else if plan.audio {
                command.args(["--sound", "silent"]);
            }
            if link.is_some() {
                command.args(["--net", "feed-guest"]);
            }
            if wakes || acpi || tpm.is_some() {
                command.arg("--acpi");
            }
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
        ctl.qmp = Some(PhysicalSeat::Native {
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
    // Owed once, and only to a plan that asked for the PDF open evidence.
    let mut pdf_card_owed = plan
        .extra_append
        .split_ascii_whitespace()
        .any(|token| token == PDF_OPEN_CMDLINE_TOKEN);
    let mut shell = plan.shell.map(serial_shell::SerialShell::new);
    let mut screens = match plan.screens {
        Some(steps) => Some(guest_screens::ScreenSteps::new(
            steps,
            guest_screens::Display::Native {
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
    if let Some(report) = screens.as_ref().and_then(|s| s.report()).filter(|_| wakes) {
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
            if let Some(report) = steps.report().filter(|_| wakes) {
                report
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
    let report = match screens.as_ref().and_then(|s| s.report()).filter(|_| wakes) {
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
            format_args!(": {}", ConsoleLines(last_lines(&console, 100))),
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
