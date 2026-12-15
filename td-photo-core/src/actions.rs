//! The photo controller vocabulary shared by all input paths.

/// The mode `state` leads with: culling the roll as a grid, or developing
/// one photo. The develop edits act on the cursor's photo; the cull view
/// (grid or single) is where the mode returns.
#[derive(Clone, Copy, Debug, Eq, PartialEq)]
pub enum Mode {
    Cull,
    Develop,
    Export,
}

impl Mode {
    pub fn word(self) -> &'static str {
        match self {
            Self::Cull => "cull",
            Self::Develop => "develop",
            Self::Export => "export",
        }
    }
}

/// The closed set of things the window does. The window pins its binding table
/// to the order of `ALL`.
#[derive(Clone, Copy, Debug, Eq, PartialEq)]
pub enum Action {
    Open,
    Choose,
    Next,
    Previous,
    Down,
    Up,
    First,
    Last,
    PageDown,
    PageUp,
    Select,
    Pick,
    Reject,
    Unflag,
    All,
    Picks,
    Rejects,
    Unflagged,
    View,
    Grid,
    Develop,
    ExposeIn,
    ExposeOut,
    ExposeInFine,
    ExposeOutFine,
    Look,
    Crop,
    AdjustCrop,
    Aspect,
    Looks,
    Reset,
    Undo,
    StepToggle,
    StepDelete,
    Uncrop,
    Exposure,
    ContrastIn,
    ContrastOut,
    Contrast,
    Highlights,
    ShadowsIn,
    ShadowsOut,
    Shadows,
    Whites,
    Blacks,
    ClarityIn,
    ClarityOut,
    Clarity,
    LightingIn,
    LightingOut,
    Lighting,
    Compare,
    Auto,
    SpotAuto,
    AutoPicks,
    /// The Nth (from 1) of the available looks, `C-1`..`C-9`.
    LookAt(u8),
    LookIntensityIn,
    LookIntensityOut,
    LookIntensity,
    DefaultLook,
    MatchLook,
    ZoomFit,
    Zoom100,
    ZoomIn,
    ZoomOut,
    Export,
    ExportMode,
    ExportPicks,
    Format,
    Quality,
    LongEdge,
    DeleteRejected,
    Scroll,
    Quit,
}

impl Action {
    pub const ALL: &'static [Action] = &[
        Action::Open,
        Action::Choose,
        Action::Next,
        Action::Previous,
        Action::Down,
        Action::Up,
        Action::First,
        Action::Last,
        Action::PageDown,
        Action::PageUp,
        Action::Select,
        Action::Pick,
        Action::Reject,
        Action::Unflag,
        Action::All,
        Action::Picks,
        Action::Rejects,
        Action::Unflagged,
        Action::View,
        Action::Grid,
        Action::Develop,
        Action::ExposeIn,
        Action::ExposeOut,
        Action::ExposeInFine,
        Action::ExposeOutFine,
        Action::Look,
        Action::Crop,
        Action::AdjustCrop,
        Action::Aspect,
        Action::Looks,
        Action::Reset,
        Action::Undo,
        Action::StepToggle,
        Action::StepDelete,
        Action::Uncrop,
        Action::Exposure,
        Action::ContrastIn,
        Action::ContrastOut,
        Action::Contrast,
        Action::Highlights,
        Action::ShadowsIn,
        Action::ShadowsOut,
        Action::Shadows,
        Action::Whites,
        Action::Blacks,
        Action::ClarityIn,
        Action::ClarityOut,
        Action::Clarity,
        Action::LightingIn,
        Action::LightingOut,
        Action::Lighting,
        Action::Compare,
        Action::Auto,
        Action::SpotAuto,
        Action::AutoPicks,
        Action::LookAt(1),
        Action::LookAt(2),
        Action::LookAt(3),
        Action::LookAt(4),
        Action::LookAt(5),
        Action::LookAt(6),
        Action::LookAt(7),
        Action::LookAt(8),
        Action::LookAt(9),
        Action::LookIntensityIn,
        Action::LookIntensityOut,
        Action::LookIntensity,
        Action::DefaultLook,
        Action::MatchLook,
        Action::ZoomFit,
        Action::Zoom100,
        Action::ZoomIn,
        Action::ZoomOut,
        Action::Export,
        Action::ExportMode,
        Action::ExportPicks,
        Action::Format,
        Action::Quality,
        Action::LongEdge,
        Action::DeleteRejected,
        Action::Scroll,
        Action::Quit,
    ];

    pub fn name(self) -> &'static str {
        match self {
            Self::Open => "open",
            Self::Choose => "choose",
            Self::Next => "next",
            Self::Previous => "previous",
            Self::Down => "down",
            Self::Up => "up",
            Self::First => "first",
            Self::Last => "last",
            Self::PageDown => "page-down",
            Self::PageUp => "page-up",
            Self::Select => "select",
            Self::Pick => "pick",
            Self::Reject => "reject",
            Self::Unflag => "unflag",
            Self::All => "all",
            Self::Picks => "picks",
            Self::Rejects => "rejects",
            Self::Unflagged => "unflagged",
            Self::View => "view",
            Self::Grid => "grid",
            Self::Develop => "develop",
            Self::ExposeIn => "expose-in",
            Self::ExposeOut => "expose-out",
            Self::ExposeInFine => "expose-in-fine",
            Self::ExposeOutFine => "expose-out-fine",
            Self::Look => "look",
            Self::Crop => "crop",
            Self::AdjustCrop => "adjust-crop",
            Self::Aspect => "aspect",
            Self::Looks => "looks",
            Self::Reset => "reset",
            Self::Undo => "undo",
            Self::StepToggle => "step-toggle",
            Self::StepDelete => "step-delete",
            Self::Uncrop => "uncrop",
            Self::Exposure => "exposure",
            Self::ContrastIn => "contrast-in",
            Self::ContrastOut => "contrast-out",
            Self::Contrast => "contrast",
            Self::Highlights => "highlights",
            Self::ShadowsIn => "shadows-in",
            Self::ShadowsOut => "shadows-out",
            Self::Shadows => "shadows",
            Self::Whites => "whites",
            Self::Blacks => "blacks",
            Self::ClarityIn => "clarity-in",
            Self::ClarityOut => "clarity-out",
            Self::Clarity => "clarity",
            Self::LightingIn => "lighting-in",
            Self::LightingOut => "lighting-out",
            Self::Lighting => "lighting",
            Self::Compare => "compare",
            Self::Auto => "auto",
            Self::SpotAuto => "spot-auto",
            Self::AutoPicks => "auto-picks",
            Self::LookAt(1) => "look-1",
            Self::LookAt(2) => "look-2",
            Self::LookAt(3) => "look-3",
            Self::LookAt(4) => "look-4",
            Self::LookAt(5) => "look-5",
            Self::LookAt(6) => "look-6",
            Self::LookAt(7) => "look-7",
            Self::LookAt(8) => "look-8",
            Self::LookAt(9) => "look-9",
            // Not an action: `parse` refuses it and dispatch ignores it.
            Self::LookAt(_) => "look-0",
            Self::LookIntensityIn => "look-intensity-in",
            Self::LookIntensityOut => "look-intensity-out",
            Self::LookIntensity => "look-intensity",
            Self::DefaultLook => "default-look",
            Self::MatchLook => "match-look",
            Self::ZoomFit => "zoom-fit",
            Self::Zoom100 => "zoom-100",
            Self::ZoomIn => "zoom-in",
            Self::ZoomOut => "zoom-out",
            Self::Export => "export",
            Self::ExportMode => "export-mode",
            Self::ExportPicks => "export-picks",
            Self::Format => "format",
            Self::Quality => "quality",
            Self::LongEdge => "long-edge",
            Self::DeleteRejected => "delete-rejected",
            Self::Scroll => "scroll",
            Self::Quit => "quit",
        }
    }

    pub fn parse(name: &str) -> Option<Action> {
        Self::ALL
            .iter()
            .copied()
            .find(|action| action.name() == name)
    }

    /// Whether holding the key repeats the action: the cursor moves and the
    /// pages do, so a held arrow walks the grid; a flag, a filter, a view
    /// or quit fires once.
    pub fn repeats(self) -> bool {
        matches!(
            self,
            Self::Next | Self::Previous | Self::Down | Self::Up | Self::PageDown | Self::PageUp
        )
    }

    /// The key list's section the action's row is shown under. Every
    /// action names one, so a new action cannot go unlisted.
    pub fn group(self) -> Group {
        match self {
            Self::Next
            | Self::Previous
            | Self::Down
            | Self::Up
            | Self::First
            | Self::Last
            | Self::PageDown
            | Self::PageUp
            | Self::Select
            | Self::Scroll => Group::Moving,
            Self::Pick
            | Self::Reject
            | Self::Unflag
            | Self::All
            | Self::Picks
            | Self::Rejects
            | Self::Unflagged
            | Self::View
            | Self::DeleteRejected => Group::Cull,
            Self::Grid | Self::Develop | Self::ExportMode => Group::Modes,
            Self::ExposeIn
            | Self::ExposeOut
            | Self::ExposeInFine
            | Self::ExposeOutFine
            | Self::Look
            | Self::Crop
            | Self::AdjustCrop
            | Self::Aspect
            | Self::Looks
            | Self::Uncrop
            | Self::Exposure
            | Self::ContrastIn
            | Self::ContrastOut
            | Self::Contrast
            | Self::Highlights
            | Self::ShadowsIn
            | Self::ShadowsOut
            | Self::Shadows
            | Self::Whites
            | Self::Blacks
            | Self::ClarityIn
            | Self::ClarityOut
            | Self::Clarity
            | Self::LightingIn
            | Self::LightingOut
            | Self::Lighting
            | Self::Compare
            | Self::Auto
            | Self::SpotAuto
            | Self::AutoPicks => Group::Develop,
            Self::Reset | Self::Undo | Self::StepToggle | Self::StepDelete => Group::History,
            Self::LookAt(_)
            | Self::LookIntensityIn
            | Self::LookIntensityOut
            | Self::LookIntensity
            | Self::DefaultLook
            | Self::MatchLook => Group::Looks,
            Self::ZoomFit | Self::Zoom100 | Self::ZoomIn | Self::ZoomOut => Group::Zoom,
            Self::Export | Self::ExportPicks | Self::Format | Self::Quality | Self::LongEdge => {
                Group::Export
            }
            Self::Open | Self::Choose | Self::Quit => Group::Roll,
        }
    }
}

/// The key list's sections of the action table, in the order it shows
/// them after the current mode's own and `Modes`
/// (`Controller::key_sections`).
#[derive(Clone, Copy, Debug, Eq, PartialEq)]
pub enum Group {
    Moving,
    /// Entering develop and the export view and leaving them: in every
    /// mode, straight after the mode's own sections.
    Modes,
    Cull,
    Develop,
    History,
    Looks,
    Zoom,
    Export,
    Roll,
}

impl Group {
    pub const ALL: &'static [Group] = &[
        Group::Moving,
        Group::Modes,
        Group::Cull,
        Group::Develop,
        Group::History,
        Group::Looks,
        Group::Zoom,
        Group::Export,
        Group::Roll,
    ];

    pub fn title(self) -> &'static str {
        match self {
            Self::Moving => "Moving around",
            Self::Modes => "Modes",
            Self::Cull => "Cull",
            Self::Develop => "Develop",
            Self::History => "History",
            Self::Looks => "Looks",
            Self::Zoom => "Zoom",
            Self::Export => "Export",
            Self::Roll => "Roll and window",
        }
    }

    /// The mode whose key list leads with the section: develop's edits,
    /// history, looks and zoom act only there.
    pub fn mode(self) -> Option<Mode> {
        match self {
            Self::Cull => Some(Mode::Cull),
            Self::Develop | Self::History | Self::Looks | Self::Zoom => Some(Mode::Develop),
            Self::Export => Some(Mode::Export),
            Self::Moving | Self::Modes | Self::Roll => None,
        }
    }

    /// The section's prose rows after its actions': a key whose meaning
    /// there is another action's help line.
    pub fn prose(self) -> &'static [(&'static str, &'static str)] {
        match self {
            Self::Develop => &[(
                "",
                "Control and a click on the photo meter that spot, a face say, as spot-auto does (not zoomed).",
            )],
            Self::History => &[("", "Down and Up choose the step in develop.")],
            _ => &[],
        }
    }
}
