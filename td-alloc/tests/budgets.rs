#![allow(clippy::unwrap_used, clippy::panic, clippy::non_canonical_clone_impl)]
use td_alloc::{Arena, Budget, BudgetError, BudgetString, BudgetVec, Buffer};

#[test]
fn one_owned_value_is_charged_through_destruction() {
    use td_alloc::BudgetBox;
    struct Check<'a>(&'a Budget, u64);
    impl Drop for Check<'_> {
        fn drop(&mut self) {
            assert_eq!(self.1, 42);
            assert_eq!(self.0.used(), self.0.limit());
        }
    }
    let baseline = Budget::metadata_bytes();
    let root = Budget::with_reservation_limit(baseline + core::mem::size_of::<Check>(), 1).unwrap();
    let empty = BudgetBox::new(&root, ()).unwrap();
    assert_eq!(root.used(), baseline);
    drop(empty);
    let mut owned = BudgetBox::new(&root, Check(&root, 1)).unwrap();
    owned.1 = 42;
    assert!(matches!(
        BudgetBox::new(&root, 1u8),
        Err(BudgetError::Limit)
    ));
    drop(owned);
    assert_eq!(root.used(), baseline);
    assert!(matches!(
        BudgetBox::new(&root, 1u8),
        Err(BudgetError::Allocation)
    ));
    assert_eq!(root.used(), baseline);
}

#[test]
fn string_buffers_hold_all_scratch_until_the_operation_ends() {
    let root = Budget::new(12 << 10).unwrap();
    let before = root.used();
    let mut scratch = td_alloc::Scratch::new(&root).unwrap();
    let small = scratch
        .buffer(1, td_alloc::string_with_capacity_in)
        .unwrap();
    let path = scratch
        .buffer(6000, td_alloc::string_with_capacity_in)
        .unwrap();
    assert!(root.used() >= before + small.capacity() + path.capacity());
    drop((small, path));
    assert!(scratch
        .buffer(7000, td_alloc::string_with_capacity_in)
        .is_none());
    drop(scratch);
    assert_eq!(root.used(), before);
}

#[test]
fn shrinking_returns_only_excess_to_all_ancestors_without_allocating() {
    let meta = Budget::metadata_bytes();
    let root = Budget::with_reservation_limit(3 * meta + 100, 2).unwrap();
    let child = root.child(2 * meta + 100).unwrap();
    let leaf = child.child(meta + 100).unwrap();
    let mut charge = leaf.charge(100).unwrap();
    charge.shrink_to(40).unwrap();
    charge.shrink_to(40).unwrap();
    assert_eq!(charge.shrink_to(41), Err(BudgetError::Limit));
    assert_eq!(charge.shrink_to(usize::MAX), Err(BudgetError::Limit));
    assert_eq!(charge.bytes(), 40);
    assert_eq!(root.used(), 3 * meta + 40);
    assert_eq!(child.used(), 2 * meta + 40);
    assert_eq!(leaf.used(), meta + 40);
    let spare = root.charge(60).unwrap();
    assert!(matches!(root.charge(1), Err(BudgetError::Limit)));
    drop(charge);
    assert_eq!(root.used(), 3 * meta + 60);
    assert_eq!(leaf.used(), meta);
    drop(spare);
    let mut charge = leaf.charge(100).unwrap();
    charge.shrink_to(0).unwrap();
    drop(leaf);
    drop(child);
    assert_eq!(root.used(), 3 * meta);
    assert_eq!(charge.budget().used(), meta);
    drop(charge);
    assert_eq!(root.used(), meta);
}

#[test]
fn shrinking_keeps_retained_bytes_admitted_while_a_sibling_uses_headroom() {
    let meta = Budget::metadata_bytes();
    let root = Budget::new(3 * meta + 100).unwrap();
    let child = root.child(meta + 100).unwrap();
    let sibling = root.child(meta + 100).unwrap();
    let mut charge = child.charge(100).unwrap();
    std::thread::scope(|scope| {
        let worker = scope.spawn(|| {
            let start = std::time::Instant::now();
            loop {
                if let Ok(spare) = sibling.charge(60) {
                    assert!(root.used() >= 3 * meta + 100);
                    assert!(matches!(sibling.charge(1), Err(BudgetError::Limit)));
                    return spare;
                }
                assert!(start.elapsed() < std::time::Duration::from_secs(10));
                std::thread::yield_now();
            }
        });
        charge.shrink_to(40).unwrap();
        let spare = worker.join().unwrap();
        assert_eq!(root.used(), 3 * meta + 100);
        drop(spare);
    });
    drop(charge);
    assert_eq!(root.used(), 3 * meta);
}

#[test]
fn ancestors_charge_live_owners_and_failed_admission_rolls_back() {
    let meta = Budget::metadata_bytes();
    let root = Budget::new(3 * meta + 100).unwrap();
    let a = root.child(meta + 100).unwrap();
    let b = root.child(meta + 100).unwrap();
    let first = Buffer::filled(&a, 60, 1u8).unwrap();
    assert_eq!(root.used(), 3 * meta + 60);
    assert!(matches!(
        Buffer::filled(&b, 41, 0u8),
        Err(BudgetError::Limit)
    ));
    assert_eq!(b.used(), meta);
    let second = Buffer::filled(&b, 40, 2u8).unwrap();
    drop(a);
    assert_eq!(root.used(), 3 * meta + 100);
    drop(first);
    assert_eq!(root.used(), 2 * meta + 40);
    drop(second);
    drop(b);
    assert_eq!(root.used(), meta);
}

#[test]
fn growth_admits_overlap_and_preserves_original_on_refusal() {
    let meta = Budget::metadata_bytes();
    let budget = Budget::new(meta + 20).unwrap();
    let mut v = BudgetVec::filled(&budget, 8, 7u8).unwrap();
    assert!(matches!(v.try_reserve_exact(5), Err(BudgetError::Limit)));
    assert_eq!(&*v, &[7; 8]);
    assert_eq!(v.capacity(), 8);
    assert_eq!(budget.used(), meta + 8);
    v.try_reserve_exact(4).unwrap();
    assert_eq!(v.capacity(), 12);
    assert_eq!(budget.used(), meta + 12);
    v.clear();
    assert_eq!(budget.used(), meta + 12);
    drop(v);
    assert_eq!(budget.used(), meta);
}

#[test]
fn every_allocator_refusal_returns_admission() {
    let meta = Budget::metadata_bytes();
    assert!(matches!(
        Budget::root_in(
            &td_alloc::Alloc::new(0) as &dyn td_alloc::Reservations,
            4096,
            usize::MAX
        ),
        Err(BudgetError::Allocation)
    ));
    let exhausted = Budget::with_reservation_limit(4096, 1).unwrap();
    let mut bytes = BudgetVec::filled(&exhausted, 16, 4u8).unwrap();
    assert!(matches!(
        exhausted.child(1024),
        Err(BudgetError::Allocation)
    ));
    assert!(matches!(
        bytes.try_reserve_exact(16),
        Err(BudgetError::Allocation)
    ));
    assert_eq!(exhausted.used(), meta + 16);
    assert_eq!(&*bytes, &[4; 16]);
    drop(bytes);
    assert_eq!(exhausted.used(), meta);

    let root = Budget::new(4096).unwrap();
    let mut bytes = BudgetVec::filled(&root, 16, 4u8).unwrap();
    let pressure = root.charge(root.limit() - root.used()).unwrap();
    assert!(matches!(
        bytes.try_reserve_exact(16),
        Err(BudgetError::Limit)
    ));
    assert_eq!(&*bytes, &[4; 16]);
    drop(pressure);
    assert_eq!(root.used(), meta + 16);
    bytes.try_reserve_exact(16).unwrap();
    assert_eq!(root.used(), meta + 32);
}

#[test]
fn a_spent_allowance_is_told_from_a_want_of_bytes_without_an_attempt() {
    let one = Budget::with_reservation_limit(4096, 1).unwrap();
    // A want of bytes, with the attempt still there however often it is asked.
    assert!(BudgetVec::filled(&one, 8192, 0u8).is_err());
    assert!(!one.is_spent() && !one.is_spent());
    let bytes = BudgetVec::filled(&one, 16, 0u8).unwrap();
    assert!(one.is_spent());
    // An attempt spent does not come back with its bytes.
    drop(bytes);
    assert!(one.is_spent());

    let root = Budget::with_reservation_limit(65536, 2).unwrap();
    let child = root.child(4096).unwrap();
    assert!(!child.is_spent());
    drop(BudgetVec::filled(&root, 16, 0u8).unwrap());
    // The parent's end is the child's, which has no allowance of its own.
    assert!(root.is_spent() && child.is_spent());

    let unlimited = Budget::new(4096).unwrap();
    assert!(!unlimited.is_spent() && !unlimited.child(1024).unwrap().is_spent());
}

#[test]
fn zero_sized_values_overalignment_and_overflow() {
    #[derive(Clone, Copy)]
    #[repr(align(256))]
    struct Aligned(u8);
    let root = Budget::new(4096).unwrap();
    let none = Budget::with_reservation_limit(4096, 0).unwrap();
    let zero = Buffer::filled(&none, 100, ()).unwrap();
    assert_eq!(zero.len(), 100);
    assert_eq!(root.used(), Budget::metadata_bytes());
    let data = Buffer::filled(&root, 3, Aligned(5)).unwrap();
    assert_eq!(data.as_ptr() as usize % 256, 0);
    assert!(data.iter().all(|v| v.0 == 5));
    assert!(matches!(
        BudgetVec::<u64>::with_capacity(&root, usize::MAX),
        Err(BudgetError::Overflow)
    ));
}

#[test]
fn shared_budget_crosses_threads_and_survives_original_owner() {
    let meta = Budget::metadata_bytes();
    let root = Budget::new(meta + 64).unwrap();
    let other = root.try_clone().unwrap();
    let (send, recv) = std::sync::mpsc::sync_channel(1);
    let (release, wait) = std::sync::mpsc::sync_channel(1);
    let worker = std::thread::spawn(move || {
        let bytes = Buffer::filled(&other, 64, 9u8).unwrap();
        send.send(()).unwrap();
        wait.recv().unwrap();
        bytes
    });
    recv.recv().unwrap();
    assert!(matches!(root.charge(1), Err(BudgetError::Limit)));
    drop(root);
    release.send(()).unwrap();
    let bytes = worker.join().unwrap();
    assert_eq!(&*bytes, &[9; 64]);
    assert_eq!(bytes.budget().used(), meta + 64);
}

#[test]
fn concurrent_siblings_never_exceed_ancestor() {
    let meta = Budget::metadata_bytes();
    let root = Budget::new(9 * meta + 128).unwrap();
    let children: [_; 8] = std::array::from_fn(|_| root.child(meta + 128).unwrap());
    std::thread::scope(|scope| {
        for child in children {
            let root = &root;
            scope.spawn(move || {
                for _ in 0..1000 {
                    if let Ok(bytes) = Buffer::filled(&child, 48, 0u8) {
                        assert!(root.used() <= root.limit());
                        std::hint::black_box(bytes);
                    }
                }
            });
        }
    });
    assert_eq!(root.used(), meta);
}

#[test]
fn typed_arena_drops_values_and_indices_survive_growth() {
    struct Count<'a>(&'a std::cell::Cell<usize>);
    impl Drop for Count<'_> {
        fn drop(&mut self) {
            self.0.set(self.0.get() + 1);
        }
    }
    let drops = std::cell::Cell::new(0);
    let root = Budget::new(8192).unwrap();
    let mut arena = Arena::new(&root).unwrap();
    for i in 0..100 {
        assert_eq!(arena.try_insert(Count(&drops)).unwrap(), i);
    }
    assert_eq!(drops.get(), 0);
    assert!(arena.get(99).is_some());
    assert!(arena.get(100).is_none());
    drop(arena);
    assert_eq!(drops.get(), 100);
    assert_eq!(root.used(), Budget::metadata_bytes());
}

#[test]
fn utf8_and_copy_do_not_call_clone() {
    #[derive(Copy)]
    struct CopyOnly;
    impl Clone for CopyOnly {
        fn clone(&self) -> Self {
            panic!("must copy");
        }
    }
    let root = Budget::new(4096).unwrap();
    let mut v = BudgetVec::filled(&root, 2, CopyOnly).unwrap();
    v.try_extend_from_slice(&[CopyOnly; 4]).unwrap();
    assert_eq!(v.len(), 6);
    let mut text = BudgetString::new(&root).unwrap();
    text.try_push_str("héllö 🌍").unwrap();
    assert_eq!(text.as_str(), "héllö 🌍");
}

#[test]
fn depth_limit_and_unwind_return_all_charges() {
    let root = Budget::new(65536).unwrap();
    let mut current = root.try_clone().unwrap();
    for _ in 1..Budget::MAX_DEPTH {
        current = current.child(65536).unwrap();
    }
    assert!(matches!(current.child(65536), Err(BudgetError::Limit)));
    drop(current);
    let result = std::panic::catch_unwind(|| {
        let child = root.child(4096).unwrap();
        let _bytes = Buffer::filled(&child, 128, 0u8).unwrap();
        panic!("operation cancellation");
    });
    assert!(result.is_err());
    assert_eq!(root.used(), Budget::metadata_bytes());
}

#[test]
fn tight_budget_vector_growth_uses_one_allocation_instead_of_exact_steps() {
    let meta = Budget::metadata_bytes();
    for ancestor_limited in [false, true] {
        let root = Budget::with_reservation_limit(
            2 * meta + if ancestor_limited { 5000 } else { 8000 },
            3,
        )
        .unwrap();
        let child = root
            .child(meta + if ancestor_limited { 8000 } else { 5000 })
            .unwrap();
        let mut values = BudgetVec::filled(&child, 2048, 7u8).unwrap();
        for _ in 2048..2500 {
            values.try_push(7).unwrap();
        }
        assert_eq!(values.len(), 2500);
        assert!(values.iter().all(|&value| value == 7));
        assert_eq!(root.used(), 2 * meta + values.capacity());
        assert!(root.used() <= root.limit());
        assert!(child.used() <= child.limit());
        drop(values);
        assert_eq!(root.used(), 2 * meta);
    }
}

#[test]
fn tight_budget_string_growth_uses_one_allocation_instead_of_exact_steps() {
    let meta = Budget::metadata_bytes();
    let root = Budget::with_reservation_limit(meta + 5000, 2).unwrap();
    let mut text = BudgetString::with_capacity(&root, 2048).unwrap();
    for _ in 0..2500 {
        text.try_push_str("x").unwrap();
    }
    assert_eq!(text.as_str().len(), 2500);
    assert!(text.as_str().bytes().all(|byte| byte == b'x'));
    assert!(root.used() <= root.limit());
    drop(text);
    assert_eq!(root.used(), meta);
}

#[test]
fn tight_budget_arena_growth_uses_one_allocation_instead_of_exact_steps() {
    let root = Budget::with_reservation_limit(Budget::metadata_bytes() + 5000, 2).unwrap();
    let mut arena = Arena::with_capacity(&root, 2048).unwrap();
    for index in 0..2500 {
        assert_eq!(arena.try_insert(7u8).unwrap(), index);
    }
    assert_eq!(arena.get(0), Some(&7));
    assert_eq!(arena.get(2499), Some(&7));
    drop(arena);
    assert_eq!(root.used(), Budget::metadata_bytes());
}

#[test]
fn a_shared_handle_observes_the_last_other_owner_leaving() {
    let budget = Budget::with_reservation_limit(4096, 1).unwrap();
    let owner = td_alloc::BudgetShared::new(&budget, 42).unwrap();
    assert!(owner.is_sole_owner());
    let other = owner.try_clone().unwrap();
    std::thread::scope(|scope| {
        scope.spawn(move || {
            assert!(!other.is_sole_owner());
            assert!(!other.try_clone().unwrap().is_sole_owner());
        });
    });
    assert!(owner.is_sole_owner());
    assert!(budget.is_spent());
}

#[test]
fn shared_retained_bytes_follow_the_last_handle() {
    use td_alloc::BudgetShared;
    let budget = Budget::new(4096).unwrap();
    let before = budget.used();
    let owner = BudgetShared::with_retained_bytes(&budget, 0u8, 2048).unwrap();
    let after = budget.used();
    assert!(after >= before + 2048);
    let other = owner.try_clone().unwrap();
    drop(owner);
    assert_eq!(budget.used(), after);
    assert!(matches!(
        BudgetShared::with_retained_bytes(&budget, 0u8, 2048),
        Err(BudgetError::Limit)
    ));
    assert!(matches!(
        BudgetShared::with_retained_bytes(&budget, 0u8, usize::MAX),
        Err(BudgetError::Overflow)
    ));
    drop(other);
    assert_eq!(budget.used(), before);
}

#[test]
fn shared_values_charge_once_and_release_nested_storage_after_the_last_owner() {
    use td_alloc::BudgetShared;
    let root = Budget::with_reservation_limit(4096, 3).unwrap();
    let nested = Buffer::filled(&root, 128, 9u8).unwrap();
    let value = BudgetShared::new(&root, nested).unwrap();
    let charged = root.used();
    assert!(charged > Budget::metadata_bytes() + 128);
    let other = value.try_clone().unwrap();
    assert_eq!(root.used(), charged);
    drop(value);
    assert_eq!(&**other, &[9; 128]);
    assert_eq!(root.used(), charged);
    std::thread::spawn(move || drop(other)).join().unwrap();
    assert_eq!(root.used(), Budget::metadata_bytes());
    let nested = Buffer::filled(&root, 128, 9u8).unwrap();
    assert!(matches!(
        BudgetShared::new(&root, nested),
        Err(BudgetError::Allocation)
    ));
    assert_eq!(root.used(), Budget::metadata_bytes());
}

#[test]
fn growing_preserves_overaligned_values_and_drops_each_once() {
    #[repr(align(256))]
    struct Item<'a>(&'a std::cell::Cell<usize>, usize);
    impl Drop for Item<'_> {
        fn drop(&mut self) {
            self.0.set(self.0.get() + 1);
        }
    }
    let drops = std::cell::Cell::new(0);
    let root = Budget::new(65536).unwrap();
    let mut values = BudgetVec::new(&root).unwrap();
    for i in 0..65 {
        values.try_push(Item(&drops, i)).unwrap();
        assert_eq!(values.as_ptr() as usize % 256, 0);
        assert_eq!(drops.get(), 0);
        assert!(values.iter().enumerate().all(|(at, v)| at == v.1));
    }
    assert!(values.remove(65).is_none());
    drop(values.remove(0).unwrap());
    assert_eq!(drops.get(), 1);
    drop(values);
    assert_eq!(drops.get(), 65);
    assert_eq!(root.used(), Budget::metadata_bytes());
}

#[test]
fn string_growth_and_copy_preserve_utf8_and_refused_owners() {
    let exhausted = Budget::with_reservation_limit(4096, 1).unwrap();
    let mut denied = BudgetString::copy(&exhausted, "é🌎").unwrap();
    let charged = exhausted.used();
    assert!(matches!(
        denied.try_push('語'),
        Err(BudgetError::Allocation)
    ));
    assert_eq!(denied.as_str(), "é🌎");
    assert_eq!(exhausted.used(), charged);
    drop(denied);
    assert_eq!(exhausted.used(), Budget::metadata_bytes());

    let root = Budget::new(4096).unwrap();
    let mut text = BudgetString::copy(&root, "é🌎").unwrap();
    let before = root.used();
    let pressure = root.charge(root.limit() - before).unwrap();
    assert!(matches!(text.try_push('語'), Err(BudgetError::Limit)));
    drop(pressure);
    assert_eq!(text.as_str(), "é🌎");
    assert_eq!(root.used(), before);
    text.try_push('語').unwrap();
    let copy = text.try_clone().unwrap();
    assert_eq!(text, copy);
    assert_eq!(text.as_str(), "é🌎語");
    drop(text);
    drop(copy);
    assert_eq!(root.used(), Budget::metadata_bytes());
}

#[test]
fn string_truncation_keeps_utf8_and_its_charge() {
    let root = Budget::new(4096).unwrap();
    let mut text = BudgetString::copy(&root, "aé🌎b").unwrap();
    let held = root.used();
    let capacity = text.capacity();
    text.truncate(64);
    assert_eq!(text.as_str(), "aé🌎b");
    // Inside the globe's four bytes: back to its start.
    text.truncate(5);
    assert_eq!(text.as_str(), "aé");
    text.truncate(2);
    assert_eq!(text.as_str(), "a");
    text.truncate(0);
    assert_eq!(text.as_str(), "");
    assert_eq!(root.used(), held);
    assert_eq!(text.capacity(), capacity);
}

#[test]
fn reserved_push_returns_unstored_values_without_allocation_or_early_drop() {
    #[derive(Debug)]
    struct Item<'a>(&'a std::cell::Cell<usize>);
    impl Drop for Item<'_> {
        fn drop(&mut self) {
            self.0.set(self.0.get() + 1);
        }
    }
    let drops = std::cell::Cell::new(0);
    let budget = Budget::with_reservation_limit(4096, 1).unwrap();
    let mut values = BudgetVec::with_capacity(&budget, 1).unwrap();
    let charged = budget.used();
    {
        values.push_within_capacity(Item(&drops)).unwrap();
        let refused = values.push_within_capacity(Item(&drops)).unwrap_err();
        assert_eq!(drops.get(), 0);
        assert_eq!(values.len(), 1);
        assert_eq!(budget.used(), charged);
        drop(refused);
        assert_eq!(drops.get(), 1);
    }
    drop(values);
    assert_eq!(drops.get(), 2);
    assert_eq!(budget.used(), Budget::metadata_bytes());
    let mut zero = BudgetVec::<()>::new(&budget).unwrap();
    zero.push_within_capacity(()).unwrap();
    assert_eq!(zero.len(), 1);
}

#[test]
fn sorted_map_refusal_preserves_entries_and_borrowed_lookup() {
    use td_alloc::BudgetMap;
    let root = Budget::with_reservation_limit(65536, 7).unwrap();
    let mut map = BudgetMap::with_capacity(&root, 3).unwrap();
    for (key, value) in [("z", 1), ("a", 2), ("m", 3)] {
        map.try_insert(BudgetString::copy(&root, key).unwrap(), value)
            .unwrap();
    }
    assert_eq!(
        map.keys().map(|k| k.as_str()).collect::<Vec<_>>(),
        ["a", "m", "z"]
    );
    assert_eq!(map.get("m"), Some(&3));
    assert_eq!(
        map.get_index(0).map(|(k, v)| (k.as_str(), *v)),
        Some(("a", 2))
    );
    assert!(map.get_index(map.len()).is_none());
    let replacement = BudgetString::copy(&root, "m").unwrap();
    let key = BudgetString::copy(&root, "b").unwrap();
    let retry_key = BudgetString::copy(&root, "b").unwrap();
    assert_eq!(map.try_insert(replacement, 4).unwrap(), Some(3));
    let charged = root.used() - key.capacity();
    assert_eq!(map.try_insert(key, 5), Err(BudgetError::Allocation));
    assert_eq!(map.len(), 3);
    assert_eq!(root.used(), charged);
    assert_eq!(map.remove("m"), Some(4));
    assert_eq!(map.remove("m"), None);
    *map.try_get_or_insert_with(retry_key, |_| Ok(6)).unwrap() += 1;
    assert_eq!(map.get("b"), Some(&7));
    drop(map);
    assert_eq!(root.used(), Budget::metadata_bytes());
}

#[test]
fn consuming_iterator_keeps_backing_charge_and_drops_unconsumed_values() {
    struct Item<'a>(&'a std::cell::Cell<usize>);
    impl Drop for Item<'_> {
        fn drop(&mut self) {
            self.0.set(self.0.get() + 1);
        }
    }
    let drops = std::cell::Cell::new(0);
    let root = Budget::new(4096).unwrap();
    for consume_all in [false, true] {
        let before = drops.get();
        let mut values = BudgetVec::with_capacity(&root, 4).unwrap();
        for _ in 0..4 {
            values.try_push(Item(&drops)).unwrap();
        }
        let charged = root.used();
        let mut iter = values.into_iter();
        drop(iter.next());
        drop(iter.next_back());
        assert_eq!(iter.len(), 2);
        assert_eq!(iter.as_slice().len(), 2);
        assert_eq!(drops.get(), before + 2);
        if consume_all {
            for item in iter.by_ref() {
                drop(item);
            }
        }
        assert_eq!(root.used(), charged);
        drop(iter);
        assert_eq!(drops.get(), before + 4);
        assert_eq!(root.used(), Budget::metadata_bytes());
    }
}

#[test]
fn fixed_text_keeps_utf8_and_never_allocates_or_partially_appends() {
    use td_alloc::SmallText;
    {
        for value in ["", "é語🌍", "ABCDEFGHIJKLMN", "a\0b", "ééééééé"] {
            let mut text = SmallText::<14>::copy(value).unwrap();
            assert_eq!(text.as_str(), value);
            assert_eq!(text.as_bytes(), value.as_bytes());
            let before = text;
            assert_eq!(text.try_push_str("🌍🌍🌍🌍"), Err(BudgetError::Limit));
            assert_eq!(text.as_str(), before.as_str());
            text.make_ascii_lowercase();
            assert_eq!(text.as_str(), value.to_ascii_lowercase());
        }
        let mut text = SmallText::<8>::new();
        for value in ["é", "語", "a", "é"] {
            text.try_push_str(value).unwrap();
        }
        assert_eq!(text.as_str(), "é語aé");
        assert!(SmallText::<0>::copy("").is_some());
        assert!(SmallText::<0>::copy("x").is_none());
        let text = "x".repeat(255);
        assert_eq!(SmallText::<256>::copy(&text).unwrap().as_str(), text);
        assert!(SmallText::<256>::copy(&"x".repeat(256)).is_none());
    }
}

#[test]
fn string_append_inside_capacity_never_reserves_and_refuses_atomically() {
    let budget = Budget::with_reservation_limit(4096, 1).unwrap();
    let mut text = BudgetString::with_capacity(&budget, 5).unwrap();
    let held = budget.used();
    text.push_str_within_capacity("é").unwrap();
    assert_eq!(
        text.push_str_within_capacity("abcd"),
        Err(BudgetError::Limit)
    );
    assert_eq!(text.as_str(), "é");
    text.push_str_within_capacity("界").unwrap();
    assert_eq!(text.as_str(), "é界");
    text.push_str_within_capacity("").unwrap();
    assert_eq!(budget.used(), held);
}

#[test]
fn owned_storage_uses_one_explicit_allowance_for_allocations_and_replacements() {
    let root = Budget::with_reservation_limit(8192, 4).unwrap();
    let baseline = root.used();
    let mut v = BudgetVec::with_capacity(&root, 1).unwrap();
    v.try_push(1u8).unwrap();
    v.try_push(2).unwrap(); // one replacement allocation
    let mut text = BudgetString::new(&root).unwrap();
    text.try_push_str("abc").unwrap();
    let shared = td_alloc::BudgetShared::new(&root, 42).unwrap();
    assert_eq!(v.try_reserve_exact(128), Err(BudgetError::Allocation));
    assert_eq!(
        text.try_push_str("an append that must grow"),
        Err(BudgetError::Allocation)
    );
    assert_eq!(v.as_slice(), &[1, 2]);
    assert_eq!(text.as_str(), "abc");
    assert_eq!(*shared, 42);
    drop((shared, text, v));
    assert_eq!(root.used(), baseline);
    assert!(matches!(root.child(4096), Err(BudgetError::Allocation)));
    assert_eq!(root.used(), baseline);
}

#[test]
fn default_budget_owns_its_policy_from_metadata_through_worker_growth() {
    let root = Budget::new(65536).unwrap();
    let child = root.child(32768).unwrap();
    let values = std::thread::scope(|scope| {
        scope
            .spawn(|| BudgetVec::filled(&child, 8, 1u8))
            .join()
            .unwrap()
    })
    .unwrap();
    assert_eq!(&*values, &[1; 8]);
    assert_eq!(root.used(), 2 * Budget::metadata_bytes() + 8);
    drop((values, child));
    assert_eq!(root.used(), Budget::metadata_bytes());
}

#[test]
fn explicit_ancestor_bounds_all_workers_even_through_unlimited_children() {
    let root = Budget::with_reservation_limit(65536, 18).unwrap();
    let child = root
        .child_with_reservation_limit(32768, usize::MAX)
        .unwrap();
    let leaf = child.child(16384).unwrap();
    let baseline = root.used();
    let successes = std::thread::scope(|scope| {
        let workers: Vec<_> = (0..4)
            .map(|_| {
                scope.spawn(|| {
                    (0..16)
                        .filter(|_| BudgetVec::<u8>::with_capacity(&leaf, 1).is_ok())
                        .count()
                })
            })
            .collect();
        workers
            .into_iter()
            .map(|worker| worker.join().unwrap())
            .sum::<usize>()
    });
    assert_eq!(successes, 16);
    assert_eq!(root.used(), baseline);
}

#[test]
fn zero_attempts_allows_existing_capacity_and_zero_sized_storage() {
    let parent = Budget::new(8192).unwrap();
    let child = parent.child_with_reservation_limit(4096, 0).unwrap();
    let mut empty = BudgetVec::<u8>::new(&child).unwrap();
    empty.try_reserve(0).unwrap();
    BudgetVec::filled(&child, 20, ()).unwrap();
    assert_eq!(empty.try_push(5), Err(BudgetError::Allocation));
    // A byte refusal never reaches allocation admission.
    let tiny = Budget::with_reservation_limit(Budget::metadata_bytes() + 1, 1).unwrap();
    assert!(matches!(
        BudgetVec::<u8>::with_capacity(&tiny, 2),
        Err(BudgetError::Limit)
    ));
    BudgetVec::<u8>::with_capacity(&tiny, 1).unwrap();
}
