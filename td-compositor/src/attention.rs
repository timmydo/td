use crate::authority::consent::Request;
use crate::authority::{HostnameIntake, Queue};
use crate::ui;

#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub(crate) enum Notice {
    /// The menu, its `H` row as root's last `9f` answer gave it when the
    /// screen opened.
    Menu(HostnameIntake),
    Pending,
    PowerConfirm(crate::authority::consent::Power),
    PowerAccepted(crate::authority::consent::Power),
    PowerFailed,
    SleepConfirm,
    Resumed,
    Unlocked,
    Stored,
    NoWrite,
    NoInstall,
    /// Root's `99 01`: the queued update cannot read the login record
    /// (td-authd/DESIGN.md, amendment 8).
    UpdateRefused,
    Installed,
    /// Root's success for `deploy-rollback`.
    RolledBack,
    /// Root's `9d 01`: the principal table refuses the elevation or cannot
    /// be read (td-authd/DESIGN.md, "Elevation operations").
    ElevationRefused,
    /// Root's `9d 02`: the boot selectors cannot be read or name one
    /// deployment, so there is no previous system to roll back to.
    NoPrevious,
    /// Root's `9e 00`: no settings change waits, or the slot is busy.
    NoHostname,
    /// Root's success for `set-hostname`.
    HostnameSaved,
    TimeSaved,
    VolumeSaved,
    ProcessesSignalled,
    AdminKeySaved,
    /// Root's success for tag 46: the admin service started the job.
    AdminUpdateSubmitted,
    /// Root's success for tag 48: the write has begun, and its command
    /// tells the end.
    WriteApproved,
    /// Root's `ae 04`: the menu's `U` started trusted main's update.
    UpdateStarted,
    /// Root's `ae 03`, or no end in time: `td-admin submit` failed, could
    /// not start or timed out, which proves nothing about the service.
    UpdateNotSubmitted,
    /// A letter the menu does not bind: the lifetime ends unchosen, so a
    /// burst of typed letters reaches no later one.
    NoChoice,
    PublisherSaved,
    /// A committed device-bound disk installation, before its recovery key:
    /// the screen then closes by itself (secret_client).
    Returning,
    Enrolled,
    Unenrolled,
    Unavailable,
    Failed,
    Busy,
    /// The credential store's screen `V` opens.
    CredentialStore,
    /// The key-management screen `K` opens.
    LoginKeys,
    /// The storage screen `S` opens (DESIGN.md, "Storage operations").
    DiskEncryption,
    /// The upgrade's shape screen `P` opens, and the chosen shape's count
    /// screen.
    Protect,
    NewKeys(crate::authority::consent::UpgradeShape),
    /// A protector addition's role screen `A` opens.
    AddRole,
    /// A protected machine's authorization choice for a login-key
    /// operation (DESIGN.md, "Storage operations"): the disk proofs, and
    /// for an addition or removal an enrolled key.
    Authorize {
        enrolled: bool,
    },
    /// Removal digits: the enrolled key count and the chosen positions as
    /// bits, position 1 lowest.
    Removing {
        keys: u8,
        chosen: u8,
    },
    /// A login selection (`K`'s keys, `D`, `L`) with no login state from
    /// root's `1a` answer: the direct profile, which has no authority.
    StateUnknown,
    /// Root refused a storage operation as this build's (`a0 00`).
    NotAvailable,
    /// A login-key operation's end (td-login/TOKEN-LOGIN.md, "Failure
    /// texts").
    Login(&'static [&'static str]),
    /// A write whose outcome is uncertain, then its kind's rows.
    Uncertain(&'static [&'static str]),
    /// Root restarts the machine after a failed revocation, so no
    /// selection is sent (td-authd/DESIGN.md, amendment 7).
    Restarting,
}

impl Default for Notice {
    fn default() -> Self {
        Self::Menu(HostnameIntake::default())
    }
}

/// The PIN field beneath a presented PIN step's prompt, or the touch
/// request that follows it: a count of bytes typed, never a byte.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub(crate) enum Field {
    Pin(u8),
    Touch,
}

/// The field's rows (td-login/TOKEN-LOGIN.md, "PIN entry, presence and
/// retries").
const PIN_PROMPT: &str = "ENTER THE PIN FOR THIS KEY";
const TOUCH_PROMPT: &str = "TOUCH YOUR KEY";
/// The recovery-key profile's rows (td-compositor/DESIGN.md, "Storage
/// operations").
const RECOVERY_PROMPT: &str = "TYPE THE DISK RECOVERY KEY";
const CHECKING_PROMPT: &str = "CHECKING THE RECOVERY KEY";
/// A removal's choose step's (DESIGN.md, "Protector management").
const CHOOSE_PROMPT: &str = "TYPE A NUMBER FROM THE LIST";
const CHOSEN_PROMPT: &str = "KEY CHOSEN";
/// The most masks the field shows: FIDO's longest PIN.
const MASKS: usize = 63;
/// The recovery-key profile's masks: its 48 digits, in groups of six one
/// mask advance apart.
const RECOVERY_MASKS: usize = 48;
const RECOVERY_GROUP: usize = 6;
/// A mask's side and advance in the prompt's font pixels, so that every
/// mask fits one row inside the narrowest prompt's margins.
const MASK_SIDE: usize = 3;
const MASK_ADVANCE: usize = 4;

/// A store operation's or installation review's ceiling, in seconds; a
/// login operation's is its own (td-authd's `login_ceiling`).
const OPERATION_SECONDS: u64 = 120;
/// A prompt whose rows this output cannot hold whole: refused, not clipped.
pub(crate) const PROMPT_TOO_TALL: &str = "output cannot hold every trusted prompt argument";
/// A PIN step's prompt whose band cannot hold its field whole: refused.
pub(crate) const FIELD_TOO_TALL: &str = "output cannot hold the PIN field beneath this prompt";

/// Rasterize once, retaining the exact immutable description beside its pixels.
#[derive(Debug)]
pub(crate) struct Prepared {
    request: Request,
    pixels: Vec<u8>,
    geometry: (usize, usize, usize),
    /// The prompt's scale and the foot of its last row: the field goes in
    /// the band below, which the prompt leaves free.
    scale: usize,
    foot: usize,
    /// A PIN step's field rows, rasterized with the prompt's font.
    field_rows: Option<FieldRows>,
}

/// Each field row's ink as offsets from the row's origin, and the rows'
/// height.
#[derive(Debug)]
struct FieldRows {
    height: usize,
    pin: Vec<(usize, usize)>,
    touch: Vec<(usize, usize)>,
    /// The recovery-key profile: its rows, and its masks grouped.
    recovery: bool,
}

impl Prepared {
    #[cfg(test)]
    pub fn new(
        request: Request,
        width: usize,
        height: usize,
        stride: usize,
    ) -> Result<Self, String> {
        Self::with_time(
            &crate::allocation::Alloc::UNLIMITED,
            request,
            width,
            height,
            stride,
            None,
        )
    }

    /// At the doubled scale where the output allows it. A disk proof's
    /// prompt (td-authd amendment 10) that cannot hold its rows and field
    /// there falls back to the single scale, and only then; any other
    /// prompt is refused as too tall.
    pub fn with_time(
        admission: &crate::allocation::Alloc,
        request: Request,
        width: usize,
        height: usize,
        stride: usize,
        remaining: Option<u64>,
    ) -> Result<Self, String> {
        let doubled = width >= 800 && height >= 600;
        // A disk proof's, an upgrade's and protector management's prompts
        // fall back to the single scale where the doubled cannot hold them.
        let fallback = request.login_proof().is_some()
            || request.upgrade_step().is_some()
            || request.protector_step().is_some();
        let scales: &[usize] = match (doubled, fallback) {
            (true, true) => &[2, 1],
            (true, false) => &[2],
            (false, _) => &[1],
        };
        Self::at_scale(admission, request, width, height, stride, remaining, scales)
    }

    fn at_scale(
        admission: &crate::allocation::Alloc,
        request: Request,
        width: usize,
        height: usize,
        stride: usize,
        remaining: Option<u64>,
        scales: &[usize],
    ) -> Result<Self, String> {
        let length = stride
            .checked_mul(height)
            .ok_or("prompt output size overflow")?;
        if width < 320
            || height < 200
            || stride < width.saturating_mul(4)
            || length > crate::framebuffer::MAX_FRAMEBUFFER_BYTES
        {
            return Err("output cannot hold a complete trusted prompt".into());
        }
        let font = crate::font::pinned()?;
        let ceiling = request.ceiling().map_or(OPERATION_SECONDS, |c| c.as_secs());
        let mut time_storage = [0; 64];
        let time = if let Some(seconds) = remaining {
            if !(1..=ceiling).contains(&seconds) {
                return Err("invalid trusted operation time budget".into());
            }
            let unit = if seconds == 1 { "SECOND" } else { "SECONDS" };
            Some(
                crate::allocation::format_into(
                    &mut time_storage,
                    format_args!("TIME LEFT WHEN SHOWN: {seconds} {unit}"),
                )
                .map_err(|_| "time row exceeds its bound")?,
            )
        } else {
            None
        };
        let legacy = std::cell::OnceCell::new();
        let visit = |columns: usize, emit: &mut dyn FnMut(usize, &str)| -> Result<(), String> {
            let mut line = |text: &str| -> Result<(), String> {
                if !text.is_ascii() || !text.chars().all(|c| font.covers(c)) {
                    return Err("trusted prompt contains an unsupported glyph".into());
                }
                let mut rest = text;
                let mut indent = 0;
                while !rest.is_empty() {
                    let count = (columns - indent).min(rest.len());
                    let (chunk, tail) = rest
                        .split_at_checked(count)
                        .ok_or("invalid trusted prompt text")?;
                    emit(indent, chunk);
                    rest = tail;
                    indent = 2;
                }
                Ok(())
            };
            if !request.bounded_rows(|args| {
                let mut storage = [0; 256];
                line(
                    crate::allocation::format_into(&mut storage, args)
                        .map_err(|_| "trusted prompt row exceeds its bound")?,
                )
            })? {
                for text in legacy.get_or_init(|| request.lines()) {
                    line(text)?;
                }
            }
            if let Some(time) = time {
                line(time)?;
            }
            Ok(())
        };
        let mut chosen = None;
        let mut refusal = PROMPT_TOO_TALL;
        for &scale in scales {
            let cell_width = font
                .width()
                .checked_mul(scale)
                .ok_or("prompt cell overflow")?;
            let cell_height = font
                .height()
                .checked_mul(scale)
                .ok_or("prompt cell overflow")?;
            let Some(columns) = width
                .saturating_sub(48)
                .checked_div(cell_width)
                .filter(|n| *n >= 24)
            else {
                refusal = "output cannot hold a complete trusted prompt";
                continue;
            };
            let mut rows = 0usize;
            visit(columns, &mut |_, _| rows += 1)?;
            let row_height = cell_height
                .checked_add(4 * scale)
                .ok_or("prompt row overflow")?;
            let text_height = rows
                .checked_mul(row_height)
                .and_then(|h| h.checked_sub(4 * scale))
                .ok_or("prompt height overflow")?;
            if text_height > height.saturating_sub(48) {
                refusal = PROMPT_TOO_TALL;
                continue;
            }
            let top = (height - text_height) / 2;
            let foot = top + text_height;
            if request.asks_pin()
                && field_positions(width, height, foot, scale, cell_height).is_none()
            {
                refusal = FIELD_TOO_TALL;
                continue;
            }
            chosen = Some((
                scale,
                cell_width,
                cell_height,
                columns,
                row_height,
                top,
                foot,
            ));
            break;
        }
        let (scale, cell_width, cell_height, columns, row_height, top, foot) =
            chosen.ok_or(refusal)?;
        let mut pixels =
            crate::allocation::filled_vec(admission, length, 0u8).map_err(|_| String::new())?;
        ui::fill(
            &mut pixels,
            width,
            height,
            stride,
            (0, 0, width, height),
            [0x28, 0x20, 0x18, 0],
        );
        let mut row = 0;
        visit(columns, &mut |indent, text| {
            for (column, character) in text.chars().enumerate() {
                let glyph = font.index(character);
                for y in 0..font.height() {
                    for x in 0..font.width() {
                        if font.pixel(glyph, x, y) {
                            ui::fill(
                                &mut pixels,
                                width,
                                height,
                                stride,
                                (
                                    24 + (column + indent) * cell_width + x * scale,
                                    top + row * row_height + y * scale,
                                    scale,
                                    scale,
                                ),
                                [0xff, 0xff, 0xff, 0],
                            );
                        }
                    }
                }
            }
            row += 1;
        })?;
        let field_rows = if request.asks_pin() {
            let recovery = request.asks_recovery_key();
            let choose =
                request.protector_step() == Some(crate::authority::consent::LoginStep::Choose);
            let (pin, touch) = if recovery {
                (RECOVERY_PROMPT, CHECKING_PROMPT)
            } else if choose {
                (CHOOSE_PROMPT, CHOSEN_PROMPT)
            } else {
                (PIN_PROMPT, TOUCH_PROMPT)
            };
            Some(FieldRows {
                height: cell_height,
                pin: ink(admission, &font, pin, scale)?,
                touch: ink(admission, &font, touch, scale)?,
                recovery,
            })
        } else {
            None
        };
        Ok(Self {
            request,
            pixels,
            geometry: (width, height, stride),
            scale,
            foot,
            field_rows,
        })
    }

    pub fn request(&self) -> &Request {
        &self.request
    }

    pub fn paint(&self, frame: &mut [u8], width: usize, height: usize, stride: usize) -> bool {
        if self.geometry != (width, height, stride) || frame.len() != self.pixels.len() {
            return false;
        }
        frame.copy_from_slice(&self.pixels);
        true
    }

    /// Where the field goes: a row gap below the prompt's last row, its
    /// text row's top and its masks row's, with a row gap's margin below.
    /// None for a step that asks no PIN, or where the band the prompt
    /// leaves free cannot hold the field whole with all 63 masks: the
    /// prompt is never moved, shrunk or overdrawn to make room.
    fn field_layout(&self) -> Option<(&FieldRows, usize, usize)> {
        let rows = self.field_rows.as_ref()?;
        let (width, height, _) = self.geometry;
        let (text, masks) = field_positions(width, height, self.foot, self.scale, rows.height)?;
        Some((rows, text, masks))
    }

    /// Whether the band beneath this prompt holds the PIN field.
    pub fn holds_field(&self) -> bool {
        self.field_layout().is_some()
    }

    /// The prompt exactly as presented, with `field` beneath it: the PIN
    /// field's row and one square mask per byte typed, or the touch
    /// request.
    pub fn paint_field(
        &self,
        frame: &mut [u8],
        width: usize,
        height: usize,
        stride: usize,
        field: Field,
    ) -> bool {
        let Some((rows, text, masks)) = self.field_layout() else {
            return false;
        };
        let (ink, count) = match field {
            Field::Pin(count) => (&rows.pin, usize::from(count)),
            Field::Touch => (&rows.touch, 0),
        };
        let most = if rows.recovery { RECOVERY_MASKS } else { MASKS };
        if count > most || !self.paint(frame, width, height, stride) {
            return false;
        }
        let white = [0xff, 0xff, 0xff, 0];
        for (x, y) in ink {
            ui::fill(
                frame,
                width,
                height,
                stride,
                (24 + x, text + y, self.scale, self.scale),
                white,
            );
        }
        let side = MASK_SIDE * self.scale;
        for column in 0..count {
            // A recovery key's masks skip one advance after each group.
            let slot = if rows.recovery {
                column + column / RECOVERY_GROUP
            } else {
                column
            };
            ui::fill(
                frame,
                width,
                height,
                stride,
                (24 + slot * MASK_ADVANCE * self.scale, masks, side, side),
                white,
            );
        }
        true
    }
}

fn field_positions(
    width: usize,
    height: usize,
    foot: usize,
    scale: usize,
    cell_height: usize,
) -> Option<(usize, usize)> {
    let gap = 4 * scale;
    let text = foot.checked_add(gap)?;
    let masks = text.checked_add(cell_height)?.checked_add(gap)?;
    let bottom = masks.checked_add(MASK_SIDE * scale)?.checked_add(gap)?;
    let row = MASKS.checked_mul(MASK_ADVANCE * scale)?.checked_add(48)?;
    (bottom <= height && row <= width).then_some((text, masks))
}

/// `text`'s ink in the prompt's font at `scale`: each set font pixel's
/// offset from the row's origin.
fn ink(
    admission: &crate::allocation::Alloc,
    font: &crate::font::Font,
    text: &str,
    scale: usize,
) -> Result<Vec<(usize, usize)>, String> {
    if !text.chars().all(|c| font.covers(c)) {
        return Err("PIN field contains an unsupported glyph".into());
    }
    let pixels = || {
        text.chars().enumerate().flat_map(|(column, c)| {
            let glyph = font.index(c);
            (0..font.height()).flat_map(move |y| {
                (0..font.width()).filter_map(move |x| {
                    font.pixel(glyph, x, y)
                        .then_some(((column * font.width() + x) * scale, y * scale))
                })
            })
        })
    };
    let mut ink = crate::allocation::with_capacity_in(admission, pixels().count())
        .map_err(|_| String::new())?;
    for pixel in pixels() {
        crate::allocation::push_in(admission, &mut ink, pixel).map_err(|_| String::new())?;
    }
    Ok(ink)
}

/// `9a`'s `02` and `03` (td-authd/DESIGN.md, amendment 7), on the lock
/// surface and the attention screen.
pub(crate) const RESTARTING_NOTICE: &str = "A CONSOLE SESSION COULD NOT BE CLOSED: RESTARTING";
pub(crate) const HELD_NOTICE: &str = "SESSION REVOCATION FAILED AFTER A RESTART";

/// What a committed device-bound disk installation shows before attention
/// closes by itself: its recovery key is shown, and said kept, in td-setup.
pub(crate) const RETURNING_NOTICE: &str = "INSTALLING - RETURNING TO SETUP FOR THE RECOVERY KEY";

/// Display-only pixels: ordinary scene rendering never calls this painter.
/// A lifetime that left the lock surface keeps its success notice while
/// held input drains: that drain cancels nothing. Nor does the close after
/// a committed device-bound installation's returning notice. `revocation`
/// is a failed revocation's notice, drawn below the padded rows, so the
/// menu's keep their places, unless the notice already says it.
#[allow(clippy::too_many_arguments)]
pub(crate) fn paint(
    frame: &mut [u8],
    width: usize,
    height: usize,
    stride: usize,
    draining: bool,
    unlocked: bool,
    notice: Notice,
    revocation: Option<&str>,
) {
    let bounds = (0, 0, width, height);
    ui::fill(frame, width, height, stride, bounds, [0x28, 0x20, 0x18, 0]);
    let (scale, columns) = layout(width, height);
    let mut rows = vec![String::from("TD SECURE ATTENTION")];
    if draining && !unlocked && notice != Notice::Returning {
        rows.push("CANCELLING REQUEST".into());
    } else {
        rows.extend(notice_rows(notice));
    }
    // The menu's rows keep their places, and the last row stays below them.
    if rows.len() < MENU_ROWS {
        rows.resize(MENU_ROWS, String::new());
    }
    if let Some(text) = revocation.filter(|text| !rows.iter().any(|row| row == text)) {
        rows.push(text.into());
    }
    rows.push(
        if draining {
            "RELEASE KEYS AND BUTTONS"
        } else {
            "ESC TO RETURN"
        }
        .into(),
    );
    draw_rows(frame, width, height, stride, scale, columns, &rows);
}

/// The lock surface's state row for an enrolled account.
const UNLOCK_ROWS: &[&str] = &["PRESS CTRL+ALT+ESC TO UNLOCK"];

/// The lock surface's rows for root's `1a` answer (td-login/TOKEN-LOGIN.md,
/// "Session lock"): its hostname, unless empty, and username, uppercase,
/// then `LOCKED`, the state's rows and a failed revocation's notice. With
/// no answer, `LOCKED` alone.
pub(crate) fn lock_rows(answer: Option<&crate::authority::Answer>) -> Vec<String> {
    use crate::authority::LoginState;
    use crate::secret_client::login_failure;
    let Some(answer) = answer else {
        return vec!["LOCKED".into()];
    };
    let state = match answer.state() {
        LoginState::Enrolled(_) => Some(UNLOCK_ROWS),
        LoginState::Unavailable(cause) => crate::secret_client::unavailable_rows(*cause),
        LoginState::Unenrolled => login_failure(0x09, 0),
    };
    let hostname = Some(answer.hostname()).filter(|name| !name.is_empty());
    hostname
        .into_iter()
        .chain([answer.username(), "LOCKED"])
        .map(str::to_ascii_uppercase)
        .chain(
            state
                .unwrap_or_default()
                .iter()
                .map(|row| String::from(*row)),
        )
        .chain(answer.revocation().notice().map(String::from))
        .collect()
}

/// The lock surface, over the whole output: display-only pixels, as the
/// attention screen's are, in its chrome rows and place. A row wider than
/// the output's columns, as a long hostname is, wraps.
pub(crate) fn paint_lock(
    frame: &mut [u8],
    width: usize,
    height: usize,
    stride: usize,
    rows: &[String],
) {
    ui::fill(
        frame,
        width,
        height,
        stride,
        (0, 0, width, height),
        [0x28, 0x20, 0x18, 0],
    );
    let (scale, columns) = layout(width, height);
    draw_rows(frame, width, height, stride, scale, columns, rows);
}

/// `rows`, each wrapped to `columns`, from the menu's place down.
fn draw_rows(
    frame: &mut [u8],
    width: usize,
    height: usize,
    stride: usize,
    scale: usize,
    columns: usize,
    rows: &[String],
) {
    let bounds = (0, 0, width, height);
    let rows: Vec<String> = rows.iter().flat_map(|row| wrap(row, columns)).collect();
    let glyph = ui::GLYPH_HEIGHT * scale;
    let pitch = 18 * scale;
    // Rows that cannot all fit at the usual pitch close up rather than run
    // off the output: the menu with a failed revocation's notice on the
    // smallest output is the one screen that needs it.
    let gaps = rows.len().saturating_sub(1);
    let pitch = if gaps > 0 && gaps.saturating_mul(pitch).saturating_add(glyph) > height {
        (height.saturating_sub(glyph) / gaps).max(glyph.saturating_add(scale))
    } else {
        pitch
    };
    let block = rows
        .len()
        .saturating_sub(1)
        .saturating_mul(pitch)
        .saturating_add(glyph);
    let top = rows_top(height, block);
    for (index, text) in rows.iter().enumerate() {
        ui::draw_text_clipped(
            frame,
            width,
            height,
            stride,
            24,
            top.saturating_add(index.saturating_mul(pitch)),
            scale,
            text,
            [0xff, 0xff, 0xff, 0],
            bounds,
        );
    }
}

/// Every screen's rows are padded to the title and six more, and its last
/// row is drawn below them: at 528 on 1280x800, where the menu's is when
/// only its fixed rows show. Each conditional row the menu draws moves
/// its last row one lower (td-compositor/DESIGN.md, "The menu's rows").
const MENU_ROWS: usize = 7;

/// The first row's top for rows `block` pixels tall, the last row's foot
/// included: the menu's long-standing place, where the boot oracles read
/// its rows, wherever the whole block fits below it; on an output too short
/// for that, the least shift up that makes it fit with the output's last
/// line clear, so a foot on that line can only be a clipped row's.
fn rows_top(height: usize, block: usize) -> usize {
    let top = height.saturating_sub(248) / 2;
    top.min(height.saturating_sub(block).saturating_sub(1))
}

/// The chrome font's scale on an output, the prompt's rule, and the columns
/// a row has from 24 pixels in with as much to spare on the right.
pub(crate) fn layout(width: usize, height: usize) -> (usize, usize) {
    let scale = if width >= 800 && height >= 600 { 2 } else { 1 };
    (
        scale,
        width.saturating_sub(48) / (ui::GLYPH_ADVANCE * scale),
    )
}

/// A row too wide for `columns` as several, broken at a space where one
/// falls within the row; a row that fits is kept exactly as it is.
fn wrap(text: &str, columns: usize) -> Vec<String> {
    let columns = columns.max(1);
    let mut rows = Vec::new();
    let mut rest = text;
    while rest.len() > columns {
        let cut = rest
            .get(..=columns)
            .and_then(|head| head.rfind(' '))
            .filter(|cut| *cut > 0)
            .unwrap_or(columns);
        let (Some(head), Some(tail)) = (rest.get(..cut), rest.get(cut..)) else {
            break;
        };
        rows.push(head.trim_end().to_string());
        rest = tail.trim_start();
    }
    if !rest.is_empty() || rows.is_empty() {
        rows.push(rest.to_string());
    }
    rows
}

/// The menu's `H` row (td-compositor/DESIGN.md, "Elevation consent"):
/// whether a settings change waits and, when there are any, the intake's
/// consecutive unapproved requests; or that the intake refuses every
/// request while root cannot read or write its backoff.
fn hostname_row(intake: HostnameIntake) -> String {
    let state = match intake.queue() {
        Queue::Refusing => return "H: REFUSED - SETTINGS BACKOFF UNUSABLE".into(),
        Queue::Waiting => "H: REVIEW SETTINGS",
        Queue::Empty => "H: NO SETTINGS WAITING",
    };
    match intake.denied() {
        0 => state.into(),
        denied => format!("{state} - {denied} DENIED"),
    }
}

/// The menu's rows from `V` to `B`, in their order, each conditional one
/// only where root's last answers say it applies (td-compositor/DESIGN.md,
/// "The menu's rows"). Only the drawing follows them: a hidden row's key
/// still asks root, which says when nothing waits, so an answer a turn
/// behind never refuses a request that just arrived.
fn menu_rows(intake: HostnameIntake) -> impl Iterator<Item = &'static str> {
    [
        Some("V: CREDENTIAL STORE"),
        intake
            .write()
            .then_some("W: REVIEW PENDING CREDENTIAL WRITE"),
        intake
            .install()
            .then_some("I: REVIEW PENDING SYSTEM INSTALLATION"),
        Some("K: LOGIN KEYS"),
        Some("L: LOCK SCREEN  D: DISPLAY OFF"),
        intake
            .previous()
            .then_some("B: ROLL BACK TO THE PREVIOUS SYSTEM"),
    ]
    .into_iter()
    .flatten()
}

/// A notice's rows below the title: the menu's only those that apply.
fn notice_rows(notice: Notice) -> Vec<String> {
    let first = match notice {
        Notice::Menu(_) => "U: UPDATE FROM TRUSTED MAIN",
        Notice::Pending => "PREPARING REQUEST",
        Notice::PowerConfirm(crate::authority::consent::Power::Restart) => "RESTART THE COMPUTER?",
        Notice::PowerConfirm(crate::authority::consent::Power::Off) => "POWER OFF THE COMPUTER?",
        Notice::PowerAccepted(crate::authority::consent::Power::Restart) => "RESTART REQUESTED",
        Notice::PowerAccepted(crate::authority::consent::Power::Off) => "POWER OFF REQUESTED",
        Notice::SleepConfirm => "SUSPEND THE COMPUTER?",
        Notice::Resumed => "SUSPEND RETURNED",
        Notice::PowerFailed => "POWER REQUEST FAILED - REOPEN TO TRY AGAIN",
        Notice::NoInstall => "NO INSTALLATION IS READY TO REVIEW",
        Notice::UpdateRefused => "UPDATE CANNOT READ LOGIN KEYS",
        Notice::Installed => "SYSTEM INSTALLED - RESTART TO BOOT IT",
        Notice::RolledBack => "ROLLED BACK - RESTART TO BOOT IT",
        Notice::ElevationRefused => "REFUSED BY THE ELEVATION TABLE",
        Notice::NoPrevious => "NO PREVIOUS SYSTEM TO ROLL BACK TO",
        Notice::NoHostname => "NO SETTINGS CHANGE IS READY",
        Notice::HostnameSaved => "HOSTNAME SAVED",
        Notice::TimeSaved => "TIME SETTINGS SAVED",
        Notice::ProcessesSignalled => "PROCESS SIGNAL RESULTS SENT",
        Notice::VolumeSaved => "VOLUME CHANGE APPLIED",
        Notice::AdminKeySaved => "REMOTE ADMIN KEY ENROLLED",
        Notice::AdminUpdateSubmitted => "UPDATE JOB SUBMITTED",
        Notice::WriteApproved => "DISK WRITE APPROVED",
        Notice::UpdateStarted => "UPDATE FROM MAIN STARTED",
        Notice::UpdateNotSubmitted => "UPDATE NOT SUBMITTED",
        Notice::NoChoice => "NOT A MENU CHOICE - REOPEN TO TRY AGAIN",
        Notice::PublisherSaved => "UPDATE PUBLISHER TRUST REPLACED",
        Notice::Returning => RETURNING_NOTICE,
        Notice::Stored => "CREDENTIAL STORED",
        Notice::NoWrite => "NO READY CREDENTIAL WRITE - RUN TD-SECRET SET FIRST",
        Notice::Unlocked => "SECRETS UNLOCKED",
        Notice::Enrolled => "STORE ENROLLED - REOPEN AND PRESS V THEN U",
        Notice::Unenrolled => "STORE NOT ENROLLED - REOPEN TO TRY AGAIN",
        Notice::Unavailable => "STORE STATE UNAVAILABLE",
        Notice::Failed => "REQUEST FAILED",
        Notice::Busy => "PREVIOUS REQUEST IS STILL FINISHING",
        Notice::CredentialStore => "CREDENTIAL STORE",
        Notice::LoginKeys => "LOGIN KEYS",
        Notice::StateUnknown => "LOGIN KEY STATE NOT KNOWN",
        Notice::DiskEncryption => "DISK ENCRYPTION",
        Notice::Protect => "PROTECT THE DISK WITH:",
        Notice::NewKeys(crate::authority::consent::UpgradeShape::Tpm) => {
            "NEW RECOVERY SECURITY KEYS:"
        }
        Notice::NewKeys(crate::authority::consent::UpgradeShape::Fido2) => {
            "NEW PRIMARY SECURITY KEYS:"
        }
        Notice::AddRole => "ADD A DISK SECURITY KEY AS:",
        Notice::Authorize { .. } => "AUTHORIZE WITH:",
        Notice::NotAvailable => "NOT AVAILABLE IN THIS BUILD",
        Notice::Uncertain(_) => "RESULT UNCERTAIN",
        Notice::Restarting => RESTARTING_NOTICE,
        Notice::Login(rows) => return rows.iter().map(|row| String::from(*row)).collect(),
        Notice::Removing { keys, chosen } => {
            let named: Vec<String> = (1..=keys)
                .filter(|position| {
                    1u8.checked_shl(u32::from(position.saturating_sub(1)))
                        .is_some_and(|bit| chosen & bit != 0)
                })
                .map(|position| position.to_string())
                .collect();
            return vec![
                format!("REMOVE: PRESS 1 TO {keys} THEN ENTER"),
                if named.is_empty() {
                    "SELECTED: NONE".into()
                } else {
                    format!("SELECTED: {}", named.join(" "))
                },
            ];
        }
    };
    let rest: &[&str] = match notice {
        Notice::SleepConfirm => &["ENTER TO CONFIRM", "ENROLLED SESSIONS LOCK BEFORE SLEEP"],
        Notice::PowerConfirm(_) => &["ENTER TO CONFIRM", "UNSAVED WORK MAY BE LOST"],
        Notice::CredentialStore => &[
            "U: UNLOCK  T: RECOVERY TOKEN",
            "E: ENROLL TWO TOKENS - HAVE BOTH READY",
            "X: ENROLL WITHOUT RECOVERY - LOSS IS FINAL",
        ],
        Notice::LoginKeys => &[
            "1: ENROLL ONE KEY",
            "2: ENROLL TWO KEYS",
            "A: ADD A KEY",
            "D: REMOVE KEYS",
        ],
        // One row per storage operation, in operation-byte order.
        Notice::DiskEncryption => &[
            "U: UPDATE THE BOOT SELECTOR",
            "P: PROTECT THE DISK",
            "C: CANCEL PROTECTING THE DISK",
            "A: ADD A DISK SECURITY KEY",
            "R: REMOVE A DISK SECURITY KEY",
            "X: REMOVE THE RECOVERY KEY",
            "N: CHANGE THE DISK PIN",
            "T: CLEAR THE TPM",
            "E: RE-ENROLL A NEW TPM",
        ],
        Notice::AddRole => &[
            "P: A PRIMARY KEY THAT UNLOCKS",
            "AND LOGS IN AT BOOT",
            "R: A RECOVERY KEY THAT ONLY",
            "UNLOCKS THE DISK",
            "TPM DISKS TAKE RECOVERY KEYS ONLY",
        ],
        // The trade-offs ENCRYPTION.md's phase 1 has the FIDO2 choice
        // disclose, each under its shape's name.
        Notice::Protect => &[
            "T: TPM AND PIN - THE DEFAULT",
            "K: SECURITY KEYS ONLY",
            "KEYS: AN ALTERED BOOT CAN TAKE",
            "THE DISK FROM ONE KEY USE",
            "TPM: A FIRMWARE GUESS COUNT",
            "CAN ROLL BACK WITH ITS FLASH",
        ],
        Notice::NewKeys(crate::authority::consent::UpgradeShape::Tpm) => &[
            "0: NONE",
            "1: ONE",
            "2: TWO",
            "MORE CAN BE ADDED ONCE PROTECTED",
        ],
        Notice::NewKeys(crate::authority::consent::UpgradeShape::Fido2) => {
            &["1: ONE", "2: TWO", "MORE CAN BE ADDED ONCE PROTECTED"]
        }
        Notice::Authorize { enrolled: true } => &[
            "R: THE DISK RECOVERY KEY",
            "S: A DISK SECURITY KEY",
            "K: AN ENROLLED LOGIN KEY",
        ],
        Notice::Authorize { enrolled: false } => {
            &["R: THE DISK RECOVERY KEY", "S: A DISK SECURITY KEY"]
        }
        Notice::HostnameSaved => &["A RESTART COMPLETES THE CHANGE"],
        Notice::UpdateStarted => &[
            "IT INSTALLS FOR THE NEXT BOOT",
            "TD-ADMIN STATUS FOLLOWS IT",
        ],
        Notice::UpdateNotSubmitted => &["TD-ADMIN STATUS SAYS WHAT RUNS"],
        Notice::Uncertain(rows) => rows,
        _ => &[],
    };
    let menu = match notice {
        Notice::Menu(intake) => Some(intake),
        _ => None,
    };
    let mut rows: Vec<String> = std::iter::once(first)
        .chain(rest.iter().copied())
        .chain(menu.into_iter().flat_map(menu_rows))
        .map(String::from)
        .collect();
    if let Some(intake) = menu {
        if intake.settings() {
            rows.push(hostname_row(intake));
        }
        rows.push("S: DISK ENCRYPTION".into());
        rows.push("R: REBOOT  P: POWER OFF  Z: SLEEP".into());
    }
    rows
}

#[cfg(test)]
mod tests {
    #![allow(clippy::unwrap_used, clippy::indexing_slicing)]
    use super::*;
    static UNLIMITED: crate::allocation::Alloc = crate::allocation::Alloc::UNLIMITED;
    use crate::authority::consent::Operation;

    fn request(name: &str) -> Request {
        Request::new(
            [1; 32],
            1000,
            Operation::Set {
                role: crate::authority::consent::Role::Primary,
                application: "mail".into(),
                name: name.into(),
                application_uid: 65537,
                requester: 1000,
            },
        )
        .unwrap()
    }

    #[test]
    fn signal_prompt_renders_with_one_reservation() {
        let make = || {
            Request::new(
                [3; 32],
                1000,
                Operation::SignalProcesses {
                    requester: 1000,
                    setting: "SIGTERM sandbox demo 82 subtree 3 514".into(),
                },
            )
            .unwrap()
        };
        let chosen = {
            let render = |limit| {
                Prepared::with_time(
                    &crate::allocation::Alloc::new(limit),
                    make(),
                    800,
                    600,
                    3200,
                    Some(90),
                )
            };
            assert!(render(0).unwrap_err().is_empty());
            render(1).unwrap()
        };
        let ordinary = Prepared::with_time(&UNLIMITED, make(), 800, 600, 3200, Some(90)).unwrap();
        assert_eq!(ordinary.pixels, chosen.pixels);
    }

    #[test]
    fn complete_prompt_preserves_identifier_case_and_refuses_clipping() {
        let upper = Prepared::new(request("Main"), 800, 600, 3200).unwrap();
        let lower = Prepared::new(request("main"), 800, 600, 3200).unwrap();
        assert_ne!(upper.pixels, lower.pixels);
        assert_eq!(upper.request(), &request("Main"));
        assert!(Prepared::new(request(&"a".repeat(64)), 320, 200, 1280).is_err());
        assert!(Prepared::new(request("main"), 200, 200, 800).is_err());
        assert!(Prepared::new(request("main"), 800, 600, 1).is_err());
        assert!(Prepared::new(request("main"), 800, usize::MAX, 3200).is_err());
        assert!(Prepared::new(request("main"), 7680, 4320, 7680 * 4).is_ok());
        assert!(Prepared::new(request("main"), 8192, 8193, 8192 * 4).is_err());
        let mut display = vec![0; 800 * 600 * 4];
        assert!(upper.paint(&mut display, 800, 600, 3200));
        assert_eq!(display, upper.pixels);
        let before = display.clone();
        assert!(!upper.paint(&mut display, 799, 600, 3200));
        assert_eq!(display, before);
    }

    /// The widest disk installation summary, every field at its bound and a
    /// time line, is shown whole from 1024x768; smaller outputs that cannot
    /// hold it refuse rather than clip.
    #[test]
    fn the_widest_disk_installation_prompt_fits_a_1024_by_768_output() {
        use crate::authority::consent::{
            Label, Storage, DISK_NAME_BYTES, HOSTNAME_BYTES, USERNAME_BYTES,
        };
        let widest = Request::new(
            [1; 32],
            1000,
            Operation::InstallDisk {
                preserve: false,
                requester: 1000,
                disk: "d".repeat(DISK_NAME_BYTES),
                capacity: u64::MAX,
                model: Some(Label::model(&[0xff; 64])),
                serial: Some(Label::serial(&[0xff; 64])),
                hostname: "h".repeat(HOSTNAME_BYTES),
                username: "u".repeat(USERNAME_BYTES),
                deployment: [0xff; 8],
                storage: Storage::DeviceBound,
            },
        )
        .unwrap();
        assert!(
            Prepared::with_time(&UNLIMITED, widest.clone(), 1024, 768, 4096, Some(120)).is_ok()
        );
        assert_eq!(
            Prepared::with_time(&UNLIMITED, widest, 800, 600, 3200, Some(120))
                .err()
                .unwrap(),
            "output cannot hold every trusted prompt argument"
        );
        let typical = Request::new(
            [1; 32],
            1000,
            Operation::InstallDisk {
                preserve: false,
                requester: 1000,
                disk: "nvme0n1".into(),
                capacity: 512_110_190_592,
                model: Some(Label::model(b"Samsung SSD 980 PRO 1TB")),
                serial: Some(Label::serial(b"S5GXNX0T123456A")),
                hostname: "td-laptop".into(),
                username: "tester".into(),
                deployment: [0xab; 8],
                storage: Storage::Unencrypted,
            },
        )
        .unwrap();
        assert!(Prepared::with_time(&UNLIMITED, typical, 800, 600, 3200, Some(120)).is_ok());
    }

    /// The returning notice is drawn whole at a 1280-wide output, and is
    /// what the screen says while it closes, never a cancellation.
    #[test]
    fn the_returning_notice_is_whole_and_never_says_cancelling() {
        let font = crate::font::pinned().unwrap();
        assert!(RETURNING_NOTICE.chars().all(|c| font.covers(c)));
        assert!(24 + RETURNING_NOTICE.len() * font.width() * 2 <= 1280);
        assert_eq!(
            notice_rows(Notice::Returning),
            vec![String::from(RETURNING_NOTICE)]
        );
        let painted = |draining: bool, notice: Notice| {
            let mut frame = vec![0; 1280 * 800 * 4];
            paint(
                &mut frame,
                1280,
                800,
                1280 * 4,
                draining,
                false,
                notice,
                None,
            );
            frame
        };
        assert_ne!(
            painted(false, Notice::Returning),
            painted(false, Notice::Installed)
        );
        // Every other notice says CANCELLING REQUEST while draining; the
        // returning notice stays.
        assert_eq!(
            painted(true, Notice::Installed),
            painted(true, Notice::default())
        );
        assert_ne!(
            painted(true, Notice::Returning),
            painted(true, Notice::default())
        );
    }

    /// The prompts awaiting approval, rollback with both IDs, a hostname
    /// change with both names at 63 bytes and an update with its full ID,
    /// are shown whole with a time line from 800x600, and 320x200, which
    /// cannot hold their wrapped arguments, refuses rather than clips.
    #[test]
    fn the_widest_elevation_prompts_fit_an_800_by_600_output() {
        use crate::authority::consent::Label;
        let prompts = [
            Operation::ReplacePublisher {
                requester: 65533,
                fingerprint: "a".repeat(64),
            },
            Operation::EnrollAdminKey {
                requester: 65533,
                blob: "AAAAC3NzaC1lZDI1NTE5AAAAIGmTjqOMdHoPzoqbE+wEE5Q4aNmEGC0tgJbQOkxqdgUi".into(),
            },
            Operation::AdminUpdate {
                requester: 65533,
                source: true,
                reboot: false,
            },
            Operation::DeployRollback {
                current: "a".repeat(64),
                previous: "b".repeat(64),
            },
            Operation::SetHostname {
                requester: 65533,
                old: "a".repeat(63),
                new: "b".repeat(63),
            },
            Operation::Install {
                deployment: "c".repeat(64),
                requester: 65533,
            },
            // The longest extra-volume change: a 16-byte name, exec.
            Operation::ManageVolumes {
                requester: 65533,
                setting: "add abcdefghijklmnop 3f1c2a4e-9b7d-4c21-8e55-0d6a7b8c9e10 btrfs exec"
                    .into(),
            },
            // A disk of 16 TiB whose own words are as long as they are shown.
            Operation::WriteMedia {
                requester: 65533,
                id: [0xa5; 16],
                disk: "sdzz".into(),
                sequence: u64::MAX,
                bytes: 16 << 40,
                model: Some(Label::model(&[b'M'; 128])),
                serial: Some(Label::serial(&[0xff; 128])),
                holds: "a".repeat(64),
            },
        ]
        .map(|operation| Request::new([1; 32], 65533, operation).unwrap());
        for request in prompts {
            assert!(
                Prepared::with_time(&UNLIMITED, request.clone(), 800, 600, 3200, Some(120)).is_ok()
            );
            assert_eq!(
                Prepared::with_time(&UNLIMITED, request, 320, 200, 1280, Some(120))
                    .err()
                    .unwrap(),
                "output cannot hold every trusted prompt argument"
            );
        }
    }

    /// The login disclosure prompts (TOKEN-LOGIN.md, "Enrollment, addition and removal"),
    /// each with its whole time line: the tallest, a one-key enrollment's
    /// and a removal of seven of eight keys, are shown whole from 1024x768
    /// and at 640x480, a two-key enrollment's from 800x600; the one-key
    /// enrollment's refuses 800x600 rather than clips.
    #[test]
    fn the_login_disclosure_prompts_fit_a_1024_by_768_output() {
        use crate::authority::consent::{LoginStep, Slot, LOGIN_KEYS};
        let disclosures = || {
            let enroll = |after| Operation::LoginEnroll {
                account: 65533,
                before: 0,
                after,
                key: 1,
                step: LoginStep::Connect,
                proof: None,
            };
            let remove = |removed: u8| Operation::LoginRemove {
                account: 65533,
                before: LOGIN_KEYS,
                after: LOGIN_KEYS - removed,
                removed: (1..=removed)
                    .map(|position| Slot {
                        position,
                        key: [0xff; 4],
                    })
                    .collect(),
                step: LoginStep::Identify,
                proof: None,
            };
            [
                enroll(1),
                enroll(2),
                remove(LOGIN_KEYS - 1),
                remove(LOGIN_KEYS),
            ]
            .map(|operation| Request::new([1; 32], 65533, operation).unwrap())
        };
        let prompt = |request: &Request, width: usize, height: usize| {
            let ceiling = request.login_ceiling().unwrap().as_secs();
            Prepared::with_time(
                &UNLIMITED,
                request.clone(),
                width,
                height,
                width * 4,
                Some(ceiling),
            )
        };
        for request in disclosures() {
            for (width, height) in [(1024, 768), (1366, 768), (1280, 800), (640, 480)] {
                assert!(prompt(&request, width, height).is_ok(), "{width}x{height}");
            }
        }
        let [one, two, ..] = disclosures();
        assert!(prompt(&two, 800, 600).is_ok());
        assert_eq!(
            prompt(&one, 800, 600).err().unwrap(),
            "output cannot hold every trusted prompt argument"
        );
    }

    /// Consent keeps every login row within `PROMPT_COLUMNS`, this renderer's
    /// columns at its narrowest accepted width, so wrapping never splits a
    /// fingerprint. The widest login prompt asks for a PIN, and at 800x600
    /// its field would not fit beneath it, so it is shown, with room for
    /// its field, at 1024x768.
    #[test]
    fn login_rows_fit_the_narrowest_prompt_and_the_tallest_refuse_800_by_600() {
        use crate::authority::consent::{LoginStep, Slot, LOGIN_KEYS, PROMPT_COLUMNS};
        let font = crate::font::pinned().unwrap();
        assert_eq!((320 - 48) / font.width(), PROMPT_COLUMNS);
        let widest = Request::new(
            [1; 32],
            65533,
            Operation::LoginRemove {
                account: 65533,
                before: LOGIN_KEYS,
                after: 0,
                removed: (1..=LOGIN_KEYS)
                    .map(|position| Slot {
                        position,
                        key: [0xff; 4],
                    })
                    .collect(),
                step: LoginStep::Authorize {
                    key: [0xff; 4],
                    retries: 255,
                },
                proof: None,
            },
        )
        .unwrap();
        assert!(Prepared::with_time(&UNLIMITED, widest.clone(), 320, 480, 1280, Some(120)).is_ok());
        assert!(
            Prepared::with_time(&UNLIMITED, widest.clone(), 319, 480, 1276, Some(120)).is_err()
        );
        assert_eq!(
            Prepared::with_time(&UNLIMITED, widest.clone(), 800, 600, 3200, Some(120))
                .err()
                .unwrap(),
            "output cannot hold the PIN field beneath this prompt"
        );
        assert!(
            Prepared::with_time(&UNLIMITED, widest, 1024, 768, 4096, Some(120))
                .unwrap()
                .holds_field()
        );
    }

    /// A login prompt's time budget is its operation's ceiling, up to 240
    /// seconds for two ceremonies; every other prompt's stays 120.
    #[test]
    fn a_prompts_time_budget_is_its_operations_ceiling() {
        use crate::authority::consent::LoginStep;
        let add = Request::new(
            [1; 32],
            1000,
            Operation::LoginAdd {
                account: 1000,
                before: 1,
                after: 2,
                step: LoginStep::Identify,
                proof: None,
            },
        )
        .unwrap();
        let unlock = Request::new(
            [1; 32],
            1000,
            Operation::LoginUnlock {
                account: 1000,
                before: 1,
                after: 1,
                step: LoginStep::Identify,
            },
        )
        .unwrap();
        for (request, ceiling) in [(add, 240), (unlock, 120), (request("main"), 120)] {
            for seconds in [1, ceiling] {
                assert!(Prepared::with_time(
                    &UNLIMITED,
                    request.clone(),
                    800,
                    600,
                    3200,
                    Some(seconds)
                )
                .is_ok());
            }
            for seconds in [0, ceiling + 1] {
                assert_eq!(
                    Prepared::with_time(&UNLIMITED, request.clone(), 800, 600, 3200, Some(seconds))
                        .err()
                        .unwrap(),
                    "invalid trusted operation time budget"
                );
            }
        }
    }

    /// The menu before root's first `af` answer, every row shown but `H`,
    /// which the default answer (nothing waits) hides: on 1280x800 the
    /// title at 276, the selections from 312, 36 apart, `I` at 420, `B` at
    /// 528, `S` at 564, power at 600 and Escape at 636; on 800x600 from
    /// 176; on 320x200 an 18-pixel pitch. A waiting change adds `H` below
    /// `B`, the fullest menu, which keeps those places and closes to a
    /// 17-pixel pitch on 320x200.
    #[test]
    fn the_menu_keeps_its_large_output_rows_and_fits_power_choices() {
        const MENU: &[&str] = &[
            "TD SECURE ATTENTION",
            "U: UPDATE FROM TRUSTED MAIN",
            "V: CREDENTIAL STORE",
            "W: REVIEW PENDING CREDENTIAL WRITE",
            "I: REVIEW PENDING SYSTEM INSTALLATION",
            "K: LOGIN KEYS",
            "L: LOCK SCREEN  D: DISPLAY OFF",
            "B: ROLL BACK TO THE PREVIOUS SYSTEM",
            "S: DISK ENCRYPTION",
            "R: REBOOT  P: POWER OFF  Z: SLEEP",
            "ESC TO RETURN",
        ];
        let mut fullest = MENU.to_vec();
        fullest.insert(8, "H: REVIEW SETTINGS");
        let waiting = Notice::Menu(HostnameIntake::decode(&[0x9f, 1, 0]).unwrap());
        for (notice, rows, width, height, top, scale, pitch) in [
            (Notice::default(), MENU, 1280, 800, 276, 2, 36),
            (Notice::default(), MENU, 800, 600, 176, 2, 36),
            (Notice::default(), MENU, 320, 200, 0, 1, 18),
            (waiting, &fullest[..], 1280, 800, 276, 2, 36),
            (waiting, &fullest[..], 800, 600, 176, 2, 36),
            (waiting, &fullest[..], 320, 200, 0, 1, 17),
        ] {
            let stride = width * 4;
            let mut painted = vec![0; stride * height];
            paint(
                &mut painted,
                width,
                height,
                stride,
                false,
                false,
                notice,
                None,
            );
            let mut expected = vec![0; stride * height];
            let bounds = (0, 0, width, height);
            ui::fill(
                &mut expected,
                width,
                height,
                stride,
                bounds,
                [0x28, 0x20, 0x18, 0],
            );
            for (index, text) in rows.iter().enumerate() {
                ui::draw_text_clipped(
                    &mut expected,
                    width,
                    height,
                    stride,
                    24,
                    top + index * pitch,
                    scale,
                    text,
                    [0xff, 0xff, 0xff, 0],
                    bounds,
                );
            }
            assert!(painted == expected, "{width}x{height} {}", rows.len());
        }
        // The fullest menu's twelve doubled rows, the last row's foot
        // included, are 410 tall and keep their top on 800 and 600 lines;
        // on 200 twelve single rows, 194 tall at their closed-up pitch,
        // start at the top.
        assert_eq!(rows_top(800, 11 * 36 + 14), 276);
        assert_eq!(rows_top(600, 11 * 36 + 14), 176);
        assert_eq!(rows_top(200, 11 * 17 + 7), 0);
    }

    /// `W`, `I` and `B` show as root's `af` flags say, every one before
    /// its first answer; `H` while a change waits, the intake refuses or a
    /// request went unapproved. The rest always show, in one order.
    #[test]
    fn the_menu_draws_only_the_rows_that_apply() {
        let rows = |queue: &[u8], flags: Option<u8>| {
            let intake = HostnameIntake::decode(queue).unwrap();
            let intake = match flags {
                Some(flags) => intake.with_rows(&[0xaf, flags]).unwrap(),
                None => intake,
            };
            notice_rows(Notice::Menu(intake))
        };
        let fixed = [
            "U: UPDATE FROM TRUSTED MAIN",
            "V: CREDENTIAL STORE",
            "K: LOGIN KEYS",
            "L: LOCK SCREEN  D: DISPLAY OFF",
            "S: DISK ENCRYPTION",
            "R: REBOOT  P: POWER OFF  Z: SLEEP",
        ];
        assert_eq!(rows(&[0x9f, 0, 0], Some(0)), fixed);
        assert_eq!(
            rows(&[0x9f, 1, 2], Some(7)),
            [
                "U: UPDATE FROM TRUSTED MAIN",
                "V: CREDENTIAL STORE",
                "W: REVIEW PENDING CREDENTIAL WRITE",
                "I: REVIEW PENDING SYSTEM INSTALLATION",
                "K: LOGIN KEYS",
                "L: LOCK SCREEN  D: DISPLAY OFF",
                "B: ROLL BACK TO THE PREVIOUS SYSTEM",
                "H: REVIEW SETTINGS - 2 DENIED",
                "S: DISK ENCRYPTION",
                "R: REBOOT  P: POWER OFF  Z: SLEEP",
            ]
        );
        for (flags, shown) in [
            (1, "I: REVIEW PENDING SYSTEM INSTALLATION"),
            (2, "W: REVIEW PENDING CREDENTIAL WRITE"),
            (4, "B: ROLL BACK TO THE PREVIOUS SYSTEM"),
        ] {
            let drawn = rows(&[0x9f, 0, 0], Some(flags));
            assert_eq!(drawn.len(), fixed.len() + 1);
            assert!(drawn.iter().any(|row| row == shown), "{shown}");
        }
        for queue in [&[0x9f, 0, 1][..], &[0x9f, 2, 0]] {
            assert!(rows(queue, Some(0))
                .iter()
                .any(|row| row.starts_with("H: ")));
        }
        assert_eq!(rows(&[0x9f, 0, 0], None).len(), fixed.len() + 3);
    }

    /// The `H` row says what root's last `9f` answer said: nothing waits,
    /// a change waits, the count of consecutive unapproved requests when
    /// there are any, or that the intake refuses. Every form fits the
    /// narrowest output whole, 45 columns, in the chrome face.
    #[test]
    fn the_h_row_says_what_waits_and_the_denial_count() {
        let row = |answer: &[u8]| hostname_row(HostnameIntake::decode(answer).unwrap());
        for (answer, text) in [
            (&[0x9f, 0, 0][..], "H: NO SETTINGS WAITING"),
            (&[0x9f, 0, 1][..], "H: NO SETTINGS WAITING - 1 DENIED"),
            (&[0x9f, 0, 255][..], "H: NO SETTINGS WAITING - 255 DENIED"),
            (&[0x9f, 1, 0][..], "H: REVIEW SETTINGS"),
            (&[0x9f, 1, 12][..], "H: REVIEW SETTINGS - 12 DENIED"),
            (&[0x9f, 2, 0][..], "H: REFUSED - SETTINGS BACKOFF UNUSABLE"),
        ] {
            assert_eq!(row(answer), text);
            assert!(text.len() <= layout(320, 200).1, "{text}");
            assert!(text.bytes().all(ui::is_mapped), "{text}");
            // Shown, above `S` and power, unless nothing waits, nothing was
            // denied and the intake works.
            let shown = notice_rows(Notice::Menu(HostnameIntake::decode(answer).unwrap()));
            let h = shown.iter().rev().nth(2).map(String::as_str);
            if answer == [0x9f, 0, 0] {
                assert_eq!(h, Some("B: ROLL BACK TO THE PREVIOUS SYSTEM"));
                assert!(!shown.iter().any(|row| row.starts_with("H:")));
            } else {
                assert_eq!(h, Some(text));
            }
        }
        assert_eq!(
            notice_rows(Notice::HostnameSaved),
            ["HOSTNAME SAVED", "A RESTART COMPLETES THE CHANGE"]
        );
    }

    /// HEAD's painter, before narrow outputs: every row doubled, 36 apart
    /// from `(height - 248) / 2`, padded to seven rows and then the last.
    /// The menu, eight rows since `L` and nine since `B`, has no padding,
    /// so only its last row moves.
    fn unchanged(width: usize, height: usize, draining: bool, notice: Notice) -> Vec<u8> {
        let stride = width * 4;
        let mut frame = vec![0; stride * height];
        let bounds = (0, 0, width, height);
        ui::fill(
            &mut frame,
            width,
            height,
            stride,
            bounds,
            [0x28, 0x20, 0x18, 0],
        );
        let mut rows = vec![String::from("TD SECURE ATTENTION")];
        if draining && notice != Notice::Returning {
            rows.push("CANCELLING REQUEST".into());
        } else {
            rows.extend(notice_rows(notice));
        }
        if rows.len() < 7 {
            rows.resize(7, String::new());
        }
        rows.push(
            if draining {
                "RELEASE KEYS AND BUTTONS"
            } else {
                "ESC TO RETURN"
            }
            .into(),
        );
        let top = (height - 248) / 2;
        for (index, text) in rows.iter().enumerate() {
            ui::draw_text_clipped(
                &mut frame,
                width,
                height,
                stride,
                24,
                top + index * 36,
                2,
                text,
                [0xff, 0xff, 0xff, 0],
                bounds,
            );
        }
        frame
    }

    /// Every screen on every common output, where the old layout fits, is
    /// drawn exactly as at HEAD but for the menu's `L` and the last row
    /// below it, so the boot oracles' rows do not move: at 1280x800 the
    /// title stays at 276, the notice at 312 and `I` at 456, and every
    /// other screen's last row at 528.
    #[test]
    fn rows_do_not_move_where_the_old_layout_fits() {
        for (width, height) in [
            (800, 600),
            (1024, 768),
            (1280, 720),
            (1280, 800),
            (1280, 1024),
            (1366, 768),
            (1440, 900),
            (1600, 900),
            (1920, 1080),
            (1920, 1200),
            (2560, 1440),
        ] {
            for draining in [false, true] {
                for notice in &screens() {
                    // Newer than HEAD's painter, which clipped it where it
                    // is now wrapped; where it fits one row it is the same.
                    if *notice == Notice::Returning && width < 24 + RETURNING_NOTICE.len() * 16 {
                        continue;
                    }
                    // The additional power row moves only the 800x600 menu up.
                    if !draining && matches!(notice, Notice::Menu(_)) && height == 600 {
                        continue;
                    }
                    let stride = width * 4;
                    let mut frame = vec![0; stride * height];
                    paint(
                        &mut frame, width, height, stride, draining, false, *notice, None,
                    );
                    assert!(
                        frame == unchanged(width, height, draining, *notice),
                        "{width}x{height} {notice:?}"
                    );
                }
            }
        }
        // The eight doubled rows end 266 below the title, inside 800.
        assert_eq!(rows_top(800, 7 * 36 + 14), 276);
        // Rows the old place cannot hold move up only as far as they must.
        assert_eq!(rows_top(800, 600), 199);
        assert_eq!(rows_top(250, 7 * 36 + 14), 0);
        assert_eq!(rows_top(200, 7 * 18 + 7), 0);
    }

    fn menu(answer: &[u8]) -> Notice {
        Notice::Menu(HostnameIntake::decode(answer).unwrap())
    }

    fn screens() -> Vec<Notice> {
        let mut screens = vec![
            Notice::default(),
            menu(&[0x9f, 1, 0]),
            menu(&[0x9f, 0, 255]),
            menu(&[0x9f, 1, 255]),
            menu(&[0x9f, 2, 0]),
        ];
        screens.extend_from_slice(SCREENS);
        screens
    }

    const SCREENS: &[Notice] = &[
        Notice::Pending,
        Notice::Unlocked,
        Notice::Stored,
        Notice::NoWrite,
        Notice::NoInstall,
        Notice::UpdateRefused,
        Notice::Installed,
        Notice::RolledBack,
        Notice::ElevationRefused,
        Notice::NoPrevious,
        Notice::NoHostname,
        Notice::HostnameSaved,
        Notice::TimeSaved,
        Notice::VolumeSaved,
        Notice::AdminKeySaved,
        Notice::AdminUpdateSubmitted,
        Notice::WriteApproved,
        Notice::PublisherSaved,
        Notice::Returning,
        Notice::Enrolled,
        Notice::Unenrolled,
        Notice::Unavailable,
        Notice::Failed,
        Notice::Busy,
        Notice::UpdateStarted,
        Notice::UpdateNotSubmitted,
        Notice::NoChoice,
        Notice::CredentialStore,
        Notice::LoginKeys,
        Notice::StateUnknown,
        Notice::DiskEncryption,
        Notice::Protect,
        Notice::NewKeys(crate::authority::consent::UpgradeShape::Tpm),
        Notice::NewKeys(crate::authority::consent::UpgradeShape::Fido2),
        Notice::AddRole,
        Notice::Authorize { enrolled: true },
        Notice::Authorize { enrolled: false },
        Notice::NotAvailable,
        Notice::Removing {
            keys: 8,
            chosen: 0xff,
        },
        Notice::Removing { keys: 1, chosen: 0 },
        Notice::Login(&["LOGIN KEY STATE UNAVAILABLE:", "STATE COULD NOT BE READ"]),
        Notice::Login(&["A RETAINED SYSTEM CANNOT READ KEYS"]),
        Notice::Login(&["THE OPERATION FAILED"]),
        Notice::Login(crate::secret_client::TOO_SMALL),
        Notice::Uncertain(&["LOGIN KEY STATE UNAVAILABLE:", "DIRECTORY DAMAGED"]),
        Notice::Restarting,
    ];

    /// DESIGN.md, "The upgrade": the TPM review stays doubled from 1024x768
    /// and falls back at 800x600, the FIDO2 review falls back at all four
    /// outputs, and every key step is prepared, a PIN step with its field.
    #[test]
    fn an_upgrade_prompt_falls_back_to_the_single_scale_only_where_it_must() {
        use crate::authority::consent::{LoginStep, UpgradeShape, UpgradeStep};
        let upgrade = |shape, count, step| {
            Request::new(
                [1; 32],
                1000,
                Operation::Upgrade {
                    account: 1000,
                    shape,
                    count,
                    current: "ab".repeat(32),
                    step,
                },
            )
            .unwrap()
        };
        let outputs = [(1366, 768), (1280, 800), (1024, 768), (800, 600)];
        for (shape, count) in [
            (UpgradeShape::Tpm, 0),
            (UpgradeShape::Tpm, 2),
            (UpgradeShape::Fido2, 1),
            (UpgradeShape::Fido2, 2),
        ] {
            let seconds = 240 + 120 * u64::from(count);
            for (width, height) in outputs {
                let review = upgrade(shape, count, UpgradeStep::Review);
                let prepared = Prepared::with_time(
                    &UNLIMITED,
                    review,
                    width,
                    height,
                    width * 4,
                    Some(seconds),
                )
                .unwrap();
                let doubled = shape == UpgradeShape::Tpm && height >= 768;
                assert_eq!(
                    prepared.scale,
                    if doubled { 2 } else { 1 },
                    "{shape:?} {count} {width}x{height}"
                );
                for key in 1..=count {
                    for step in [
                        LoginStep::Connect,
                        LoginStep::Create { retries: 8 },
                        LoginStep::Prove {
                            key: [1; 4],
                            retries: 8,
                        },
                        LoginStep::Repeat {
                            key: [1; 4],
                            retries: 7,
                        },
                        LoginStep::Probe { key: [1; 4] },
                    ] {
                        let prepared = Prepared::with_time(
                            &UNLIMITED,
                            upgrade(shape, count, UpgradeStep::Key { key, step }),
                            width,
                            height,
                            width * 4,
                            Some(seconds),
                        )
                        .unwrap();
                        assert_eq!(prepared.field_rows.is_some(), step.asks_pin());
                    }
                }
            }
        }
    }

    /// Every protector-management step is prepared at each oracle output,
    /// at either scale, a secret step with its field, and a choose step's
    /// field rows are its own.
    #[test]
    fn a_protector_prompt_is_prepared_with_its_field() {
        use crate::authority::consent::{
            DiskRole, DiskToken, LoginStep, Proof, Removal, UpgradeShape,
        };
        let removal = |chosen| Removal {
            shape: UpgradeShape::Fido2,
            marker: true,
            tpm_pin: false,
            tokens: (1..=4u8)
                .map(|key| DiskToken {
                    role: if key < 3 {
                        DiskRole::Primary
                    } else {
                        DiskRole::Recovery
                    },
                    key: [key; 4],
                })
                .collect(),
            chosen,
        };
        let authorize = LoginStep::DiskAuthorize {
            key: [2; 4],
            retries: 8,
        };
        let made = [9; 4];
        let mut operations = vec![
            Operation::ProtectorRemove {
                account: 1000,
                proof: Proof::DiskKey,
                removal: removal(0),
                step: LoginStep::Choose,
            },
            Operation::ProtectorRemove {
                account: 1000,
                proof: Proof::DiskKey,
                removal: removal(1),
                step: authorize,
            },
            Operation::RecoveryRemove {
                account: 1000,
                step: LoginStep::DiskIdentify,
            },
        ];
        for step in [
            LoginStep::RecoveryKey,
            LoginStep::Connect,
            LoginStep::Create { retries: 8 },
            LoginStep::Prove {
                key: made,
                retries: 8,
            },
        ] {
            operations.push(Operation::ProtectorAdd {
                account: 1000,
                proof: Proof::RecoveryKey,
                role: DiskRole::Primary,
                step,
            });
        }
        // Each request, alone or replacing a pending one, at either
        // proof's step: the TPM clear's rows are the most.
        use crate::authority::consent::DiskRequest;
        for request in [
            DiskRequest::PinChange,
            DiskRequest::TpmClear,
            DiskRequest::Reenroll,
        ] {
            for step in [LoginStep::RecoveryKey, LoginStep::DiskIdentify, authorize] {
                for pending in [
                    None,
                    Some(DiskRequest::PinChange),
                    Some(DiskRequest::TpmClear),
                    Some(DiskRequest::Reenroll),
                ] {
                    operations.push(Operation::ProtectorRequest {
                        account: 1000,
                        proof: if step == LoginStep::RecoveryKey {
                            Proof::RecoveryKey
                        } else {
                            Proof::DiskKey
                        },
                        request,
                        pending,
                        step,
                    });
                }
            }
        }
        for operation in operations {
            let request = Request::new([1; 32], 1000, operation).unwrap();
            let ceiling = request.ceiling().unwrap().as_secs();
            for (width, height) in [(1366, 768), (1280, 800), (1024, 768), (800, 600)] {
                let prepared = Prepared::with_time(
                    &UNLIMITED,
                    request.clone(),
                    width,
                    height,
                    width * 4,
                    Some(ceiling),
                )
                .unwrap();
                let asks = request.ceremony_step().unwrap().asks_pin();
                assert_eq!(prepared.field_rows.is_some(), asks, "{request:?}");
                // DESIGN.md: one falls back at the oracle outputs, a TPM
                // clear's security-key PIN step at 800x600.
                let single = height == 600
                    && matches!(
                        request.operation(),
                        Operation::ProtectorRequest {
                            request: DiskRequest::TpmClear,
                            step: LoginStep::DiskAuthorize { .. },
                            ..
                        }
                    );
                let scale = if single { 1 } else { 2 };
                assert_eq!(prepared.scale, scale, "{request:?} {width}x{height}");
            }
        }
        let choose = Request::new(
            [1; 32],
            1000,
            Operation::ProtectorRemove {
                account: 1000,
                proof: Proof::DiskKey,
                removal: removal(0),
                step: LoginStep::Choose,
            },
        )
        .unwrap();
        let prompt = Prepared::with_time(&UNLIMITED, choose, 1280, 800, 5120, Some(360)).unwrap();
        for field in [Field::Pin(1), Field::Touch] {
            let mut painted = vec![0; 5120 * 800];
            assert!(prompt.paint_field(&mut painted, 1280, 800, 5120, field));
            assert!(painted == expected_field(&prompt, field), "{field:?}");
        }
    }

    /// Every screen's rows, wrapped where the output needs it, inside the
    /// output from 24 pixels in, at the smallest output a prompt takes and
    /// at the oracles'. A row that fits is drawn as it is. A failed
    /// revocation's notice beneath any of them fits too.
    #[test]
    fn every_screen_fits_the_output_it_is_drawn_on() {
        for (width, height) in [(320, 200), (799, 600), (800, 600), (1280, 800)] {
            let (scale, columns) = layout(width, height);
            for (draining, revocation) in [false, true].into_iter().flat_map(|draining| {
                [None, Some(RESTARTING_NOTICE), Some(HELD_NOTICE)]
                    .map(|revocation| (draining, revocation))
            }) {
                for notice in screens() {
                    let stride = width * 4;
                    let mut frame = vec![0; stride * height];
                    paint(
                        &mut frame, width, height, stride, draining, false, notice, revocation,
                    );
                    // The painted extent: inked rows and columns.
                    let ink = |x: usize, y: usize| frame[y * stride + x * 4] == 0xff;
                    let lowest = (0..height)
                        .rev()
                        .find(|y| (0..width).any(|x| ink(x, *y)))
                        .unwrap();
                    let right = (0..width)
                        .rev()
                        .find(|x| (0..height).any(|y| ink(*x, y)))
                        .unwrap();
                    assert!(right < width - 24, "{width} {notice:?} {right}");
                    // The last row, the return line, whose first glyph inks
                    // its foot, is whole and on screen.
                    assert!(lowest < height - 1, "{width}x{height} {notice:?}");
                    for row in notice_rows(notice) {
                        for part in wrap(&row, columns) {
                            assert!(part.len() <= columns, "{part}");
                        }
                        if row.len() <= columns {
                            assert_eq!(wrap(&row, columns), std::slice::from_ref(&row));
                        }
                    }
                }
            }
            assert_eq!(scale, if width >= 800 { 2 } else { 1 });
        }
        // At 320 pixels a row has 45 columns; at 800, 62.
        assert_eq!(layout(320, 200), (1, 45));
        assert_eq!(layout(800, 600), (2, 62));
        assert_eq!(
            wrap("NO READY CREDENTIAL WRITE - RUN TD-SECRET SET FIRST", 45),
            ["NO READY CREDENTIAL WRITE - RUN TD-SECRET SET", "FIRST"]
        );
        assert_eq!(
            wrap("U: UNLOCK  T: RECOVERY TOKEN", 12),
            ["U: UNLOCK", "T: RECOVERY", "TOKEN"]
        );
        assert_eq!(wrap("ABCDEFGH", 3), ["ABC", "DEF", "GH"]);
        assert_eq!(wrap("", 3), [""]);
    }

    #[test]
    fn login_screens_and_ends_fit_and_draw_every_glyph() {
        let notices = [
            Notice::PowerConfirm(crate::authority::consent::Power::Restart),
            Notice::PowerConfirm(crate::authority::consent::Power::Off),
            Notice::PowerAccepted(crate::authority::consent::Power::Restart),
            Notice::PowerAccepted(crate::authority::consent::Power::Off),
            Notice::PowerFailed,
            Notice::SleepConfirm,
            Notice::Resumed,
            Notice::Enrolled,
            Notice::UpdateStarted,
            Notice::UpdateNotSubmitted,
            Notice::NoChoice,
            Notice::CredentialStore,
            Notice::LoginKeys,
            Notice::StateUnknown,
            Notice::Removing {
                keys: 8,
                chosen: 0xff,
            },
            Notice::Removing { keys: 1, chosen: 0 },
            Notice::Login(&["LOGIN KEY STATE UNAVAILABLE:", "STATE COULD NOT BE READ"]),
            Notice::Login(&["PIN BLOCKED; USE ANOTHER KEY"]),
            Notice::Uncertain(&["TIMED OUT"]),
        ];
        for notice in notices {
            let rows = notice_rows(notice);
            assert!(!rows.is_empty() && rows.len() < MENU_ROWS, "{notice:?}");
            for row in &rows {
                // Unwrapped on the narrowest output.
                assert!(row.len() <= layout(320, 200).1, "{row}");
                assert!(row.bytes().all(ui::is_mapped), "{row}");
            }
        }
        assert_eq!(
            notice_rows(Notice::Removing {
                keys: 3,
                chosen: 0b101
            }),
            ["REMOVE: PRESS 1 TO 3 THEN ENTER", "SELECTED: 1 3"]
        );
        assert_eq!(
            notice_rows(Notice::Uncertain(&["TIMED OUT"])),
            ["RESULT UNCERTAIN", "TIMED OUT"]
        );
        assert_eq!(
            notice_rows(Notice::LoginKeys),
            [
                "LOGIN KEYS",
                "1: ENROLL ONE KEY",
                "2: ENROLL TWO KEYS",
                "A: ADD A KEY",
                "D: REMOVE KEYS"
            ]
        );
    }

    /// After a login unlock's success the drain keeps the notice above
    /// `RELEASE KEYS AND BUTTONS`: it cancels nothing. Not draining, the
    /// screen is the ordinary one.
    #[test]
    fn an_unlocked_lifetimes_drain_keeps_its_success_notice() {
        let (width, height, stride) = (1280, 800, 1280 * 4);
        let notice = Notice::Login(&["SESSION UNLOCKED"]);
        let mut painted = vec![0x55; stride * height];
        paint(
            &mut painted,
            width,
            height,
            stride,
            true,
            true,
            notice,
            None,
        );
        let mut expected = vec![0; stride * height];
        let bounds = (0, 0, width, height);
        ui::fill(
            &mut expected,
            width,
            height,
            stride,
            bounds,
            [0x28, 0x20, 0x18, 0],
        );
        for (row, text) in [
            (0, "TD SECURE ATTENTION"),
            (1, "SESSION UNLOCKED"),
            (7, "RELEASE KEYS AND BUTTONS"),
        ] {
            ui::draw_text_clipped(
                &mut expected,
                width,
                height,
                stride,
                24,
                276 + row * 36,
                2,
                text,
                [0xff, 0xff, 0xff, 0],
                bounds,
            );
        }
        assert!(painted == expected);
        let mut ordinary = vec![0; stride * height];
        paint(
            &mut painted,
            width,
            height,
            stride,
            false,
            true,
            notice,
            None,
        );
        paint(
            &mut ordinary,
            width,
            height,
            stride,
            false,
            false,
            notice,
            None,
        );
        assert!(painted == ordinary);
    }

    /// `9a`'s `02` and `03` notices are drawn on the attention screen
    /// below the padded rows and above the last one, so no row the boot
    /// oracles read moves; the restart notice is drawn once where the
    /// screen already says it.
    #[test]
    fn a_failed_revocations_notice_is_drawn_below_rows_it_does_not_move() {
        let (width, height, stride) = (1280, 800, 1280 * 4);
        let expected = |rows: &[(usize, &str)]| {
            let mut frame = vec![0; stride * height];
            let bounds = (0, 0, width, height);
            ui::fill(
                &mut frame,
                width,
                height,
                stride,
                bounds,
                [0x28, 0x20, 0x18, 0],
            );
            for (row, text) in rows {
                ui::draw_text_clipped(
                    &mut frame,
                    width,
                    height,
                    stride,
                    24,
                    276 + row * 36,
                    2,
                    text,
                    [0xff, 0xff, 0xff, 0],
                    bounds,
                );
            }
            frame
        };
        for text in [RESTARTING_NOTICE, HELD_NOTICE] {
            let mut painted = vec![0; stride * height];
            paint(
                &mut painted,
                width,
                height,
                stride,
                false,
                false,
                Notice::Pending,
                Some(text),
            );
            assert!(
                painted
                    == expected(&[
                        (0, "TD SECURE ATTENTION"),
                        (1, "PREPARING REQUEST"),
                        (7, text),
                        (8, "ESC TO RETURN"),
                    ]),
                "{text}"
            );
            let menu = Notice::default();
            paint(
                &mut painted,
                width,
                height,
                stride,
                false,
                false,
                menu,
                Some(text),
            );
            let mut rows: Vec<(usize, String)> = std::iter::once("TD SECURE ATTENTION".into())
                .chain(notice_rows(menu))
                .enumerate()
                .collect();
            assert_eq!(rows[4], (4, "I: REVIEW PENDING SYSTEM INSTALLATION".into()));
            let below = rows.len();
            rows.push((below, text.into()));
            rows.push((below + 1, "ESC TO RETURN".into()));
            let rows: Vec<(usize, &str)> =
                rows.iter().map(|(at, row)| (*at, row.as_str())).collect();
            assert!(painted == expected(&rows), "menu {text}");
        }
        let mut once = vec![0; stride * height];
        let mut plain = vec![0; stride * height];
        let notice = Notice::Restarting;
        paint(
            &mut once,
            width,
            height,
            stride,
            false,
            false,
            notice,
            Some(RESTARTING_NOTICE),
        );
        paint(
            &mut plain, width, height, stride, false, false, notice, None,
        );
        assert!(once == plain);
        assert!(
            plain
                == expected(&[
                    (0, "TD SECURE ATTENTION"),
                    (1, RESTARTING_NOTICE),
                    (7, "ESC TO RETURN"),
                ])
        );
        // The menu with the restart notice on the smallest output closes
        // its rows up rather than lose the last one off the bottom.
        let (width, height, stride) = (320, 200, 320 * 4);
        let mut small = vec![0; stride * height];
        paint(
            &mut small,
            width,
            height,
            stride,
            false,
            false,
            Notice::default(),
            Some(RESTARTING_NOTICE),
        );
        let inked = |y: usize| (0..width).any(|x| small[y * stride + x * 4] == 0xff);
        // Thirteen rows at a 16-pixel pitch: the last foot ends at 199.
        assert!(inked(0) && (180..200).any(inked) && !inked(199));
    }

    /// The lock surface's rows end in `02`'s or `03`'s notice; `00` and
    /// `01` add nothing.
    #[test]
    fn the_lock_rows_end_in_a_failed_revocations_notice() {
        let base = lock_rows(Some(&answer(&[0], "td-laptop")));
        for (byte, notice) in [
            (0, None),
            (1, None),
            (2, Some(RESTARTING_NOTICE)),
            (3, Some(HELD_NOTICE)),
        ] {
            let rows = lock_rows(Some(&revoked(&[0], "td-laptop", byte)));
            assert_eq!(rows[..base.len()], base[..], "{byte}");
            assert_eq!(rows.get(base.len()).map(String::as_str), notice, "{byte}");
            assert!(rows.len() <= base.len() + 1);
        }
        assert_eq!(wrap(RESTARTING_NOTICE, 45).len(), 2);
        assert_eq!(wrap(RESTARTING_NOTICE, 62).len(), 1);
        assert_eq!(wrap(HELD_NOTICE, 45).len(), 1);
        assert!(RESTARTING_NOTICE
            .bytes()
            .chain(HELD_NOTICE.bytes())
            .all(ui::is_mapped));
    }

    /// An unenrolled protected machine's cause, `0d`, has its own rows,
    /// which no failure kind's text shares, each within the prompt's
    /// columns and drawn in mapped glyphs.
    #[test]
    fn an_unenrolled_protected_machine_says_how_to_unlock() {
        use crate::authority::consent::PROMPT_COLUMNS;
        use crate::secret_client::{login_failure, unavailable_rows, PROTECTED, PROTECTED_ROWS};
        assert_eq!(PROTECTED, 0x0d);
        assert_eq!(
            PROTECTED_ROWS,
            [
                "NO LOGIN KEYS ENROLLED",
                "BOOT WITH THE DISK PIN OR A",
                "PRIMARY DISK KEY TO UNLOCK",
            ]
        );
        assert_eq!(
            lock_rows(Some(&answer(&[2, 0x0d], "td-laptop"))),
            [
                "TD-LAPTOP",
                "TESTER",
                "LOCKED",
                "NO LOGIN KEYS ENROLLED",
                "BOOT WITH THE DISK PIN OR A",
                "PRIMARY DISK KEY TO UNLOCK",
            ]
        );
        assert_ne!(unavailable_rows(PROTECTED), login_failure(PROTECTED, 0));
        for cause in [0x0a, 0x0b, 0x0c] {
            assert_eq!(unavailable_rows(cause), login_failure(cause, 0));
        }
        for cause in [0x00, 0x09, 0x0e, 0xff] {
            assert_eq!(unavailable_rows(cause), None);
        }
        for row in PROTECTED_ROWS {
            assert!(row.len() <= PROMPT_COLUMNS, "{row}");
            assert!(row.bytes().all(ui::is_mapped), "{row}");
        }
    }

    /// Root's `9a` for `state`, for the primary `tester`, as the worker
    /// keeps it.
    fn answer(state: &[u8], hostname: &str) -> crate::authority::Answer {
        revoked(state, hostname, 0)
    }

    /// The same with the revocation byte `revocation`.
    fn revoked(state: &[u8], hostname: &str, revocation: u8) -> crate::authority::Answer {
        let login = crate::authority::Login::default();
        let host = u8::try_from(hostname.len()).unwrap();
        let bytes = [
            &[0x9a][..],
            state,
            b"\x06tester",
            &[host],
            hostname.as_bytes(),
            &[revocation, 0, 0],
        ]
        .concat();
        login.answer(&bytes).unwrap();
        login.current().unwrap()
    }

    /// The lock surface's background with `rows` drawn at their tops.
    fn lock_drawn(width: usize, height: usize, scale: usize, rows: &[(usize, &str)]) -> Vec<u8> {
        let stride = width * 4;
        let mut expected = vec![0; stride * height];
        let bounds = (0, 0, width, height);
        ui::fill(
            &mut expected,
            width,
            height,
            stride,
            bounds,
            [0x28, 0x20, 0x18, 0],
        );
        for (top, text) in rows {
            ui::draw_text_clipped(
                &mut expected,
                width,
                height,
                stride,
                24,
                *top,
                scale,
                text,
                [0xff, 0xff, 0xff, 0],
                bounds,
            );
        }
        expected
    }

    fn lock_painted(width: usize, height: usize, rows: &[String]) -> Vec<u8> {
        let stride = width * 4;
        let mut painted = vec![0x55; stride * height];
        paint_lock(&mut painted, width, height, stride, rows);
        assert!(painted.chunks(4).all(|pixel| pixel[0] != 0x55));
        painted
    }

    /// The lock surface is the attention screen's chrome over the whole
    /// output, so no client pixel survives it: the `1a` answer's hostname
    /// and username, uppercase, then `LOCKED` and the state's rows, from
    /// the menu's place down. On 1280x800 a one-row hostname is at 276,
    /// the username at 312, `LOCKED` at 348 and the next row at 384; an
    /// empty hostname draws no row.
    #[test]
    fn the_lock_surface_draws_the_names_then_the_states_rows() {
        let enrolled = [1, 2, 1, 1, 1, 1, 2, 2, 2, 2];
        let unlock = "PRESS CTRL+ALT+ESC TO UNLOCK";
        let cases: &[(&[u8], &str, &[&str])] = &[
            (
                &enrolled,
                "td-laptop",
                &["TD-LAPTOP", "TESTER", "LOCKED", unlock],
            ),
            (
                &[2, 0x0a],
                "td-laptop",
                &[
                    "TD-LAPTOP",
                    "TESTER",
                    "LOCKED",
                    "LOGIN KEY STATE UNAVAILABLE:",
                    "DIRECTORY DAMAGED",
                ],
            ),
            (
                &[2, 0x0b],
                "td",
                &[
                    "TD",
                    "TESTER",
                    "LOCKED",
                    "LOGIN KEY STATE UNAVAILABLE:",
                    "RECORD DAMAGED",
                ],
            ),
            (
                &[2, 0x0c],
                "td",
                &[
                    "TD",
                    "TESTER",
                    "LOCKED",
                    "LOGIN KEY STATE UNAVAILABLE:",
                    "STATE COULD NOT BE READ",
                ],
            ),
            (
                &[0],
                "td-laptop",
                &["TD-LAPTOP", "TESTER", "LOCKED", "NO LOGIN KEYS ENROLLED"],
            ),
            (&enrolled, "", &["TESTER", "LOCKED", unlock]),
        ];
        for (state, hostname, expected) in cases {
            let rows = lock_rows(Some(&answer(state, hostname)));
            assert_eq!(rows, *expected);
            let placed: Vec<(usize, &str)> = expected
                .iter()
                .enumerate()
                .map(|(index, row)| (276 + 36 * index, *row))
                .collect();
            assert!(
                lock_painted(1280, 800, &rows) == lock_drawn(1280, 800, 2, &placed),
                "{expected:?}"
            );
            // Every row but the hostname fits the narrowest output whole,
            // and every glyph is the font's.
            for (index, row) in rows.iter().enumerate() {
                assert!(row.bytes().all(ui::is_mapped), "{row}");
                if index > 0 || hostname.is_empty() {
                    assert!(row.len() <= layout(320, 200).1, "{row}");
                }
            }
        }
        // With no answer, which no paired generation has once connected.
        assert_eq!(lock_rows(None), ["LOCKED"]);
        assert!(
            lock_painted(1280, 800, &lock_rows(None))
                == lock_drawn(1280, 800, 2, &[(276, "LOCKED")])
        );
    }

    /// A 63-byte hostname has no space to wrap at, so where it is wider
    /// than the output's columns it breaks at the last column, and the
    /// username and the state's rows follow below it.
    #[test]
    fn a_63_byte_hostname_wraps_at_the_last_column() {
        let hostname = format!("{}.{}", "a".repeat(31), "b".repeat(31));
        assert_eq!(hostname.len(), 63);
        let upper = hostname.to_ascii_uppercase();
        let rows = lock_rows(Some(&answer(&[2, 0x0c], &hostname)));
        assert_eq!(rows[0], upper);
        let cause = ["LOGIN KEY STATE UNAVAILABLE:", "STATE COULD NOT BE READ"];
        // 1280x800 has 102 columns: one row.
        let mut placed = vec![(276, upper.as_str()), (312, "TESTER"), (348, "LOCKED")];
        placed.extend([(384, cause[0]), (420, cause[1])]);
        assert!(lock_painted(1280, 800, &rows) == lock_drawn(1280, 800, 2, &placed));
        // 800x600 has 62: the last byte wraps, from the menu's place, 176.
        assert_eq!(layout(800, 600), (2, 62));
        let placed = [
            (176, &upper[..62]),
            (212, &upper[62..]),
            (248, "TESTER"),
            (284, "LOCKED"),
            (320, cause[0]),
            (356, cause[1]),
        ];
        assert!(lock_painted(800, 600, &rows) == lock_drawn(800, 600, 2, &placed));
        // The smallest output a prompt takes has 45, at single scale, and
        // the block moves up to fit, as little as it must: to the top.
        assert_eq!(layout(320, 200), (1, 45));
        let placed = [
            (0, &upper[..45]),
            (18, &upper[45..]),
            (36, "TESTER"),
            (54, "LOCKED"),
            (72, cause[0]),
            (90, cause[1]),
        ];
        assert!(lock_painted(320, 200, &rows) == lock_drawn(320, 200, 1, &placed));
    }

    // The PIN field.

    /// Every login PIN step consent accepts, each operation's at its
    /// widest: the largest account, fingerprints and retries, every count
    /// of keys before and after, and every removal of a leading run.
    fn pin_steps() -> Vec<Request> {
        use crate::authority::consent::{LoginStep, Slot, LOGIN_KEYS};
        let key = [0xff; 4];
        let steps = [
            LoginStep::Authorize { key, retries: 255 },
            LoginStep::Create { retries: 255 },
            LoginStep::Prove { key, retries: 255 },
            LoginStep::Repeat { key, retries: 255 },
            LoginStep::Unlock { key, retries: 255 },
        ];
        let mut operations = Vec::new();
        for before in 0..=LOGIN_KEYS {
            for after in 0..=LOGIN_KEYS {
                for step in steps {
                    let account = 65533;
                    operations.push(Operation::LoginUnlock {
                        account,
                        before,
                        after,
                        step,
                    });
                    operations.push(Operation::LoginAdd {
                        account,
                        before,
                        after,
                        step,
                        proof: None,
                    });
                    for created in 1..=2 {
                        operations.push(Operation::LoginEnroll {
                            account,
                            before,
                            after,
                            key: created,
                            step,
                            proof: None,
                        });
                    }
                    for removed in 1..=before {
                        operations.push(Operation::LoginRemove {
                            account,
                            before,
                            after,
                            removed: (1..=removed)
                                .map(|position| Slot { position, key })
                                .collect(),
                            step,
                            proof: None,
                        });
                    }
                }
            }
        }
        let requests: Vec<Request> = operations
            .into_iter()
            .filter_map(|operation| Request::new([1; 32], 65533, operation).ok())
            .collect();
        assert!(requests
            .iter()
            .all(|request| request.login_step().is_some_and(LoginStep::asks_pin)));
        requests
    }

    /// The prompt with its whole time line, the longest a login prompt shows,
    /// or none where the output refuses it as too tall for its rows or its
    /// field. Any other error, a refused allocation among them, fails the
    /// test rather than passing for a refusal.
    fn pin_prompt(request: &Request, width: usize, height: usize) -> Option<Prepared> {
        let ceiling = request.login_ceiling().unwrap().as_secs();
        match Prepared::with_time(
            &UNLIMITED,
            request.clone(),
            width,
            height,
            width * 4,
            Some(ceiling),
        ) {
            Ok(prompt) => Some(prompt),
            Err(error) if error == PROMPT_TOO_TALL || error == FIELD_TOO_TALL => None,
            Err(error) => panic!("{width}x{height} prompt failed: {error:?}"),
        }
    }

    /// The field drawn independently of `paint_field`: the prompt's pixels,
    /// then the row in the prompt's font and the masks, a row gap below the
    /// prompt's last row.
    fn expected_field(prompt: &Prepared, field: Field) -> Vec<u8> {
        let (width, height, stride) = prompt.geometry;
        let font = crate::font::pinned().unwrap();
        let scale = prompt.scale;
        let mut expected = prompt.pixels.clone();
        let white = [0xff, 0xff, 0xff, 0];
        let text = prompt.foot + 4 * scale;
        let recovery = prompt.request.asks_recovery_key();
        let choose =
            prompt.request.protector_step() == Some(crate::authority::consent::LoginStep::Choose);
        let (line, count) = match (field, recovery, choose) {
            (Field::Pin(count), false, false) => ("ENTER THE PIN FOR THIS KEY", usize::from(count)),
            (Field::Touch, false, false) => ("TOUCH YOUR KEY", 0),
            (Field::Pin(count), true, _) => ("TYPE THE DISK RECOVERY KEY", usize::from(count)),
            (Field::Touch, true, _) => ("CHECKING THE RECOVERY KEY", 0),
            (Field::Pin(count), false, true) => ("TYPE A NUMBER FROM THE LIST", usize::from(count)),
            (Field::Touch, false, true) => ("KEY CHOSEN", 0),
        };
        for (column, character) in line.chars().enumerate() {
            let glyph = font.index(character);
            for y in 0..font.height() {
                for x in 0..font.width() {
                    if font.pixel(glyph, x, y) {
                        let left = 24 + (column * font.width() + x) * scale;
                        let rect = (left, text + y * scale, scale, scale);
                        ui::fill(&mut expected, width, height, stride, rect, white);
                    }
                }
            }
        }
        let masks = text + font.height() * scale + 4 * scale;
        for column in 0..count {
            // Eight groups of six, one advance between groups.
            let slot = if recovery {
                column + column / 6
            } else {
                column
            };
            let rect = (24 + slot * 4 * scale, masks, 3 * scale, 3 * scale);
            ui::fill(&mut expected, width, height, stride, rect, white);
        }
        expected
    }

    /// The three disk-proof steps whose prompt and field a 768-row output
    /// cannot hold at the doubled scale: a recovery-key or disk-key
    /// one-key enrollment's first step, and a recovery-key removal leaving
    /// one key.
    fn tallest_proof_steps() -> Vec<Request> {
        use crate::authority::consent::{LoginStep, Proof, Slot};
        let enroll = |step, proof| Operation::LoginEnroll {
            account: 65533,
            before: 0,
            after: 1,
            key: 1,
            step,
            proof: Some(proof),
        };
        [
            enroll(LoginStep::RecoveryKey, Proof::RecoveryKey),
            enroll(LoginStep::DiskIdentify, Proof::DiskKey),
            Operation::LoginRemove {
                account: 65533,
                before: 8,
                after: 1,
                removed: (1..=7)
                    .map(|position| Slot {
                        position,
                        key: [0xff; 4],
                    })
                    .collect(),
                step: LoginStep::RecoveryKey,
                proof: Some(Proof::RecoveryKey),
            },
        ]
        .into_iter()
        .map(|operation| Request::new([1; 32], 65533, operation).unwrap())
        .collect()
    }

    /// A disk proof's prompt that the doubled scale cannot hold with its
    /// field falls back to the single scale, and only then: at 1024x768
    /// and 1280x800 the three tallest are refused doubled and shown single
    /// (the one-key recovery-key enrollment's at both, the others at 768
    /// rows), every other proof step stays doubled, and no ordinary prompt
    /// ever falls back. At the single scale the field still masks: its
    /// row, one square per byte and no digit, the prompt untouched.
    #[test]
    fn a_field_that_fits_at_single_scale_spends_only_its_rendering_allowance() {
        let request = tallest_proof_steps().remove(0);
        let width = 1024;
        let height = 768;
        let ceiling = request.login_ceiling().unwrap().as_secs();
        let chosen = {
            let render = |limit| {
                Prepared::with_time(
                    &crate::allocation::Alloc::new(limit),
                    request.clone(),
                    width,
                    height,
                    width * 4,
                    Some(ceiling),
                )
            };
            for limit in 0..3 {
                assert!(render(limit).unwrap_err().is_empty());
            }
            render(3).unwrap()
        };
        assert_eq!(chosen.scale, 1);
        let ordinary = pin_prompt(&request, width, height).unwrap();
        assert_eq!(chosen.pixels, ordinary.pixels);
        assert_eq!(
            expected_field(&chosen, Field::Pin(7)),
            expected_field(&ordinary, Field::Pin(7))
        );
    }

    #[test]
    fn only_a_disk_proof_prompt_falls_back_to_the_single_scale() {
        for (width, height) in [(1024, 768), (1280, 800)] {
            for (index, step) in tallest_proof_steps().iter().enumerate() {
                let ceiling = step.login_ceiling().unwrap().as_secs();
                let doubled = Prepared::at_scale(
                    &UNLIMITED,
                    step.clone(),
                    width,
                    height,
                    width * 4,
                    Some(ceiling),
                    &[2],
                );
                let prompt = pin_prompt(step, width, height).unwrap();
                // Only the recovery-key enrollment's is refused at 800 rows.
                if height == 768 || index == 0 {
                    assert!(doubled.is_err(), "{index} {width}x{height}");
                    assert_eq!(prompt.scale, 1, "{index}");
                } else {
                    assert!(doubled.is_ok() && prompt.scale == 2, "{index}");
                }
                if prompt.field_rows.is_some() {
                    let gap = 4 * prompt.scale;
                    let rows = (prompt.foot + gap) * width * 4;
                    for field in [Field::Pin(0), Field::Pin(48), Field::Touch] {
                        let mut painted = vec![0; width * 4 * height];
                        assert!(prompt.paint_field(&mut painted, width, height, width * 4, field));
                        assert!(painted[..rows] == prompt.pixels[..rows]);
                        assert!(painted == expected_field(&prompt, field), "{field:?}");
                    }
                }
            }
            for step in recovery_steps() {
                let prompt = pin_prompt(&step, width, height).unwrap();
                // None of these is the one-key enrollment.
                let tall = height == 768 && tallest_proof_steps().contains(&step);
                assert_eq!(prompt.scale == 1, tall, "{width}x{height}");
            }
            // Every ordinary PIN step is doubled where it is shown at all.
            for step in pin_steps() {
                if let Some(prompt) = pin_prompt(&step, width, height) {
                    assert_eq!(prompt.scale, 2);
                }
            }
        }
        // An ordinary prompt too tall doubled is refused, not shrunk: at
        // 800x600 a one-key enrollment's disclosure, which single scale
        // would hold.
        let enroll = Request::new(
            [1; 32],
            65533,
            Operation::LoginEnroll {
                account: 65533,
                before: 0,
                after: 1,
                key: 1,
                step: crate::authority::consent::LoginStep::Connect,
                proof: None,
            },
        )
        .unwrap();
        assert_eq!(
            pin_prompt(&enroll, 800, 600).map(|prompt| prompt.scale),
            None
        );
        assert!(Prepared::at_scale(&UNLIMITED, enroll, 800, 600, 3200, Some(240), &[1]).is_ok());
    }

    /// Every recovery-key step: an enrollment, addition or removal by the
    /// recovery key, at its widest counts.
    fn recovery_steps() -> Vec<Request> {
        use crate::authority::consent::{LoginStep, Proof, Slot, LOGIN_KEYS};
        let step = LoginStep::RecoveryKey;
        let proof = Some(Proof::RecoveryKey);
        let removed: Vec<Slot> = (1..=LOGIN_KEYS)
            .map(|position| Slot {
                position,
                key: [0xff; 4],
            })
            .collect();
        [
            Operation::LoginEnroll {
                account: 65533,
                before: 0,
                after: 2,
                key: 1,
                step,
                proof,
            },
            Operation::LoginAdd {
                account: 65533,
                before: 7,
                after: 8,
                step,
                proof,
            },
            Operation::LoginRemove {
                account: 65533,
                before: 8,
                after: 1,
                removed: removed[..7].to_vec(),
                step,
                proof,
            },
            Operation::LoginRemove {
                account: 65533,
                before: 8,
                after: 6,
                removed: removed[..2].to_vec(),
                step,
                proof,
            },
        ]
        .into_iter()
        .map(|operation| Request::new([1; 32], 65533, operation).unwrap())
        .collect()
    }

    /// The recovery-key profile (DESIGN.md, "Storage operations"): its row
    /// names the recovery key, its 48 masks stand in eight groups of six,
    /// 220 prompt pixels from 24 in, so the row fits from 320 wide, and its
    /// touch row is the check's. The prompt above keeps its pixels, and a
    /// 49th mask is refused.
    #[test]
    fn the_recovery_key_field_groups_its_48_masks_in_sixes() {
        for (width, height) in [(320, 240), (1280, 800)] {
            let prompts: Vec<Prepared> = recovery_steps()
                .iter()
                .filter_map(|step| pin_prompt(step, width, height))
                .collect();
            assert!(!prompts.is_empty());
            if width == 1280 {
                assert_eq!(prompts.len(), recovery_steps().len());
            }
            for prompt in &prompts {
                assert!(prompt.holds_field());
                for field in (0..=48).map(Field::Pin).chain([Field::Touch]) {
                    let mut painted = vec![0; width * 4 * height];
                    assert!(prompt.paint_field(&mut painted, width, height, width * 4, field));
                    assert!(painted == expected_field(prompt, field), "{field:?}");
                }
                let mut painted = vec![0; width * 4 * height];
                assert!(!prompt.paint_field(
                    &mut painted,
                    width,
                    height,
                    width * 4,
                    Field::Pin(49)
                ));
                // The masks row ends 24 plus 219 advances' pixels in, inside
                // the right margin.
                assert!(24 + 219 * prompt.scale <= width - 24);
            }
        }
    }

    /// The field goes beneath the presented step's prompt and leaves it
    /// exactly as presented: every prompt row, the operation, the key's
    /// fingerprint, its retries and the time line, keeps its pixels. No
    /// PIN step's prompt fits 320x200, so none is shown there; at 320x240,
    /// the narrowest output that shows one, and at 1280x800 every PIN step
    /// shown holds the field, the tallest included, and at 1280x800 every
    /// one is shown.
    #[test]
    fn the_pin_field_leaves_the_prompt_untouched_beneath_every_pin_step() {
        let steps = pin_steps();
        assert!(steps
            .iter()
            .all(|step| pin_prompt(step, 320, 200).is_none()));
        for (width, height) in [(320, 240), (1280, 800)] {
            // One prompt at a time, keeping only the tallest: holding every
            // 1280x800 prompt at once would take a third of the test
            // binary's memory ceiling.
            let mut shown = 0;
            let mut tallest: Option<Prepared> = None;
            for step in &steps {
                let Some(prompt) = pin_prompt(step, width, height) else {
                    continue;
                };
                assert!(prompt.holds_field());
                // Each step's prompt with its widest field.
                let mut painted = vec![0; width * 4 * height];
                assert!(prompt.paint_field(&mut painted, width, height, width * 4, Field::Pin(63)));
                assert!(painted == expected_field(&prompt, Field::Pin(63)));
                shown += 1;
                // The last of the tallest, as `max_by_key` picks.
                if tallest.as_ref().is_none_or(|kept| prompt.foot >= kept.foot) {
                    tallest = Some(prompt);
                }
            }
            if width == 1280 {
                assert_eq!(shown, steps.len());
            }
            let tallest = &tallest.unwrap();
            let gap = 4 * tallest.scale;
            for field in (0..=63).map(Field::Pin).chain([Field::Touch]) {
                let mut painted = vec![0; width * 4 * height];
                assert!(tallest.paint_field(&mut painted, width, height, width * 4, field));
                // The prompt's rows, and the row gap below them, untouched.
                let rows = (tallest.foot + gap) * width * 4;
                assert!(painted[..rows] == tallest.pixels[..rows], "{field:?}");
                // Beneath them only the field's row and its masks.
                assert!(painted == expected_field(tallest, field), "{field:?}");
                // A row gap's margin below the field, and 24 pixels right.
                let ink = |x: usize, y: usize| painted[(y * width + x) * 4] == 0xff;
                let margin = height - gap;
                assert!((margin..height).all(|y| (0..width).all(|x| !ink(x, y))));
                assert!((0..height).all(|y| (width - 24..width).all(|x| !ink(x, y))));
            }
        }
        // At 320x240 the PIN steps shown leave a 32-pixel band, one more
        // than the field needs; taller ones are refused whole, as before.
        let shown: Vec<Prepared> = steps
            .iter()
            .filter_map(|step| pin_prompt(step, 320, 240))
            .collect();
        assert!(shown.iter().all(|prompt| 240 - prompt.foot == 32));
        assert!(shown.len() < steps.len());
    }

    /// Where the band beneath a PIN step's prompt cannot hold the field
    /// whole, the prompt is not shown at all, so the operation fails before
    /// any PIN reaches the key; the field is never squeezed and
    /// the prompt never moves. The paint keeps the check as a backstop. A
    /// step that asks no PIN has no field.
    #[test]
    fn a_pin_step_without_room_for_its_field_is_not_presented() {
        const NO_FIELD: &str = "output cannot hold the PIN field beneath this prompt";
        const NO_PROMPT: &str = "output cannot hold every trusted prompt argument";
        let steps = pin_steps();
        let widest = steps.iter().max_by_key(|step| step.lines().len()).unwrap();
        let ceiling = widest.login_ceiling().unwrap().as_secs();
        let (mut held, mut refused) = (0, 0);
        for height in 200..=600 {
            match Prepared::with_time(&UNLIMITED, widest.clone(), 320, height, 1280, Some(ceiling))
            {
                Ok(prompt) => {
                    assert!(height - prompt.foot >= 4 + 16 + 4 + 3 + 4, "{height}");
                    assert!(prompt.holds_field());
                    held += 1;
                }
                Err(error) if error == NO_FIELD => refused += 1,
                Err(error) => assert_eq!(error, NO_PROMPT),
            }
        }
        assert!(held > 0 && refused > 0);
        // At 800x600 the five tallest, removals of five keys or more, are
        // refused for their field; every other is shown with room for it.
        let refused: Vec<&Request> = steps
            .iter()
            .filter(|step| {
                let ceiling = step.login_ceiling().unwrap().as_secs();
                match Prepared::with_time(
                    &UNLIMITED,
                    (*step).clone(),
                    800,
                    600,
                    3200,
                    Some(ceiling),
                ) {
                    Ok(prompt) => {
                        assert!(prompt.holds_field());
                        false
                    }
                    Err(error) => {
                        assert_eq!(error, NO_FIELD);
                        true
                    }
                }
            })
            .collect();
        assert_eq!(refused.len(), 5);
        assert!(refused.iter().all(|step| matches!(
            step.operation(),
            Operation::LoginRemove { removed, .. } if removed.len() >= 5
        )));
        // The backstop: a prompt whose band is too small paints no field.
        let mut prompt = pin_prompt(&steps[0], 800, 600).unwrap();
        let mut painted = vec![0; 800 * 600 * 4];
        assert!(prompt.paint_field(&mut painted, 800, 600, 3200, Field::Pin(63)));
        // More masks than a PIN has bytes are refused.
        assert!(!prompt.paint_field(&mut painted, 800, 600, 3200, Field::Pin(64)));
        prompt.foot = 600 - 61;
        assert!(!prompt.holds_field());
        assert!(!prompt.paint_field(&mut painted, 800, 600, 3200, Field::Touch));
        let set = Prepared::new(request("main"), 800, 600, 3200).unwrap();
        assert!(!set.holds_field());
        assert!(!set.paint_field(&mut painted, 800, 600, 3200, Field::Touch));
    }
}
