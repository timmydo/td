//! A `wl_surface.commit` as a transaction.
//!
//! The client's dispatch thread decides everything a commit can refuse —
//! the protocol checks and the configure gate — charges the client for what
//! it attached, and records what the commit does to the scene as
//! `CommitStep`s. Applying them is `apply`, which takes the runtime and not
//! the client: what it needs of the client travels in the steps, and what it
//! owes the client back is handed to a sink as `CommitEffect`s, in the order
//! the application produced them.
//!
//! A step names the surface it applies to by key AND generation. The
//! runtime stamps a new generation when a surface is created, when the role
//! that put it in the scene goes and when td takes it down outside a commit,
//! and drops it when the surface is destroyed. A step whose surface changed
//! between the decision and the application applies nothing; it still gives
//! its buffer back and hands its frame callbacks on, which is what the client
//! was owed for a commit td accepted.

use crate::buffer::{Contents, DamageRegion, DmabufBuffer, Surface, Unshown};
use crate::ledger::{LeaseToken, Ledger};
use crate::runtime::Runtime;
use crate::scene::{
    PopupPlacement, SharedInputRegion, SurfaceKey, WindowGeometry, MAX_CURSOR_DIMENSION,
};
use crate::server::{copy_buffer, copy_new, Buffer};
use std::fs::File;
use std::sync::Arc;

/// A surface as one step saw it when it was decided.
#[derive(Clone, Copy, Debug, Eq, PartialEq)]
pub(crate) struct Target {
    pub(crate) key: SurfaceKey,
    pub(crate) generation: u64,
}

/// A client buffer a step places, addressed by the object id the client
/// attached it as.
pub(crate) struct Attached {
    pub(crate) description: Option<String>,
    pub(crate) object: u32,
    pub(crate) buffer: AttachedBuffer,
    /// Why td takes nothing of the buffer and gives it back at once.
    pub(crate) unshown: Option<Unshown>,
    /// A placement kept the shm buffer to read later; its lease gives it
    /// back.
    pub(crate) kept: bool,
}

#[derive(Clone)]
pub(crate) enum AttachedBuffer {
    /// Read when the step applies, and given back then.
    Shm(Buffer),
    /// Held, never read. With a lease, the lease gives it back once
    /// nothing shows it; without one (a cursor's, which td declines) the
    /// step gives it back when it applies.
    Dmabuf {
        serial: u64,
        buffer: Arc<DmabufBuffer>,
        lease: Option<Arc<LeaseToken>>,
        /// The sync file of the fences the buffer carried when it was
        /// committed, until it has signalled.
        fence: Option<Arc<File>>,
    },
}

impl Attached {
    pub(crate) fn serial(&self) -> u64 {
        match &self.buffer {
            AttachedBuffer::Shm(buffer) => buffer.serial(),
            AttachedBuffer::Dmabuf { serial, .. } => *serial,
        }
    }

    fn dimensions(&self) -> (usize, usize) {
        match &self.buffer {
            AttachedBuffer::Shm(buffer) => (buffer.width(), buffer.height()),
            AttachedBuffer::Dmabuf { buffer, .. } => (buffer.width(), buffer.height()),
        }
    }

    /// What a placement that shows the buffer holds: a copy, refilled in
    /// place when it can be, or the dmabuf under its lease with a copy of
    /// its damage queued for CPU composition; a plain window for a buffer
    /// td does not show, or not yet.
    fn contents(
        &mut self,
        damage: &DamageRegion,
        runtime: &mut Runtime,
        key: SurfaceKey,
    ) -> Result<Contents, String> {
        if let Some(why) = self.unshown {
            return Ok(runtime.unshown_contents(key, self.dimensions(), why));
        }
        match &self.buffer {
            AttachedBuffer::Shm(buffer) => {
                let contents = copy_buffer(buffer, self.object, damage, runtime, key)?;
                self.kept =
                    matches!(&contents, Contents::Copied(surface) if surface.keeps_buffer());
                Ok(contents)
            }
            AttachedBuffer::Dmabuf { buffer, lease, .. } => {
                Ok(runtime.dmabuf_contents(key, buffer, lease.as_ref(), damage))
            }
        }
    }

    /// The buffer as a surface of its own, for a holder outside the scene.
    fn surface(&mut self, runtime: &mut Runtime, key: SurfaceKey) -> Result<Surface, String> {
        if let Some(why) = self.unshown {
            return Ok(runtime.unshown_surface(key, self.dimensions(), why));
        }
        match &self.buffer {
            AttachedBuffer::Shm(buffer) => {
                let surface = runtime.shm_surface(key, self.object, buffer)?;
                self.kept = surface.keeps_buffer();
                Ok(surface)
            }
            AttachedBuffer::Dmabuf { buffer, lease, .. } => {
                Ok(runtime.dmabuf_surface(key, buffer, lease.as_ref()))
            }
        }
    }

    /// Whether the client is owed the buffer back as soon as the step
    /// applies, which is true of everything a lease does not hold.
    pub(crate) fn returned_on_apply(&self) -> bool {
        !self.kept && !matches!(self.buffer, AttachedBuffer::Dmabuf { lease: Some(_), .. })
    }
}

/// One step of a commit transaction. A transaction is its steps in
/// application order: the committed surface's own, then each subsurface
/// parent's configuration followed by the synchronized children it
/// applies, depth first. Held by value in storage the client reuses from
/// commit to commit.
#[allow(clippy::large_enum_variant)]
pub(crate) enum CommitStep {
    Surface(SurfaceStep),
    Subsurfaces(SubsurfaceStep),
}

/// A parent commit's subsurface state: new edges, scheduled positions and
/// the sibling stack.
pub(crate) struct SubsurfaceStep {
    pub(crate) parent: Target,
    pub(crate) children: Vec<(SurfaceKey, i32, i32)>,
    /// Each child's generation, by index into `children`.
    pub(crate) generations: Vec<u64>,
    pub(crate) stack: Vec<Option<SurfaceKey>>,
}

pub(crate) struct SurfaceStep {
    pub(crate) target: Target,
    pub(crate) action: SurfaceAction,
    /// Removed from the client's objects and reserved for delete_id when the
    /// step was decided.
    pub(crate) callbacks: Vec<u32>,
    /// The surface's opaque region, present only when the commit changed
    /// it: surface state whatever role the surface plays, so it is the
    /// step's rather than an action's, and an expired fence still applies
    /// it.
    pub(crate) opaque_region: Option<Option<SharedInputRegion>>,
}

/// What one surface's commit does to the scene, by role. Input regions in
/// the `Option<Option<_>>` form are present only when the commit changed
/// them; the plain `Option` form is the surface's whole current region.
pub(crate) enum SurfaceAction {
    /// Nothing reaches the scene; the step carries frame callbacks alone.
    Nothing,
    /// A role-less or retired surface's contents taken away.
    InactiveDetach,
    /// A role-less or retired surface's contents as the surface they become,
    /// kept outside the scene.
    InactiveBuffer {
        attached: Attached,
        /// The surface's whole input region, for a commit that lands on a
        /// subsurface given meanwhile.
        input_region: Option<SharedInputRegion>,
    },
    CursorDetach {
        offset: (i32, i32),
    },
    CursorBuffer {
        attached: Attached,
        offset: (i32, i32),
    },
    SubsurfaceDetach,
    SubsurfaceBuffer {
        attached: Attached,
        damage: DamageRegion,
        input_region: Option<SharedInputRegion>,
    },
    SubsurfaceInput {
        input_region: Option<SharedInputRegion>,
    },
    /// A popup's pixels taken away by a null attach; its configure tracker
    /// was reset when the commit was decided.
    PopupUnmap,
    /// A popup that can no longer be placed, taken down and told: at its
    /// initial commit with no buffer, or with the buffer it attached.
    PopupDismiss {
        attached: Option<Attached>,
    },
    PopupBuffer {
        attached: Attached,
        damage: DamageRegion,
        placement: PopupPlacement,
        input_region: Option<SharedInputRegion>,
        geometry: Option<WindowGeometry>,
    },
    PopupState {
        placement: PopupPlacement,
        input_region: Option<Option<SharedInputRegion>>,
        geometry: Option<WindowGeometry>,
    },
    TileUnmap {
        geometry: Option<WindowGeometry>,
    },
    TileBuffer {
        attached: Attached,
        damage: DamageRegion,
        input_region: Option<SharedInputRegion>,
        geometry: Option<WindowGeometry>,
    },
    TileState {
        input_region: Option<Option<SharedInputRegion>>,
        geometry: Option<WindowGeometry>,
    },
}

/// What applying a step owes the client, which only the client's own
/// threads can send or record.
pub(crate) enum CommitEffect<'a> {
    /// `wl_buffer.release`, if the object still names the buffer with this
    /// serial.
    GiveBack { object: u32, serial: u64 },
    /// The popups a take-down cascaded over: their charges refunded and
    /// their clients told, topmost first.
    Dropped(&'a [SurfaceKey]),
    /// This surface's own popup taken down: told after its submenus.
    Dismiss(u32),
    /// Frame callbacks of an applied step, for the runtime to pace.
    Callbacks(&'a mut Vec<u32>),
}

pub(crate) type EffectSink<'s> = dyn FnMut(CommitEffect<'_>) -> Result<(), String> + 's;

/// Apply `client`'s transaction, draining `steps` so the caller keeps their
/// storage, and hand each effect to `sink` as it arises. An error is a
/// failed copy or an effect the client could not take, each of which ends
/// the client. Every step is drained, applied or not.
pub(crate) fn apply(
    runtime: &mut Runtime,
    client: u64,
    steps: &mut Vec<CommitStep>,
    sink: &mut EffectSink<'_>,
) -> Result<(), String> {
    let current = runtime.client_registered(client);
    for step in steps.drain(..) {
        match step {
            CommitStep::Surface(step) => apply_surface(runtime, current, step, sink)?,
            CommitStep::Subsurfaces(step) => {
                if !current || !runtime.surface_is(step.parent) {
                    continue;
                }
                let SubsurfaceStep {
                    parent,
                    mut children,
                    generations,
                    mut stack,
                } = step;
                // A child that went since is neither placed nor stacked.
                let moved = |key: SurfaceKey| {
                    children
                        .iter()
                        .zip(&generations)
                        .any(|((child, _, _), generation)| {
                            *child == key
                                && !runtime.surface_is(Target {
                                    key,
                                    generation: *generation,
                                })
                        })
                };
                stack.retain(|entry| entry.map_or(true, |key| !moved(key)));
                let mut kept = generations.iter();
                children.retain(|(key, _, _)| {
                    kept.next().is_some_and(|generation| {
                        runtime.surface_is(Target {
                            key: *key,
                            generation: *generation,
                        })
                    })
                });
                runtime.configure_subsurfaces(parent.key, &children, stack)?;
            }
        }
    }
    Ok(())
}

fn apply_surface(
    runtime: &mut Runtime,
    current: bool,
    mut step: SurfaceStep,
    sink: &mut EffectSink<'_>,
) -> Result<(), String> {
    let key = step.target.key;
    if !current || !runtime.surface_is(step.target) {
        // A leased dmabuf goes back when its token, dropped with this step,
        // leaves its lease with no holder.
        if let Some(attached) = step.action.attached() {
            give_back(attached, key.client, runtime.ledger(), sink)?;
        }
        return sink(CommitEffect::Callbacks(&mut step.callbacks));
    }
    // Before the buffer is stored, so the buffer is measured against it.
    if let Some(region) = step.opaque_region.take() {
        runtime.set_opaque_region(key, region)?;
    }
    match step.action {
        SurfaceAction::Nothing => {}
        // A role-less commit that waited in the client's queue while the
        // surface was given a wl_subsurface: the client's latest contents
        // for it, so they become the subsurface's.
        SurfaceAction::InactiveDetach if runtime.has_subsurface_role(key) => {
            runtime.detach_subsurface(key)?;
        }
        SurfaceAction::InactiveBuffer {
            mut attached,
            input_region,
            ..
        } if runtime.has_subsurface_role(key) => {
            let contents = attached.contents(&DamageRegion::default(), runtime, key)?;
            runtime.commit_subsurface_contents(key, Some(contents), Some(input_region))?;
            give_back(&attached, key.client, runtime.ledger(), sink)?;
        }
        SurfaceAction::InactiveDetach => runtime.set_roleless(key, None),
        SurfaceAction::InactiveBuffer { mut attached, .. } => {
            let contents = attached.surface(runtime, key)?;
            runtime.set_roleless(key, Some(contents));
            give_back(&attached, key.client, runtime.ledger(), sink)?;
        }
        // A cursor surface with its buffer taken away has no image to be,
        // so td's own cross stands. Deliberately NOT read as "hide": a
        // client asking for no cursor says so with a null SURFACE, which
        // cannot be confused with a client between two frames of an
        // animated one.
        SurfaceAction::CursorDetach { offset } => runtime.detach_cursor(key, offset)?,
        SurfaceAction::CursorBuffer { attached, offset } => {
            // The dimension bound is applied HERE rather than at the scene,
            // because `copy_new` allocates and reads the whole image:
            // refusing it afterwards bounds what is RETAINED and not what is
            // spent. The scene checks again on what it keeps; this is what
            // stops the copy from happening at all. A cursor is drawn from
            // linear bytes, so a dmabuf is declined as an oversized image
            // is.
            match &attached.buffer {
                AttachedBuffer::Shm(buffer)
                    if buffer.width() <= MAX_CURSOR_DIMENSION
                        && buffer.height() <= MAX_CURSOR_DIMENSION =>
                {
                    let image = Surface::shm(copy_new(buffer)?);
                    runtime.commit_cursor(key, image, offset)?;
                }
                // Still a REPLACEMENT: the surface's contents are now
                // something td will not draw, so the frame it held is one
                // the client has superseded.
                _ => runtime.detach_cursor(key, offset)?,
            }
            // Released whether or not the image was KEPT. A client left
            // waiting on the buffer it would have reused is a client that
            // stops drawing — a worse failure than the cursor it asked for
            // not appearing.
            give_back(&attached, key.client, runtime.ledger(), sink)?;
        }
        SurfaceAction::SubsurfaceDetach => runtime.detach_subsurface(key)?,
        SurfaceAction::SubsurfaceBuffer {
            mut attached,
            damage,
            input_region,
        } => {
            let contents = attached.contents(&damage, runtime, key)?;
            runtime.commit_subsurface_contents(key, Some(contents), Some(input_region))?;
            give_back(&attached, key.client, runtime.ledger(), sink)?;
        }
        SurfaceAction::SubsurfaceInput { input_region } => {
            runtime.commit_subsurface(key, None, Some(input_region))?;
        }
        SurfaceAction::PopupUnmap => {
            let dropped = runtime.unmap_popup(key)?;
            sink(CommitEffect::Dropped(&dropped))?;
        }
        SurfaceAction::PopupDismiss { attached } => {
            // Submenus FIRST: the protocol takes popups down topmost first,
            // and a submenu may be mapped over a menu that is not.
            let dropped = runtime.unmap_popup(key)?;
            sink(CommitEffect::Dropped(&dropped))?;
            sink(CommitEffect::Dismiss(key.object))?;
            if let Some(attached) = attached {
                give_back(&attached, key.client, runtime.ledger(), sink)?;
            }
        }
        SurfaceAction::PopupBuffer {
            mut attached,
            damage,
            placement,
            input_region,
            geometry,
        } => {
            let contents = attached.contents(&damage, runtime, key)?;
            runtime.commit_popup_contents(
                key,
                Some(contents),
                placement,
                Some(input_region),
                geometry,
            )?;
            give_back(&attached, key.client, runtime.ledger(), sink)?;
        }
        SurfaceAction::PopupState {
            placement,
            input_region,
            geometry,
        } => runtime.commit_popup(key, None, placement, input_region, geometry)?,
        SurfaceAction::TileUnmap { geometry } => {
            let dropped = runtime.unmap(key)?;
            sink(CommitEffect::Dropped(&dropped))?;
            // The one commit shape where the geometry is applied on its own,
            // and it needs no atomicity: a surface with no pixels is drawn
            // nowhere and aimed at by nothing, so the unmap and the crop
            // cannot be told apart from outside whichever order they land in.
            if geometry.is_some() {
                runtime.set_window_geometry(key, geometry)?;
            }
        }
        SurfaceAction::TileBuffer {
            mut attached,
            damage,
            input_region,
            geometry,
        } => {
            let contents = attached.contents(&damage, runtime, key)?;
            runtime.apply_contents(key, Some(contents), Some(input_region), geometry)?;
            runtime.set_description(key, attached.description.take());
            give_back(&attached, key.client, runtime.ledger(), sink)?;
        }
        SurfaceAction::TileState {
            input_region,
            geometry,
        } => runtime.apply_commit(key, None, input_region, geometry)?,
    }
    sink(CommitEffect::Callbacks(&mut step.callbacks))
}

/// The buffer back, now, unless a lease gives it back later: its own, or one
/// of another surface that waits to read it.
fn give_back(
    attached: &Attached,
    client: u64,
    ledger: &Ledger,
    sink: &mut EffectSink<'_>,
) -> Result<(), String> {
    if !attached.returned_on_apply() || ledger.holds(client, attached.serial()) {
        return Ok(());
    }
    sink(CommitEffect::GiveBack {
        object: attached.object,
        serial: attached.serial(),
    })
}

impl SurfaceAction {
    /// The buffer the step would read and give back, if it holds one.
    pub(crate) fn attached(&self) -> Option<&Attached> {
        match self {
            SurfaceAction::InactiveBuffer { attached, .. }
            | SurfaceAction::CursorBuffer { attached, .. }
            | SurfaceAction::SubsurfaceBuffer { attached, .. }
            | SurfaceAction::PopupBuffer { attached, .. }
            | SurfaceAction::TileBuffer { attached, .. } => Some(attached),
            SurfaceAction::PopupDismiss { attached } => attached.as_ref(),
            SurfaceAction::Nothing
            | SurfaceAction::InactiveDetach
            | SurfaceAction::CursorDetach { .. }
            | SurfaceAction::SubsurfaceDetach
            | SurfaceAction::SubsurfaceInput { .. }
            | SurfaceAction::PopupUnmap
            | SurfaceAction::PopupState { .. }
            | SurfaceAction::TileUnmap { .. }
            | SurfaceAction::TileState { .. } => None,
        }
    }
}

impl SurfaceAction {
    fn attached_mut(&mut self) -> Option<&mut Attached> {
        match self {
            SurfaceAction::InactiveBuffer { attached, .. }
            | SurfaceAction::CursorBuffer { attached, .. }
            | SurfaceAction::SubsurfaceBuffer { attached, .. }
            | SurfaceAction::PopupBuffer { attached, .. }
            | SurfaceAction::TileBuffer { attached, .. } => Some(attached),
            SurfaceAction::PopupDismiss { attached } => attached.as_mut(),
            _ => None,
        }
    }
}

impl CommitStep {
    /// The surface a step shows a client dmabuf on — a tile, popup or
    /// subsurface placement under lease — which a role-less surface's or a
    /// cursor's never is.
    pub(crate) fn shown_dmabuf(&self) -> Option<Target> {
        let CommitStep::Surface(step) = self else {
            return None;
        };
        match &step.action {
            SurfaceAction::TileBuffer { attached, .. }
            | SurfaceAction::PopupBuffer { attached, .. }
            | SurfaceAction::SubsurfaceBuffer { attached, .. }
                if matches!(
                    attached.buffer,
                    AttachedBuffer::Dmabuf { lease: Some(_), .. }
                ) =>
            {
                Some(step.target)
            }
            _ => None,
        }
    }

    /// The step's surface and the sync file its dmabuf still waits on. One td
    /// takes nothing of, which has no lease, is waited for by nobody.
    pub(crate) fn fence_mut(&mut self) -> Option<(Target, &mut Option<Arc<File>>)> {
        let CommitStep::Surface(step) = self else {
            return None;
        };
        let target = step.target;
        match &mut step.action.attached_mut()?.buffer {
            AttachedBuffer::Dmabuf {
                fence,
                lease: Some(_),
                ..
            } => Some((target, fence)),
            AttachedBuffer::Dmabuf { lease: None, .. } | AttachedBuffer::Shm(_) => None,
        }
    }

    /// Frame callbacks the step carries.
    pub(crate) fn callbacks(&self) -> usize {
        match self {
            CommitStep::Surface(step) => step.callbacks.len(),
            CommitStep::Subsurfaces(_) => 0,
        }
    }
}

/// Merge a later transaction into the queued one, per surface, as
/// Wayland's pending state merges. Each later surface step folds into the
/// queued step for the same surface — the latest state wins (buffer,
/// input region, geometry, placement), a replaced buffer is given back
/// unshown (a leased dmabuf when its token goes with it) and the later
/// buffer's damage is read against the frame before both, frame callbacks
/// accumulate — and a later subsurface configuration replaces the queued
/// one for its parent. A step with no queued counterpart, or one after a
/// popup's dismissal, which must still be told, is kept after the others.
/// The result holds at most one step per surface and configuration per
/// parent, beside dismissals. `later` is left empty.
pub(crate) fn merge(
    queued: &mut Vec<CommitStep>,
    later: &mut Vec<CommitStep>,
    ledger: &Ledger,
    sink: &mut EffectSink<'_>,
) -> Result<(), String> {
    for step in later.drain(..) {
        match step {
            CommitStep::Surface(mut y) => {
                let earlier = queued.iter_mut().find_map(|step| match step {
                    CommitStep::Surface(x)
                        if x.target == y.target
                            && !matches!(x.action, SurfaceAction::PopupDismiss { .. }) =>
                    {
                        Some(x)
                    }
                    _ => None,
                });
                let Some(x) = earlier else {
                    crate::allocation::push_in(
                        &crate::allocation::Alloc::UNLIMITED,
                        queued,
                        CommitStep::Surface(y),
                    )
                    .map_err(|_| "queued commit storage refused".to_string())?;
                    continue;
                };
                let first = std::mem::replace(&mut x.action, SurfaceAction::Nothing);
                let second = std::mem::replace(&mut y.action, SurfaceAction::Nothing);
                let (merged, replaced) = merged_action(first, second);
                x.action = merged;
                x.callbacks.append(&mut y.callbacks);
                if y.opaque_region.is_some() {
                    x.opaque_region = y.opaque_region.take();
                }
                if let Some(replaced) = replaced {
                    give_back(&replaced, x.target.key.client, ledger, sink)?;
                }
            }
            CommitStep::Subsurfaces(y) => {
                let earlier = queued.iter_mut().find(
                    |step| matches!(step, CommitStep::Subsurfaces(x) if x.parent == y.parent),
                );
                match earlier {
                    Some(x) => *x = CommitStep::Subsurfaces(y),
                    None => crate::allocation::push_in(
                        &crate::allocation::Alloc::UNLIMITED,
                        queued,
                        CommitStep::Subsurfaces(y),
                    )
                    .map_err(|_| "queued commit storage refused".to_string())?,
                }
            }
        }
    }
    Ok(())
}

/// `merge`'s rule over two actions of one placement: the action that
/// results, and the queued buffer a later one replaced.
fn merged_action(x: SurfaceAction, y: SurfaceAction) -> (SurfaceAction, Option<Attached>) {
    use SurfaceAction::{
        Nothing, PopupBuffer, PopupState, SubsurfaceBuffer, SubsurfaceInput, TileBuffer, TileState,
    };
    // The damage a later buffer is read with: against the frame before the
    // queued one too, which was never read; empty reads it whole.
    let read_with = |earlier: &DamageRegion, later: &mut DamageRegion| {
        if earlier.is_empty() || later.is_empty() {
            *later = DamageRegion::default();
        } else {
            later.union(earlier);
        }
    };
    match (x, y) {
        (x, Nothing) => (x, None),
        (Nothing, y) => (y, None),
        (
            TileBuffer {
                attached: replaced,
                damage: earlier,
                geometry: old,
                ..
            },
            TileBuffer {
                attached,
                mut damage,
                input_region,
                geometry,
            },
        ) => {
            read_with(&earlier, &mut damage);
            (
                TileBuffer {
                    attached,
                    damage,
                    input_region,
                    geometry: geometry.or(old),
                },
                Some(replaced),
            )
        }
        (
            TileState { geometry: old, .. },
            TileBuffer {
                attached,
                damage,
                input_region,
                geometry,
            },
        ) => (
            TileBuffer {
                attached,
                damage,
                input_region,
                geometry: geometry.or(old),
            },
            None,
        ),
        (
            TileBuffer {
                attached,
                damage,
                input_region: old_region,
                geometry: old,
            },
            TileState {
                input_region,
                geometry,
            },
        ) => (
            TileBuffer {
                attached,
                damage,
                input_region: input_region.unwrap_or(old_region),
                geometry: geometry.or(old),
            },
            None,
        ),
        (
            TileState {
                input_region: old_region,
                geometry: old,
            },
            TileState {
                input_region,
                geometry,
            },
        ) => (
            TileState {
                input_region: input_region.or(old_region),
                geometry: geometry.or(old),
            },
            None,
        ),
        (
            PopupBuffer {
                attached: replaced,
                damage: earlier,
                geometry: old,
                ..
            },
            PopupBuffer {
                attached,
                mut damage,
                placement,
                input_region,
                geometry,
            },
        ) => {
            read_with(&earlier, &mut damage);
            (
                PopupBuffer {
                    attached,
                    damage,
                    placement,
                    input_region,
                    geometry: geometry.or(old),
                },
                Some(replaced),
            )
        }
        (
            PopupState { geometry: old, .. },
            PopupBuffer {
                attached,
                damage,
                placement,
                input_region,
                geometry,
            },
        ) => (
            PopupBuffer {
                attached,
                damage,
                placement,
                input_region,
                geometry: geometry.or(old),
            },
            None,
        ),
        (
            PopupBuffer {
                attached,
                damage,
                input_region: old_region,
                geometry: old,
                ..
            },
            PopupState {
                placement,
                input_region,
                geometry,
            },
        ) => (
            PopupBuffer {
                attached,
                damage,
                placement,
                input_region: input_region.unwrap_or(old_region),
                geometry: geometry.or(old),
            },
            None,
        ),
        (
            PopupState {
                input_region: old_region,
                geometry: old,
                ..
            },
            PopupState {
                placement,
                input_region,
                geometry,
            },
        ) => (
            PopupState {
                placement,
                input_region: input_region.or(old_region),
                geometry: geometry.or(old),
            },
            None,
        ),
        (
            SubsurfaceBuffer {
                attached: replaced,
                damage: earlier,
                ..
            },
            SubsurfaceBuffer {
                attached,
                mut damage,
                input_region,
            },
        ) => {
            read_with(&earlier, &mut damage);
            (
                SubsurfaceBuffer {
                    attached,
                    damage,
                    input_region,
                },
                Some(replaced),
            )
        }
        (SubsurfaceInput { .. }, y @ SubsurfaceBuffer { .. }) => (y, None),
        (
            SubsurfaceBuffer {
                attached, damage, ..
            },
            SubsurfaceInput { input_region },
        ) => (
            SubsurfaceBuffer {
                attached,
                damage,
                input_region,
            },
            None,
        ),
        (SubsurfaceInput { .. }, y @ SubsurfaceInput { .. }) => (y, None),
        // A queued role-less buffer, then the subsurface the surface was
        // given meanwhile: its buffer stays, read whole as its landing is.
        (SurfaceAction::InactiveBuffer { attached, .. }, SubsurfaceInput { input_region }) => (
            SubsurfaceBuffer {
                attached,
                damage: DamageRegion::default(),
                input_region,
            },
            None,
        ),
        // Any other pair: the later action is the surface's latest state.
        // A queued buffer it replaces goes back; a later buffer after a
        // queued null attach is read whole, since its client drew it for
        // a surface it had emptied; a tile's geometry carries.
        (x, y) => {
            let emptied = matches!(
                x,
                SurfaceAction::TileUnmap { .. }
                    | SurfaceAction::PopupUnmap
                    | SurfaceAction::SubsurfaceDetach
                    | SurfaceAction::InactiveDetach
                    | SurfaceAction::CursorDetach { .. }
            );
            // A later change of state alone leaves a queued null attach in
            // place: the surface's latest buffer is still none. A tile's
            // later geometry rides on the unmap.
            if emptied
                && matches!(
                    y,
                    TileState { .. } | PopupState { .. } | SubsurfaceInput { .. }
                )
            {
                return match (x, y) {
                    (SurfaceAction::TileUnmap { geometry: old }, TileState { geometry, .. }) => (
                        SurfaceAction::TileUnmap {
                            geometry: geometry.or(old),
                        },
                        None,
                    ),
                    (x, _) => (x, None),
                };
            }
            let old_geometry = match &x {
                TileState { geometry, .. } | SurfaceAction::TileUnmap { geometry } => *geometry,
                _ => None,
            };
            // A later buffer's damage was drawn against a queued role-less
            // buffer, which is never read either.
            let unread = emptied || matches!(x, SurfaceAction::InactiveBuffer { .. });
            let replaced = match x {
                TileBuffer { attached, .. }
                | PopupBuffer { attached, .. }
                | SubsurfaceBuffer { attached, .. }
                | SurfaceAction::InactiveBuffer { attached, .. }
                | SurfaceAction::CursorBuffer { attached, .. } => Some(attached),
                _ => None,
            };
            let y = match y {
                TileBuffer {
                    attached,
                    damage,
                    input_region,
                    geometry,
                } => TileBuffer {
                    attached,
                    damage: if unread {
                        DamageRegion::default()
                    } else {
                        damage
                    },
                    input_region,
                    geometry: geometry.or(old_geometry),
                },
                PopupBuffer {
                    attached,
                    damage,
                    placement,
                    input_region,
                    geometry,
                } => PopupBuffer {
                    attached,
                    damage: if unread {
                        DamageRegion::default()
                    } else {
                        damage
                    },
                    placement,
                    input_region,
                    geometry,
                },
                SubsurfaceBuffer {
                    attached,
                    damage,
                    input_region,
                } => SubsurfaceBuffer {
                    attached,
                    damage: if unread {
                        DamageRegion::default()
                    } else {
                        damage
                    },
                    input_region,
                },
                SurfaceAction::TileUnmap { geometry } => SurfaceAction::TileUnmap {
                    geometry: geometry.or(old_geometry),
                },
                other => other,
            };
            (y, replaced)
        }
    }
}

impl SurfaceAction {
    /// The action with its buffer left out — the surface keeps its previous
    /// contents — and its state kept: what an expired fence leaves.
    pub(crate) fn without_buffer(&mut self) -> SurfaceAction {
        match std::mem::replace(self, SurfaceAction::Nothing) {
            SurfaceAction::TileBuffer {
                input_region,
                geometry,
                ..
            } => SurfaceAction::TileState {
                input_region: Some(input_region),
                geometry,
            },
            SurfaceAction::PopupBuffer {
                placement,
                input_region,
                geometry,
                ..
            } => SurfaceAction::PopupState {
                placement,
                input_region: Some(input_region),
                geometry,
            },
            SurfaceAction::SubsurfaceBuffer { input_region, .. } => {
                SurfaceAction::SubsurfaceInput { input_region }
            }
            // A role-less surface keeps its previous copy.
            SurfaceAction::InactiveBuffer { .. } => SurfaceAction::Nothing,
            other => other,
        }
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    fn step(action: SurfaceAction, callbacks: Vec<u32>) -> CommitStep {
        CommitStep::Surface(SurfaceStep {
            target: Target {
                key: SurfaceKey {
                    client: 1,
                    object: 6,
                },
                generation: 1,
            },
            action,
            callbacks,
            opaque_region: None,
        })
    }

    /// A popup's dismissal stays in the queue to be told: a later commit
    /// for the same surface is kept after it rather than folded into it,
    /// and one after that folds into the later one.
    #[test]
    fn a_merge_keeps_a_queued_popup_dismissal() {
        let mut queued = vec![step(SurfaceAction::PopupDismiss { attached: None }, vec![])];
        let mut later = vec![step(SurfaceAction::Nothing, vec![9])];
        merge(&mut queued, &mut later, &Ledger::new(0), &mut |_| Ok(())).unwrap();
        let mut last = vec![step(SurfaceAction::Nothing, vec![10])];
        merge(&mut queued, &mut last, &Ledger::new(0), &mut |_| Ok(())).unwrap();
        let shape: Vec<(bool, Vec<u32>)> = queued
            .iter()
            .map(|step| match step {
                CommitStep::Surface(step) => (
                    matches!(step.action, SurfaceAction::PopupDismiss { .. }),
                    step.callbacks.clone(),
                ),
                CommitStep::Subsurfaces(_) => (false, Vec::new()),
            })
            .collect();
        assert_eq!(shape, [(true, vec![]), (false, vec![9, 10])]);
    }

    fn dmabuf(object: u32) -> Attached {
        Attached {
            description: None,
            object,
            unshown: None,
            kept: false,
            buffer: AttachedBuffer::Dmabuf {
                serial: u64::from(object),
                buffer: Arc::new(DmabufBuffer::for_test(4, 4, 64)),
                lease: None,
                fence: None,
            },
        }
    }

    /// A later subsurface buffer drew its damage against a queued role-less
    /// buffer nobody read, so it is read whole; a later state-only
    /// subsurface step keeps the role-less buffer, read whole.
    #[test]
    fn a_queued_roleless_buffer_is_read_whole_after_it() {
        let mut damage = DamageRegion::default();
        damage.add(crate::buffer::DamageRect::from_request(0, 0, 1, 1));
        let roleless = || SurfaceAction::InactiveBuffer {
            attached: dmabuf(40),
            input_region: None,
        };
        let (merged, replaced) = merged_action(
            roleless(),
            SurfaceAction::SubsurfaceBuffer {
                attached: dmabuf(41),
                damage,
                input_region: None,
            },
        );
        assert!(matches!(
            merged,
            SurfaceAction::SubsurfaceBuffer { ref damage, .. } if damage.is_empty()
        ));
        assert_eq!(replaced.map(|attached| attached.object), Some(40));
        let (merged, replaced) = merged_action(
            roleless(),
            SurfaceAction::SubsurfaceInput { input_region: None },
        );
        assert!(matches!(
            merged,
            SurfaceAction::SubsurfaceBuffer { ref attached, ref damage, .. }
                if attached.object == 40 && damage.is_empty()
        ));
        assert!(replaced.is_none());
    }
}
