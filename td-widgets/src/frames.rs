//! Frame lifecycle over host-owned Wayland backing files.
use crate::present::{BufferState, Layout};

/// Access to the file requires an exclusive borrow of its owner.
pub trait FrameBuffer {
    type File;
    fn id(&self) -> u32;
    fn layout(&self) -> Layout;
    fn state(&self) -> &BufferState;
    fn parts(&mut self) -> (&mut BufferState, &Self::File);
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
