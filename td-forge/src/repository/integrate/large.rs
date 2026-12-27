//! Candidates whose commits are over what a check takes (DESIGN.md, "The
//! order of checks"). Each leaves a note (`notes::LARGE`).
use super::*;
use td_git::pack::Error;

/// Whether what a bundle holds, and not this machine or a full forge,
/// stopped it.
pub(super) fn is(failure: &Failure) -> bool {
    !failure.is_full() && matches!(failure, Failure::Pack(Error::Limit | Error::Exceeds(_)))
}

#[cfg(test)]
#[allow(clippy::unwrap_used)]
mod tests {
    use super::*;

    #[test]
    fn a_full_forge_makes_no_candidate_too_large() {
        use td_git::pack::Bound;
        assert!(is(&Error::Limit.into()) && is(&Error::Exceeds(Bound::Pack).into()));
        assert!(!is(&Error::Exceeds(Bound::Snapshot).into()));
    }

    #[test]
    fn only_its_size_makes_a_candidate_too_large() {
        assert!(is(&Error::Limit.into()));
        assert!(is(&Error::Exceeds(td_git::pack::Bound::Pack).into()));
        for other in [Error::Allocation, Error::Checksum, Error::Missing] {
            assert!(!is(&other.into()));
        }
        assert!(!is(&refs::Error::Allocation.into()));
    }
}
