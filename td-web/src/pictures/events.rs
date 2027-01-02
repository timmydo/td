//! A scripted raster request belongs to an element and its precise
//! source inputs. Its answer can outlive the list index it started at.
use super::*;

#[derive(Default)]
pub(super) struct Pending {
    pub(super) opaque: AtomicBool,
    pub(super) gone: AtomicBool,
    answer: Mutex<Option<Outcome>>,
}

impl Pending {
    pub(super) fn put(&self, outcome: Outcome) {
        let mut slot = self.answer.lock().unwrap_or_else(PoisonError::into_inner);
        if !self.gone.load(Ordering::SeqCst) && slot.is_none() {
            *slot = Some(outcome);
        }
    }

    pub(super) fn transfer(&self, place: &mut Place) {
        if !matches!(place, Place::Empty) {
            return;
        }
        let mut slot = self.answer.lock().unwrap_or_else(PoisonError::into_inner);
        if let Some(answer) = slot.take() {
            *place = Place::Ready(answer, None);
        }
    }

    // As with Inbox, close under the same lock as put. Only the
    // renderer clears leftover decoded answers.
    fn close(&self, clear: bool) {
        let mut slot = self.answer.lock().unwrap_or_else(PoisonError::into_inner);
        self.gone.store(true, Ordering::SeqCst);
        if clear {
            drop(slot.take());
        }
    }

    #[cfg(test)]
    pub(super) fn ready(&self) -> bool {
        self.answer
            .lock()
            .unwrap_or_else(PoisonError::into_inner)
            .is_some()
    }
}

impl Entry {
    /// Reloading released pixels owes no new event. A replacement
    /// still does, even if it arrives before those pixels settle.
    pub(super) fn finish_request(&mut self, success: bool) {
        if self.size.is_none() {
            self.finish(success);
        }
    }

    pub(super) fn finish(&mut self, success: bool) {
        self.event = self
            .pending
            .as_ref()
            .filter(|p| !p.opaque.load(Ordering::SeqCst))
            .map(|_| success);
    }
}

impl Pictures {
    pub(super) fn owed(&self, at: usize) -> Result<Owed, BudgetError> {
        let pending = if self.inbox.icon_origin(at).is_some() {
            self.icon_pending.as_ref()
        } else {
            self.entries.get(at).and_then(|e| e.pending.as_ref())
        };
        Ok(Owed {
            at,
            inbox: self.inbox.try_clone()?,
            pending: pending.map(BudgetShared::try_clone).transpose()?,
            armed: false,
        })
    }

    pub(super) fn pending(&self) -> impl Iterator<Item = &Pending> {
        self.entries
            .iter()
            .filter_map(|entry| entry.pending.as_deref())
            .chain(self.icon_pending.as_deref())
    }

    pub(super) fn close_pending(&self, clear: bool) {
        for request in self.pending() {
            request.close(clear);
        }
    }

    /// The entries are in their own tree's order. Check the generation
    /// too, since the other snapshot can reuse a slot.
    pub(super) fn picture_index(&self, tree: &Tree, node: NodeId) -> Option<usize> {
        let at = self
            .entries
            .binary_search_by_key(&tree.rank(node), |e| tree.rank(e.node))
            .ok()?;
        (self.entries.get(at)?.node == node).then_some(at)
    }

    /// Move, never copy, a request between successive snapshots. Leaving
    /// the retired list cancels only requests which did not move.
    pub fn inherit(&mut self, previous: &mut Self, before: &Tree, after: &Tree) {
        let (Some(access), Some(old)) = (&self.inbox.access, &previous.inbox.access) else {
            return;
        };
        if !BudgetShared::ptr_eq(access, old)
            || !self.term.ptr_eq(&previous.term)
            || previous.inbox.stopped()
            || !before.same_base(after)
        {
            return;
        }
        if let (Some(icon), Some(was)) =
            (self.backdrops.first_mut(), previous.backdrops.first_mut())
        {
            if self.icon_pending.is_some()
                && previous.icon_pending.is_some()
                && icon.url.as_str() == was.url.as_str()
            {
                std::mem::swap(&mut self.icon_pending, &mut previous.icon_pending);
                std::mem::swap(&mut icon.state, &mut was.state);
            }
        }
        self.event_next = previous.event_next.min(self.entries.len());
        for (at, entry) in self.entries.iter_mut().enumerate() {
            if entry.drawing {
                continue;
            }
            let Some(was) = previous.picture_index(before, entry.node) else {
                continue;
            };
            let Some(prior) = previous.entries.get_mut(was).filter(|old| !old.drawing) else {
                continue;
            };
            if !before.same_image_inputs(after, entry.node) {
                continue;
            }
            std::mem::swap(entry, prior);
            if matches!(entry.state, State::Refused(Why::Away)) {
                self.window.inherit();
            }
            // This snapshot's first layout omitted all pictures. Lay
            // each inherited image again before reporting its success.
            if let State::Shown { came, .. } = &mut entry.state {
                self.came = self.came.saturating_add(1);
                *came = self.came;
            } else if entry.size.is_some() {
                self.came = self.came.saturating_add(1);
            }
            if let (Some(new), Some(old)) =
                (self.choices.get_mut(at), previous.choices.get_mut(was))
            {
                std::mem::swap(new, old);
                if let Some((_, came)) = &mut new.arrived {
                    self.came = self.came.saturating_add(1);
                    *came = self.came;
                }
            }
        }
        let environment = self.environment;
        self.environment = previous.environment;
        self.rechoose(after, &environment);
    }

    fn event_at(&self) -> Option<usize> {
        if self.inbox.access.is_none() || self.inbox.stopped() {
            return None;
        }
        let len = self.entries.len();
        (self.event_next..len)
            .chain(0..self.event_next)
            .find(|&at| {
                let Some(entry) = self.entries.get(at) else {
                    return false;
                };
                match entry.event {
                    None => false,
                    Some(false) => true,
                    Some(true) => {
                        matches!(entry.state, State::Shown { came, .. } if came <= self.settled)
                            && self.choices.get(at).is_none_or(|c| c.arrived.is_none())
                    }
                }
            })
    }

    pub fn has_event(&self) -> bool {
        self.event_at().is_some()
    }

    /// Rotate even when a handler keeps changing an earlier image.
    pub fn take_event(&mut self) -> Option<(NodeId, bool)> {
        let at = self.event_at()?;
        let entry = self.entries.get_mut(at)?;
        self.event_next = at + 1;
        let event = entry.event.take()?;
        if event && entry.near != Some(true) {
            self.window.changed();
        }
        Some((entry.node, event))
    }

    pub fn discard_events(&mut self) {
        for entry in self.entries.iter_mut() {
            if entry.event.take() == Some(true) && entry.near != Some(true) {
                self.window.changed();
            }
        }
    }
}

#[cfg(test)]
#[allow(clippy::unwrap_used, clippy::indexing_slicing)]
mod tests {
    use super::*;
    use subresource::assets::Limit;
    use td_js_web::script::{Resource, Resources};

    fn page() -> impl Fn(&str) -> (Tree, Pictures) {
        let page = Budget::new(64 << 20).unwrap();
        let make = on_page(page.try_clone().unwrap());
        move |markup| {
            let tree = Tree::parse(markup, td_page::tree::Source::Markup, &page).unwrap();
            let pictures = make(&tree);
            (tree, pictures)
        }
    }

    fn on_page(page: Budget) -> impl Fn(&Tree) -> Pictures {
        let url = Url::parse("https://example.org/").unwrap();
        let resources = Resources::of(&page, &url, std::iter::empty()).unwrap();
        let resources = BudgetShared::new(&page, resources).unwrap();
        let access = Limit::new(&url, &page, (&resources, Resource::Image), false).unwrap();
        move |tree| {
            Pictures::new_with(
                tree,
                &url,
                &page,
                16 << 20,
                FIT_WORK,
                &Environment::default(),
                false,
                Limit::revision(&access),
            )
            .unwrap()
            .unwrap()
        }
    }

    fn ask(p: &mut Pictures, at: usize) -> Owed {
        assert!(p.inbox.rearm(at));
        let mut owed = p.owed(at).unwrap();
        owed.armed = true;
        p.asked(at, false);
        owed
    }

    #[test]
    fn requests_follow_reordered_images_but_not_recycled_slots() {
        use td_html::document::mutable::{Fuel, MutableDocument};
        use td_html::document::{parse, Namespace};
        let page = Budget::new(64 << 20).unwrap();
        let make = on_page(page.try_clone().unwrap());
        let doc = parse("<img src=a><img src=b><img src=c>").unwrap();
        let mut live = MutableDocument::new(doc, Default::default()).unwrap();
        let mut fuel = Fuel::new(100000);
        let before = Tree::from_snapshot(live.snapshot(&page).unwrap(), &page).unwrap();
        let mut previous = make(&before);
        let (a, b, c) = (
            before.pictures()[0],
            before.pictures()[1],
            before.pictures()[2],
        );
        let parent = before.document().node(a).unwrap().parent().unwrap();
        previous.refuse(0, Why::Failed);
        previous.refuse(2, Why::Failed);
        live.append_child(parent, a, &mut fuel).unwrap();
        live.remove_child(parent, c, &mut fuel).unwrap();
        live.free(c).unwrap();
        let fresh = live
            .create_element("img", Namespace::Html, &mut fuel)
            .unwrap();
        assert_eq!(c.index(), fresh.index());
        assert_ne!(c, fresh);
        live.set_attribute(fresh, "src", "c", &mut fuel).unwrap();
        live.append_child(parent, fresh, &mut fuel).unwrap();
        let after = Tree::from_snapshot(live.snapshot(&page).unwrap(), &page).unwrap();
        assert_eq!(after.pictures(), &[b, a, fresh]);
        let mut current = make(&after);
        assert_eq!(previous.picture_index(&before, fresh), None);
        current.inherit(&mut previous, &before, &after);
        assert!(matches!(current.entries[0].state, State::Wanted));
        assert!(matches!(
            current.entries[1].state,
            State::Refused(Why::Failed)
        ));
        assert!(matches!(current.entries[2].state, State::Wanted));
        assert_eq!(current.take_event(), Some((a, false)));
        assert_eq!(current.take_event(), None);
    }

    #[test]
    fn script_pictures_keep_answers_and_consume_each_refusal_once() {
        let make = page();
        let (before, mut previous) = make("<img src=a><img src=b><img src=c>");
        previous.refuse(0, Why::Failed);
        previous.refuse(1, Why::Failed);
        previous.refuse(2, Why::Failed);
        assert!(previous.has_event());
        assert_eq!(previous.take_event(), Some((before.pictures()[0], false)));
        let (after, mut current) = make("<img src=a><img src=b><img srcset=d>");
        current.inherit(&mut previous, &before, &after);
        previous.leave();
        assert!(current.term.ptr_eq(&previous.term));
        assert!(matches!(current.entries[0].state, State::Refused(_)));
        assert!(matches!(current.entries[2].state, State::Wanted));
        assert_eq!(current.take_event(), Some((after.pictures()[1], false)));
        assert_eq!(current.take_event(), None);
        current.refuse(2, Why::Failed);
        assert!(current.has_event());
        current.discard_events();
        assert!(!current.has_event());
        assert_eq!(current.take_event(), None);
    }

    #[test]
    fn script_pictures_move_pending_replies_and_wait_for_layout() {
        let make = page();

        let (before, mut previous) = make("<img src=z><img src=a><img src=b>");
        let stale = ask(&mut previous, 0);
        let shown = ask(&mut previous, 1);
        let refused = ask(&mut previous, 2);
        let (after, mut current) = make("<img><img src=a><img src=b>");
        current.inherit(&mut previous, &before, &after);
        previous.leave();
        assert!(stale.gone());
        assert!(!shown.gone());
        drop(stale);
        let body = td_png::encode_rgb8(1, 1, &[1, 2, 3]).unwrap();
        shown.answer(decoded(
            &body,
            None,
            (1., 1.),
            &current.term,
            &current.inbox,
            true,
        ));
        assert!(current.take());
        assert!(!current.has_event());
        assert_eq!(current.take_event(), None);
        drop(refused);
        assert!(current.take());
        assert_eq!(current.take_event(), Some((after.pictures()[1], false)));
        current.settle(None, drop);
        assert!(current.has_event());
        assert_eq!(current.take_event(), Some((after.pictures()[0], true)));
        assert!(!current.has_event());
    }

    fn answer(p: &mut Pictures, replacing: bool) {
        let body = td_png::encode_rgb8(2, 1, &[1, 2, 3, 4, 5, 6]).unwrap();
        assert!(p.inbox.rearm(0));
        let mut owed = p.owed(0).unwrap();
        owed.armed = true;
        p.asked(0, replacing);
        owed.answer(decoded(&body, None, (1., 1.), &p.term, &p.inbox, true));
        assert!(p.take());
    }

    fn long_page(markup: &str) -> (Tree, Pictures, BudgetShared<Laid>) {
        let (tree, pictures) = page()(&format!("{markup}{}", "<img src=b>".repeat(128)));
        (tree, pictures, crate::made::laid(markup))
    }

    #[test]
    fn scrolling_away_keeps_a_load_queued_until_its_settle_and_delivery() {
        for settled in [false, true] {
            let (tree, mut p, laid) = long_page("<img src=a>");
            let node = tree.all_pictures()[0];
            answer(&mut p, false);
            if settled {
                p.settle(None, drop);
            }
            p.viewport(&laid, 2000, drop);
            if !settled {
                assert_eq!(p.take_event(), None);
                p.settle(None, drop);
            }
            assert_eq!(p.take_event(), Some((node, true)));
            p.viewport(&laid, 2000, drop);
            assert_eq!(p.refused(0), Some(Why::Away));
            p.viewport(&laid, 0, drop);
            answer(&mut p, false);
            p.settle(None, drop);
            assert_eq!(p.take_event(), None);
        }
    }

    #[test]
    fn an_unsized_picture_keeps_its_size_until_restored_pixels_settle() {
        let (tree, mut p, laid) = long_page("<img src=a>");
        let node = tree.all_pictures()[0];
        answer(&mut p, false);
        p.settle(None, drop);
        assert_eq!(p.take_event(), Some((node, true)));
        p.viewport(&laid, 2000, drop);
        p.viewport(&laid, 0, drop);
        answer(&mut p, false);
        let memory = Budget::new(1 << 20).unwrap();
        let set = p.set(&tree, &Environment::default(), &memory).unwrap();
        assert!(set.get(node).is_none());
        assert_eq!(set.intrinsic(node).unwrap().width, Some(128));
        p.settle(None, drop);
        assert!(p
            .set(&tree, &Environment::default(), &memory)
            .unwrap()
            .get(node)
            .is_some());
        assert!(p.entries[0].size.is_none());
        assert!(!p.has_event());
    }

    #[test]
    fn a_new_density_chosen_during_restoration_has_its_own_event() {
        for success in [true, false] {
            let (tree, mut p, laid) = long_page("<img src=a srcset='two 2x'>");
            let node = tree.all_pictures()[0];
            answer(&mut p, false);
            p.settle(None, drop);
            assert_eq!(p.take_event(), Some((node, true)));
            p.viewport(&laid, 2000, drop);
            p.viewport(&laid, 0, drop);
            let again = ask(&mut p, 0);
            let env = Environment {
                resolution_dppx: 2.,
                ..Environment::default()
            };
            p.rechoose(&tree, &env);
            assert!(p.choices[0].then.is_some());
            let body = td_png::encode_rgb8(1, 1, &[1, 2, 3]).unwrap();
            again.answer(decoded(&body, None, (1., 1.), &p.term, &p.inbox, true));
            assert!(p.take());
            assert!(p.choices[0].next.is_some());
            if success {
                answer(&mut p, true);
                assert!(!p.has_event());
            } else {
                p.refuse_ask(0, true, Why::Failed);
            }
            p.settle(None, drop);
            assert_eq!(p.take_event(), Some((node, success)));
            assert!(!p.has_event());
            assert!(p.entries[0].size.is_none());
        }
    }

    #[test]
    fn script_pictures_recover_after_a_shorter_snapshot_without_a_second_load_event() {
        let make = page();
        let markup = "<img src=a width=5 height=4>";
        let (before, mut previous) = make(&format!("{markup}{}", "<img src=b>".repeat(128)));
        let body = td_png::encode_rgb8(1, 1, &[1, 2, 3]).unwrap();
        let reply = |p: &mut Pictures| {
            ask(p, 0).answer(decoded(&body, None, (1., 1.), &p.term, &p.inbox, true));
            assert!(p.take());
            p.settle(None, drop);
        };
        reply(&mut previous);
        assert_eq!(
            previous.take_event(),
            Some((before.all_pictures()[0], true))
        );
        let layout = crate::made::laid(markup);
        previous.viewport(&layout, 2000, drop);
        assert_eq!(previous.refused(0), Some(Why::Away));
        let (after, mut current) = make(markup);
        current.inherit(&mut previous, &before, &after);
        current.viewport(&layout, 0, drop);
        assert!(current.wanted());
        reply(&mut current);
        assert!(!current.has_event());
    }

    #[test]
    fn script_pictures_do_not_move_between_pages_bases_or_source_choices() {
        let make = page();
        let markup = "<base href=/x/><picture><source srcset=a><img src=b></picture>";
        let (before, mut original) = make(markup);
        original.refuse(0, Why::Failed);
        for (after, mut next) in [
            page()(markup),
            make(&markup.replace("/x/", "/y/")),
            make(&markup.replace("srcset=a", "srcset=c")),
        ] {
            next.inherit(&mut original, &before, &after);
            assert!(!next.has_event());
            assert!(next.wanted());
            assert!(original.has_event());
        }
        original.inbox.access.as_ref().unwrap().stop();
        assert!(!original.has_event());
        assert_eq!(original.take_event(), None);
    }

    #[test]
    fn script_pictures_keep_an_opaque_first_attempt_across_density_fallback() {
        let make = page();
        let markup = "<img srcset='small 0.5x, large 1x'>";
        for opaque in [true, false] {
            let (before, mut original) = make(markup);
            let first = ask(&mut original, 0);
            first
                .pending
                .as_ref()
                .unwrap()
                .opaque
                .store(opaque, Ordering::SeqCst);
            first.answer(Outcome::Refused(Why::Large));
            assert!(original.take());
            assert!(!original.has_event());
            let (after, mut current) = make(markup);
            current.inherit(&mut original, &before, &after);
            original.leave();
            let node = after.pictures()[0];
            assert!(current.fall_below(&after, 0, node));
            assert_eq!(after.candidate(current.chosen(0).unwrap()), Some("small"));
            drop(ask(&mut current, 0));
            assert!(current.take());
            assert_eq!(current.take_event(), (!opaque).then_some((node, false)));
            assert!(!current.has_event());
        }
    }
}
