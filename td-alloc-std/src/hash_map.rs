//! Fallible growth of a caller-owned hash map.
#![forbid(unsafe_code)]

use super::allocation::{Error, Reservations};
use core::hash::{BuildHasher, Hash};
use std::collections::HashMap;

pub fn reserve<K, V, S>(
    admission: &(impl Reservations + ?Sized),
    out: &mut HashMap<K, V, S>,
    additional: usize,
) -> Result<(), Error>
where
    K: Eq + Hash,
    S: BuildHasher,
{
    if additional > out.capacity().saturating_sub(out.len()) {
        admission.admit_allocation()?;
        out.try_reserve(additional).map_err(|_| Error)?;
    }
    Ok(())
}

/// Reserves for an insertion even when it might replace an existing key.
/// Hashing/equality and key/value destruction remain caller-owned code.
pub fn insert<K, V, S>(
    admission: &(impl Reservations + ?Sized),
    out: &mut HashMap<K, V, S>,
    key: K,
    value: V,
) -> Result<Option<V>, Error>
where
    K: Eq + Hash,
    S: BuildHasher,
{
    reserve(admission, out, 1)?;
    Ok(out.insert(key, value))
}
