//! A `wl_surface.commit` as a transaction.
//!
//! The client's dispatch thread decides everything a commit can refuse —
//! the protocol checks, the configure gate, the dimension bounds and the
//! client's buffer charge — and records what the commit does to the scene as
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

use crate::buffer::{BufferCharge, Contents, DamageRegion, DmabufBuffer, LeaseToken, Surface};
use crate::runtime::Runtime;
use crate::scene::{
    PopupPlacement, SharedInputRegion, SurfaceKey, WindowGeometry, MAX_CURSOR_DIMENSION,
};
use crate::server::{copy_buffer, copy_new, Buffer};
use std::sync::Arc;

/// A surface as one step saw it when it was decided.
#[derive(Clone, Copy, Debug, Eq, PartialEq)]
pub(crate) struct Target {
    pub(crate) key: SurfaceKey,
    pub(crate) generation: u64,
}

/// A client buffer a step places, addressed by the object id the client
/// attached it as.
#[derive(Clone)]
pub(crate) struct Attached {
    pub(crate) object: u32,
    pub(crate) buffer: AttachedBuffer,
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
    },
}

impl Attached {
    pub(crate) fn serial(&self) -> u64 {
        match &self.buffer {
            AttachedBuffer::Shm(buffer) => buffer.serial(),
            AttachedBuffer::Dmabuf { serial, .. } => *serial,
        }
    }

    /// What a placement that shows the buffer holds: a copy, refilled in
    /// place when it can be, or the dmabuf under its lease.
    fn contents(
        &self,
        damage: &DamageRegion,
        runtime: &mut Runtime,
        key: SurfaceKey,
    ) -> Result<Contents, String> {
        match &self.buffer {
            AttachedBuffer::Shm(buffer) => copy_buffer(buffer, damage, runtime, key),
            AttachedBuffer::Dmabuf { buffer, lease, .. } => Ok(Contents::Copied(Surface::dmabuf(
                Arc::clone(buffer),
                lease.as_ref().map(Arc::clone),
            ))),
        }
    }

    /// The buffer as a surface of its own, for a holder outside the scene.
    fn surface(&self) -> Result<Surface, String> {
        match &self.buffer {
            AttachedBuffer::Shm(buffer) => copy_new(buffer),
            AttachedBuffer::Dmabuf { buffer, lease, .. } => Ok(Surface::dmabuf(
                Arc::clone(buffer),
                lease.as_ref().map(Arc::clone),
            )),
        }
    }

    /// Whether the client is owed the buffer back as soon as the step
    /// applies, which is true of everything but a leased dmabuf.
    fn returned_on_apply(&self) -> bool {
        !matches!(self.buffer, AttachedBuffer::Dmabuf { lease: Some(_), .. })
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
}

/// What one surface's commit does to the scene, by role. Input regions in
/// the `Option<Option<_>>` form are present only when the commit changed
/// them; the plain `Option` form is the surface's whole current region.
pub(crate) enum SurfaceAction {
    /// Nothing reaches the scene; the step carries frame callbacks alone.
    Nothing,
    /// A role-less or retired surface's contents taken away.
    InactiveDetach,
    /// A role-less or retired surface's contents, charged to the scene's
    /// inactive reservation and kept by the client.
    InactiveBuffer {
        attached: Attached,
        charge: BufferCharge,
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
    /// A role-less surface's copied contents, which the client keeps.
    Inactive {
        surface: u32,
        contents: crate::buffer::Surface,
    },
    /// Frame callbacks of an applied step, for the runtime to pace.
    Callbacks(&'a mut Vec<u32>),
}

pub(crate) type EffectSink<'s> = dyn FnMut(CommitEffect<'_>) -> Result<(), String> + 's;

/// Apply `client`'s transaction, draining `steps` so the caller keeps their
/// storage, and hand each effect to `sink` as it arises. An error is a
/// failed copy, a scene refusal or an effect the client could not take,
/// each of which ends the client. Every step is drained, applied or not.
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
            give_back(attached, sink)?;
        }
        return sink(CommitEffect::Callbacks(&mut step.callbacks));
    }
    match step.action {
        SurfaceAction::Nothing => {}
        SurfaceAction::InactiveDetach => runtime.detach_inactive_surface(key),
        SurfaceAction::InactiveBuffer { attached, charge } => {
            let contents = attached.surface()?;
            runtime.replace_inactive_surface(key, charge)?;
            sink(CommitEffect::Inactive {
                surface: key.object,
                contents,
            })?;
            give_back(&attached, sink)?;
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
                    let image = copy_new(buffer)?;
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
            give_back(&attached, sink)?;
        }
        SurfaceAction::SubsurfaceDetach => runtime.detach_subsurface(key)?,
        SurfaceAction::SubsurfaceBuffer {
            attached,
            damage,
            input_region,
        } => {
            let contents = attached.contents(&damage, runtime, key)?;
            runtime.commit_subsurface_contents(key, Some(contents), Some(input_region))?;
            give_back(&attached, sink)?;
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
                give_back(&attached, sink)?;
            }
        }
        SurfaceAction::PopupBuffer {
            attached,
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
            give_back(&attached, sink)?;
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
            attached,
            damage,
            input_region,
            geometry,
        } => {
            let contents = attached.contents(&damage, runtime, key)?;
            runtime.apply_contents(key, Some(contents), Some(input_region), geometry)?;
            give_back(&attached, sink)?;
        }
        SurfaceAction::TileState {
            input_region,
            geometry,
        } => runtime.apply_commit(key, None, input_region, geometry)?,
    }
    sink(CommitEffect::Callbacks(&mut step.callbacks))
}

/// The buffer back, now, unless a lease gives it back later.
fn give_back(attached: &Attached, sink: &mut EffectSink<'_>) -> Result<(), String> {
    if !attached.returned_on_apply() {
        return Ok(());
    }
    sink(CommitEffect::GiveBack {
        object: attached.object,
        serial: attached.serial(),
    })
}

impl SurfaceAction {
    /// The buffer the step would read and give back, if it holds one.
    fn attached(&self) -> Option<&Attached> {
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
