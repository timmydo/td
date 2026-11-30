//! A diskless client guest for the seeded server. Only the public key goes
//! into the seed. The client learns the server's host key over the wire.
use super::{error, line, observe, End, Fingerprint, Guest, RecipeCheckRunner};
use std::{
    fs, io,
    os::{
        fd::OwnedFd,
        unix::{
            fs::OpenOptionsExt,
            net::{UnixDatagram, UnixStream},
        },
    },
    path::{Path, PathBuf},
    process::{Command, Stdio},
    time::Instant,
};
use td_engine::cpio::{Entry, Kind};

const INIT: &[u8] = br#"#!/bin/sh
set -e
export PATH=/bin HOME=/root USER=root
/bin/td-init mount -t devtmpfs dev /dev
/bin/td-init mount -t proc proc /proc
/bin/td-init mount -t sysfs sys /sys
/bin/td-netd up eth0
/bin/td-ssh-keygen -q -t ed25519 -N '' -f /run/stranger
account=$(/bin/td-util cat /root/account)
ssh() {
    /bin/td-ssh -F /dev/null -o BatchMode=yes -o IdentitiesOnly=yes -o StrictHostKeyChecking=accept-new -o UserKnownHostsFile=/run/known -i "$1" "${2:-$account}@192.0.2.2" id -un
}
who=$(ssh /root/metadata)
[ "$who" = "$account" ]
if [ -f /root/provisioned ]; then
    rc=0
    ssh /root/provisioned root > /run/refusal 2>&1 || rc=$?
    [ "$rc" = 255 ]
    [ "$(/bin/td-util cat /run/refusal)" = "root@192.0.2.2: Permission denied (publickey)." ]
    who=$(ssh /root/provisioned)
    [ "$who" = "$account" ]
fi
echo TD-PEER-LOGIN-OK
read host kind blob < /run/known
[ "$host" = 192.0.2.2 ]
[ "$kind" = ssh-ed25519 ]
echo "$kind $blob" > /run/server.pub
set -- $(/bin/td-ssh-keygen -l -f /run/server.pub)
echo "TD-PEER-HOSTKEY $2"
rc=0
ssh /run/stranger > /run/refusal 2>&1 || rc=$?
[ "$rc" = 255 ]
[ "$(/bin/td-util cat /run/refusal)" = "$account@192.0.2.2: Permission denied (publickey)." ]
echo TD-PEER-STRANGER-REFUSED
/bin/td-init reboot -f
"#;

const CLOUD_INIT: &[u8] = br#"#!/bin/sh
set -e
/bin/td-init mount -t devtmpfs dev /dev
/bin/td-init mount -t proc proc /proc
/bin/td-init mount -t sysfs sys /sys
/bin/td-netd up eth0
exec /bin/td-cloud-fixture "$provider"
"#;

pub(super) struct Service {
    guest: Guest,
    serial: UnixStream,
    start: Instant,
}
impl Service {
    pub(super) fn finish(&mut self) -> Result<(), String> {
        // The server has reached steady health. Cut the peer, then drain all
        // queued records so a rejection after the last expected request fails.
        self.guest
            .stop()
            .map_err(|e| error("stop metadata peer", e))?;
        let timeout = super::super::boot_timeout();
        observe(
            &mut self.serial,
            &["TD-CLOUD-PEER-EXCHANGES-OK"],
            End::Reboot,
            self.start,
            timeout,
            None,
        )?;
        Ok(())
    }
}

pub(super) struct Peer {
    pub(super) public_key: String,
    pub(super) cloud: Option<&'static str>,
    kernel: PathBuf,
    initrd: PathBuf,
}

pub(super) fn child(parent: &Path, leaf: &str) -> Result<PathBuf, String> {
    let parent = parent.to_str().ok_or("non-UTF-8 peer fixture path")?;
    line(format_args!("{parent}/{leaf}")).map(PathBuf::from)
}

pub(super) fn output(runner: &RecipeCheckRunner, recipe: &str) -> Result<PathBuf, String> {
    runner.prepare_recipe_target(recipe)?;
    let build = runner.build_plan(recipe)?;
    runner.ladder_out_from(&build, recipe)
}

fn file<'a>(name: &'a str, mode: u32, bytes: &'a [u8]) -> Entry<'a> {
    Entry {
        name,
        mode,
        kind: Kind::File(bytes),
    }
}

pub(super) fn keypair(keygen_path: &Path, private: &Path) -> Result<String, String> {
    let ok = Command::new(keygen_path)
        .env_clear()
        .args([
            "-q",
            "-t",
            "ed25519",
            "-C",
            "td-native-peer",
            "-N",
            "",
            "-f",
        ])
        .arg(private)
        .stdin(Stdio::null())
        .status()
        .map_err(|e| error("generate SSH client key", e))?;
    if !ok.success() {
        return Err(error("generate SSH client key", ok));
    }
    fs::read_to_string(private.with_extension("pub")).map_err(|e| error("read public key", e))
}

impl Peer {
    pub(super) fn prepare(
        runner: &RecipeCheckRunner,
        root: &Path,
        cloud: Option<(&'static str, &Path)>,
    ) -> Result<Self, String> {
        let (kernel, base) = super::super::build_kernel(runner)?;
        let read = |path: &Path| fs::read(path).map_err(|e| error("read SSH peer input", e));
        let tools = output(runner, "td-ssh")?;
        let ssh = read(&child(&tools, "bin/td-ssh")?)?;
        let keygen_path = child(&tools, "bin/td-ssh-keygen")?;
        let keygen = read(&keygen_path)?;
        let netd = read(&child(&output(runner, "td-netd")?, "bin/td-netd")?)?;
        let private = child(root, "metadata")?;
        let public_key = keypair(&keygen_path, &private)?;
        let secret = read(&private)?;
        let dir = |name| Entry {
            name,
            mode: 0o755,
            kind: Kind::Directory,
        };
        let archive = td_engine::cpio::build(&[
            dir("root"),
            dir("etc"),
            dir("run"),
            dir("sys"),
            dir("proc"),
            file("peer-init", 0o755, INIT),
            file(
                "root/account",
                0o644,
                if cloud.is_some() {
                    super::CLOUD_ACCOUNT.as_bytes()
                } else {
                    b"tester"
                },
            ),
            file("bin/td-ssh", 0o755, &ssh),
            file("bin/td-ssh-keygen", 0o755, &keygen),
            file("bin/td-netd", 0o755, &netd),
            file("root/metadata", 0o600, &secret),
            file("etc/passwd", 0o644, b"root:x:0:0:root:/root:/bin/sh\n"),
        ])?;
        let initrd = child(root, "peer.cpio")?;
        let mut input = fs::File::open(base).map_err(|e| error("open diskless initramfs", e))?;
        let mut dest = fs::OpenOptions::new()
            .create_new(true)
            .write(true)
            .mode(0o600)
            .open(&initrd)
            .map_err(|e| error("create private client archive", e))?;
        let len = io::copy(&mut input, &mut dest).map_err(|e| error("copy client initramfs", e))?;
        super::super::append_initramfs(
            &initrd,
            usize::try_from(len).map_err(|e| error("client archive size", e))?,
            &archive,
        )?;
        if let Some((_, baked)) = cloud {
            let fixture = output(runner, "td-cloud-fixture")?;
            let binary = read(&child(&fixture, "bin/td-cloud-fixture")?)?;
            let provisioned = read(baked)?;
            let extra = td_engine::cpio::build(&[
                file("cloud-init", 0o755, CLOUD_INIT),
                file("bin/td-cloud-fixture", 0o755, &binary),
                file("root/metadata.pub", 0o644, public_key.as_bytes()),
                file("root/provisioned", 0o600, &provisioned),
            ])?;
            let offset = dest
                .metadata()
                .map_err(|e| error("stat peer archive", e))?
                .len();
            super::super::append_initramfs(
                &initrd,
                usize::try_from(offset).map_err(|e| error("peer archive size", e))?,
                &extra,
            )?;
        }
        Ok(Self {
            cloud: cloud.map(|c| c.0),
            public_key,
            kernel,
            initrd,
        })
    }

    fn spawn(
        &self,
        vmm: &Path,
        append: &str,
        link: UnixDatagram,
    ) -> Result<(UnixStream, Guest), String> {
        let (serial, guest) = UnixStream::pair().map_err(|e| error("create client console", e))?;
        let child = Guest(
            Command::new(vmm)
                .arg(&self.kernel)
                .arg(&self.initrd)
                .args([append, "--net", "pair-client"])
                .stdin(Stdio::from(OwnedFd::from(link)))
                .stdout(Stdio::from(OwnedFd::from(guest)))
                .spawn()
                .map_err(|e| error("start SSH client guest", e))?,
        );
        Ok((serial, child))
    }

    pub(super) fn serve(
        &self,
        vmm: &Path,
        link: &UnixDatagram,
        provider: &str,
    ) -> Result<Service, String> {
        let args = line(format_args!(
            "console=ttyS0 panic=1 rdinit=/cloud-init provider={provider}"
        ))?;
        let link = link
            .try_clone()
            .map_err(|e| error("clone Ethernet endpoint", e))?;
        let (mut serial, guest) = self.spawn(vmm, &args, link)?;
        let start = Instant::now();
        observe(
            &mut serial,
            &["TD-CLOUD-PEER-LISTENING"],
            End::Cut,
            start,
            super::super::boot_timeout(),
            None,
        )?;
        Ok(Service {
            guest,
            serial,
            start,
        })
    }

    pub(super) fn login(
        &self,
        vmm: &Path,
        link: UnixDatagram,
        key: &Fingerprint,
    ) -> Result<(), String> {
        let (mut serial, mut child) =
            self.spawn(vmm, "console=ttyS0 panic=1 rdinit=/peer-init", link)?;
        let key = std::str::from_utf8(key).map_err(|e| error("server fingerprint", e))?;
        let expected = line(format_args!("TD-PEER-HOSTKEY {key}"))?;
        let start = Instant::now();
        let timeout = super::super::boot_timeout();
        observe(
            &mut serial,
            &["TD-PEER-LOGIN-OK", &expected, "TD-PEER-STRANGER-REFUSED"],
            End::Reboot,
            start,
            timeout,
            None,
        )?;
        child.wait_reset(start, timeout)
    }
}
