use std::fs::OpenOptions;

use crate::check_runner::HOST_GAP;

#[derive(Debug, PartialEq, Eq, Clone, Copy)]
enum KvmStatus {
    Usable,
    /// KVM virtualizes the HOST architecture; no device permission makes it accelerate
    /// a foreign-arch guest.
    WrongArch,
    /// The node did not open O_RDWR: absent, or present but owned by a `kvm` group this
    /// user is not in.
    NodeUnavailable,
}

impl KvmStatus {
    fn refusal(self) -> Option<&'static str> {
        match self {
            Self::Usable => None,
            Self::WrongArch => Some(
                "KVM accelerates only a guest of the host's own architecture, and this \
                 guest is x86_64",
            ),
            Self::NodeUnavailable => Some(
                "/dev/kvm does not open read/write for this process; it is absent, or its \
                 `kvm` group is not among this process's groups (a login started before \
                 joining the group keeps the old ones)",
            ),
        }
    }
}

/// The pure half of the probe: what an architecture and an open attempt mean together.
/// A foreign arch wins over an openable node — an aarch64 host has its own working
/// /dev/kvm, and it still cannot run an x86_64 guest natively.
fn kvm_status_from(arch: &str, node_opens: bool) -> KvmStatus {
    if arch != "x86_64" {
        KvmStatus::WrongArch
    } else if node_opens {
        KvmStatus::Usable
    } else {
        KvmStatus::NodeUnavailable
    }
}

fn kvm_status() -> KvmStatus {
    let arch = std::env::consts::ARCH;
    let node_opens = arch == "x86_64"
        && OpenOptions::new()
            .read(true)
            .write(true)
            .open("/dev/kvm")
            .is_ok();
    kvm_status_from(arch, node_opens)
}

/// Direct td-vmm invocations require a native x86 KVM guest.
pub(crate) fn require_native_kvm(admission: &td_engine::allocation::Alloc) -> Result<(), String> {
    native_kvm(admission, kvm_status())
}

fn native_kvm(admission: &td_engine::allocation::Alloc, status: KvmStatus) -> Result<(), String> {
    match status.refusal() {
        None => Ok(()),
        Some(why) => Err(crate::check_runner::command_diagnostic(
            admission,
            &[HOST_GAP, why],
        )),
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn native_kvm_preserves_host_gap_with_one_reservation() {
        use td_engine::allocation::Alloc;
        {
            assert_eq!(native_kvm(&Alloc::new(0), KvmStatus::Usable), Ok(()));
            for status in [KvmStatus::WrongArch, KvmStatus::NodeUnavailable] {
                assert_eq!(native_kvm(&Alloc::new(0), status), Err(String::new()));
                let expected = format!("{HOST_GAP}{}", status.refusal().unwrap());
                assert_eq!(native_kvm(&Alloc::new(1), status), Err(expected.clone()));
                assert_eq!(native_kvm(&Alloc::UNLIMITED, status), Err(expected));
            }
        };
    }
}
