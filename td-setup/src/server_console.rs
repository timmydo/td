//! Fresh server installation on the local console. The broker hands the
//! unprivileged wizard its service socket and an already-open console.
use crate::outcome::Ending;
use crate::service::{Answer, Service, Stage, Standing};
use std::fs::File;
use std::io::{self, BufRead, BufReader, Write};
use std::os::fd::AsFd;
use td_install::installation_plan::{Candidate, Contents, Destination, Settings, Storage};
use td_install::server_access::Access;

fn line<'a>(input: &mut impl BufRead, storage: &'a mut [u8]) -> io::Result<&'a str> {
    let mut length = 0;
    loop {
        let chunk = input.fill_buf()?;
        if chunk.is_empty() {
            return Err(io::Error::new(
                io::ErrorKind::UnexpectedEof,
                "console closed",
            ));
        }
        let end = chunk.iter().position(|b| *b == b'\n');
        let bytes = chunk
            .get(..end.unwrap_or(chunk.len()))
            .ok_or_else(|| io::Error::other("input length"))?;
        let target = storage
            .get_mut(length..)
            .and_then(|s| s.get_mut(..bytes.len()))
            .ok_or_else(|| io::Error::other("console input too long"))?;
        target.copy_from_slice(bytes);
        length += bytes.len();
        let consumed = bytes.len() + usize::from(end.is_some());
        input.consume(consumed);
        if end.is_some() {
            let text = storage
                .get(..length)
                .and_then(|s| std::str::from_utf8(s).ok())
                .ok_or_else(|| io::Error::other("invalid console input"))?;
            return Ok(text.trim_end_matches('\r'));
        }
    }
}

fn disk(out: &mut impl Write, d: &Destination, contents: &Contents) -> io::Result<()> {
    writeln!(
        out,
        "/dev/{}  {} bytes  device {:?}  sequence {}  sector {}  removable {}",
        d.name(),
        d.capacity(),
        d.number(),
        d.sequence(),
        d.sector(),
        d.removable()
    )?;
    writeln!(out, "  contents {}", contents.words())?;
    for (label, value) in [
        ("model", d.model()),
        ("serial", d.serial()),
        ("WWID", d.wwid()),
    ] {
        if let Some(value) = value {
            write!(out, "  {label} ")?;
            for byte in value.bytes().flat_map(std::ascii::escape_default) {
                out.write_all(&[byte])?;
            }
            writeln!(out)?;
        }
    }
    Ok(())
}

fn confirmed(answer: &str, disk: &str, challenge: u32) -> bool {
    answer
        .strip_prefix("ERASE ")
        .and_then(|s| s.split_once(' '))
        .is_some_and(|(name, code)| {
            name == disk
                && code.len() == 8
                && code.bytes().all(|b| b.is_ascii_hexdigit())
                && u32::from_str_radix(code, 16) == Ok(challenge)
        })
}

pub fn run() -> io::Result<()> {
    let mut service = Service::inherited()?;
    let mut input = BufReader::new(File::from(io::stdout().as_fd().try_clone_to_owned()?));
    let mut out = io::stdout().lock();
    let access = Access::read()?;
    let err = io::Error::other;
    let unexpected = || io::Error::other("unexpected installation service response");
    writeln!(out, "\nTD Server installation")?;
    let mut bytes = [0; 128];
    let (mut plan, contents) = loop {
        writeln!(out, "Eligible disks")?;
        service.destinations().map_err(err)?;
        let Answer::Destinations(disks) = service.wait()? else {
            return Err(unexpected());
        };
        for d in &disks {
            disk(&mut out, &d.disk, &d.contents)?;
        }
        if disks.is_empty() {
            writeln!(out, "No eligible destination disk.")?;
            return Ok(());
        }
        writeln!(
            out,
            "Enter the destination kernel name (for example vda), or press Return to cancel."
        )?;
        let position = loop {
            let selected = line(&mut input, &mut bytes)?;
            if selected.is_empty() {
                writeln!(out, "Installation cancelled.")?;
                return Ok(());
            }
            if let Some(position) = disks
                .iter()
                .position(|listed| listed.disk.name() == selected)
            {
                break position;
            }
            writeln!(
                out,
                "Unknown disk. Enter a listed kernel name, or Return to cancel."
            )?;
        };
        let Candidate {
            disk: destination,
            contents,
        } = disks.into_iter().nth(position).ok_or_else(unexpected)?;
        service.timezones().map_err(err)?;
        let Answer::Timezones(zones) = service.wait()? else {
            return Err(unexpected());
        };
        writeln!(out, "Hostname [td-server]")?;
        let mut name = [0; 64];
        let name = line(&mut input, &mut name)?;
        let hostname = if name.is_empty() { "td-server" } else { name };
        let settings = loop {
            writeln!(out, "Time zone [Etc/UTC], or CANCEL")?;
            let timezone = line(&mut input, &mut bytes)?;
            if timezone == "CANCEL" {
                return Ok(());
            }
            let timezone = if timezone.is_empty() {
                "Etc/UTC"
            } else {
                timezone
            };
            if !zones.iter().any(|zone| zone == timezone) {
                writeln!(
                    out,
                    "Unknown time zone. Enter an IANA name, e.g. Europe/London."
                )?;
                continue;
            }
            break Settings::new(access.records()?.0, hostname, "us", timezone);
        };
        let settings = match settings {
            Ok(s) => s,
            Err(why) => {
                writeln!(out, "{why}. Select the disk to retry.")?;
                continue;
            }
        };
        service.propose(destination, settings, false).map_err(err)?;
        match service.wait()? {
            Answer::Reviewed(plan) => break (plan, contents),
            Answer::Refused(why) => writeln!(out, "{why}. Select a disk to retry.")?,
            _ => return Err(unexpected()),
        }
    };
    let nonce = loop {
        writeln!(out, "\nErase this entire disk and install TD Server")?;
        disk(&mut out, plan.destination(), &contents)?;
        writeln!(
            out,
            "Hostname {}  time zone {}  keyboard {}  storage {:?}",
            plan.settings().hostname(),
            plan.settings().timezone(),
            plan.settings().keyboard(),
            plan.storage()
        )?;
        write!(out, "Deployment ")?;
        for byte in plan.deployment() {
            write!(out, "{byte:02x}")?;
        }
        writeln!(out, "\nSSH access")?;
        access.describe(&mut out)?;
        let alternative = match (plan.basis().storage(), plan.storage()) {
            (Storage::DeviceBound, Storage::DeviceBound) => {
                writeln!(out,"Encryption binds this disk to its TPM. The recovery key will be displayed on this console and may be captured in serial logs. Type UNENCRYPTED to review without encryption.")?;
                Some(("UNENCRYPTED", true))
            }
            (Storage::DeviceBound, Storage::Unencrypted) => {
                writeln!(
                    out,
                    "The disk will be unencrypted. Type ENCRYPTED to review with TPM binding."
                )?;
                Some(("ENCRYPTED", false))
            }
            _ => {
                writeln!(out, "The disk will be unencrypted on this machine.")?;
                None
            }
        };
        let nonce = *plan.nonce();
        let challenge = u32::from_be_bytes(*nonce.first_chunk().ok_or_else(unexpected)?);
        writeln!(
            out,
            "To erase the reviewed disk, type ERASE {} {challenge:08x}. Return cancels.",
            plan.destination().name()
        )?;
        out.flush()?;
        let answer = line(&mut input, &mut bytes)?;
        if confirmed(answer, plan.destination().name(), challenge) {
            break nonce;
        }
        service.withdraw(nonce).map_err(err)?;
        if !matches!(service.wait()?, Answer::Withdrawn) {
            return Err(unexpected());
        }
        if let Some((_, unencrypted)) = alternative.filter(|(word, _)| answer == *word) {
            let (destination, settings) = plan.into_proposal();
            service
                .propose(destination, settings, unencrypted)
                .map_err(err)?;
            plan = match service.wait()? {
                Answer::Reviewed(plan) => plan,
                Answer::Refused(why) => return Err(io::Error::other(why)),
                _ => return Err(unexpected()),
            };
            continue;
        }
        writeln!(out, "Installation cancelled.")?;
        return Ok(());
    };
    service.execute(*plan).map_err(err)?;
    let mut state = service.wait()?;
    let mut previous = None;
    loop {
        let Answer::Standing(Standing::Review { nonce: id, stage }) = state else {
            return Err(unexpected());
        };
        if id != nonce {
            return Err(unexpected());
        }
        match stage {
            Stage::Running(phase) if previous != Some(stage) => writeln!(out, "{}", phase.label())?,
            Stage::Failed(failure) => return Err(io::Error::other(failure.explanation())),
            Stage::Abandoned(reason) => return Err(io::Error::other(reason)),
            Stage::Recovery if previous != Some(stage) => {
                service.recovery_key(nonce).map_err(err)?;
                let Answer::RecoveryKey(key) = service.wait()? else {
                    return Err(unexpected());
                };
                writeln!(out, "Keep this disk recovery key privately. Anyone with console access can see it.\n{}", key.display().as_str())?;
                writeln!(
                    out,
                    "Type KEPT after storing the key. Leaving now withdraws the installation."
                )?;
                if line(&mut input, &mut bytes)? != "KEPT" {
                    return Err(io::Error::other("recovery key unconfirmed"));
                }
                service.acknowledge_recovery(nonce).map_err(err)?;
                if !matches!(service.wait()?, Answer::Acknowledged) {
                    return Err(unexpected());
                }
            }
            Stage::Complete => break,
            _ => {}
        }
        previous = Some(stage);
        std::thread::sleep(std::time::Duration::from_millis(250));
        service.status().map_err(err)?;
        state = service.wait()?;
    }
    writeln!(
        out,
        "Installation complete. Type POWEROFF or REBOOT, or press Return to stay here."
    )?;
    writeln!(
        out,
        "Remove the ISO after power-off or when the firmware startup screen returns."
    )?;
    let ending = match line(&mut input, &mut bytes)? {
        "POWEROFF" => Some(Ending::PowerOff),
        "REBOOT" => Some(Ending::Restart),
        _ => None,
    };
    if let Some(ending) = ending {
        service.end(nonce, ending).map_err(err)?;
        if !matches!(service.wait()?, Answer::Ending(_)) {
            return Err(unexpected());
        }
    }
    Ok(())
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn confirmation_requires_the_reviewed_name_and_fresh_challenge() {
        for answer in [
            "",
            "ERASE vda",
            "ERASE vda 12345679",
            "ERASE vdb 12345678",
            "ERASE vda +2345678",
        ] {
            assert!(!confirmed(answer, "vda", 0x12345678));
        }
        assert!(confirmed("ERASE vda 00cd1234", "vda", 0xcd1234));
    }

    #[test]
    fn eof_and_overlong_input_never_synthesize_an_answer() {
        let mut storage = [0; 4];
        assert!(line(&mut &b"vda"[..], &mut storage).is_err());
        assert!(line(&mut &b"01234\n"[..], &mut storage).is_err());
        assert_eq!(line(&mut &b"vda\r\n"[..], &mut storage).ok(), Some("vda"));
    }
}
