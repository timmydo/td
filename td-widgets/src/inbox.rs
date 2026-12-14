//! Wayland stream framing and received rights. An event and its right
//! may arrive on different reads, so the consumer drains each in order.

use crate::wire::{self, Message};
use td_alloc::Reservations;
use td_std::{string::String, vec::Vec};

pub const READ_BYTES: usize = 16 * 1024;
pub const PENDING_BYTES: usize = 128 * 1024;
pub const DESCRIPTORS: usize = 8;

#[derive(Debug, Eq, PartialEq)]
pub enum Error {
    Budget,
    Storage,
}

pub struct Inbox<R> {
    pending: Vec<u8>,
    rights: [Option<R>; DESCRIPTORS],
}

impl<R> Default for Inbox<R> {
    fn default() -> Self {
        Self {
            pending: Vec::new(),
            rights: core::array::from_fn(|_| None),
        }
    }
}

impl<R> Inbox<R> {
    /// Admit the entire byte budget up front for a long-running connection.
    pub fn new_in(admission: &dyn Reservations) -> Result<Self, Error> {
        Ok(Self {
            pending: td_alloc::with_capacity_in(admission, PENDING_BYTES)
                .map_err(|_| Error::Storage)?,
            ..Self::default()
        })
    }

    pub fn descriptors(&self) -> usize {
        self.rights.iter().take_while(|slot| slot.is_some()).count()
    }

    pub fn has_bytes(&self) -> bool {
        !self.pending.is_empty()
    }

    /// A refused read drops only the new rights and queues no bytes.
    pub fn receive_in(
        &mut self,
        admission: &dyn Reservations,
        bytes: &[u8],
        rights: Vec<R>,
    ) -> Result<(), Error> {
        let start = self.descriptors();
        if bytes.len() > READ_BYTES
            || bytes.len() > PENDING_BYTES.saturating_sub(self.pending.len())
            || rights.len() > DESCRIPTORS.saturating_sub(start)
        {
            return Err(Error::Budget);
        }
        let slots = self.rights.get_mut(start..).ok_or(Error::Budget)?;
        td_alloc::extend_from_slice_in(admission, &mut self.pending, bytes)
            .map_err(|_| Error::Storage)?;
        for (slot, right) in slots.iter_mut().zip(rights) {
            *slot = Some(right);
        }
        Ok(())
    }

    /// Enqueue a single right delivered separately from its event.
    pub fn push(&mut self, right: R) -> Result<(), Error> {
        let slot = self
            .rights
            .iter_mut()
            .find(|slot| slot.is_none())
            .ok_or(Error::Budget)?;
        *slot = Some(right);
        Ok(())
    }

    pub fn pop(&mut self) -> Option<R> {
        let right = self.rights.first_mut()?.take()?;
        self.rights.rotate_left(1);
        Some(right)
    }

    pub fn take_in(&mut self, admission: &dyn Reservations) -> Result<Option<Message>, String> {
        wire::take_in(admission, &mut self.pending)
    }
}

#[cfg(test)]
#[allow(clippy::unwrap_used)]
mod tests {
    use super::*;
    use td_alloc::Alloc;

    #[test]
    fn a_split_message_keeps_its_right_until_consumed_even_on_refusal() {
        let no = Alloc::new(0);
        assert!(matches!(Inbox::<u32>::new_in(&no), Err(Error::Storage)));
        let mut inbox = Inbox::new_in(&Alloc::new(1)).unwrap();
        let mut body = wire::Builder::new();
        body.u32(99);
        let encoded = body.message(2, 0).unwrap();
        let (start, rest) = encoded.split_at(3);
        inbox.receive_in(&no, start, vec![1, 2]).unwrap();
        assert_eq!(inbox.take_in(&no), Ok(None));
        inbox.receive_in(&no, rest, vec![3]).unwrap();
        assert_eq!(inbox.take_in(&no), Err(String::new()));
        assert_eq!(inbox.descriptors(), 3);
        let unlimited = Alloc::UNLIMITED;
        assert_eq!(
            inbox.take_in(&unlimited).unwrap().unwrap().payload,
            99u32.to_ne_bytes()
        );
        assert!(!inbox.has_bytes());
        assert_eq!(inbox.pop(), Some(1));
        inbox.push(4).unwrap();
        assert_eq!(
            core::array::from_fn(|_| inbox.pop()),
            [Some(2), Some(3), Some(4), None]
        );
    }

    #[test]
    fn refused_reads_drop_their_own_rights_only() {
        struct Right<'a>(&'a core::cell::Cell<usize>);
        impl Drop for Right<'_> {
            fn drop(&mut self) {
                self.0.set(self.0.get() + 1);
            }
        }
        let drops = core::cell::Cell::new(0);
        let no = Alloc::new(0);
        let mut inbox = Inbox::default();
        inbox.push(Right(&drops)).unwrap();
        assert_eq!(
            inbox.receive_in(&no, &[1], vec![Right(&drops)]),
            Err(Error::Storage)
        );
        assert_eq!(drops.get(), 1);
        assert_eq!(inbox.descriptors(), 1);
        for _ in 1..DESCRIPTORS {
            inbox.push(Right(&drops)).unwrap();
        }
        assert_eq!(
            inbox.receive_in(&no, &[1], vec![Right(&drops)]),
            Err(Error::Budget)
        );
        assert_eq!(drops.get(), 2);
        assert!(!inbox.has_bytes());
        drop(inbox);
        assert_eq!(drops.get(), DESCRIPTORS + 2);
    }

    #[test]
    fn filling_the_byte_budget_prevents_queuing_a_new_right() {
        let no = Alloc::new(0);
        let mut inbox = Inbox::new_in(&Alloc::new(1)).unwrap();
        for _ in 0..PENDING_BYTES / READ_BYTES {
            inbox.receive_in(&no, &[1; READ_BYTES], vec![]).unwrap();
        }
        assert_eq!(inbox.receive_in(&no, &[1], vec![7]), Err(Error::Budget));
        assert_eq!(inbox.descriptors(), 0);
    }
}
