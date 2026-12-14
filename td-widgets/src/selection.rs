//! Clipboard and primary selection lifetimes on one Wayland seat.

use crate::client::{Globals, InitialRequest, Kind, Objects, Tag};
use crate::data::{Board, DeviceAction, Offers};
use crate::wire::Message;
use td_std::string::String;

/// A binding outlives device release to drain the retired device's offers.
pub struct Binding {
    global: u32,
    pub manager: u32,
    pub device: Option<u32>,
    pub source: Option<u32>,
    pub offers: Offers,
}

#[derive(Default)]
pub struct Selections {
    clipboard: Option<Binding>,
    primary: Option<Binding>,
}

impl Selections {
    /// Bind each optional manager once, after its seat. Keep the clipboard
    /// binding if a later primary request fails.
    pub fn bind_in<T: Tag>(
        &mut self,
        admission: &dyn td_alloc::Reservations,
        globals: &Globals,
        objects: &mut Objects<T>,
        seat: Option<u32>,
        wants_primary: bool,
        mut send: impl FnMut(InitialRequest<'_>) -> Result<(), String>,
    ) -> Result<(), String> {
        let Some(seat) = seat else { return Ok(()) };
        let error = |why| td_alloc::string_in(admission, why).unwrap_or_default();
        for board in [Board::Clipboard, Board::Primary] {
            if board == Board::Primary && !wants_primary {
                continue;
            }
            let (name, version) = board.global();
            let Some((global, _)) = globals.find(name, version) else {
                continue;
            };
            let manager = objects.allocate(Kind::DataManager(board)).map_err(error)?;
            let device = objects.allocate(Kind::DataDevice(board)).map_err(error)?;
            send(InitialRequest::Bind {
                global,
                name,
                version,
                id: manager,
            })?;
            send(InitialRequest::Words(manager, 1, &[device, seat]))?;
            *self.pair(board).0 = Some(Binding {
                global,
                manager,
                device: Some(device),
                source: None,
                offers: Offers::default(),
            });
        }
        Ok(())
    }

    fn pair(&mut self, board: Board) -> (&mut Option<Binding>, &mut Option<Binding>) {
        match board {
            Board::Clipboard => (&mut self.clipboard, &mut self.primary),
            Board::Primary => (&mut self.primary, &mut self.clipboard),
        }
    }

    pub fn get(&self, board: Board) -> Option<&Binding> {
        match board {
            Board::Clipboard => self.clipboard.as_ref(),
            Board::Primary => self.primary.as_ref(),
        }
    }

    pub fn get_mut(&mut self, board: Board) -> Option<&mut Binding> {
        self.pair(board).0.as_mut()
    }

    pub fn active_manager(&self, board: Board) -> Option<u32> {
        let data = self.get(board)?;
        data.device.map(|_| data.global)
    }

    pub fn offer_board(&self, id: u32) -> Option<Board> {
        [Board::Clipboard, Board::Primary]
            .into_iter()
            .find(|board| self.get(*board).is_some_and(|d| d.offers.get(id).is_some()))
    }

    pub fn announce_in(
        &mut self,
        admission: &(dyn td_alloc::Reservations + Sync),
        board: Board,
        message: &Message,
    ) -> Result<(), String> {
        let mime = board.offer_ref(admission, message)?;
        self.get_mut(board)
            .and_then(|d| d.offers.announce_in(admission, message.object, mime))
            .ok_or_else(|| {
                td_alloc::format_in(admission, format_args!("unknown {} offer", board.name()))
                    .unwrap_or_default()
            })?
            .map_err(|_| String::new())
    }

    pub fn device_in(
        &mut self,
        admission: &(dyn td_alloc::Reservations + Sync),
        board: Board,
        message: &Message,
    ) -> Result<DeviceAction, String> {
        let (data, other) = self.pair(board);
        let data = data.as_mut().ok_or_else(|| {
            td_alloc::format_in(
                admission,
                format_args!("{} device without a manager", board.name()),
            )
            .unwrap_or_default()
        })?;
        board.route_device_in(
            admission,
            message,
            data.device,
            &mut data.offers,
            other.as_mut().map(|d| &mut d.offers),
        )
    }
}

#[cfg(test)]
#[allow(clippy::unwrap_used)]
mod tests {
    use super::*;

    #[derive(Debug, PartialEq, Eq, Clone, Copy)]
    struct App;
    impl Tag for App {
        fn retired(self) -> bool {
            false
        }
    }

    fn globals() -> Globals {
        let storage = td_alloc::Alloc::UNLIMITED;
        let mut globals = Globals::default();
        for (id, board) in [(7, Board::Clipboard), (5, Board::Primary)] {
            let (name, version) = board.global();
            let mut body = crate::wire::Builder::new();
            body.u32(id);
            body.string(name).unwrap();
            body.u32(version);
            let mut bytes = body.message(2, 0).unwrap();
            let message = crate::wire::take(&mut bytes).unwrap().unwrap();
            globals.announce_in(&storage, &message.payload).unwrap();
        }
        globals
    }

    #[test]
    fn only_complete_manager_and_device_pairs_become_active() {
        let globals = globals();
        let none = td_alloc::Alloc::new(0);
        for (seat, primary, limit, attempts) in [
            (None, true, 4, 0),
            (Some(10), false, 4, 2),
            (Some(10), true, 1, 2),
            (Some(10), true, 3, 4),
            (Some(10), true, 4, 4),
        ] {
            let mut selections = Selections::default();
            let mut objects = Objects::<App>::default();
            objects.allocate(Kind::Seat).unwrap();
            let mut count = 0;
            let result =
                selections.bind_in(&none, &globals, &mut objects, seat, primary, |request| {
                    count += 1;
                    if count == 2 {
                        assert_eq!(request, InitialRequest::Words(11, 1, &[12, 10]));
                    }
                    if count == 4 {
                        assert_eq!(request, InitialRequest::Words(13, 1, &[14, 10]));
                    }
                    if count > limit {
                        Err(String::new())
                    } else {
                        Ok(())
                    }
                });
            assert_eq!(count, attempts);
            assert_eq!(result.is_ok(), count <= limit);
            assert_eq!(
                selections.active_manager(Board::Clipboard),
                (count.min(limit) >= 2).then_some(7)
            );
            assert_eq!(
                selections.active_manager(Board::Primary),
                (count.min(limit) == 4).then_some(5)
            );
        }
    }
}
