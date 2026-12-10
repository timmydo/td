//! The default colors assigned to theme roles in a draw stream.

pub const PAPER: u32 = 0xeee8dc;
pub const INK: u32 = 0x48453f;
pub const CHROME: u32 = 0xe1dbcf;
pub const BORDER: u32 = 0xb5ada0;
pub const SELECTED: u32 = 0x536b73;
pub const INACTIVE_SELECTION: u32 = 0xc8c4bb;
pub const LINE_NUMBER: u32 = 0x817a6f;
pub const MISSPELLED: u32 = 0x9c5548;
/// Status inks a line is drawn in for what it means, legible on paper and
/// as a band under paper ink.
pub const SUCCESS: u32 = 0x4d6b3c;
pub const WARNING: u32 = 0x86601a;
pub const ACCENT: u32 = 0x7a4d74;
/// The ground of a message list's bubble of the person's own messages,
/// set off in hue from `CHROME`, which the others' bubbles are.
pub const BUBBLE: u32 = 0xdbe2d3;

/// A panel's selected-row background and its disabled ink.
pub const SELECTED_ROW: u32 = 0xffc9c1b2;
pub const DISABLED: u32 = 0xff827a6d;

/// The roles a theme colours.
pub const ROLES: usize = 14;

/// The colour each role is drawn in by the shared palette, in the order a
/// theme lists its own; `SAND` is these colours.
pub const KEYS: [u32; ROLES] = [
    PAPER,
    INK,
    CHROME,
    BORDER,
    SELECTED,
    INACTIVE_SELECTION,
    LINE_NUMBER,
    MISSPELLED,
    SELECTED_ROW & 0xff_ffff,
    DISABLED & 0xff_ffff,
    SUCCESS,
    WARNING,
    ACCENT,
    BUBBLE,
];
