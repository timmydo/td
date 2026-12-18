//! Clipboard and primary selection lifetimes on one Wayland seat.

use crate::client::{Globals, Kind, Objects, Request, Tag, DISPLAY};
use crate::data::{Board, DeviceAction, Offers};
use crate::wire::Message;
use td_std::string::String;

/// A binding outlives device release to drain the retired device's offers.
struct Binding {
    global: u32,
    manager: u32,
    device: Option<u32>,
    source: Option<u32>,
    offers: Offers,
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
        mut send: impl FnMut(Request<'_>) -> Result<(), String>,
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
            send(Request::Bind {
                global,
                name,
                version,
                id: manager,
            })?;
            send(Request::Words(manager, 1, &[device, seat]))?;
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

    fn get(&self, board: Board) -> Option<&Binding> {
        match board {
            Board::Clipboard => self.clipboard.as_ref(),
            Board::Primary => self.primary.as_ref(),
        }
    }

    fn get_mut(&mut self, board: Board) -> Option<&mut Binding> {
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

    pub fn offers(&self, board: Board) -> Option<&Offers> {
        Some(&self.get(board)?.offers)
    }

    /// A server-created wl_buffer can reuse an offer's id before the
    /// sync covering its destructor. The old barrier must not own it.
    pub(crate) fn claim_buffer(&mut self, id: u32) -> bool {
        let Some(board) = self.offer_board(id) else {
            return true;
        };
        self.get_mut(board)
            .is_some_and(|d| d.offers.forget_retired(id))
    }

    /// Keyboard focus loss invalidates both selections in protocol order.
    pub fn clear_in<T: Tag>(
        &mut self,
        admission: &dyn td_alloc::Reservations,
        objects: &mut Objects<T>,
        mut send: impl FnMut(u32, u16, &[u32]) -> Result<(), String>,
    ) -> Result<(), String> {
        for board in [Board::Clipboard, Board::Primary] {
            self.apply_in(
                admission,
                objects,
                board,
                DeviceAction::Select(0),
                &mut send,
            )?;
        }
        Ok(())
    }

    /// Clear offers first. The inert binding remains to drain late events.
    pub fn release_in<T: Tag>(
        &mut self,
        admission: &dyn td_alloc::Reservations,
        objects: &mut Objects<T>,
        board: Board,
        mut send: impl FnMut(u32, u16, &[u32]) -> Result<(), String>,
    ) -> Result<(), String> {
        self.apply_in(
            admission,
            objects,
            board,
            DeviceAction::Select(0),
            &mut send,
        )?;
        self.withdraw_in(admission, objects, board, &mut send)?;
        if let Some(device) = self.get_mut(board).and_then(|d| d.device.take()) {
            send(device, board.release(), &[])?;
            objects
                .retire(device)
                .map_err(|why| td_alloc::string_in(admission, why).unwrap_or_default())?;
        }
        Ok(())
    }

    pub fn source(&self, board: Board) -> Option<u32> {
        self.get(board)?.source
    }

    /// Keep the previous source live through all four publication requests.
    /// Retire it only after its destructor reaches the connection.
    pub fn publish_in<T: Tag>(
        &mut self,
        admission: &(dyn td_alloc::Reservations + Sync),
        objects: &mut Objects<T>,
        board: Board,
        serial: u32,
        mut send: impl FnMut(&[u8]) -> Result<(), String>,
    ) -> Result<u32, String> {
        let missing = || {
            td_alloc::format_in(admission, format_args!("no {} device", board.name()))
                .unwrap_or_default()
        };
        let data = self.get_mut(board).ok_or_else(missing)?;
        let device = data.device.ok_or_else(missing)?;
        let error = |why| td_alloc::string_in(admission, why).unwrap_or_default();
        let source = objects.allocate(Kind::DataSource(board)).map_err(error)?;
        board.publish_in(admission, data.manager, device, source, serial, &mut send)?;
        let previous = data.source;
        data.source = Some(source);
        if let Some(id) = previous {
            let body = crate::wire::Builder::new_in(admission);
            send(&body.message(id, board.destroy_source())?)?;
            objects.retire(id).map_err(error)?;
        }
        Ok(source)
    }

    /// Cancellation and explicit withdrawal share the same destructor.
    pub fn withdraw_in<T: Tag>(
        &mut self,
        admission: &dyn td_alloc::Reservations,
        objects: &mut Objects<T>,
        board: Board,
        mut send: impl FnMut(u32, u16, &[u32]) -> Result<(), String>,
    ) -> Result<bool, String> {
        let Some(source) = self.get_mut(board).and_then(|d| d.source.take()) else {
            return Ok(false);
        };
        send(source, board.destroy_source(), &[])?;
        objects
            .retire(source)
            .map_err(|why| td_alloc::string_in(admission, why).unwrap_or_default())?;
        Ok(true)
    }

    /// Apply the decoder's disposition. A null selection also clears a
    /// board on focus loss, including a board that was never bound.
    fn apply_in<T: Tag>(
        &mut self,
        admission: &dyn td_alloc::Reservations,
        objects: &mut Objects<T>,
        board: Board,
        action: DeviceAction,
        mut send: impl FnMut(u32, u16, &[u32]) -> Result<(), String>,
    ) -> Result<(), String> {
        let Some(data) = self.get_mut(board) else {
            return match action {
                DeviceAction::Ignore | DeviceAction::Select(0) => Ok(()),
                _ => {
                    Err(td_alloc::string_in(admission, "missing selection device")
                        .unwrap_or_default())
                }
            };
        };
        let offers = &mut data.offers;
        let mut destroy = |offers: &mut Offers, id| {
            let first = offers.retire(id).ok_or_else(|| {
                td_alloc::format_in(admission, format_args!("unknown {} offer", board.name()))
                    .unwrap_or_default()
            })?;
            if first {
                send(id, board.destroy_offer(), &[])?;
            }
            Ok::<_, String>(())
        };
        match action {
            DeviceAction::Ignore => return Ok(()),
            DeviceAction::Retire(id) => destroy(offers, id)?,
            DeviceAction::Select(id) => {
                let others = offers.select(id).ok_or_else(|| {
                    td_alloc::string_in(admission, "selection names unknown or retired offer")
                        .unwrap_or_default()
                })?;
                for other in others.into_iter().flatten() {
                    destroy(offers, other)?;
                }
            }
        }
        Self::queue_in(admission, objects, board, offers, send)
    }

    fn queue_in<T: Tag>(
        admission: &dyn td_alloc::Reservations,
        objects: &mut Objects<T>,
        board: Board,
        offers: &mut Offers,
        mut send: impl FnMut(u32, u16, &[u32]) -> Result<(), String>,
    ) -> Result<(), String> {
        if !offers.needs_barrier() {
            return Ok(());
        }
        let error = |why| td_alloc::string_in(admission, why).unwrap_or_default();
        let barrier = objects.allocate(Kind::DataSync(board)).map_err(error)?;
        if !offers.start_barrier(barrier) {
            return Err(error("cannot queue offer barrier"));
        }
        send(DISPLAY, 0, &[barrier])
    }

    /// Release only the generations covered by this callback. A later
    /// batch may already be waiting for its own barrier.
    pub fn barrier_done_in<T: Tag>(
        &mut self,
        admission: &dyn td_alloc::Reservations,
        objects: &mut Objects<T>,
        board: Board,
        id: u32,
        send: impl FnMut(u32, u16, &[u32]) -> Result<(), String>,
    ) -> Result<(), String> {
        let data = self.get_mut(board).ok_or_else(|| {
            td_alloc::format_in(
                admission,
                format_args!("{} barrier without a device", board.name()),
            )
            .unwrap_or_default()
        })?;
        if !data.offers.finish_barrier(id) {
            return Err(td_alloc::format_in(
                admission,
                format_args!("missing {} barrier", board.name()),
            )
            .unwrap_or_default());
        }
        objects
            .retire(id)
            .map_err(|why| td_alloc::string_in(admission, why).unwrap_or_default())?;
        Self::queue_in(admission, objects, board, &mut data.offers, send)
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

    /// Return whether the consumer should receive a selection change.
    pub fn device_in<T: Tag>(
        &mut self,
        admission: &(dyn td_alloc::Reservations + Sync),
        objects: &mut Objects<T>,
        board: Board,
        message: &Message,
        send: impl FnMut(u32, u16, &[u32]) -> Result<(), String>,
    ) -> Result<bool, String> {
        let (data, other) = self.pair(board);
        let data = data.as_mut().ok_or_else(|| {
            td_alloc::format_in(
                admission,
                format_args!("{} device without a manager", board.name()),
            )
            .unwrap_or_default()
        })?;
        let action = board.route_device_in(
            admission,
            message,
            data.device,
            &mut data.offers,
            other.as_mut().map(|d| &mut d.offers),
        )?;
        let selected = matches!(action, DeviceAction::Select(_));
        self.apply_in(admission, objects, board, action, send)?;
        Ok(selected)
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

    fn bound() -> (Selections, Objects<App>) {
        let mut selections = Selections::default();
        let mut objects = Objects::default();
        let seat = objects.allocate(Kind::Seat).unwrap();
        selections
            .bind_in(
                &td_alloc::Alloc::new(0),
                &globals(),
                &mut objects,
                Some(seat),
                true,
                |_| Ok(()),
            )
            .unwrap();
        (selections, objects)
    }

    #[test]
    fn release_drains_late_offers_after_the_source_and_device_are_gone() {
        let storage = td_alloc::Alloc::UNLIMITED;
        for (board, device) in [(Board::Clipboard, 12), (Board::Primary, 14)] {
            let (mut selections, mut objects) = bound();
            let source = selections
                .publish_in(&storage, &mut objects, board, 2, |_| Ok(()))
                .unwrap();
            let mut sent = td_std::vec::Vec::new();
            let mut send = |id, op, words: &[u32]| {
                sent.push((id, op, words.first().copied()));
                Ok(())
            };
            let offer = |id: u32| Message {
                object: device,
                opcode: 0,
                payload: id.to_ne_bytes().to_vec(),
            };
            let first = 0xff00_0000;
            assert!(!selections
                .device_in(&storage, &mut objects, board, &offer(first), &mut send)
                .unwrap());
            selections
                .release_in(&storage, &mut objects, board, &mut send)
                .unwrap();
            assert_eq!(selections.active_manager(board), None);
            assert_eq!(selections.source(board), None);
            assert_eq!(objects.get(device), Some(Kind::RetiredDataDevice(board)));
            assert!(!selections
                .device_in(&storage, &mut objects, board, &offer(first + 1), &mut send)
                .unwrap());
            selections
                .release_in(&storage, &mut objects, board, &mut send)
                .unwrap();
            assert_eq!(
                sent,
                [
                    (first, board.destroy_offer(), None),
                    (DISPLAY, 0, Some(16)),
                    (source, board.destroy_source(), None),
                    (device, board.release(), None),
                    (first + 1, board.destroy_offer(), None),
                ]
            );
        }
    }

    #[test]
    fn replacement_switches_sources_after_the_set_request_and_before_destroy() {
        let storage = td_alloc::Alloc::UNLIMITED;
        for board in [Board::Clipboard, Board::Primary] {
            for fail in 1..=6 {
                let (mut selections, mut objects) = bound();
                let previous = selections
                    .publish_in(&storage, &mut objects, board, 7, |_| Ok(()))
                    .unwrap();
                let mut count = 0;
                let result = selections.publish_in(&storage, &mut objects, board, 8, |bytes| {
                    count += 1;
                    if count == 5 {
                        let mut bytes = bytes.to_vec();
                        let msg = crate::wire::take(&mut bytes).unwrap().unwrap();
                        assert_eq!((msg.object, msg.opcode), (previous, board.destroy_source()));
                        assert!(msg.payload.is_empty());
                    }
                    if count == fail {
                        Err(String::new())
                    } else {
                        Ok(())
                    }
                });
                assert_eq!(result.is_ok(), fail == 6);
                assert_eq!(count, fail.min(5));
                assert_eq!(
                    selections.source(board),
                    Some(if fail <= 4 { previous } else { previous + 1 })
                );
                assert_eq!(
                    objects.get(previous),
                    Some(if fail == 6 {
                        Kind::RetiredDataSource(board)
                    } else {
                        Kind::DataSource(board)
                    })
                );
            }
            let (mut selections, mut objects) = bound();
            let id = selections
                .publish_in(&storage, &mut objects, board, 1, |_| Ok(()))
                .unwrap();
            let mut destroys = td_std::vec::Vec::new();
            for live in [true, false] {
                assert_eq!(
                    selections.withdraw_in(&storage, &mut objects, board, |object, op, words| {
                        destroys.push((object, op, words.len()));
                        Ok(())
                    }),
                    Ok(live)
                );
            }
            assert_eq!(destroys, [(id, board.destroy_source(), 0)]);
            assert_eq!(objects.get(id), Some(Kind::RetiredDataSource(board)));
        }
    }

    #[test]
    fn retirements_coalesce_and_a_failed_destroy_stops_the_batch() {
        let storage = td_alloc::Alloc::UNLIMITED;
        let a = 0xff00_0000;
        let b = a + 1;
        for board in [Board::Clipboard, Board::Primary] {
            let (mut selections, mut objects) = bound();
            let offers = &mut selections.get_mut(board).unwrap().offers;
            offers.register_in(&storage, b, None).unwrap();
            offers.register_in(&storage, a, None).unwrap();
            let mut sent = td_std::vec::Vec::new();
            let mut send = |id, op, words: &[u32]| {
                sent.push((id, op, words.first().copied()));
                Ok(())
            };
            for id in [a, a, b] {
                selections
                    .apply_in(
                        &storage,
                        &mut objects,
                        board,
                        DeviceAction::Retire(id),
                        &mut send,
                    )
                    .unwrap();
            }
            selections
                .barrier_done_in(&storage, &mut objects, board, 15, &mut send)
                .unwrap();
            assert_eq!(
                sent,
                [
                    (a, board.destroy_offer(), None),
                    (DISPLAY, 0, Some(15)),
                    (b, board.destroy_offer(), None),
                    (DISPLAY, 0, Some(16))
                ]
            );
            assert_eq!(objects.get(15), Some(Kind::RetiredDataSync(board)));
            assert_eq!(selections.offer_board(a), None);
            assert_eq!(selections.offer_board(b), Some(board));
            let (mut selections, mut objects) = bound();
            let offers = &mut selections.get_mut(board).unwrap().offers;
            offers.register_in(&storage, b, None).unwrap();
            offers.register_in(&storage, a, None).unwrap();
            let mut attempted = td_std::vec::Vec::new();
            assert!(selections
                .apply_in(
                    &storage,
                    &mut objects,
                    board,
                    DeviceAction::Select(0),
                    |id, _, _| {
                        attempted.push(id);
                        Err(String::new())
                    }
                )
                .is_err());
            assert_eq!(attempted, [a]);
            assert_eq!(objects.get(15), Some(Kind::Free));
        }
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
                        assert_eq!(request, Request::Words(11, 1, &[12, 10]));
                    }
                    if count == 4 {
                        assert_eq!(request, Request::Words(13, 1, &[14, 10]));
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
