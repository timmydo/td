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
use td_engine::allocation::Alloc;
use td_engine::cpio::{Entry, Kind};

/// Bytes that are not their own neighbours, so a dropped or repeated block shows.
fn payload(admission: &Alloc) -> Result<Vec<u8>, String> {
    let mut bytes = td_engine::allocation::filled_vec(admission, 2 * 1024 * 1024, 0)
        .map_err(|_| String::new())?;
    let mut state = 0xcbf2_9ce4_8422_2325u64;
    for byte in &mut bytes {
        state = state.wrapping_mul(0x0000_0100_0000_01b3) ^ (state >> 29);
        *byte = state as u8;
    }
    Ok(bytes)
}

const INIT: &[u8] = br#"#!/bin/sh
set -e
export PATH=/bin HOME=/root USER=root
/bin/td-init mount -t devtmpfs dev /dev
/bin/td-init mount -t proc proc /proc
/bin/td-init mount -t sysfs sys /sys
/bin/td-netd up eth0
/bin/td-ssh-keygen -q -t ed25519 -N '' -f /run/stranger
account=$(/bin/td-util cat /root/account)
transport() {
    if [ -f /run/openssh ]; then
        /run/ld-linux-x86-64.so.2 --library-path /run /run/openssh -o LogLevel=ERROR "$@"
    else
        /bin/td-ssh "$@"
    fi
}
client() {
    transport -F /dev/null -o BatchMode=yes -o IdentitiesOnly=yes -o StrictHostKeyChecking=accept-new -o UserKnownHostsFile=/run/known "$@"
}
ssh() {
    client -i "$1" "${2:-$account}@192.0.2.2" id -un
}
cr=$(/bin/td-util printf '\r')
refused() {
    rc=0
    diagnostic=$(ssh "$1" "$2" 2>&1) || rc=$?
    [ "$rc" = 255 ] && [ "${diagnostic%"$cr"}" = "$2@192.0.2.2: Permission denied (publickey)." ]
}
who=$(ssh /root/metadata)
[ "$who" = "$account" ]
identity=/root/metadata
if [ -f /run/openssh ]; then [ -f /root/provisioned ]; fi
if [ -f /root/provisioned ]; then
    identity=/root/provisioned
    who=$(ssh "$identity")
    [ "$who" = "$account" ]
fi
refused "$identity" root
echo TD-PEER-LOGIN-OK
read host kind blob < /run/known
[ "$host" = 192.0.2.2 ]
[ "$kind" = ssh-ed25519 ]
echo "$kind $blob" > /run/server.pub
set -- $(/bin/td-ssh-keygen -l -f /run/server.pub)
echo "TD-PEER-HOSTKEY $2"
refused /run/stranger "$account"
echo TD-PEER-STRANGER-REFUSED
if [ -f /root/probe ]; then
    primary() { client -i "$identity" "$account@192.0.2.2" "$@"; }
    refused "$identity" td-git
    refused /root/operator "$account"
    primary 'umask 077 && /bin/cat > operator' < /root/operator
    primary 'umask 077 && /bin/cat > probe && /bin/chmod 0700 probe' < /root/probe
    if [ -n "${forge_action:-}" ]; then
        primary './probe steady' </dev/null
        if [ "$forge_action" = rollback ]; then /root/probe rollback; fi
    else
        primary './probe' </dev/null
    fi
    echo TD-FORGE-OK
fi
if [ -n "${mail_action:-}" ]; then . /root/mail; fi
if [ -f /root/session-payload ]; then
    session() { client -i "$identity" -l "$account" "$@"; }
    status=$(session 192.0.2.2 '/bin/td-svc status sshd && /bin/cat /var/log/svc/sshd.log >/dev/null')
    case "$status" in "sshd "*" pid="*" failures="*) ;; *) exit 1 ;; esac
    rc=0
    session 192.0.2.2 '/bin/td-svc stop sshd' > /run/stop-out 2> /run/stop-err || rc=$?
    [ "$rc" = 1 ]
    case "$(/bin/td-util cat /run/stop-err)" in *"/run/td-svc/control: Permission denied"*) ;; *) exit 1 ;; esac
    echo TD-PEER-SERVICE-OBSERVED
    session 192.0.2.2 'umask 077 && /bin/mkdir -p .ssh && /bin/cat >> .ssh/authorized_keys' < /run/stranger.pub
    who=$(ssh /run/stranger)
    [ "$who" = "$account" ]
    if [ -f /root/admin ]; then
        refused "$identity" td-admin
        refused /root/admin "$account"
        if [ -f /root/installed ]; then
            response=$(client -i /root/admin td-admin@192.0.2.2 status)
            [ "$response" = "No update has been requested." ]
            queued=$(client -i /root/admin td-admin@192.0.2.2 update-from-source --no-reboot)
            [ "$queued" = "$(/bin/td-util printf 'job 1: queued source-update\nreboot false')" ]
            report=$(client -i /root/admin td-admin@192.0.2.2 status 1)
            case "$report" in "job 1:"*) ;; *) exit 1 ;; esac
            admin_marker=TD-PEER-INSTALLED-ADMIN-OK
        else
            refused /root/admin td-admin
            admin_marker=TD-PEER-LIVE-ADMIN-REFUSED
        fi
    fi
    echo TD-PEER-ACCOUNT-KEY-OK
    pty=$(session -tt 192.0.2.2 '/bin/td-util readlink /proc/self/fd/0' </dev/null)
    case "$pty" in /dev/pts/[0-9]*) ;; *) exit 1 ;; esac
    echo TD-PEER-PTY-OK
    session -v -o RekeyLimit=1M 192.0.2.2 '/bin/tee copied-payload' < /root/session-payload > /run/echoed 2> /run/rekey
    /bin/td-util cmp /root/session-payload /run/echoed
    rekeyed=no
    initial=no
    while read -r level action count unit; do
        count=${count%"$cr"}
        if [ "$level $action $count" = 'debug1: SSH2_MSG_NEWKEYS sent' ] && [ -z "$unit" ]; then
            if [ "$initial" = yes ]; then rekeyed=openssh; fi
            initial=yes
        fi
        if [ "$level" = debug1: ] && [ "$action" = rekeyed ] && [ "$unit" = times ] && [ "$count" -gt 0 ]; then rekeyed=yes; fi
    done < /run/rekey
    [ "$rekeyed" != no ]
    session 192.0.2.2 '/bin/cat copied-payload && /bin/rm copied-payload' > /run/received
    /bin/td-util cmp /root/session-payload /run/received
    if [ "$rekeyed" = openssh ]; then
        echo TD-PEER-OPENSSH-REKEY-COPY-OK
    else
        echo TD-PEER-REKEY-COPY-OK
    fi
    if [ -n "${admin_marker:-}" ]; then echo "$admin_marker"; fi
fi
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
    pub(super) fn finish(&mut self, admission: &Alloc) -> Result<(), String> {
        // The server has reached steady health. Cut the peer, then drain all
        // queued records so a rejection after the last expected request fails.
        self.guest
            .stop()
            .map_err(|e| error(admission, "stop metadata peer", e))?;
        let timeout = super::super::boot_timeout();
        observe(
            admission,
            &mut self.serial,
            &["TD-CLOUD-PEER-EXCHANGES-OK"],
            End::Reboot,
            self.start,
            timeout,
            super::Checks::Fixture(None),
        )?;
        Ok(())
    }
}

#[derive(Clone, Copy)]
pub(super) enum Forge {
    Recovery,
    Readback,
    Rollback,
}

pub(super) struct Peer {
    pub(super) public_key: String,
    pub(super) cloud: Option<&'static str>,
    kernel: PathBuf,
    initrd: PathBuf,
    session_marker: Option<&'static str>,
    admin_marker: Option<&'static str>,
    pub(super) forge: Option<Forge>,
    pub(super) mail: Option<super::mail::Mail>,
}

pub(in super::super) use super::super::fixture_path as child;

pub(in super::super) fn output(
    runner: &RecipeCheckRunner,
    recipe: &str,
) -> Result<PathBuf, String> {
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

pub(in super::super) fn keypair(
    admission: &Alloc,
    keygen_path: &Path,
    private: &Path,
) -> Result<String, String> {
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
        .map_err(|e| error(admission, "generate SSH client key", e))?;
    if !ok.success() {
        return Err(error(admission, "generate SSH client key", ok));
    }
    fs::read_to_string(private.with_extension("pub"))
        .map_err(|e| error(admission, "read public key", e))
}

impl Peer {
    pub(super) fn prepare(
        runner: &RecipeCheckRunner,
        root: &Path,
        account: &str,
        cloud: Option<(&'static str, &Path)>,
    ) -> Result<Self, String> {
        let (kernel, base) = super::super::build_kernel(runner)?;
        let read = |path: &Path| {
            fs::read(path).map_err(|e| error(runner.admission, "read SSH peer input", e))
        };
        let tools = output(runner, "td-ssh")?;
        let ssh = read(&child(runner.admission, &tools, "bin/td-ssh")?)?;
        let keygen_path = child(runner.admission, &tools, "bin/td-ssh-keygen")?;
        let keygen = read(&keygen_path)?;
        let netd = read(&child(
            runner.admission,
            &output(runner, "td-netd")?,
            "bin/td-netd",
        )?)?;
        let private = child(runner.admission, root, "metadata")?;
        let public_key = keypair(runner.admission, &keygen_path, &private)?;
        let secret = read(&private)?;
        let dir = |name| Entry {
            name,
            mode: 0o755,
            kind: Kind::Directory,
        };
        let archive = super::super::fixture_archive(
            runner.admission,
            &[
                dir("root"),
                dir("etc"),
                dir("run"),
                dir("sys"),
                dir("proc"),
                file("peer-init", 0o755, INIT),
                file("root/account", 0o644, account.as_bytes()),
                file("bin/td-ssh", 0o755, &ssh),
                file("bin/td-ssh-keygen", 0o755, &keygen),
                file("bin/td-netd", 0o755, &netd),
                file("root/metadata", 0o600, &secret),
                file("etc/passwd", 0o644, b"root:x:0:0:root:/root:/bin/sh\n"),
            ],
        )?;
        let initrd = child(runner.admission, root, "peer.cpio")?;
        let mut input = fs::File::open(base)
            .map_err(|e| error(runner.admission, "open diskless initramfs", e))?;
        let mut dest = fs::OpenOptions::new()
            .create_new(true)
            .write(true)
            .mode(0o600)
            .open(&initrd)
            .map_err(|e| error(runner.admission, "create private client archive", e))?;
        let len = io::copy(&mut input, &mut dest)
            .map_err(|e| error(runner.admission, "copy client initramfs", e))?;
        super::super::append_initramfs(
            runner.admission,
            &initrd,
            usize::try_from(len).map_err(|e| error(runner.admission, "client archive size", e))?,
            &archive,
        )?;
        if let Some((_, baked)) = cloud {
            let fixture = output(runner, "td-cloud-fixture")?;
            let binary = read(&child(runner.admission, &fixture, "bin/td-cloud-fixture")?)?;
            let provisioned = read(baked)?;
            let extra = super::super::fixture_archive(
                runner.admission,
                &[
                    file("cloud-init", 0o755, CLOUD_INIT),
                    file("bin/td-cloud-fixture", 0o755, &binary),
                    file("root/metadata.pub", 0o644, public_key.as_bytes()),
                    file("root/provisioned", 0o600, &provisioned),
                ],
            )?;
            let offset = dest
                .metadata()
                .map_err(|e| error(runner.admission, "stat peer archive", e))?
                .len();
            super::super::append_initramfs(
                runner.admission,
                &initrd,
                usize::try_from(offset)
                    .map_err(|e| error(runner.admission, "peer archive size", e))?,
                &extra,
            )?;
        }
        Ok(Self {
            cloud: cloud.map(|c| c.0),
            public_key,
            kernel,
            initrd,
            session_marker: None,
            admin_marker: None,
            forge: None,
            mail: None,
        })
    }

    pub(super) fn published(
        runner: &RecipeCheckRunner,
        root: &Path,
        account: &str,
        baked: Option<&Path>,
    ) -> Result<Self, String> {
        let archive = {
            let payload = payload(runner.admission)?;
            super::super::fixture_archive(
                runner.admission,
                &[file("root/session-payload", 0o400, &payload)],
            )?
        };
        let mut peer = Self::prepare(runner, root, account, None)?;
        peer.append_archive(runner.admission, &archive)?;
        drop(archive);
        peer.session_marker = Some("TD-PEER-REKEY-COPY-OK");
        if let Some(baked) = baked {
            let read = |path: &Path| {
                fs::read(path).map_err(|e| error(runner.admission, "read stock SSH peer input", e))
            };
            let ssh = read(&child(
                runner.admission,
                &output(runner, "openssh-x86-64")?,
                "bin/ssh",
            )?)?;
            let glibc = child(
                runner.admission,
                &output(runner, "glibc-x86-64")?,
                crate::checks::rust_toolchain::GLIBC_STAGE,
            )?;
            let loader = read(&child(
                runner.admission,
                &glibc,
                "lib/ld-linux-x86-64.so.2",
            )?)?;
            let libc = read(&child(runner.admission, &glibc, "lib/libc.so.6")?)?;
            let secret = read(baked)?;
            peer.append_archive(
                runner.admission,
                &super::super::fixture_archive(
                    runner.admission,
                    &[
                        file("run/openssh", 0o755, &ssh),
                        file("run/ld-linux-x86-64.so.2", 0o755, &loader),
                        file("run/libc.so.6", 0o755, &libc),
                        file("root/provisioned", 0o600, &secret),
                    ],
                )?,
            )?;
            peer.session_marker = Some("TD-PEER-OPENSSH-REKEY-COPY-OK");
        }
        Ok(peer)
    }

    pub(super) fn provision_forge(
        &mut self,
        runner: &RecipeCheckRunner,
        root: &Path,
    ) -> Result<String, String> {
        let admission = runner.admission;
        let private = child(admission, root, "operator")?;
        let keygen = child(admission, &output(runner, "td-ssh")?, "bin/td-ssh-keygen")?;
        let key = keypair(admission, &keygen, &private)?;
        let secret = fs::read(private).map_err(|e| error(admission, "read fixture key", e))?;
        let probe = fs::read(child(
            admission,
            &output(runner, "td-forge-test")?,
            "bin/probe",
        )?)
        .map_err(|e| error(admission, "read forge probe", e))?;
        self.append_archive(
            admission,
            &super::super::fixture_archive(
                admission,
                &[
                    file("root/operator", 0o600, &secret),
                    file("root/probe", 0o500, &probe),
                ],
            )?,
        )?;
        self.forge = Some(Forge::Recovery);
        Ok(key)
    }

    pub(super) fn forge_rollback(
        &mut self,
        admission: &Alloc,
        key: &Path,
        current: &str,
        previous: &str,
    ) -> Result<(), String> {
        let secret = fs::read(key).map_err(|e| error(admission, "read rollback key", e))?;
        let receipt = line(
            admission,
            format_args!(
                "job 1: rolled back\ncurrent {current}\nprevious {previous}\nreboot false\n"
            ),
        )?;
        self.append_archive(
            admission,
            &super::super::fixture_archive(
                admission,
                &[
                    file("root/rollback", 0o600, &secret),
                    file("root/receipt", 0o400, receipt.as_bytes()),
                ],
            )?,
        )?;
        self.forge = Some(Forge::Rollback);
        Ok(())
    }

    pub(super) fn provision_admin(
        &mut self,
        runner: &RecipeCheckRunner,
        root: &Path,
    ) -> Result<(String, [String; 2]), String> {
        let admission = runner.admission;
        let private = child(admission, root, "installer-admin")?;
        let keygen = child(admission, &output(runner, "td-ssh")?, "bin/td-ssh-keygen")?;
        let key = keypair(admission, &keygen, &private)?;
        let secret =
            fs::read(private).map_err(|e| error(admission, "read private admin fixture", e))?;
        self.append_archive(
            admission,
            &super::super::fixture_archive(admission, &[file("root/admin", 0o600, &secret)])?,
        )?;
        self.admin_marker = Some("TD-PEER-LIVE-ADMIN-REFUSED");
        let grant = |account: &str, name| {
            let output = Command::new(&keygen)
                .args(["-l", "-f"])
                .arg(child(admission, root, name)?)
                .output()
                .map_err(|e| error(admission, "fingerprint fixture grant", e))?;
            let fingerprint = std::str::from_utf8(&output.stdout)
                .ok()
                .and_then(|s| s.split_ascii_whitespace().nth(1))
                .filter(|s| {
                    output.status.success()
                        && s.starts_with("SHA256:")
                        && s.len() == super::super::SHA256_FINGERPRINT_LEN
                })
                .ok_or("fixture keygen did not identify the public key")?;
            line(admission, format_args!("{account}  {fingerprint}"))
        };
        Ok((
            key,
            [
                grant("hedy", "metadata.pub")?,
                grant(
                    "td-admin (updates, rollback and reboot)",
                    "installer-admin.pub",
                )?,
            ],
        ))
    }

    /// Keys for the mail server's operator, its backup and td-admin, and what
    /// the peer does with them. Returns the public ones of the first and the
    /// last: the operator gives the server the second.
    pub(super) fn provision_mail(
        &self,
        runner: &RecipeCheckRunner,
        root: &Path,
        script: &[u8],
    ) -> Result<[String; 2], String> {
        let admission = runner.admission;
        let read =
            |path: &Path| fs::read(path).map_err(|e| error(admission, "read mail peer input", e));
        let keygen = child(admission, &output(runner, "td-ssh")?, "bin/td-ssh-keygen")?;
        let key = |name| {
            let private = child(admission, root, name)?;
            let public = keypair(admission, &keygen, &private)?;
            Ok::<_, String>((public, read(&private)?))
        };
        let (operator, operator_secret) = key("mail-operator")?;
        let (backup, backup_secret) = key("mail-backup")?;
        let (admin, admin_secret) = key("mail-admin")?;
        let database = output(runner, "td-db-server")?;
        let database = read(&child(admission, &database, "bin/td-db-server")?)?;
        self.append_archive(
            admission,
            &super::super::fixture_archive(
                admission,
                &[
                    file("root/mail", 0o400, script),
                    file("root/mail-operator", 0o600, &operator_secret),
                    file("root/mail-backup", 0o600, &backup_secret),
                    file("root/mail-backup.pub", 0o400, backup.as_bytes()),
                    file("root/mail-admin", 0o600, &admin_secret),
                    file("bin/td-db-server", 0o755, &database),
                ],
            )?,
        )?;
        Ok([operator, admin])
    }

    pub(super) fn expect_installed_admin(&mut self, admission: &Alloc) -> Result<(), String> {
        self.append_archive(
            admission,
            &super::super::fixture_archive(admission, &[file("root/installed", 0o400, b"")])?,
        )?;
        self.admin_marker = Some("TD-PEER-INSTALLED-ADMIN-OK");
        Ok(())
    }

    fn append_archive(&self, admission: &Alloc, archive: &[u8]) -> Result<(), String> {
        let len = fs::metadata(&self.initrd)
            .map_err(|e| error(admission, "stat peer archive", e))?
            .len();
        super::super::append_initramfs(
            admission,
            &self.initrd,
            usize::try_from(len).map_err(|e| error(admission, "peer archive size", e))?,
            archive,
        )
    }

    fn arguments(&self, command: &mut Command, append: &str) {
        command.arg(&self.kernel).arg(&self.initrd).args([
            append,
            "--acpi",
            "--net",
            "pair-client",
        ]);
        if self.mail.is_some() {
            // It holds a whole backup.
            command.args(["--memory-mib", "1024"]);
        }
    }

    fn spawn(
        &self,
        admission: &Alloc,
        vmm: &Path,
        append: &str,
        link: UnixDatagram,
    ) -> Result<(UnixStream, Guest), String> {
        let (serial, guest) =
            UnixStream::pair().map_err(|e| error(admission, "create client console", e))?;
        let mut command = Command::new(vmm);
        self.arguments(&mut command, append);
        let child = Guest(
            command
                .stdin(Stdio::from(OwnedFd::from(link)))
                .stdout(Stdio::from(OwnedFd::from(guest)))
                .spawn()
                .map_err(|e| error(admission, "start SSH client guest", e))?,
        );
        Ok((serial, child))
    }

    /// Run `init` in the peer's place, which has `disk` and no network, until
    /// it reports `marker` and restarts.
    pub(super) fn prepare_disk(
        &self,
        admission: &Alloc,
        vmm: &Path,
        disk: &Path,
        files: &[(&str, u32, &[u8])],
        marker: &str,
    ) -> Result<(), String> {
        let mut entries = Vec::new();
        for (name, mode, bytes) in files {
            let entry = file(name, *mode, bytes);
            td_engine::allocation::push_in(admission, &mut entries, entry)
                .map_err(|_| String::new())?;
        }
        self.append_archive(
            admission,
            &super::super::fixture_archive(admission, &entries)?,
        )?;
        let (mut serial, guest) =
            UnixStream::pair().map_err(|e| error(admission, "create disk console", e))?;
        let mut child = Guest(
            Command::new(vmm)
                .arg(&self.kernel)
                .arg(&self.initrd)
                .args(["console=ttyS0 panic=1 rdinit=/disk-init", "--acpi"])
                .args(["--memory-mib", "1024", "--install-target"])
                .arg(disk)
                .stdin(Stdio::null())
                .stdout(Stdio::from(OwnedFd::from(guest)))
                .spawn()
                .map_err(|e| error(admission, "start the disk's guest", e))?,
        );
        let start = Instant::now();
        let timeout = super::super::boot_timeout();
        observe(
            admission,
            &mut serial,
            &[marker],
            End::Reboot,
            start,
            timeout,
            super::Checks::Fixture(None),
        )?;
        child.wait_reset(admission, start, timeout)
    }

    pub(super) fn serve(
        &self,
        admission: &Alloc,
        vmm: &Path,
        link: &UnixDatagram,
        provider: &str,
    ) -> Result<Service, String> {
        let args = line(
            admission,
            format_args!("console=ttyS0 panic=1 rdinit=/cloud-init provider={provider}"),
        )?;
        let link = link
            .try_clone()
            .map_err(|e| error(admission, "clone Ethernet endpoint", e))?;
        let (mut serial, guest) = self.spawn(admission, vmm, &args, link)?;
        let start = Instant::now();
        observe(
            admission,
            &mut serial,
            &["TD-CLOUD-PEER-LISTENING"],
            End::Cut,
            start,
            super::super::boot_timeout(),
            super::Checks::Fixture(None),
        )?;
        Ok(Service {
            guest,
            serial,
            start,
        })
    }

    pub(super) fn login(
        &self,
        admission: &Alloc,
        vmm: &Path,
        link: UnixDatagram,
        key: &Fingerprint,
        stable: bool,
    ) -> Result<(), String> {
        let key =
            std::str::from_utf8(key).map_err(|e| error(admission, "server fingerprint", e))?;
        let mut buffer = [0; "TD-PEER-HOSTKEY ".len() + super::super::SHA256_FINGERPRINT_LEN];
        let expected =
            td_engine::allocation::format_into(&mut buffer, format_args!("TD-PEER-HOSTKEY {key}"))
                .map_err(|_| String::new())?;
        let append = match (self.mail, self.forge) {
            (Some(mail), _) => mail.arguments(),
            (None, Some(Forge::Readback)) => {
                "console=ttyS0 panic=1 rdinit=/peer-init forge_action=readback"
            }
            (None, Some(Forge::Rollback)) => {
                "console=ttyS0 panic=1 rdinit=/peer-init forge_action=rollback"
            }
            _ => "console=ttyS0 panic=1 rdinit=/peer-init",
        };
        let (mut serial, mut child) = self.spawn(admission, vmm, append, link)?;
        let start = Instant::now();
        let timeout = super::super::boot_timeout();
        let basic = ["TD-PEER-LOGIN-OK", expected, "TD-PEER-STRANGER-REFUSED"];
        let [login, key, refusal] = basic;
        let (stage, outcome) = match self.forge {
            Some(Forge::Readback) => ("TD-FORGE-STEADY", "TD-FORGE-CURRENT"),
            Some(Forge::Rollback) => ("TD-FORGE-STEADY", "TD-FORGE-ROLLED-BACK"),
            _ if stable => ("TD-FORGE-RECOVERED", "TD-FORGE-RECONCILED"),
            _ => ("TD-FORGE-ENOSPC", "TD-FORGE-INTERRUPT"),
        };
        let forge = [
            login,
            key,
            refusal,
            stage,
            "TD-FORGE-ORIGINS",
            outcome,
            "TD-FORGE-OK",
        ];
        let mail = [
            login,
            key,
            refusal,
            self.mail.map_or("", super::mail::Mail::marker),
        ];
        let published = [
            login,
            key,
            refusal,
            "TD-PEER-SERVICE-OBSERVED",
            "TD-PEER-ACCOUNT-KEY-OK",
            "TD-PEER-PTY-OK",
            self.session_marker.unwrap_or_default(),
            self.admin_marker.unwrap_or_default(),
        ];
        observe(
            admission,
            &mut serial,
            if self.mail.is_some() {
                &mail
            } else if self.forge.is_some() {
                &forge
            } else if self.admin_marker.is_some() {
                &published
            } else if self.session_marker.is_some() {
                published
                    .split_last()
                    .ok_or("missing SSH session markers")?
                    .1
            } else {
                &basic
            },
            End::Reboot,
            start,
            timeout,
            super::Checks::Fixture(None),
        )?;
        child.wait_reset(admission, start, timeout)
    }
}

#[cfg(test)]
mod tests {
    #[test]
    fn a_peer_boots_with_acpi() {
        let peer = super::Peer {
            public_key: String::new(),
            cloud: None,
            kernel: "/peer/bzImage".into(),
            initrd: "/peer/initrd".into(),
            session_marker: None,
            admin_marker: None,
            forge: None,
            mail: None,
        };
        let mut command = std::process::Command::new("td-vmm");
        peer.arguments(&mut command, "console=ttyS0");
        assert!(command.get_args().eq([
            "/peer/bzImage",
            "/peer/initrd",
            "console=ttyS0",
            "--acpi",
            "--net",
            "pair-client"
        ]));
    }

    #[test]
    #[allow(clippy::unwrap_used)]
    fn fixture_path_keeps_valid_bytes_and_refuses_without_storage() {
        use std::{ffi::OsStr, os::unix::ffi::OsStrExt, path::Path};
        use td_engine::allocation::Alloc;
        {
            let parent = Path::new("/oracle/work");
            let one = Alloc::new(1);
            assert_eq!(
                super::child(&one, parent, "peer").unwrap(),
                Path::new("/oracle/work/peer")
            );
            assert_eq!(super::child(&one, parent, "peer").unwrap_err(), "");
            let binary = Path::new(OsStr::from_bytes(b"/oracle/\xff/"));
            assert_eq!(super::child(&one, binary, "peer").unwrap_err(), "");
            assert_eq!(
                super::child(&Alloc::new(1), binary, "peer")
                    .unwrap()
                    .as_os_str()
                    .as_bytes(),
                b"/oracle/\xff/peer"
            );
            assert_eq!(
                super::child(&Alloc::new(1), Path::new(""), "peer").unwrap(),
                Path::new("peer")
            );
        }
    }
    #[test]
    fn the_transfer_crosses_the_rekey_limit_and_shows_a_moved_block() {
        use td_engine::allocation::Alloc;
        let admission = Alloc::new(1);
        let bytes = {
            assert_eq!(super::payload(&Alloc::new(0)), Err(String::new()));
            let bytes = super::payload(&admission).unwrap();
            assert_eq!(super::payload(&admission), Err(String::new()));
            bytes
        };
        assert_eq!(bytes.len(), 2 * 1024 * 1024);
        assert_ne!(bytes.get(..4096), bytes.get(4096..8192));
    }

    #[test]
    #[allow(clippy::unwrap_used)]
    fn published_peer_refuses_before_building_or_creating_its_fixture() {
        use crate::checks::native_boot::release_delivery::fixture_temp::TempDir;
        use td_engine::allocation::Alloc;
        let root = TempDir::new("peer-storage-refusal").unwrap();
        for attempts in 0..=1 {
            let denied = Alloc::new(attempts);
            let mut runner = crate::check_runner::shared_test_runner(root.path());
            runner.admission = &denied;
            let result = super::Peer::published(&runner, root.path(), "td", None);
            assert_eq!(result.err(), Some(String::new()));
            assert_eq!(root.path().read_dir().unwrap().count(), 0);
        }
    }
}
