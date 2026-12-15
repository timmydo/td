//! Derive the catalog row, available actions and confirmation identity from one view.
use crate::registry::Application;
use crate::snapshot::{
    Operation, Record, Snapshot, ViewCache as CacheStatus, ViewStatus as Status,
};

/// What the selected application offers.
#[derive(Clone, Copy, Debug, Eq, PartialEq)]
pub enum Action {
    Launch,
    Install,
    Update,
    Remove,
    DeleteData,
}

impl Action {
    pub fn label(self) -> &'static str {
        match self {
            Self::Launch => "Launch",
            Self::Install => "Install",
            Self::Update => "Check now",
            Self::Remove => "Remove",
            Self::DeleteData => "Delete data",
        }
    }

    pub fn operation(self) -> Option<Operation> {
        match self {
            Self::Launch => None,
            Self::Install => Some(Operation::Install),
            Self::Update => Some(Operation::Update),
            Self::Remove => Some(Operation::Remove),
            Self::DeleteData => Some(Operation::DeleteData),
        }
    }
}

/// How the selected application stands, as its status says.
#[derive(Clone, Copy, Debug, Eq, PartialEq)]
pub enum Standing {
    /// No status has been read yet.
    Unknown,
    /// The image ships it; it updates with the system.
    BuiltIn,
    NotInstalled,
    /// Installed; `stale` when the deployment changed what it is admitted
    /// under, so a launch revalidates it.
    Installed {
        stale: bool,
    },
}

pub struct Policy<'a> {
    pub application: &'a Application,
    pub known: Option<&'a Status>,
    pub snapshot: Option<&'a Snapshot>,
    pub pending: Option<Operation>,
    pub unreachable: bool,
}

impl<'a> Policy<'a> {
    pub fn standing(&self) -> Standing {
        if self.application.flathub.is_none() {
            return Standing::BuiltIn;
        }
        let Some(status) = self.known else {
            return Standing::Unknown;
        };
        match &status.cache {
            None => Standing::BuiltIn,
            Some(cache) => match &cache.current {
                None => Standing::NotInstalled,
                Some(current) => Standing::Installed {
                    stale: !current.serves,
                },
            },
        }
    }

    /// The cache as root last read it.
    pub fn cache(&self) -> Option<&'a CacheStatus> {
        self.known?.cache.as_ref()
    }

    /// Whether root's every read so far failed: a damaged cache, which
    /// `remove` clears.
    pub fn unreadable(&self) -> bool {
        self.known.is_none()
            && self
                .snapshot
                .is_some_and(|snapshot| matches!(snapshot.record, Record::Failed))
    }

    /// What runs on it: an operation asked for, root's, or another
    /// path's writer.
    pub fn running(&self) -> Option<Option<Operation>> {
        if let Some(pending) = self.pending {
            return Some(Some(pending));
        }
        let snapshot = self.snapshot?;
        if let Some(operation) = snapshot.operation {
            return Some(Some(operation));
        }
        snapshot.busy().then_some(None)
    }

    /// Whether its actions wait: something writes the cache, or root's
    /// record predates the operation that just ended.
    pub fn busy(&self) -> bool {
        self.running().is_some()
            || self
                .snapshot
                .is_some_and(|snapshot| matches!(snapshot.record, Record::Older(_)))
    }

    pub fn actions(&self) -> impl Iterator<Item = (Action, bool)> {
        let busy = self.busy();
        let runtime = self.application.is_runtime();
        let choices = match self.standing() {
            Standing::Unknown if self.unreadable() => [Some((Action::Remove, !busy)), None, None],
            Standing::Unknown | Standing::BuiltIn => [None; 3],
            Standing::NotInstalled => {
                let removed = self.cache().is_some_and(|cache| {
                    cache.previous.is_none() && (cache.checked.is_some() || cache.refused.is_some())
                });
                [
                    Some((Action::Install, !busy)),
                    (removed && !runtime).then_some((Action::DeleteData, !busy)),
                    None,
                ]
            }
            Standing::Installed { .. } => {
                let removing = matches!(self.running(), Some(Some(Operation::Remove)));
                [
                    (!runtime).then_some((Action::Launch, !removing)),
                    Some((Action::Update, !busy)),
                    Some((Action::Remove, !busy)),
                ]
            }
        };
        choices.into_iter().flatten()
    }

    /// The list's right column.
    pub fn meta(&self) -> &'static str {
        if self.unreachable {
            return "unreachable";
        }
        match self.running() {
            Some(Some(Operation::Install)) => return "installing",
            Some(Some(Operation::Update)) => return "checking",
            Some(Some(Operation::Remove)) => return "removing",
            Some(Some(Operation::DeleteData)) => return "deleting data",
            Some(None) => return "busy",
            None => {}
        }
        match self.standing() {
            Standing::Unknown if self.unreadable() => "unreadable",
            Standing::Unknown => "...",
            Standing::BuiltIn => "built in",
            Standing::NotInstalled => "not installed",
            Standing::Installed { stale: true } => "needs checking",
            Standing::Installed { stale: false } => "installed",
        }
    }

    /// What changes the dialog's question: its standing and whether it
    /// is busy.
    pub fn key(&self) -> (Standing, bool) {
        (self.standing(), self.busy())
    }
}

/// What the folders panel offers (td-software/DESIGN.md §4.3).
#[derive(Clone, Copy, Debug, Eq, PartialEq)]
pub enum FolderAction {
    ShareReadOnly,
    ShareWritable,
    StopSharing,
    Back,
    /// While a folder is typed: share it.
    Share,
    Cancel,
}

impl FolderAction {
    pub fn label(self) -> &'static str {
        match self {
            Self::ShareReadOnly => "Share read-only",
            Self::ShareWritable => "Share writable",
            Self::StopSharing => "Stop sharing",
            Self::Back => "Back",
            Self::Share => "Share",
            Self::Cancel => "Cancel",
        }
    }
}

pub fn folder_actions(
    busy: bool,
    typing: Option<&str>,
    selected: bool,
) -> impl Iterator<Item = (FolderAction, bool)> {
    use FolderAction::*;
    let choices = match typing {
        Some(text) => [
            Some((Share, !busy && !text.is_empty())),
            Some((Cancel, true)),
            None,
            None,
        ],
        None => [
            Some((ShareReadOnly, !busy)),
            Some((ShareWritable, !busy)),
            Some((StopSharing, !busy && selected)),
            Some((Back, true)),
        ],
    };
    choices.into_iter().flatten()
}
