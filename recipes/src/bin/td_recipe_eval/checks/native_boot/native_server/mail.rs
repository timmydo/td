//! `native-boot-mail`: the mail server's image keeps its store on a second
//! disk (td-mta/SERVER.md, "The image"). A blank one is formatted, an account
//! is made over SSH, and a key pulls backups and can do nothing else. The
//! store is there after an orderly reboot, and after a power cut in a network
//! without the time, for which it waits ten minutes. Without the
//! disk, or with one that is damaged, the machine answers over SSH, takes no
//! mail and makes no new store; the disk put right serves again. A disk whose
//! store has the version before comes to this system's. The service that
//! copies accounts has an account of its own that opens nothing of the mail
//! server's, and is one process from the start of the machine to its end,
//! whatever becomes of a copy. One that a reboot or a power cut ends is said
//! to be, and begins again when told to.
use super::{
    child, create_persistent_volume_layout, error, line, peer::Peer, provision_selector,
    root_owned_identity, End, ImageInputs, Machine, RecipeCheckRunner, Source, TempDir, TestProbes,
    VolumeLayout, VolumePurpose, KEXEC, SERVER_HEALTH_STEADY_MARKER, SYSTEM_BOOT_SUCCESS_MARKER,
    TD_FIRSTBOOT_NEW_MARKER, TD_FIRSTBOOT_STABLE_MARKER,
};
use std::fs::{File, OpenOptions};
use std::io::{self, Read as _};
use std::os::unix::fs::FileExt;
use std::path::Path;
use std::process::{Command, Stdio};
use td_recipe::td_boot_protocol as protocol;

#[path = "../../../../../../../td-mta-schema/earlier.rs"]
mod earlier;

/// The mail server's schema, as td-mta-schema puts it together.
const SCHEMA: &[&str] = &["td-mta-schema/mail.tdb", "td-mta-schema/statements.tdb"];
/// The data disk's filesystem, which `mta-disk` mounts.
const DATA: &str = "9c1f3b52-6f0e-4d7c-8a51-2d3f6b7e9a04";
/// What puts a store of the version before on a disk, as `mta-disk` and
/// `mta-db` did.
const OLD_DISK: &[u8] = br#"#!/bin/sh
set -e
export PATH=/bin
/bin/td-init mount -t devtmpfs dev /dev
/bin/td-init mount -t proc proc /proc
/bin/td-init mount -t sysfs sys /sys
for disk in /dev/vd?; do :; done
/bin/td-util mkdir -p /run/data
/bin/td-init mount -t btrfs "$disk" /run/data
/bin/td-db-server create --size 256M --schema /root/earlier.tdb --store /run/data/mail.store
/bin/td-util chown 970:970 /run/data /run/data/mail.store
/bin/td-init umount /run/data
echo TD-MAIL-OLD-DISK
/bin/td-init reboot -f
"#;

pub(crate) const STEM: &str = "mail-server-x86-64";
const ACCOUNT: &str = "grace";
/// The least that td-disks formats.
const DISK_BYTES: u64 = 32 << 30;
/// The magic of a Btrfs superblock in each copy that a disk this size has.
const MAGIC: &[u64] = &[(64 << 10) + 64, (64 << 20) + 64];

/// The part of the peer that `mail_action` starts.
const SCRIPT: &[u8] = br#"tell() { echo "mail-probe: $1"; }
fail() { tell "$1"; exit 1; }
mail() { client -i "/root/mail-$1" td-mta@192.0.2.2 "$2"; }
# A command that finds something to attend to also ends with a failure.
ask() { reply=$(mail "$1" "$2" </dev/null 2>&1) || :; tell "$2: $reply"; }
has() { case "$reply" in *"$1"*) ;; *) fail "expected $1" ;; esac; }
has_not() { case "$reply" in *"$1"*) fail "unexpected $1" ;; esac; }
units() { reply=$(client -i /root/metadata "$account@192.0.2.2" /bin/td-svc status </dev/null); }
state() {
    client -i /root/metadata "$account@192.0.2.2" "/bin/td-svc status; /bin/tail -n 5 /var/log/svc/mta-*.log" </dev/null 2>&1 |
        while IFS= read -r said; do tell "$said"; done
}
until_true() {
    n=0
    until "$@"; do
        n=$((n + 1))
        [ "$n" -lt 90 ] || { state; fail "waited too long for $*"; }
        /bin/td-util sleep 10
    done
}
# Without a time server the store starts ten minutes after the machine, and
# until then status says why.
answers() {
    ask operator account-list
    case "$reply" in *'"status":"ok"'*) return 0 ;; esac
    if [ "$mail_time" = no ] && [ -z "${waited:-}" ]; then
        has '"error":"clock"'
        ask operator status
        has '"machine-clock"'
        waited=yes
    fi
    return 1
}
clock() {
    ask operator status
    has_not '"machine-clock"'
    if [ "$mail_time" = no ]; then
        [ -n "${waited:-}" ] || fail 'the store did not wait for the time'
        has '"no-network-time"'
    else
        has '"network_time":true'
    fi
}
logged() {
    client -i /root/metadata "$account@192.0.2.2" "/bin/grep -q '$2' /var/log/svc/mta-$1.log" </dev/null
}
gave_up() { units; case "$reply" in *'mta-disk failed '*) ;; *) return 1 ;; esac; }
# What the supervisor says of the service that copies accounts: its process,
# and how often it ended soon after its start.
copier() {
    units
    echo "$reply" | while read -r unit phase pid failures rest; do
        [ "$unit" != mta-copy ] || echo "$pid $failures"
    done
}
copier_runs() {
    copier=$(copier)
    case "$copier" in pid=[1-9]*' failures=0') ;; *) return 1 ;; esac
    process=${copier#pid=}
    process=${process%% *}
    reply=$(client -i /root/metadata "$account@192.0.2.2" "/bin/cat /proc/$process/status" </dev/null) || return 1
    who=$(echo "$reply" | while read -r key a b c d rest; do
        case "$key" in Uid:|Gid:|Groups:|CapEff:) printf '%s' "$key$a,$b,$c,$d; " ;; esac
    done)
    case "$who" in
        'Uid:976,976,976,976; Gid:976,976,976,976; Groups:,,,; CapEff:0000000000000000,,,; ') ;;
        'Uid:976,976,976,976; Gid:976,976,976,976; Groups:976,,,; CapEff:0000000000000000,,,; ') ;;
        *) return 1 ;;
    esac
}
# This login stands for the service that copies, as which nobody can sign in.
# Its account is as strange to the mail server as that one: neither owns the
# place, is in its group or may do more than others.
closed() {
    if reply=$(client -i /root/metadata "$account@192.0.2.2" "$1" </dev/null 2>&1); then fail "it could $1"; fi
    has "${1#* }"
    has 'ermission denied'
}
# Nothing of the mail server's is that account's or everybody's: the store,
# which holds the keys, the key of the machine, and the socket of each role but
# its own.
apart() {
    until_true copier_runs
    tell "mta-copy: $copier $who"
    began=$copier
    found=$(client -i /root/metadata "$account@192.0.2.2" "/bin/ls -ldn /var/home/td-mta /var/home/td-mta-web /run/td-mta/owner /run/td-mta/receive /run/td-mta/relay /run/td-mta/frontend /run/td-mta/acme /run/td-mta/upkeep /run/td-mta/copy /run/td-mta-copy /var/lib/td/ssh/ssh_host_ed25519_key" </dev/null 2>/dev/null) || :
    count=0
    while read -r mode links uid gid size rest; do
        [ -n "$mode" ] || continue
        tell "$mode $uid $gid $rest"
        case "$mode" in ???????---) ;; *) fail 'others may open it' ;; esac
        [ "$uid" != 976 ] || fail 'it is of the service that copies'
        case "$gid $rest" in
            976*' /run/td-mta/copy') ;;
            976*) fail 'it is of the group of the service that copies' ;;
        esac
        count=$((count + 1))
    done <<FOUND
$found
FOUND
    [ "$count" -ge 10 ] || fail "only $count places were seen"
    for place in /var/home/td-mta /run/td-mta/owner /run/td-mta/receive /run/td-mta/relay /run/td-mta/frontend /run/td-mta/acme /run/td-mta/upkeep /run/td-mta/copy /run/td-mta-copy; do
        closed "/bin/ls $place"
    done
    closed '/bin/cat /var/home/td-mta/mail.store'
    closed '/bin/cat /var/lib/td/ssh/ssh_host_ed25519_key'
    tell 'none of them opens for another account'
}
steady() {
    copier=$(copier)
    [ "$copier" = "$began" ] || fail "mta-copy was started again: $began, now $copier"
}
copy_begins() {
    reply=$(echo 'no password' | mail operator 'account-copy ada@mail.example.test https://old.example.test/.well-known/jmap ada' 2>&1) || :
    tell "account-copy: $reply"
    case "$reply" in *'"copy":"started"'*) return 0 ;; esac
    has '"unreachable"'
    return 1
}
copy_waits() {
    ask operator status
    case "$reply" in *'"state":"waiting for the other server"'*) return 0 ;; esac
    return 1
}
# Nothing answers for the other server, so a copy waits for it until it is
# stopped or the machine is.
copies() {
    apart
    ask operator status
    if [ "$1" = again ]; then
        has '"state":"interrupted, repeat account-copy"'
        has '"account-copy"'
    else
        has_not '"copies"'
    fi
    until_true copy_begins
    until_true copy_waits
    ask operator 'account-copy-stop ada@mail.example.test'
    has '"service_told":true'
    ask operator status
    has '"state":"stopped"'
    has_not '"account-copy"'
    until_true copy_begins
    until_true copy_waits
    has_not '"account-copy"'
    /bin/td-util sleep 30
    steady
}
kept() {
    until_true answers
    has ada@mail.example.test
    clock
    ask backup status
    has '"command":"status","status":"ok"'
    mail backup backup > /run/backup </dev/null
    /bin/td-db-server verify-backup --in /run/backup
    ask backup status
    has '"last_backup"'
    has_not '"backup"'
}
case "$mail_action" in
    setup)
        until_true answers
        has_not @
        ask operator 'account-create ada@mail.example.test Ada Example'
        has '"status":"ok"'
        tell 'the account is made'
        reply=$(mail operator backup-key-set < /root/mail-backup.pub)
        has '"status":"ok"'
        for denied in account-list logs restore backup-key-set 'backup now' /bin/sh; do
            if reply=$(mail backup "$denied" </dev/null 2>&1); then fail "the backup key ran $denied"; fi
            has_not '"status"'
        done
        tell 'the backup key can do nothing else'
        kept
        ask operator accept-terms
        has '"status":"ok"'
        # Only the relay needs a smart host; the others lack a certificate.
        until_true logged receive waiting-for-certificate
        until_true logged web waiting-for-certificate
        until_true logged relay waiting-for-setup
        # The search index needs none.
        until_true logged upkeep ready
        # Nor does the authority answer.
        until_true logged acme certificate-failed
        /bin/td-netd reach 192.0.2.2 25
        copies first
        echo TD-MAIL-SET-UP
        client -i /root/mail-admin td-admin@192.0.2.2 reboot </dev/null
        ;;
    kept)
        kept
        copies again
        echo TD-MAIL-KEPT
        ;;
    moved)
        until_true answers
        has_not @
        client -i /root/metadata "$account@192.0.2.2" /bin/cat /var/log/svc/mta-db.log </dev/null |
            while IFS= read -r said; do tell "$said"; done
        ask operator status
        has '"store_bytes"'
        has_not '"store_change"'
        ask operator 'account-create eve@mail.example.test Eve Example'
        has '"status":"ok"'
        # Its role is one that the store did not know.
        until_true logged upkeep ready
        apart
        echo TD-MAIL-MOVED
        ;;
    refused)
        until_true gave_up
        tell "$reply"
        for command in account-list backup; do
            ask operator "$command"
            has '"status":"error"'
        done
        # Not all is well: the clock is not known yet, or the store is missing.
        ask operator status
        has_not '"attention":[]'
        if mail operator backup-key-set < /root/mail-backup.pub; then fail 'took a key without the disk'; fi
        for port in 25 80 443; do
            if /bin/td-netd reach 192.0.2.2 "$port"; then fail "port $port is open"; fi
        done
        copier=$(copier)
        case "$copier" in 'pid=- '*) ;; *) fail "mta-copy runs without the store: $copier" ;; esac
        echo TD-MAIL-REFUSED
        ;;
esac
"#;

/// What the peer does while the server is up.
#[derive(Clone, Copy, PartialEq)]
pub(super) enum Mail {
    /// Everything on a blank disk, and then it reboots the server.
    Setup,
    Kept,
    /// The same where nothing answers for the time.
    KeptAlone,
    /// The store had the version before.
    Moved,
    Refused,
}
impl Mail {
    pub(super) fn arguments(self) -> &'static str {
        match self {
            Self::Setup => {
                "console=ttyS0 panic=1 rdinit=/peer-init mail_action=setup mail_time=yes"
            }
            Self::Kept => "console=ttyS0 panic=1 rdinit=/peer-init mail_action=kept mail_time=yes",
            Self::KeptAlone => {
                "console=ttyS0 panic=1 rdinit=/peer-init mail_action=kept mail_time=no"
            }
            Self::Moved => {
                "console=ttyS0 panic=1 rdinit=/peer-init mail_action=moved mail_time=yes"
            }
            Self::Refused => {
                "console=ttyS0 panic=1 rdinit=/peer-init mail_action=refused mail_time=yes"
            }
        }
    }

    pub(super) fn marker(self) -> &'static str {
        match self {
            Self::Setup => "TD-MAIL-SET-UP",
            Self::Kept | Self::KeptAlone => "TD-MAIL-KEPT",
            Self::Moved => "TD-MAIL-MOVED",
            Self::Refused => "TD-MAIL-REFUSED",
        }
    }
}

/// A data disk at `disk` with an empty store of the version before.
fn old_disk(
    peer: &Peer,
    runner: &RecipeCheckRunner,
    vmm: &Path,
    mkfs: &Path,
    disk: &Path,
) -> Result<(), String> {
    let admission = runner.admission;
    let mut schema = String::new();
    for file in SCHEMA {
        File::open(child(admission, runner.repo_root(), file)?)
            .and_then(|mut file| file.read_to_string(&mut schema))
            .map_err(|e| error(admission, "read the mail schema", e))?;
    }
    let earlier = line(admission, format_args!("{}", earlier::Earlier(&schema)))
        .map_err(|_| error(admission, "make the earlier schema", "not the one expected"))?;
    File::create_new(disk)
        .and_then(|file| file.set_len(DISK_BYTES))
        .map_err(|e| error(admission, "create the old data disk", e))?;
    let made = Command::new(mkfs)
        .args(["--quiet", "--uuid", DATA, "--label", "td-data"])
        .arg(disk)
        .stdin(Stdio::null())
        .status()
        .map_err(|e| error(admission, "format the old data disk", e))?;
    if !made.success() {
        return Err(error(admission, "format the old data disk", made));
    }
    println!("native-boot-mail: a store of the version before");
    peer.prepare_disk(
        admission,
        vmm,
        disk,
        &[
            ("disk-init", 0o755, OLD_DISK),
            ("root/earlier.tdb", 0o444, earlier.as_bytes()),
        ],
        "TD-MAIL-OLD-DISK",
    )
}

/// Swap the magics on the disk with `held`.
fn swap(disk: &Path, held: &mut [[u8; 8]]) -> io::Result<()> {
    let file = OpenOptions::new().read(true).write(true).open(disk)?;
    for (at, held) in MAGIC.iter().zip(held) {
        let mut found = [0; 8];
        file.read_exact_at(&mut found, *at)?;
        file.write_all_at(held, *at)?;
        *held = found;
    }
    file.sync_all()
}

pub(crate) fn run(runner: &RecipeCheckRunner, vmm: &Path) -> Result<(), String> {
    let admission = runner.admission;
    let inputs = ImageInputs::build_for(runner, STEM)?;
    let scratch = TempDir::new_in(runner.scratch_dir(), "native-mail")
        .map_err(|e| error(admission, "create mail fixture", e))?;
    let root = scratch.path();
    let identity = root_owned_identity(runner)?;
    let selector = provision_selector(admission, &inputs.selector, root, &identity)?;
    let mut peer = Peer::prepare(runner, root, ACCOUNT, None)?;
    let [operator, admin] = peer.provision_mail(runner, root, SCRIPT)?;
    let mut account = crate::checks::provisioned_account::ProvisionedAccount::new(
        STEM,
        ACCOUNT,
        peer.public_key.trim_end(),
    )?;
    account.enroll_admin(&admin, false)?;
    // Nothing answers for these names on the private network.
    account.enroll_mail(
        &operator,
        line(
            admission,
            format_args!("mail.example.test ops@example.test https://ca.example.test/directory"),
        )?,
    )?;
    let volume = child(admission, root, "mail.btrfs")?;
    let fixture = create_persistent_volume_layout(
        &inputs.deployment,
        &inputs.mkfs,
        &inputs.btrfs,
        &volume,
        VolumeLayout::Basic,
        false,
        &identity,
        TestProbes::NONE,
        VolumePurpose::Fixture,
        None,
        Some(&account),
        None,
    )?;
    let disk = child(admission, root, "data.img")?;
    File::create_new(&disk)
        .and_then(|file| file.set_len(DISK_BYTES))
        .map_err(|e| error(admission, "create the data disk", e))?;
    let old = child(admission, root, "old.img")?;
    old_disk(&peer, runner, vmm, &inputs.mkfs, &old)?;
    let selected = line(
        admission,
        format_args!(
            "{} {}",
            protocol::SELECTED_CURRENT_MARKER,
            fixture.initial_id
        ),
    )?;
    let mut boot = |what: &str, mail: Mail, data: Option<&Path>| {
        println!("native-boot-mail: {what}");
        peer.mail = Some(mail);
        let firstboot = match mail {
            Mail::Setup => TD_FIRSTBOOT_NEW_MARKER,
            _ => TD_FIRSTBOOT_STABLE_MARKER,
        };
        Machine {
            runner,
            vmm,
            source: Source::Linux {
                kernel: &inputs.kernel,
                selector: &selector,
                btrfs: Some(&inputs.btrfs),
            },
            volume: &volume,
            seed: None,
            data,
            metadata: None,
            peer: Some(&peer),
            devbox: None,
        }
        .boot(
            "",
            &[
                &selected,
                KEXEC,
                firstboot,
                SYSTEM_BOOT_SUCCESS_MARKER,
                SERVER_HEALTH_STEADY_MARKER,
            ],
            End::Cut,
        )
    };
    let key = boot("a blank data disk", Mail::Setup, Some(&disk))?;
    let mut held = [[0; 8]; 2];
    let mut same = |what: &str, mail, data| {
        if boot(what, mail, data)? != key {
            return Err(error(admission, "the host key changed", what));
        }
        Ok(())
    };
    same("after an orderly reboot", Mail::Kept, Some(&disk))?;
    same(
        "after a power cut, without the time",
        Mail::KeptAlone,
        Some(&disk),
    )?;
    same("without the data disk", Mail::Refused, None)?;
    let damage = |held: &mut [[u8; 8]]| {
        swap(&disk, held).map_err(|e| error(admission, "damage the data disk", e))
    };
    damage(&mut held)?;
    same("a damaged data disk", Mail::Refused, Some(&disk))?;
    damage(&mut held)?;
    same("the data disk put right", Mail::Kept, Some(&disk))?;
    same("a store of the version before", Mail::Moved, Some(&old))
}
