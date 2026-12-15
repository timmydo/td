//! Frame lifecycle over host-owned Wayland backing files.
use crate::client::{frame_slot, FrameSlot, Objects, Tag};
use crate::present::{BufferState, Layout};
use td_std::{string::String, vec::Vec};

/// Access to the file requires an exclusive borrow of its owner.
pub trait FrameBuffer {
    type File;
    fn id(&self) -> u32;
    fn layout(&self) -> Layout;
    fn state(&self) -> &BufferState;
    fn parts(&mut self) -> (&mut BufferState, &Self::File);
}

/// A reusable index refers to the current pool only. Consume the plan
/// before mutating the pool again.
pub struct FramePlan {
    pub surface: td_draw::Surface,
    pub layout: Layout,
    pub reusable: Option<usize>,
}

pub fn prepare_in<B: FrameBuffer, T: Tag>(
    admission: &dyn td_alloc::Reservations,
    objects: &mut Objects<T>,
    buffers: &mut Vec<B>,
    width: usize,
    height: usize,
    send: impl FnOnce(u32, u16, &[u32]) -> Result<(), String>,
) -> Result<Option<FramePlan>, String> {
    let error = |why| td_alloc::string_in(admission, why).unwrap_or_default();
    let (surface, slot) = frame_slot(width, height, buffers, |b| {
        b.state().available().then(|| b.layout().extent())
    })
    .map_err(error)?;
    let layout = Layout::frame(surface).map_err(error)?;
    let reusable = match slot {
        FrameSlot::Wait => return Ok(None),
        FrameSlot::Reuse(index) => Some(index),
        FrameSlot::Create => None,
        FrameSlot::Replace(index) => {
            let tail = buffers
                .get_mut(index..)
                .filter(|s| !s.is_empty())
                .ok_or_else(|| error("buffer slot"))?;
            tail.rotate_left(1);
            let old = buffers.pop().ok_or_else(|| error("buffer slot"))?;
            send(old.id(), 0, &[])?;
            objects.retire(old.id()).map_err(error)?;
            None
        }
    };
    Ok(Some(FramePlan {
        surface,
        layout,
        reusable,
    }))
}

/// Attempt every scrub, retaining the first error. Busy buffers remain
/// pending until release or final cleanup.
pub fn scrub<B: FrameBuffer, E>(
    repaint: &mut td_draw::Repaint,
    buffers: &mut [B],
    mut zero: impl FnMut(&B::File, usize) -> Result<(), E>,
) -> Result<(), E> {
    repaint.scrub();
    let mut result = Ok(());
    for buffer in buffers {
        let bytes = buffer.layout().bytes();
        let (state, file) = buffer.parts();
        result = result.and(state.scrub(|| zero(file, bytes)));
    }
    result
}

#[derive(Debug, Eq, PartialEq)]
pub enum ReleaseError<E> {
    Missing,
    Duplicate,
    Zero(E),
}

pub fn release<B: FrameBuffer, E>(
    buffers: &mut [B],
    id: u32,
    zero: impl FnOnce(&B::File, usize) -> Result<(), E>,
) -> Result<(), ReleaseError<E>> {
    let buffer = buffers
        .iter_mut()
        .find(|b| b.id() == id)
        .ok_or(ReleaseError::Missing)?;
    let bytes = buffer.layout().bytes();
    let (state, file) = buffer.parts();
    if !state
        .release(|| zero(file, bytes))
        .map_err(ReleaseError::Zero)?
    {
        return Err(ReleaseError::Duplicate);
    }
    Ok(())
}

#[cfg(test)]
#[allow(clippy::unwrap_used)]
mod tests {
    use super::*;

    struct Memory {
        id: u32,
        layout: Layout,
        state: BufferState,
    }

    impl Memory {
        fn new(id: u32, width: usize) -> Self {
            let surface = td_draw::Surface::new(width, 2, Default::default()).unwrap();
            Self {
                id,
                layout: Layout::frame(surface).unwrap(),
                state: BufferState::default(),
            }
        }
    }

    impl FrameBuffer for Memory {
        type File = u32;
        fn id(&self) -> u32 {
            self.id
        }
        fn layout(&self) -> Layout {
            self.layout
        }
        fn state(&self) -> &BufferState {
            &self.state
        }
        fn parts(&mut self) -> (&mut BufferState, &u32) {
            (&mut self.state, &self.id)
        }
    }

    #[test]
    fn replacement_preserves_pool_order_and_skips_unavailable_buffers() {
        use crate::client::Kind;
        let mut buffers = Vec::new();
        let mut objects = Objects::<bool>::default();
        for width in 1..=3 {
            buffers.push(Memory::new(objects.allocate(Kind::Buffer).unwrap(), width));
        }
        let mut requests = Vec::new();
        let mut send = |id, op, words: &[u32]| {
            requests.push((id, op, words.len()));
            Ok(())
        };
        let none = td_alloc::Alloc::new(0);
        let first = buffers.first_mut().unwrap();
        first.state.submit(1, || Ok::<_, ()>(())).unwrap();
        let plan = prepare_in(&none, &mut objects, &mut buffers, 3, 2, &mut send)
            .unwrap()
            .unwrap();
        assert_eq!(plan.reusable, Some(2));
        let plan = prepare_in(&none, &mut objects, &mut buffers, 1, 2, &mut send)
            .unwrap()
            .unwrap();
        assert_eq!(plan.reusable, None);
        assert_eq!(plan.layout.bytes(), 8);
        assert_eq!(requests, [(11, 0, 0)]);
        assert_eq!(objects.get(11), Some(Kind::RetiredBuffer));
        assert!(buffers.iter().map(FrameBuffer::id).eq([10, 12]));
    }

    #[test]
    fn replacing_the_first_slot_does_not_swap_the_two_survivors() {
        let mut buffers = Vec::new();
        let mut objects = Objects::<bool>::default();
        for width in 1..=3 {
            let id = objects.allocate(crate::client::Kind::Buffer).unwrap();
            buffers.push(Memory::new(id, width));
        }
        let plan = prepare_in(
            &td_alloc::Alloc::new(0),
            &mut objects,
            &mut buffers,
            4,
            2,
            |id, _, _| {
                assert_eq!(id, 10);
                Ok(())
            },
        )
        .unwrap()
        .unwrap();
        assert_eq!(plan.reusable, None);
        assert!(buffers.iter().map(FrameBuffer::id).eq([11, 12]));
    }

    #[test]
    fn scrub_visits_every_released_file_and_defers_busy_storage() {
        let mut buffers = [Memory::new(10, 1), Memory::new(11, 2), Memory::new(12, 3)];
        let [_, busy, _] = &mut buffers;
        busy.state.submit(1, || Ok::<_, ()>(())).unwrap();
        let mut zeros = td_std::vec::Vec::new();
        let result = scrub(
            &mut td_draw::Repaint::default(),
            &mut buffers,
            |id, bytes| {
                zeros.push((*id, bytes));
                Err(*id)
            },
        );
        assert_eq!(result, Err(10));
        assert_eq!(zeros, [(10, 8), (12, 24)]);
        assert!(buffers
            .iter()
            .all(|b| !b.state.available() && b.state.held().is_none()));
        assert_eq!(
            release(&mut buffers, 11, |id, bytes| {
                zeros.push((*id, bytes));
                Ok::<_, ()>(())
            }),
            Ok(())
        );
        assert_eq!(zeros.last(), Some(&(11, 16)));
        assert_eq!(
            release(&mut buffers, 11, |_, _| Err(())),
            Err(ReleaseError::Duplicate)
        );
        assert_eq!(
            release(&mut buffers, 15, |_, _| Err(())),
            Err(ReleaseError::Missing)
        );
        assert_eq!(buffers.iter().filter(|b| b.state.available()).count(), 1);
    }
}
