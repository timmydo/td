//! Standard-library collection adapters over td-alloc reservation policies.
#![forbid(unsafe_code)]

use td_alloc as allocation;
pub mod hash_map;

#[cfg(test)]
mod tests {
    #![allow(clippy::unwrap_used)]
    use super::hash_map::{insert, reserve};
    use std::collections::HashMap;
    use std::hash::{BuildHasherDefault, DefaultHasher};
    use td_alloc::{Alloc, Error, Reservations};

    #[test]
    fn full_maps_reserve_even_for_replacement() {
        let mut map = HashMap::with_hasher(BuildHasherDefault::<DefaultHasher>::default());
        let one = Alloc::new(1);
        let none: &dyn Reservations = &Alloc::new(0);
        assert_eq!(reserve(none, &mut map, 0), Ok(()));
        assert_eq!(insert(none, &mut map, 0, 0), Err(Error));
        td_alloc::with_reservation_limit(0, || insert(&one, &mut map, 0, 1)).unwrap();
        assert_eq!(insert(none, &mut map, 0, 2), Ok(Some(1)));
        for key in 1..map.capacity() {
            assert_eq!(insert(none, &mut map, key, 1), Ok(None));
        }
        let full = map.len();
        assert_eq!(insert(&one, &mut map, 0, 3), Err(Error));
        assert_eq!(
            (map.get(&0), map.len(), map.capacity()),
            (Some(&2), full, full)
        );
        let overflow = Alloc::new(1);
        assert_eq!(reserve(&overflow, &mut map, usize::MAX), Err(Error));
        assert_eq!(overflow.admit_allocation(), Err(Error));
        assert_eq!(insert(&Alloc::new(1), &mut map, 0, 3), Ok(Some(2)));
    }
}
