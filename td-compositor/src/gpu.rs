//! Per-output compute bookkeeping. No GPU device or KMS access.
use crate::buffer::{DamageRect, DamageRegion, DmabufBuffer, LeaseToken, Opacity, Surface};
use crate::output::Damage;
use std::sync::Arc;
use td_gpu::frames::Slot;
use td_gpu::frames::{Action, Failure, Flip, Frames, Job, Poll, Recovery, Reset};
use td_gpu::scene::Layer;
use td_gpu::scene::Rect;
use td_gpu::{Blit, Target};

/// Keep one per pair of private slots. Recreate on a mode change.
pub struct Repairs {
    width: u16,
    height: u16,
    first: Option<DamageRegion>,
    second: Option<DamageRegion>,
}

impl Repairs {
    pub fn new(width: u16, height: u16) -> Self {
        Self {
            width,
            height,
            first: None,
            second: None,
        }
    }

    fn owed(&mut self, slot: Slot) -> &mut Option<DamageRegion> {
        match slot {
            Slot::First => &mut self.first,
            Slot::Second => &mut self.second,
        }
    }

    /// Include changes shown by the CPU and changes while work is in flight.
    pub fn record(&mut self, damage: Damage) {
        let region = match damage {
            Damage::Region(r) => Some(r.clipped(self.width.into(), self.height.into())),
            Damage::Unknown | Damage::Whole | Damage::StatusBar => None,
        };
        for slot in [&mut self.first, &mut self.second] {
            DamageRegion::accrue(slot, region.as_ref());
        }
    }

    pub fn invalidate(&mut self, slot: Slot) {
        *self.owed(slot) = None;
    }

    pub fn invalidate_all(&mut self) {
        self.first = None;
        self.second = None;
    }

    /// Clear only the changes handed off by a successful submission.
    /// A failed sender can have touched storage. Repaint the slot fully.
    /// Polling never clears damage accumulated since this call.
    pub fn submit<T, E>(
        &mut self,
        slot: Slot,
        send: impl FnOnce(Rect) -> Result<T, E>,
    ) -> Option<Result<T, E>> {
        let (width, height) = (self.width, self.height);
        if width == 0 || height == 0 {
            return None;
        }
        let owed = self.owed(slot);
        let area = match owed {
            None => Rect {
                x: 0,
                y: 0,
                width,
                height,
            },
            Some(region) => {
                let bounds = region
                    .rects()
                    .iter()
                    .copied()
                    .reduce(|a, b| a.bounding(&b))?;
                // Only rectangles clipped to the u16 output entered the region.
                Rect {
                    x: bounds.x0 as i32,
                    y: bounds.y0 as i32,
                    width: (bounds.x1 - bounds.x0) as u16,
                    height: (bounds.y1 - bounds.y0) as u16,
                }
            }
        };
        let sent = send(area);
        *owed = sent.is_ok().then(DamageRegion::default);
        Some(sent)
    }

    /// Trusted CPU drawing dirties only the slot it lands on.
    pub fn drawn(&mut self, slot: Slot, region: &DamageRegion) {
        let region = region.clipped(self.width.into(), self.height.into());
        DamageRegion::accrue(self.owed(slot), Some(&region));
    }
}

/// Trusted placements in stacking order. Resident addresses belong to
/// the compositor's mapping of this surface's entire linear dmabuf.
/// Stable storage is a private copy or placeholder of the same geometry.
pub struct Client<'a> {
    pub surface: &'a Surface,
    pub x: i32,
    pub y: i32,
    pub resident: Option<u64>,
    pub stable: Option<(Target, Blit)>,
}

struct Read {
    _buffer: Arc<DmabufBuffer>,
    _token: Arc<LeaseToken>,
}

/// One per output. The owner keeps the mappings and command storage
/// until the corresponding job retires, including on shutdown.
pub struct Composition<const N: usize> {
    frames: Frames,
    repairs: Repairs,
    reads: [Option<Read>; N],
}

impl<const N: usize> Composition<N> {
    pub fn new(width: u16, height: u16) -> Self {
        Self {
            frames: Frames::default(),
            repairs: Repairs::new(width, height),
            reads: [const { None }; N],
        }
    }
    pub fn record(&mut self, damage: Damage) {
        self.repairs.record(damage);
    }

    /// Use only pre-resident input and output storage. No blocking waits
    /// or imports in send. Failure::Refused guarantees no work was sent.
    pub fn submit(
        &mut self,
        clients: &[Client<'_>],
        layers: &mut [Layer],
        send: impl FnOnce(Slot, Rect, &[Layer]) -> Result<u64, Failure>,
    ) -> Result<Job, Action> {
        self.checked_submit(
            clients,
            layers,
            |buf| crate::server::read_fence(buf).is_ok_and(|f| crate::fence::ready_for_read(&f)),
            send,
        )
    }

    fn checked_submit(
        &mut self,
        clients: &[Client<'_>],
        layers: &mut [Layer],
        mut ready: impl FnMut(&DmabufBuffer) -> bool,
        send: impl FnOnce(Slot, Rect, &[Layer]) -> Result<u64, Failure>,
    ) -> Result<Job, Action> {
        let Self {
            frames,
            repairs,
            reads,
        } = self;
        let mut clean = false;
        let result = frames.submit(|slot| {
            let mut retry = DamageRegion::default();
            let result = repairs
                .submit(slot, |rect| {
                    let layers = layers.get_mut(..clients.len()).ok_or(Failure::Refused)?;
                    let mut pins = reads.iter_mut();
                    for (client, layer) in clients.iter().zip(layers.iter_mut()) {
                        let surface = client.surface;
                        let width = u16::try_from(surface.width()).map_err(|_| Failure::Refused)?;
                        let height =
                            u16::try_from(surface.height()).map_err(|_| Failure::Refused)?;
                        let readable = client.resident.zip(surface.held_dmabuf()).and_then(
                            |(base, (buffer, token))| {
                                let token = token?;
                                ready(&buffer).then_some((base, buffer, token))
                            },
                        );
                        let (source, mode) = if let Some((base, buffer, token)) = readable {
                            let (_, offset, pitch) =
                                buffer.linear_plane().ok_or(Failure::Refused)?;
                            let offset = u64::from(offset);
                            let target = Target {
                                base: base.checked_add(offset).ok_or(Failure::Refused)?,
                                bytes: (buffer.charge().device_bytes() as u64)
                                    .checked_sub(offset)
                                    .ok_or(Failure::Refused)?,
                                pitch,
                                width,
                                height,
                            };
                            *pins.next().ok_or(Failure::Refused)? = Some(Read {
                                _buffer: buffer,
                                _token: token,
                            });
                            let mode = match surface.opacity() {
                                Opacity::Opaque => Blit::Copy,
                                Opacity::Alpha => Blit::Over,
                            };
                            (target, mode)
                        } else {
                            let (stable, mode) = client.stable.ok_or(Failure::Refused)?;
                            if (stable.width, stable.height) != (width, height) {
                                return Err(Failure::Refused);
                            }
                            if surface.is_dmabuf() {
                                retry.add(DamageRect::from_request(
                                    client.x,
                                    client.y,
                                    width.into(),
                                    height.into(),
                                ));
                            }
                            (stable, mode)
                        };
                        *layer = Layer {
                            source,
                            x: client.x,
                            y: client.y,
                            mode,
                        };
                    }
                    send(slot, rect, layers)
                })
                .unwrap_or_else(|| {
                    clean = true;
                    Err(Failure::Refused)
                });
            repairs.drawn(slot, &retry);
            result
        });
        if clean {
            return Err(Action::Ignore);
        }
        if let Err(action) = result {
            self.finish(action);
        }
        result
    }

    fn finish(&mut self, action: Action) {
        match action {
            Action::Cpu | Action::Retired | Action::Display(_) => self.reads.fill_with(|| None),
            Action::Recover(_) | Action::Disabled => self.repairs.invalidate_all(),
            Action::Ignore | Action::Late | Action::Wait => {}
        }
    }

    /// The callback returns all pixels changed by trusted drawing.
    pub fn poll(
        &mut self,
        job: Job,
        result: Poll,
        missed: bool,
        queue: impl FnOnce(Slot) -> Result<(Flip, DamageRegion), Failure>,
    ) -> Action {
        let action = self.frames.poll(job, result, missed, |slot| {
            // Compute retired before this callback. Even an ambiguous
            // KMS outcome can only keep the output slot busy.
            self.reads.fill_with(|| None);
            let (flip, touched) = queue(slot)?;
            self.repairs.drawn(slot, &touched);
            Ok(flip)
        });
        if matches!(action, Action::Cpu | Action::Retired | Action::Late) {
            self.repairs.invalidate(job.slot());
        }
        self.finish(action);
        action
    }
    pub fn flipped(&mut self, job: Job) -> bool {
        self.frames.flipped(job)
    }
    pub fn cpu_modeset(&mut self) {
        self.frames.cpu_modeset();
    }
    pub fn reset(&mut self, cause: Reset) -> Action {
        self.repairs.invalidate_all();
        self.frames.reset(cause)
    }
    pub fn retired_onto_cpu(&mut self, recovery: Recovery) -> bool {
        if !self.frames.retired_onto_cpu(recovery) {
            return false;
        }
        self.reads.fill_with(|| None);
        true
    }
    pub fn rebuilt(&mut self, recovery: Recovery) -> bool {
        self.frames.rebuilt(recovery)
    }
    pub fn disable(&mut self) -> Action {
        self.frames.disable()
    }
}

#[cfg(test)]
mod tests {
    #![allow(clippy::unwrap_used, clippy::panic)]
    use super::*;

    use Slot::{First, Second};

    fn paint(x: i32, y: i32) -> DamageRegion {
        let mut r = DamageRegion::default();
        r.add(DamageRect::from_request(x, y, 4, 4));
        r
    }
    fn next(r: &mut Repairs, slot: Slot) -> Option<Rect> {
        r.submit(slot, Ok::<_, ()>).map(Result::unwrap)
    }
    const ALL: Option<Rect> = Some(Rect {
        x: 0,
        y: 0,
        width: 64,
        height: 32,
    });
    #[test]
    fn repairs_include_fallback_and_changes_while_the_other_slot_is_busy() {
        let mut r = Repairs::new(64, 32);
        assert_eq!(next(&mut r, First), ALL);
        r.record(Damage::Region(paint(-2, 1)));
        assert_eq!(next(&mut r, Second), ALL);
        r.record(Damage::Region(paint(62, 25)));
        r.record(Damage::Region(paint(61, 24)));
        assert_eq!(
            next(&mut r, First),
            Some(Rect {
                x: 0,
                y: 1,
                width: 64,
                height: 28
            })
        );
        r.drawn(First, &paint(5, 5));
        assert_eq!(
            next(&mut r, Second),
            Some(Rect {
                x: 61,
                y: 24,
                width: 3,
                height: 5
            })
        );
        assert_eq!(
            next(&mut r, First),
            Some(Rect {
                x: 5,
                y: 5,
                width: 4,
                height: 4
            })
        );
        r.record(Damage::Region(paint(64, 0)));
        assert_eq!(next(&mut r, First), None);
        assert_eq!(next(&mut r, Second), None);
    }

    #[test]
    fn reset_and_trusted_clipping_respect_empty_and_invalid_slots() {
        for (w, h) in [(0, 32), (64, 0)] {
            assert_eq!(next(&mut Repairs::new(w, h), First), None);
        }
        let mut r = Repairs::new(64, 32);
        assert_eq!(next(&mut r, First), ALL);
        assert_eq!(next(&mut r, Second), ALL);
        r.drawn(First, &paint(63, 31));
        assert_eq!(
            next(&mut r, First),
            Some(Rect {
                x: 63,
                y: 31,
                width: 1,
                height: 1
            })
        );
        r.invalidate_all();
        r.drawn(First, &paint(1, 2));
        assert_eq!(next(&mut r, First), ALL);
        assert_eq!(next(&mut r, Second), ALL);
    }

    #[test]
    fn refused_or_lost_work_cannot_clear_repairs() {
        let mut r = Repairs::new(64, 32);
        for damage in [Damage::Whole, Damage::Unknown, Damage::StatusBar] {
            r.record(damage);
            assert_eq!(next(&mut r, First), ALL);
            assert_eq!(next(&mut r, Second), ALL);
            r.record(Damage::Region(paint(2, 3)));
            assert_eq!(r.submit(First, |_| Err::<(), _>(false)), Some(Err(false)));
            r.invalidate(Second);
            assert_eq!(next(&mut r, First), ALL);
            assert_eq!(next(&mut r, Second), ALL);
        }
    }

    const PRIVATE: Target = Target {
        base: 8192,
        bytes: 4096,
        pitch: 16,
        width: 4,
        height: 4,
    };
    const EMPTY: Layer = Layer {
        source: PRIVATE,
        x: 0,
        y: 0,
        mode: Blit::Copy,
    };
    fn client(surface: &Surface) -> Client<'_> {
        Client {
            surface,
            x: 3,
            y: 4,
            resident: Some(16384),
            stable: Some((PRIVATE, Blit::Copy)),
        }
    }
    fn surface(token: &Arc<LeaseToken>) -> Surface {
        Surface::dmabuf(
            Arc::new(DmabufBuffer::for_test(4, 4, 4096)),
            Some(Arc::clone(token)),
        )
    }
    fn no_flip(_: Slot) -> Result<(Flip, DamageRegion), Failure> {
        panic!("unexpected flip")
    }
    #[test]
    fn a_busy_client_uses_private_pixels_and_keeps_a_repair() {
        let mut c = Composition::<1>::new(64, 32);
        let token = Arc::new(LeaseToken);
        let busy = surface(&token);
        let other = Arc::new(LeaseToken);
        let live = surface(&other);
        let mut count = 0;
        let job = c
            .checked_submit(
                &[client(&busy), client(&live)],
                &mut [EMPTY; 2],
                |_| {
                    count += 1;
                    count == 2
                },
                |_, _, layers| {
                    let [a, b] = layers else { panic!() };
                    assert_eq!(a.source.base, PRIVATE.base);
                    assert_eq!(b.source.base, 16384);
                    assert_eq!(b.source.pitch, 16);
                    Ok(77)
                },
            )
            .unwrap();
        assert_eq!(count, 2);
        drop(busy);
        drop(live);
        assert_eq!(Arc::strong_count(&token), 1);
        assert_eq!(Arc::strong_count(&other), 2);
        assert_eq!(
            c.poll(job, Poll::Signalled, false, |_| Ok((
                Flip::Presented,
                DamageRegion::default()
            ))),
            Action::Display(Flip::Presented)
        );
        assert_eq!(Arc::strong_count(&other), 1);
        assert_eq!(
            next(&mut c.repairs, First),
            Some(Rect {
                x: 3,
                y: 4,
                width: 4,
                height: 4
            })
        );
    }

    #[test]
    fn a_late_read_holds_the_descriptor_and_lease_until_retirement() {
        let mut c = Composition::<1>::new(64, 32);
        let token = Arc::new(LeaseToken);
        let s = surface(&token);
        let buffer = Arc::downgrade(&s.held_dmabuf().unwrap().0);
        let job = c
            .checked_submit(&[client(&s)], &mut [EMPTY], |_| true, |_, _, _| Ok(1))
            .unwrap();
        drop(s);
        assert_eq!(c.poll(job, Poll::Busy, true, no_flip), Action::Late);
        c.record(Damage::Region(paint(8, 9)));
        assert!(!c.flipped(job));
        assert_eq!(
            c.submit(&[], &mut [], |_, _, _| panic!()),
            Err(Action::Ignore)
        );
        assert_eq!(buffer.strong_count(), 1);
        assert_eq!(Arc::strong_count(&token), 2);
        assert_eq!(
            c.poll(job, Poll::Signalled, false, no_flip),
            Action::Retired
        );
        assert_eq!(buffer.strong_count(), 0);
        assert_eq!(Arc::strong_count(&token), 1);
        let s = surface(&token);
        let next = c
            .checked_submit(&[client(&s)], &mut [EMPTY], |_| true, |_, _, _| Ok(1))
            .unwrap();
        assert_eq!(c.poll(job, Poll::Signalled, false, no_flip), Action::Ignore);
        assert_eq!(Arc::strong_count(&token), 3);
        let Action::Recover(old) = c.poll(next, Poll::Reset(Reset::Innocent), false, no_flip)
        else {
            panic!()
        };
        let Action::Recover(now) = c.reset(Reset::Innocent) else {
            panic!()
        };
        assert!(!c.retired_onto_cpu(old));
        assert_eq!(Arc::strong_count(&token), 3);
        assert!(c.retired_onto_cpu(now));
        assert_eq!(Arc::strong_count(&token), 2);
        assert!(c.rebuilt(now));
    }

    #[test]
    fn pin_capacity_refusal_and_unknown_acceptance_have_distinct_lifetimes() {
        let token = Arc::new(LeaseToken);
        let s = surface(&token);
        let mut c = Composition::<1>::new(64, 32);
        let clients = [client(&s), client(&s)];
        assert_eq!(
            c.checked_submit(&clients, &mut [EMPTY; 2], |_| true, |_, _, _| panic!()),
            Err(Action::Cpu)
        );
        assert_eq!(Arc::strong_count(&token), 2);
        assert_eq!(
            c.checked_submit(
                &[client(&s)],
                &mut [EMPTY],
                |_| true,
                |_, _, _| Err(Failure::Uncertain)
            ),
            Err(Action::Disabled)
        );
        drop(s);
        assert_eq!(Arc::strong_count(&token), 2);
        c.cpu_modeset();
        assert_eq!(c.reset(Reset::Innocent), Action::Disabled);
        assert_eq!(c.disable(), Action::Disabled);
        assert_eq!(Arc::strong_count(&token), 2);
    }

    #[test]
    fn a_private_placeholder_has_its_own_blend_mode() {
        use crate::buffer::{DmabufPlane, DRM_FORMAT_MOD_LINEAR};
        let plane = DmabufPlane::new(
            std::fs::File::open("/dev/null").unwrap().into(),
            64,
            32,
            4096,
        );
        let buffer = DmabufBuffer::new(
            4,
            4,
            crate::output::DRM_FORMAT_ARGB8888,
            DRM_FORMAT_MOD_LINEAR,
            [Some(plane), None, None, None],
        )
        .unwrap();
        let token = Arc::new(LeaseToken);
        let s = Surface::dmabuf(Arc::new(buffer), Some(Arc::clone(&token)));
        let mut c = Composition::<1>::new(64, 32);
        for ready in [false, true] {
            let job = c
                .checked_submit(
                    &[client(&s)],
                    &mut [EMPTY],
                    |_| ready,
                    |_, _, layers| {
                        let [layer] = layers else { panic!() };
                        if ready {
                            assert_eq!(layer.mode, Blit::Over);
                            assert_eq!(
                                (layer.source.base, layer.source.bytes, layer.source.pitch),
                                (16448, 4032, 32)
                            );
                        } else {
                            assert_eq!(layer.mode, Blit::Copy);
                            assert_eq!(layer.source.base, PRIVATE.base);
                        }
                        Ok(2)
                    },
                )
                .unwrap();
            let action = c.poll(job, Poll::Signalled, !ready, |_| Err(Failure::Uncertain));
            assert_eq!(action, if ready { Action::Disabled } else { Action::Cpu });
            assert_eq!(Arc::strong_count(&token), 2);
        }
    }

    #[test]
    fn staged_sources_and_empty_damage_never_poll_or_pin() {
        let shm = Surface::from_shm_pixels(4, 4, vec![0; 64], crate::buffer::SHM_XRGB8888).unwrap();
        let unleased = Surface::dmabuf_for_test(4, 4, 4096);
        let token = Arc::new(LeaseToken);
        let unbound = surface(&token);
        let mut c = Composition::<0>::new(64, 32);
        let mut short = client(&shm);
        short.stable = Some((
            Target {
                width: 1,
                ..PRIVATE
            },
            Blit::Copy,
        ));
        assert_eq!(
            c.submit(&[short], &mut [EMPTY], |_, _, _| panic!()),
            Err(Action::Cpu)
        );
        assert_eq!(
            c.submit(&[client(&shm)], &mut [], |_, _, _| panic!()),
            Err(Action::Cpu)
        );
        for s in [&unleased, &unbound, &shm] {
            c.record(Damage::Region(paint(3, 4)));
            let mut input = client(s);
            if std::ptr::eq(s, &unbound) {
                input.resident = None;
            }
            let job = c
                .checked_submit(&[input], &mut [EMPTY], |_| panic!(), |_, _, _| Ok(1))
                .unwrap();
            assert_eq!(
                c.poll(job, Poll::Signalled, false, |_| Ok((
                    Flip::Queued,
                    DamageRegion::default()
                ))),
                Action::Display(Flip::Queued)
            );
            assert!(c.flipped(job));
            assert_eq!(next(&mut c.repairs, job.slot()).is_some(), s.is_dmabuf());
        }
        // The other slot still owes the change to shared memory.
        assert!(next(&mut c.repairs, Second).is_some());
        assert_eq!(
            c.submit(&[], &mut [], |_, _, _| panic!()),
            Err(Action::Ignore)
        );
        assert_eq!(Arc::strong_count(&token), 2);
    }

    #[test]
    fn reset_during_submit_retains_even_unfenced_reads() {
        let token = Arc::new(LeaseToken);
        let s = surface(&token);
        let mut c = Composition::<1>::new(64, 32);
        let Err(Action::Recover(r)) = c.checked_submit(
            &[client(&s)],
            &mut [EMPTY],
            |_| true,
            |_, _, _| Err(Failure::Reset(Reset::Innocent)),
        ) else {
            panic!()
        };
        drop(s);
        assert_eq!(Arc::strong_count(&token), 2);
        assert!(c.retired_onto_cpu(r));
        assert_eq!(Arc::strong_count(&token), 1);
    }

    #[test]
    fn poll_requires_readability_and_export_failure_never_samples_the_client() {
        use std::io::Write;
        use std::os::fd::OwnedFd;
        let (reader, mut writer) = std::io::pipe().unwrap();
        let file = std::fs::File::from(OwnedFd::from(reader));
        assert!(!crate::fence::ready_for_read(&file));
        writer.write_all(&[1]).unwrap();
        assert!(crate::fence::ready_for_read(&file));
        drop(writer);
        assert!(!crate::fence::ready_for_read(&file));
        let mut c = Composition::<1>::new(64, 32);
        let token = Arc::new(LeaseToken);
        let s = surface(&token);
        let mut input = client(&s);
        input.stable = None;
        assert_eq!(
            c.submit(&[input], &mut [EMPTY], |_, _, _| panic!()),
            Err(Action::Cpu)
        );
        assert_eq!(Arc::strong_count(&token), 2);
    }
}
