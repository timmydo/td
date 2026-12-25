//! What each `apply` and `status` does, step by step. Every step reads
//! first, so a repeated command goes on where the last one stopped.
use super::api::{Api, State};
use super::resource::{self, Step};
use super::{dns, name, Profile, Result, OUTPUT};
use crate::parse;
use core::net::Ipv4Addr;
use std::fs::File;
use std::io::Write;
use std::os::unix::fs::FileExt;
use std::path::Path;
use td_json::arena::{Token, Value};

const NO_DISK: &str = "the data disk is missing, run apply bootstrap first";
const NO_IMAGE: &str = "the image is missing, run apply mail upload first";
const VHD: &str = "expected a fixed VHD of whole MiB, as build-server-image --vhd writes it";

pub(super) fn bootstrap(
    p: &Profile<'_>,
    user: &str,
    api: &mut Api<'_>,
    out: &mut impl Write,
) -> Result<()> {
    for provider in ["Microsoft.Compute", "Microsoft.Network"] {
        let mut url = [0; 256];
        let url = resource::provider_url(p, provider, &mut url)?;
        let registered = api.read(url, |v| {
            Ok(v.get("registrationState").and_then(|s| s.as_str()) == Some("Registered"))
        })?;
        if registered != Some(true) {
            return Err(
                "register Microsoft.Compute and Microsoft.Network in the subscription first",
            );
        }
    }
    for step in resource::bootstrap(user) {
        api.ensure(p, step)?;
    }
    writeln!(
        out,
        r#"{{"type":"bootstrapped","group":"{}{}","daily_account":"{user}"}}"#,
        resource::GROUP,
        p.namespace
    )
    .map_err(|_| OUTPUT)
}

/// The size of a fixed VHD file, footer included, once its footer agrees.
fn vhd(file: &File, size: u64) -> Option<u64> {
    let disk = size.checked_sub(512)?;
    let mut footer = [0; 512];
    file.read_exact_at(&mut footer, disk).ok()?;
    let word = |at: usize| {
        let bytes = footer.get(at..at.checked_add(4)?)?;
        Some(u32::from_be_bytes(bytes.try_into().ok()?))
    };
    let current = u64::from(word(48)?) << 32 | u64::from(word(52)?);
    let sum = footer
        .iter()
        .zip(0..)
        .filter(|(_, at)| !(64..68).contains(at))
        .fold(0u32, |sum, (&b, _)| sum.wrapping_add(u32::from(b)));
    (footer.starts_with(b"conectix")
        && word(60)? == 2
        && word(64)? == !sum
        && current == disk
        && disk.is_multiple_of(1 << 20)
        && disk >= 20 << 20)
        .then_some(size)
}

pub(super) fn upload(
    p: &Profile<'_>,
    path: &str,
    api: &mut Api<'_>,
    out: &mut impl Write,
) -> Result<()> {
    let base = Path::new(path).file_name().and_then(|n| n.to_str());
    if !path.starts_with('/') || base.and_then(|n| n.strip_suffix(".vhd")) != Some(p.image) {
        return Err("expected the absolute path of IMAGE.vhd, named as in the profile");
    }
    let (file, meta) =
        td_fs::open_real_file(Path::new(path), "image").map_err(|_| "cannot open the image")?;
    crate::context::check_file(&meta)?;
    let size = vhd(&file, meta.len()).ok_or(VHD)?;
    api.require(p, Step::Data, NO_DISK)?;
    let staging = Step::Upload(Some(size));
    let created = api.state(p, Step::Image)? == State::Absent;
    if created {
        api.discard(p, staging)?;
        api.ensure(p, staging)?;
        api.await_disk(p, staging, "ReadyToUpload")?;
        api.fill(p, staging, path, size)?;
        api.await_disk(p, staging, "Unattached")?;
    }
    api.ensure(p, Step::Image)?;
    api.discard(p, staging)?;
    writeln!(
        out,
        r#"{{"type":"image","image":"{}","bytes":{size},"created":{created}}}"#,
        p.image
    )
    .map_err(|_| OUTPUT)
}

fn member<'a>(v: Value<'a>, path: &[&str]) -> Option<Value<'a>> {
    path.iter().try_fold(v, |v, key| v.get(key))
}

/// Whether an existing machine was made from the profile's image.
fn current(p: &Profile<'_>, machine: Value<'_>) -> Result<bool> {
    let mut own = [0; 512];
    let own = resource::identity(p, Step::Image, &mut own)?;
    let image = ["properties", "storageProfile", "imageReference", "id"];
    member(machine, &image)
        .and_then(|v| v.as_str())
        .map(|id| id.eq_ignore_ascii_case(own))
        .ok_or("the machine names no image")
}

pub(super) fn provision(p: &Profile<'_>, api: &mut Api<'_>, out: &mut impl Write) -> Result<()> {
    api.require(p, Step::Data, NO_DISK)?;
    api.require(p, Step::Image, NO_IMAGE)?;
    let found = api.look(p, Step::Machine, |v| {
        let state = member(v, &["properties", "provisioningState"]);
        Ok((
            current(p, v)?,
            state.and_then(|s| s.as_str()) == Some("Deleting"),
        ))
    })?;
    match found {
        Some((true, false)) => (),
        Some((false, false)) => {
            return Err("the machine runs another image, use apply mail replace");
        }
        // None yet, or a replacement stopped after its deletion. The last
        // machine can hold the disk for a while after it is gone.
        _ => {
            api.gone(p, Step::Machine)?;
            api.await_disk(p, Step::Data, "Unattached")?;
        }
    }
    for &step in resource::PROVISION {
        api.ensure(p, step)?;
    }
    status(p, api, out)
}

/// Deletes the one machine the operator named and creates it again from
/// the profile's image. Everything that could stop the second half is
/// checked before the first.
pub(super) fn replace(
    p: &Profile<'_>,
    machine: &str,
    api: &mut Api<'_>,
    out: &mut impl Write,
) -> Result<()> {
    api.require(p, Step::Data, NO_DISK)?;
    api.require(p, Step::Image, NO_IMAGE)?;
    for &step in resource::PROVISION {
        if step != Step::Machine {
            api.require(p, step, "the network is incomplete, inspect status first")?;
        }
    }
    let mut kept = [0; 1024];
    let used = resource::attachments(p, &mut kept)?;
    let mut tokens = [Token::EMPTY; 64];
    let kept = parse(kept.get_mut(..used).ok_or(OUTPUT)?, &mut tokens)?;
    api.look(p, Step::Machine, |v| {
        let id = member(v, &["properties", "vmId"]).and_then(|v| v.as_str());
        if !id.is_some_and(|id| id.eq_ignore_ascii_case(machine)) {
            return Err("that is not the current machine, read status mail again");
        }
        if current(p, v)? {
            return Err("the machine already runs the profile's image");
        }
        if !super::api::matches(kept, v) {
            return Err("the machine would not leave its disks and address behind, refused");
        }
        Ok(())
    })?
    .ok_or("there is no machine to replace, use apply mail")?;
    if api.look(p, Step::System, |_| Ok(()))?.is_some() {
        return Err("this image has already served a machine, upload it under a new name");
    }
    api.delete(p, Step::Machine)?;
    provision(p, api, out)
}

fn address(p: &Profile<'_>, api: &mut Api<'_>) -> Result<Option<Ipv4Addr>> {
    let found = api.look(p, Step::Address, |v| {
        Ok(member(v, &["properties", "ipAddress"])
            .and_then(|v| v.as_str())
            .and_then(|ip| ip.parse().ok()))
    })?;
    Ok(found.flatten())
}

pub(super) fn status(p: &Profile<'_>, api: &mut Api<'_>, out: &mut impl Write) -> Result<()> {
    let mut ready = true;
    for step in [Step::Data, Step::Image].iter().chain(resource::PROVISION) {
        let state = api.state(p, *step)?;
        ready &= state == State::Ready;
        writeln!(
            out,
            r#"{{"type":"resource","kind":"{}","state":"{}"}}"#,
            step.kind(),
            state.word()
        )
        .map_err(|_| OUTPUT)?;
    }
    let address = address(p, api)?;
    let mut url = [0; 1024];
    let url = resource::running_url(p, &mut url)?;
    let known = api.read(url, |v| {
        let text = |path: &[&str]| member(v, path).and_then(|v| v.as_str());
        let id = text(&["properties", "vmId"])
            .filter(|id| id.len() == 36 && id.bytes().all(|b| b.is_ascii_hexdigit() || b == b'-'))
            .ok_or("the machine has no identifier")?;
        let image = text(&["properties", "storageProfile", "imageReference", "id"])
            .and_then(|id| id.rsplit('/').next())
            .filter(|image| name(image, 63))
            .unwrap_or("unknown");
        let power = member(v, &["properties", "instanceView", "statuses"])
            .and_then(|v| v.as_array())
            .and_then(|mut list| {
                list.find_map(|s| s.get("code")?.as_str()?.strip_prefix("PowerState/"))
            })
            .filter(|word| word.bytes().all(|b| b.is_ascii_alphabetic()))
            .unwrap_or("unknown");
        let ready = ready && power == "running" && address.is_some();
        write!(
            out,
            r#"{{"type":"status","ready":{ready},"machine_id":"{id}","image":"{image}","power":"{power}","#
        )
        .map_err(|_| OUTPUT)
    })?;
    if known.is_none() {
        write!(out, r#"{{"type":"status","ready":false,"#).map_err(|_| OUTPUT)?;
    }
    match address {
        Some(ip) => writeln!(out, r#""address":"{ip}","host":"{}"}}"#, p.host),
        None => writeln!(out, r#""address":null,"host":"{}"}}"#, p.host),
    }
    .map_err(|_| OUTPUT)
}

/// The records the operator sets by hand for `domain`.
pub(super) fn records(
    p: &Profile<'_>,
    domain: &str,
    api: &mut Api<'_>,
    out: &mut impl Write,
) -> Result<()> {
    if !dns(domain) {
        return Err("expected a lowercase domain");
    }
    let ip = address(p, api)?.ok_or("there is no public address yet, run apply mail first")?;
    writeln!(
        out,
        "{{\"type\":\"record\",\"name\":\"{host}\",\"kind\":\"A\",\"value\":\"{ip}\",\"ttl\":300}}\n{{\"type\":\"record\",\"name\":\"{domain}\",\"kind\":\"MX\",\"value\":\"10 {host}\",\"ttl\":300}}",
        host = p.host
    )
    .map_err(|_| OUTPUT)
}

#[cfg(test)]
#[allow(clippy::unwrap_used, clippy::indexing_slicing)]
mod tests {
    use super::*;

    fn footer(disk: u64) -> [u8; 512] {
        let mut bytes = [0; 512];
        bytes[..8].copy_from_slice(b"conectix");
        bytes[48..56].copy_from_slice(&disk.to_be_bytes());
        bytes[60..64].copy_from_slice(&2u32.to_be_bytes());
        let sum = bytes.iter().map(|&b| u32::from(b)).sum::<u32>();
        bytes[64..68].copy_from_slice(&(!sum).to_be_bytes());
        bytes
    }

    #[test]
    fn a_vhd_names_its_own_size() {
        const DISK: u64 = 24 << 20;
        let dir = td_fs::TempDir::new("azure-vhd").unwrap();
        let check = |disk: u64, footer: &[u8]| {
            let path = dir.join("disk.vhd");
            let file = File::create(&path).unwrap();
            file.set_len(disk).unwrap();
            file.write_all_at(footer, disk).unwrap();
            let file = File::open(&path).unwrap();
            vhd(&file, file.metadata().unwrap().len())
        };
        assert_eq!(check(DISK, &footer(DISK)), Some(DISK + 512));
        assert_eq!(check(DISK, &footer(DISK + 1)), None);
        assert_eq!(check(DISK + 512, &footer(DISK + 512)), None);
        assert_eq!(check(1 << 20, &footer(1 << 20)), None);
        assert_eq!(check(DISK, &[0; 512]), None);
        for at in [0, 63, 64, 100] {
            let mut bad = footer(DISK);
            bad[at] ^= 1;
            assert_eq!(check(DISK, &bad), None, "{at}");
        }
    }

    #[test]
    fn readback_ignores_additions_order_and_the_case_of_identifiers() {
        let same = |expected: &str, actual: &str| {
            let (mut a, mut b) = (expected.as_bytes().to_vec(), actual.as_bytes().to_vec());
            let (mut s, mut t) = ([Token::EMPTY; 64], [Token::EMPTY; 64]);
            super::super::api::matches(
                parse(&mut a, &mut s).unwrap(),
                parse(&mut b, &mut t).unwrap(),
            )
        };
        let rules = r#"{"r":[{"name":"a","n":1},{"name":"b","n":2}]}"#;
        assert!(same(
            rules,
            r#"{"r":[{"name":"b","n":2,"x":0},{"name":"a","n":1}],"etag":"y"}"#
        ));
        for other in [
            r#"{"r":[{"name":"a","n":1}]}"#,
            r#"{"r":[{"name":"a","n":1},{"name":"b","n":3}]}"#,
            r#"{"r":[{"name":"a","n":1},{"name":"b","n":2},{"name":"c","n":2}]}"#,
            r#"{"r":null}"#,
            "{}",
        ] {
            assert!(!same(rules, other), "{other}");
        }
        assert!(same(
            r#"{"id":"/subscriptions/a/B"}"#,
            r#"{"id":"/subscriptions/A/b"}"#
        ));
        assert!(!same(
            r#"{"id":"/subscriptions/a/B"}"#,
            r#"{"id":"/subscriptions/a/c"}"#
        ));
        assert!(!same(r#"{"key":"aB"}"#, r#"{"key":"ab"}"#));
        assert!(!same(r#"{"on":true}"#, r#"{"on":false}"#));
        let standard = r#"{"securityProfile":{"securityType":"Standard"}}"#;
        assert!(same(standard, "{}"));
        assert!(!same(
            standard,
            r#"{"securityProfile":{"securityType":"TrustedLaunch"}}"#
        ));
    }
}
