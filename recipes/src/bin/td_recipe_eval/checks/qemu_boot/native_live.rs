//! Firmware boots of the graphical installer and its detached target.
use super::*;
use native_console::error;
use native_server::{child, Guest};
use std::os::unix::net::UnixDatagram;
use td_engine::allocation::Alloc;

#[derive(Clone, Copy)]
pub(super) enum Monitor<'a> {
    Native(&'a Path),
    Qemu(&'a str),
}

impl Monitor<'_> {
    pub(super) fn boot(
        self,
        admission: &Alloc,
        source: BootSource<'_>,
        plan: BootPlan<'_>,
        scratch: &Path,
        timeout: Duration,
    ) -> Result<BootResult, String> {
        match self {
            Self::Qemu(qemu) => boot_source(admission, qemu, source, plan, scratch, timeout),
            Self::Native(vmm) => boot(admission, vmm, source, plan, timeout, None),
        }
    }
}

pub(super) fn boot(
    admission: &Alloc,
    vmm: &Path,
    source: BootSource<'_>,
    plan: BootPlan<'_>,
    timeout: Duration,
    link: Option<UnixDatagram>,
) -> Result<BootResult, String> {
    // The same closed token plans the QEMU path keeps: among them, the PDF
    // open evidence never shares a boot with Firefox's keyboard input.
    validate_boot_plan_tokens(plan.extra_append)?;
    let endpoints = native_console::Endpoints::new(admission, "td-live")?;
    let root = endpoints.files();
    let mut directory = [0; native_console::FD_PATH_BYTES];
    let sockets = endpoints.sockets(&mut directory)?;
    let mut command = Command::new(vmm);
    let disk = plan.disk.as_ref().ok_or("native desktop requires a disk")?;
    let screen = child(admission, sockets, "screen")?;
    let keyboard = child(admission, sockets, "keyboard")?;
    let serial = child(admission, sockets, "serial")?;
    let slot = child(admission, sockets, "pci-slot")?;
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
                .arg(disk.path)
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
            command.arg("--install-target").arg(disk.path);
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
                command.arg("--disk-ro").arg(decoy).arg("--install-target");
            } else {
                command.arg("--disk-rw");
            }
            command.arg(disk.path);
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
            None
        }
        _ => return Err(error(admission, "native desktop", "requires firmware")),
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
    let mut display = match plan.screen {
        Some(expect) => {
            let mut watch = ScreenWatch::native(expect, child(admission, sockets, "screen")?);
            watch.frame = native_console::reserve_frame(admission)?;
            Some(watch)
        }
        None => None,
    };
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
            return Err(error(admission, "native desktop exited early", status));
        }
        if plan.kill_on_marker
            && evidence.target
            && display.as_ref().is_none_or(|d| d.seen)
            && shell.as_ref().is_none_or(|s| s.done())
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
        reason
    })?;
    if let Some(shell) = &shell {
        shell.verify(&console)?;
    }
    Ok(BootResult {
        evidence,
        exited_clean: reset,
        marker_killed: !reset,
        reason: String::new(),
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
