//! EasyList and EasyPrivacy at the revision `data/README.md` pins,
//! compiled in (DESIGN.md, "The pinned lists").

use crate::List;

pub static EASYLIST: List<'static> = List {
    name: "EasyList",
    text: include_bytes!("../data/easylist.txt"),
};

pub static EASYPRIVACY: List<'static> = List {
    name: "EasyPrivacy",
    text: include_bytes!("../data/easyprivacy.txt"),
};

/// The lists a browser blocks by, in the order a hit is looked for.
pub static LISTS: &[List<'static>] = &[EASYLIST, EASYPRIVACY];

/// The budget the pinned lists' index fits in: their network rules at
/// `RULE_BYTES` each, about 111,000 of them, with room for a pin bump
/// to grow them by two thirds before this moves.
pub const INDEX_BYTES: usize = 3 << 20;
