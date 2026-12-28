//! How large main may grow here. A verified index that is missing or in a
//! format that is not read is rebuilt from the pinned packs. Its tables
//! and active bodies must fit in memory. See DESIGN.md, "How large main may grow".
use super::*;
use crate::memory::host_memory_mib;
use std::sync::OnceLock;

/// The share of the machine's memory one rebuild may take. The rest is for
/// the database, the other services and the requests beside it.
const SHARE: u64 = 2;
/// A machine of less memory than twice this gets this much all the same:
/// what a snapshot of one push's largest size takes.
const FLOOR: u64 = 1 << 30;
/// Held while a snapshot is verified whole: the most the
/// verifier's workers keep of bodies, and more than its tables measured.
const BODIES: u64 = 320 << 20;
const PER_OBJECT: u64 = 300;
const PER_LINK: u64 = 64;

/// What one snapshot holds and what its verification takes of the machine.
#[derive(Clone, Copy, Debug, Eq, PartialEq)]
pub(crate) struct Room {
    pub bytes: u64,
    pub objects: u64,
    pub links: u64,
    pub allowed: u64,
    pub resident_pack: bool,
}

impl Room {
    pub(super) fn of(bytes: u64, (objects, links): (usize, usize)) -> Self {
        Self {
            bytes,
            objects: objects as u64,
            links: links as u64,
            allowed: allowed(),
            resident_pack: false,
        }
    }

    pub fn needed(&self) -> u64 {
        self.objects
            .saturating_mul(PER_OBJECT)
            .saturating_add(self.links.saturating_mul(PER_LINK))
            .saturating_add(BODIES)
            .saturating_add(if self.resident_pack { self.bytes } else { 0 })
    }

    /// How much of the nearer limit is taken, the machine's or the format's.
    pub fn full_percent(&self) -> u64 {
        let of = |part: u64, whole: u64| part.saturating_mul(100).div_ceil(whole.max(1));
        of(self.needed(), self.allowed).max(of(self.bytes, pack::MAX_SNAPSHOT as u64))
    }

    // A first local push verifies its bounded incoming bytes in memory.
    pub(super) fn initial(self) -> Result<(), Failure> {
        Self {
            resident_pack: true,
            ..self
        }
        .admit()
    }

    /// Refuse a snapshot that would be past the machine's limit.
    pub(in crate::repository) fn admit(self) -> Result<(), Failure> {
        if self.needed() > self.allowed {
            return Err(Failure::Full(self));
        }
        Ok(())
    }
}

impl std::fmt::Display for Room {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        write!(
            f,
            "the repository is full: with this its packs would hold {} MiB and take {} MiB of memory to verify, over the {} MiB this forge allows, half of its machine's memory; nothing is lost, and the operator can make room with `repack-main` or more memory",
            self.bytes.div_ceil(1 << 20),
            self.needed().div_ceil(1 << 20),
            self.allowed >> 20,
        )
    }
}

fn allowed() -> u64 {
    static ALLOWED: OnceLock<u64> = OnceLock::new();
    #[cfg(debug_assertions)]
    if let Some(bytes) =
        std::env::var_os("TD_FORGE_TEST_MEMORY").and_then(|v| v.to_str()?.parse::<u64>().ok())
    {
        return bytes;
    }
    // Unknown memory leaves the floor, which every machine had.
    *ALLOWED.get_or_init(|| share(host_memory_mib().unwrap_or(0)))
}

fn share(memory_mib: u64) -> u64 {
    (memory_mib.saturating_mul(1 << 20) / SHARE).max(FLOOR)
}

#[cfg(test)]
#[allow(clippy::unwrap_used)]
mod tests {
    use super::*;

    #[test]
    fn a_snapshot_fits_up_to_the_allowed_memory() {
        let room = Room {
            bytes: 1000,
            objects: 10,
            links: 20,
            allowed: 0,
            resident_pack: false,
        };
        let needed = BODIES + 10 * PER_OBJECT + 20 * PER_LINK;
        assert_eq!(room.needed(), needed);
        let with = |allowed| Room { allowed, ..room };
        assert!(with(needed).admit().is_ok());
        assert!(matches!(with(needed).initial(), Err(Failure::Full(_))));
        assert!(with(needed + room.bytes).initial().is_ok());
        assert_eq!(with(needed).full_percent(), 100);
        let over = with(needed - 1);
        assert!(matches!(over.admit(), Err(Failure::Full(room)) if room == over));
        assert_eq!(over.full_percent(), 101);
        assert_eq!(with(4 * needed).full_percent(), 25);
        assert_eq!(with(1).full_percent(), needed * 100);
        // The private index's offsets end first on a machine of much memory.
        let long = Room {
            bytes: 3 << 29,
            allowed: u64::MAX,
            ..room
        };
        assert_eq!(long.needed(), needed);
        assert_eq!(long.full_percent(), 76);
    }

    #[test]
    fn a_refusal_names_the_sizes_the_limit_and_what_to_do() {
        let room = Room {
            bytes: 3000 << 20,
            objects: 0,
            links: 0,
            allowed: 2048 << 20,
            resident_pack: false,
        };
        let text = room.to_string();
        for part in ["3000 MiB", "2048 MiB", "repack-main", "more memory"] {
            assert!(text.contains(part), "{part}: {text}");
        }
        // It is a line of the refusal log.
        assert!(text.len() < 400 && !text.contains('\n'));
    }

    #[test]
    fn half_the_memory_is_allowed_and_a_small_machine_keeps_the_floor() {
        assert_eq!(share(8 << 10), 4 << 30);
        assert_eq!(share(64 << 10), 32 << 30);
        for small in [0, 512, 2 << 10] {
            assert_eq!(share(small), FLOOR);
        }
        assert_eq!(share(u64::MAX), u64::MAX / SHARE);
    }
}
