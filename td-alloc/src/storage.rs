use crate::{raw, Budget, BudgetError, Charge};
use core::borrow::Borrow;
use core::fmt;
use core::hash::{Hash, Hasher};
use core::ops::{Deref, DerefMut};
use td_std::{
    boxed::Box,
    string::String,
    vec::{IntoIter, Vec},
};

fn growth_capacity<T>(budget: &Budget, current: usize, needed: usize) -> usize {
    let minimum = match core::mem::size_of::<T>() {
        1 => 8,
        2..=1024 => 4,
        _ => 1,
    };
    let preferred = current.saturating_mul(2).max(minimum).max(needed);
    let available = budget
        .remaining()
        .min(isize::MAX as usize)
        .checked_div(core::mem::size_of::<T>())
        .unwrap_or(usize::MAX);
    // Take usable spare capacity together instead of repeatedly reallocating
    // one element near a stable cap. This hint never replaces admission, and
    // needed still gets an attempt if a concurrent owner returns its storage.
    preferred.min(available).max(needed)
}

/// Holds the charges for a single operation that asks its caller
/// for fresh buffers. Account separately for any retained
/// output before releasing this scratch.
pub struct Scratch(BudgetVec<Charge>);

impl Scratch {
    pub fn new(budget: &Budget) -> Result<Self, BudgetError> {
        Ok(Self(BudgetVec::new(budget)?))
    }

    /// The supplier must request only the given capacity in bytes.
    pub fn buffer<T>(
        &mut self,
        bytes: usize,
        supply: impl FnOnce(&Budget, usize) -> Result<T, crate::Error>,
    ) -> Option<T> {
        let charge = self.0.budget().charge(bytes).ok()?;
        self.0.try_push(charge).ok()?;
        match supply(self.0.budget(), bytes) {
            Ok(buffer) => Some(buffer),
            Err(_) => {
                self.0.pop();
                None
            }
        }
    }
}

/// Owned storage whose capacity is admitted before allocating. Only slice
/// access escapes; growth and ownership retain the original budget.
pub struct BudgetVec<T> {
    // Field order is part of the contract: free storage before releasing charge.
    values: Vec<T>,
    charge: Charge,
}
impl<T> BudgetVec<T> {
    pub fn new(budget: &Budget) -> Result<Self, BudgetError> {
        Self::with_capacity(budget, 0)
    }
    pub fn with_capacity(budget: &Budget, capacity: usize) -> Result<Self, BudgetError> {
        let layout =
            core::alloc::Layout::array::<T>(capacity).map_err(|_| BudgetError::Overflow)?;
        let charge = budget.charge(layout.size())?;
        let values = raw::vector(budget, capacity)?;
        Ok(Self { values, charge })
    }
    pub fn as_slice(&self) -> &[T] {
        &self.values
    }
    pub fn capacity(&self) -> usize {
        self.values.capacity()
    }
    pub fn budget(&self) -> &Budget {
        self.charge.budget()
    }
    pub fn try_reserve_exact(&mut self, additional: usize) -> Result<(), BudgetError> {
        let capacity = self
            .len()
            .checked_add(additional)
            .ok_or(BudgetError::Overflow)?;
        if capacity <= self.capacity() {
            return Ok(());
        }
        // Conservatively admit the full replacement even when realloc can
        // extend in place. On refusal the old allocation and charge survive.
        let layout =
            core::alloc::Layout::array::<T>(capacity).map_err(|_| BudgetError::Overflow)?;
        self.charge.replace_layout(layout.size(), |budget| {
            raw::grow_vector(budget, &mut self.values, capacity)
        })
    }
    pub fn try_reserve(&mut self, additional: usize) -> Result<(), BudgetError> {
        let needed = self
            .len()
            .checked_add(additional)
            .ok_or(BudgetError::Overflow)?;
        if needed <= self.capacity() {
            return Ok(());
        }
        let preferred = growth_capacity::<T>(self.budget(), self.capacity(), needed);
        match self.try_reserve_exact(preferred - self.len()) {
            Err(BudgetError::Limit | BudgetError::Overflow) if preferred != needed => {
                self.try_reserve_exact(additional)
            }
            result => result,
        }
    }
    #[inline]
    pub fn try_push(&mut self, value: T) -> Result<(), BudgetError> {
        if self.values.len() == self.values.capacity() {
            self.try_reserve(1)?;
        }
        self.values.push(value);
        Ok(())
    }
    /// Append without allocating, returning the value if capacity is full.
    #[inline]
    pub fn push_within_capacity(&mut self, value: T) -> Result<(), T> {
        if self.values.len() == self.values.capacity() {
            return Err(value);
        }
        self.values.push(value);
        Ok(())
    }
    /// Remove an element without allocating; an invalid index changes nothing.
    pub fn remove(&mut self, index: usize) -> Option<T> {
        if index < self.len() {
            Some(self.values.remove(index))
        } else {
            None
        }
    }
    pub fn pop(&mut self) -> Option<T> {
        self.values.pop()
    }
    pub fn clear(&mut self) {
        self.values.clear();
    }
    pub fn truncate(&mut self, len: usize) {
        self.values.truncate(len);
    }
    pub fn freeze(self) -> Buffer<T> {
        Buffer(self)
    }
}
impl<T: PartialEq> BudgetVec<T> {
    pub fn dedup(&mut self) {
        self.values.dedup();
    }
}
impl<T: Copy> BudgetVec<T> {
    pub fn filled(budget: &Budget, len: usize, value: T) -> Result<Self, BudgetError> {
        let mut out = Self::with_capacity(budget, len)?;
        out.values.resize_with(len, || value);
        Ok(out)
    }
    pub fn try_extend_from_slice(&mut self, values: &[T]) -> Result<(), BudgetError> {
        self.try_reserve(values.len())?;
        // Deliberately do not invoke a user-defined Clone implementation.
        for &value in values {
            self.values.push(value);
        }
        Ok(())
    }
}
impl<T> Deref for BudgetVec<T> {
    type Target = [T];
    #[inline]
    fn deref(&self) -> &[T] {
        &self.values
    }
}
impl<T> DerefMut for BudgetVec<T> {
    #[inline]
    fn deref_mut(&mut self) -> &mut [T] {
        &mut self.values
    }
}

impl<T: fmt::Debug> fmt::Debug for BudgetVec<T> {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        self.values.fmt(f)
    }
}
impl<T: PartialEq> PartialEq for BudgetVec<T> {
    fn eq(&self, other: &Self) -> bool {
        self.values == other.values
    }
}
impl<T: Eq> Eq for BudgetVec<T> {}
impl<'a, T> IntoIterator for &'a BudgetVec<T> {
    type Item = &'a T;
    type IntoIter = core::slice::Iter<'a, T>;
    fn into_iter(self) -> Self::IntoIter {
        self.iter()
    }
}
impl<'a, T> IntoIterator for &'a mut BudgetVec<T> {
    type Item = &'a mut T;
    type IntoIter = core::slice::IterMut<'a, T>;
    fn into_iter(self) -> Self::IntoIter {
        self.iter_mut()
    }
}

/// Consuming iteration retains the backing allocation's charge until drop.
pub struct BudgetIntoIter<T> {
    values: IntoIter<T>,
    _charge: Charge,
}
impl<T> IntoIterator for BudgetVec<T> {
    type Item = T;
    type IntoIter = BudgetIntoIter<T>;
    fn into_iter(self) -> Self::IntoIter {
        BudgetIntoIter {
            values: self.values.into_iter(),
            _charge: self.charge,
        }
    }
}
impl<T> BudgetIntoIter<T> {
    pub fn as_slice(&self) -> &[T] {
        self.values.as_slice()
    }
}
impl<T> Iterator for BudgetIntoIter<T> {
    type Item = T;
    fn next(&mut self) -> Option<T> {
        self.values.next()
    }
    fn size_hint(&self) -> (usize, Option<usize>) {
        self.values.size_hint()
    }
}
impl<T> DoubleEndedIterator for BudgetIntoIter<T> {
    fn next_back(&mut self) -> Option<T> {
        self.values.next_back()
    }
}
impl<T> ExactSizeIterator for BudgetIntoIter<T> {}
impl<T> core::iter::FusedIterator for BudgetIntoIter<T> {}
impl<T: Hash> Hash for BudgetVec<T> {
    fn hash<H: Hasher>(&self, state: &mut H) {
        self.values.hash(state);
    }
}

/// Sorted, compact owned map. Lookup is logarithmic; insertion shifts entries.
/// Keys and values must own admission for any nested allocations.
#[derive(Debug, PartialEq, Eq)]
pub struct BudgetMap<K, V> {
    entries: BudgetVec<(K, V)>,
}
impl<K, V> BudgetMap<K, V> {
    pub fn with_capacity(budget: &Budget, capacity: usize) -> Result<Self, BudgetError> {
        Ok(Self {
            entries: BudgetVec::with_capacity(budget, capacity)?,
        })
    }

    pub fn new(budget: &Budget) -> Result<Self, BudgetError> {
        Ok(Self {
            entries: BudgetVec::new(budget)?,
        })
    }
    pub fn budget(&self) -> &Budget {
        self.entries.budget()
    }
    pub fn len(&self) -> usize {
        self.entries.len()
    }
    pub fn is_empty(&self) -> bool {
        self.entries.is_empty()
    }
    pub fn capacity(&self) -> usize {
        self.entries.capacity()
    }
    /// Borrow the entry at its sorted position, without exposing key mutation.
    pub fn get_index(&self, index: usize) -> Option<(&K, &V)> {
        self.entries.get(index).map(|(key, value)| (key, value))
    }
    pub fn iter(&self) -> impl DoubleEndedIterator<Item = (&K, &V)> + ExactSizeIterator {
        self.entries.iter().map(|(key, value)| (key, value))
    }
    pub fn keys(&self) -> impl DoubleEndedIterator<Item = &K> + ExactSizeIterator {
        self.entries.iter().map(|(key, _)| key)
    }
    pub fn values(&self) -> impl DoubleEndedIterator<Item = &V> + ExactSizeIterator {
        self.entries.iter().map(|(_, value)| value)
    }
    pub fn values_mut(&mut self) -> impl DoubleEndedIterator<Item = &mut V> + ExactSizeIterator {
        self.entries.iter_mut().map(|(_, value)| value)
    }
}
impl<K: Ord, V> BudgetMap<K, V> {
    fn locate<Q: Ord + ?Sized>(&self, key: &Q) -> Result<usize, usize>
    where
        K: Borrow<Q>,
    {
        self.entries
            .binary_search_by(|(stored, _)| stored.borrow().cmp(key))
    }
    pub fn get<Q: Ord + ?Sized>(&self, key: &Q) -> Option<&V>
    where
        K: Borrow<Q>,
    {
        self.entries
            .get(self.locate(key).ok()?)
            .map(|(_, value)| value)
    }
    pub fn get_mut<Q: Ord + ?Sized>(&mut self, key: &Q) -> Option<&mut V>
    where
        K: Borrow<Q>,
    {
        let index = self.locate(key).ok()?;
        self.entries.get_mut(index).map(|(_, value)| value)
    }
    pub fn contains_key<Q: Ord + ?Sized>(&self, key: &Q) -> bool
    where
        K: Borrow<Q>,
    {
        self.locate(key).is_ok()
    }
    pub fn try_insert(&mut self, key: K, value: V) -> Result<Option<V>, BudgetError> {
        match self.locate(&key) {
            Ok(index) => {
                let (_, stored) = self.entries.get_mut(index).ok_or(BudgetError::Overflow)?;
                Ok(Some(core::mem::replace(stored, value)))
            }
            Err(index) => {
                self.entries.try_push((key, value))?;
                self.entries
                    .get_mut(index..)
                    .ok_or(BudgetError::Overflow)?
                    .rotate_right(1);
                Ok(None)
            }
        }
    }
    pub fn try_get_or_insert_with(
        &mut self,
        key: K,
        make: impl FnOnce(&Budget) -> Result<V, BudgetError>,
    ) -> Result<&mut V, BudgetError> {
        let index = match self.locate(&key) {
            Ok(index) => index,
            Err(index) => {
                let value = make(self.budget())?;
                self.entries.try_push((key, value))?;
                self.entries
                    .get_mut(index..)
                    .ok_or(BudgetError::Overflow)?
                    .rotate_right(1);
                index
            }
        };
        self.entries
            .get_mut(index)
            .map(|(_, value)| value)
            .ok_or(BudgetError::Overflow)
    }
    pub fn remove<Q: Ord + ?Sized>(&mut self, key: &Q) -> Option<V>
    where
        K: Borrow<Q>,
    {
        self.entries
            .remove(self.locate(key).ok()?)
            .map(|(_, value)| value)
    }
}
impl<K: Hash, V: Hash> Hash for BudgetMap<K, V> {
    fn hash<H: Hasher>(&self, state: &mut H) {
        self.entries.hash(state);
    }
}
impl<K, V> IntoIterator for BudgetMap<K, V> {
    type Item = (K, V);
    type IntoIter = BudgetIntoIter<(K, V)>;
    fn into_iter(self) -> Self::IntoIter {
        self.entries.into_iter()
    }
}
impl<'a, K, V> IntoIterator for &'a BudgetMap<K, V> {
    type Item = (&'a K, &'a V);
    type IntoIter =
        core::iter::Map<core::slice::Iter<'a, (K, V)>, fn(&'a (K, V)) -> (&'a K, &'a V)>;
    fn into_iter(self) -> Self::IntoIter {
        self.entries.iter().map(|(k, v)| (k, v))
    }
}

/// Fixed-length, movable backing for parsers. Neither growth nor uncharged
/// ownership extraction is exposed. Views remain borrowed from this owner.
pub struct Buffer<T>(BudgetVec<T>);
impl<T: Copy> Buffer<T> {
    pub fn copy(budget: &Budget, values: &[T]) -> Result<Self, BudgetError> {
        let mut out = BudgetVec::with_capacity(budget, values.len())?;
        out.try_extend_from_slice(values)?;
        Ok(out.freeze())
    }
    pub fn filled(budget: &Budget, len: usize, value: T) -> Result<Self, BudgetError> {
        Ok(BudgetVec::filled(budget, len, value)?.freeze())
    }
}
impl<T> Buffer<T> {
    pub fn budget(&self) -> &Budget {
        self.0.budget()
    }
    pub fn into_vec(self) -> BudgetVec<T> {
        self.0
    }
}
impl<T> Deref for Buffer<T> {
    type Target = [T];
    #[inline]
    fn deref(&self) -> &[T] {
        &self.0
    }
}
impl<T> DerefMut for Buffer<T> {
    #[inline]
    fn deref_mut(&mut self) -> &mut [T] {
        &mut self.0
    }
}

/// UTF-8 storage with fallible growth and no mutable byte/Vec escape hatch.
pub struct BudgetString {
    values: String,
    charge: Charge,
}
impl BudgetString {
    pub fn copy(budget: &Budget, text: &str) -> Result<Self, BudgetError> {
        let mut out = Self::with_capacity(budget, text.len())?;
        out.try_push_str(text)?;
        Ok(out)
    }
    pub fn try_clone(&self) -> Result<Self, BudgetError> {
        Self::copy(self.budget(), self.as_str())
    }
    #[inline]
    pub fn try_push(&mut self, value: char) -> Result<(), BudgetError> {
        if self.values.capacity() - self.values.len() >= value.len_utf8() {
            self.values.push(value);
            Ok(())
        } else {
            self.try_push_str(value.encode_utf8(&mut [0; 4]))
        }
    }
    pub fn capacity(&self) -> usize {
        self.values.capacity()
    }
    pub fn make_ascii_lowercase(&mut self) {
        self.values.make_ascii_lowercase();
    }

    pub fn new(budget: &Budget) -> Result<Self, BudgetError> {
        Self::with_capacity(budget, 0)
    }
    pub fn with_capacity(budget: &Budget, capacity: usize) -> Result<Self, BudgetError> {
        let BudgetVec { values, charge } = BudgetVec::<u8>::with_capacity(budget, capacity)?;
        // Empty, valid UTF-8. String adopts the exact capacity without copying.
        let values = String::from_utf8(values).map_err(|_| BudgetError::Overflow)?;
        Ok(Self { values, charge })
    }
    /// Append only inside admitted capacity, without attempting growth.
    /// A refusal leaves the string unchanged.
    #[inline]
    pub fn push_str_within_capacity(&mut self, value: &str) -> Result<(), BudgetError> {
        if value.len() > self.values.capacity() - self.values.len() {
            return Err(BudgetError::Limit);
        }
        self.values.push_str(value);
        Ok(())
    }
    #[inline]
    pub fn try_push_str(&mut self, value: &str) -> Result<(), BudgetError> {
        let needed = self
            .values
            .len()
            .checked_add(value.len())
            .ok_or(BudgetError::Overflow)?;
        if needed > self.values.capacity() {
            let preferred = growth_capacity::<u8>(self.budget(), self.values.capacity(), needed);
            match self.charge.replace_layout(preferred, |budget| {
                raw::grow_string(budget, &mut self.values, preferred)
            }) {
                Err(BudgetError::Limit | BudgetError::Overflow) if preferred != needed => {
                    self.charge.replace_layout(needed, |budget| {
                        raw::grow_string(budget, &mut self.values, needed)
                    })?;
                }
                result => result?,
            }
        }
        self.values.push_str(value);
        Ok(())
    }
    #[inline]
    pub fn as_str(&self) -> &str {
        &self.values
    }
    pub fn clear(&mut self) {
        self.values.clear();
    }
    /// Shortens it to at most `len` bytes, cut further back to the char
    /// boundary at or below; its capacity and charge are kept.
    pub fn truncate(&mut self, len: usize) {
        let mut len = len.min(self.values.len());
        while !self.values.is_char_boundary(len) {
            len -= 1;
        }
        self.values.truncate(len);
    }
    pub fn budget(&self) -> &Budget {
        self.charge.budget()
    }
}

impl Deref for BudgetString {
    type Target = str;
    #[inline]
    fn deref(&self) -> &str {
        self.as_str()
    }
}
impl fmt::Debug for BudgetString {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        self.values.fmt(f)
    }
}
impl fmt::Display for BudgetString {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        self.values.fmt(f)
    }
}
impl PartialEq for BudgetString {
    fn eq(&self, other: &Self) -> bool {
        self.values == other.values
    }
}
impl PartialEq<str> for BudgetString {
    fn eq(&self, other: &str) -> bool {
        self.as_str() == other
    }
}
impl PartialEq<&str> for BudgetString {
    fn eq(&self, other: &&str) -> bool {
        self.as_str() == *other
    }
}
impl Eq for BudgetString {}
impl PartialOrd for BudgetString {
    fn partial_cmp(&self, other: &Self) -> Option<core::cmp::Ordering> {
        Some(self.cmp(other))
    }
}
impl Ord for BudgetString {
    fn cmp(&self, other: &Self) -> core::cmp::Ordering {
        self.as_str().cmp(other.as_str())
    }
}
impl Hash for BudgetString {
    fn hash<H: Hasher>(&self, state: &mut H) {
        self.as_str().hash(state);
    }
}
impl Borrow<str> for BudgetString {
    fn borrow(&self) -> &str {
        self.as_str()
    }
}

/// One mutable value. Free its allocation before returning the charge.
pub struct BudgetBox<T> {
    value: Box<[T; 1]>,
    _charge: Charge,
}

impl<T> BudgetBox<T> {
    pub fn new(budget: &Budget, value: T) -> Result<Self, BudgetError> {
        let mut slot = BudgetVec::with_capacity(budget, 1)?;
        slot.push_within_capacity(value)
            .map_err(|_| BudgetError::Overflow)?;
        let BudgetVec { values, charge } = slot;
        // Vec to Box<[T; 1]> is in place at exact capacity. A zero-sized
        // T has no allocation at all.
        let value = values.try_into().map_err(|_| BudgetError::Overflow)?;
        Ok(Self {
            value,
            _charge: charge,
        })
    }
}

impl<T> Deref for BudgetBox<T> {
    type Target = T;

    fn deref(&self) -> &T {
        let [value] = self.value.as_ref();
        value
    }
}

impl<T> DerefMut for BudgetBox<T> {
    fn deref_mut(&mut self) -> &mut T {
        let [value] = self.value.as_mut();
        value
    }
}

/// Fallible immutable shared ownership. The control block and value stay
/// charged until the final owner drops; nested allocations need owned storage.
pub struct BudgetShared<T>(raw::Shared<SharedValue<T>>);
struct SharedValue<T> {
    value: T,
    charge: Charge,
}
impl<T> BudgetShared<T> {
    pub fn ptr_eq(left: &Self, right: &Self) -> bool {
        core::ptr::eq(left.deref(), right.deref())
    }

    /// A snapshot only. Another thread borrowing this handle can clone it.
    pub fn is_sole_owner(&self) -> bool {
        self.0.is_sole_owner()
    }

    pub fn new(budget: &Budget, value: T) -> Result<Self, BudgetError> {
        Self::with_retained_bytes(budget, value, 0)
    }

    /// Keep accounting for externally allocated storage owned by the
    /// value, including its spare capacity, until the last handle drops.
    pub fn with_retained_bytes(
        budget: &Budget,
        value: T,
        retained: usize,
    ) -> Result<Self, BudgetError> {
        let bytes = raw::Shared::<SharedValue<T>>::bytes()
            .checked_add(retained)
            .ok_or(BudgetError::Overflow)?;
        let charge = budget.charge(bytes)?;
        Ok(Self(raw::Shared::new(
            budget,
            SharedValue { value, charge },
        )?))
    }
    pub fn try_clone(&self) -> Result<Self, BudgetError> {
        Ok(Self(self.0.try_clone()?))
    }
    pub fn budget(&self) -> &Budget {
        self.0.get().charge.budget()
    }
}
impl<T> Deref for BudgetShared<T> {
    type Target = T;
    fn deref(&self) -> &T {
        &self.0.get().value
    }
}
impl<T: fmt::Debug> fmt::Debug for BudgetShared<T> {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        self.deref().fmt(f)
    }
}
impl<T: PartialEq> PartialEq for BudgetShared<T> {
    fn eq(&self, other: &Self) -> bool {
        self.deref() == other.deref()
    }
}
impl<T: Eq> Eq for BudgetShared<T> {}
impl<T> AsRef<T> for BudgetShared<T> {
    fn as_ref(&self) -> &T {
        self
    }
}
impl<T: Ord> PartialOrd for BudgetShared<T> {
    fn partial_cmp(&self, other: &Self) -> Option<core::cmp::Ordering> {
        Some(self.cmp(other))
    }
}
impl<T: Ord> Ord for BudgetShared<T> {
    fn cmp(&self, other: &Self) -> core::cmp::Ordering {
        self.deref().cmp(other.deref())
    }
}
impl<T: Hash> Hash for BudgetShared<T> {
    fn hash<H: Hasher>(&self, state: &mut H) {
        self.deref().hash(state);
    }
}
impl Borrow<str> for BudgetShared<BudgetString> {
    fn borrow(&self) -> &str {
        self.as_str()
    }
}

impl PartialEq<&str> for BudgetShared<BudgetString> {
    fn eq(&self, other: &&str) -> bool {
        self.as_str() == *other
    }
}

/// Typed arena with stable indices, not stable addresses. Values are destroyed
/// together on drop; references borrow the arena and prevent simultaneous growth.
/// Indices belong to this arena and are ordinary bounds-checked offsets.
pub struct Arena<T>(BudgetVec<T>);
impl<T> Arena<T> {
    pub fn new(budget: &Budget) -> Result<Self, BudgetError> {
        Ok(Self(BudgetVec::new(budget)?))
    }
    pub fn with_capacity(budget: &Budget, capacity: usize) -> Result<Self, BudgetError> {
        Ok(Self(BudgetVec::with_capacity(budget, capacity)?))
    }
    pub fn try_insert(&mut self, value: T) -> Result<usize, BudgetError> {
        let index = self.0.len();
        self.0.try_push(value)?;
        Ok(index)
    }
    pub fn get(&self, index: usize) -> Option<&T> {
        self.0.get(index)
    }
    pub fn get_mut(&mut self, index: usize) -> Option<&mut T> {
        self.0.get_mut(index)
    }
    pub fn len(&self) -> usize {
        self.0.len()
    }
    pub fn is_empty(&self) -> bool {
        self.0.is_empty()
    }
}
