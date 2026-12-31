//! A past state of main is the first part of main's pack, so its verified
//! index is cut from main's instead of verified again (DESIGN.md, "Verified
//! snapshot indexes").
use super::*;

impl Objects {
    /// The verified index of `past`, a state that the ref `name` was in
    /// before `now`, from that of `now`. None if `now` does not begin with
    /// the packs of `past` or has no index at hand.
    pub(in crate::repository) fn cut_back(
        &self,
        admission: &impl Reservations,
        name: &str,
        now: &Head,
        past: &Head,
    ) -> Result<Option<pack::CachedIndex>, Failure> {
        if now.digest != past.digest || !now.parts.starts_with(&past.parts) {
            return Ok(None);
        }
        let (whole, size) = self.pin(admission, now, pack::MAX_SNAPSHOT)?;
        let (start, length) = self.pin(admission, past, pack::MAX_SNAPSHOT)?;
        let Some(index) = self.cache(admission, now, name, &whole)? else {
            return Ok(None);
        };
        Ok(timed("cut-index", || {
            index.cut_back(
                admission,
                (now.id, &whole.prefix, size as usize),
                (past.id, &start.prefix, length as usize),
                start.binding,
                hash,
            )
        })?)
    }
}
