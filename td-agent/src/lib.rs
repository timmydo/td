//! td-agent: td's agent harness (DESIGN.md).
//!
//! The crate is `std` and td's own crates: td-ui, td-json, td-toml and
//! td-fetch-client, the fetch service's client.
//!
//! The binary is three personalities of one program (DESIGN.md §2): the
//! window (`window`, over `ui` and `control`), the broker (`broker`, over
//! `supervisor`), which speak `window_wire` through a `peer`, and a
//! conversation process per open or running conversation
//! (`conversation`), which speak `protocol` in `frame`s over a socketpair.
//! Only a conversation process writes its conversation's directory of the
//! `store`. The model client (DESIGN.md §5) is `client`, a streamed reply
//! read by `sse` and put back together by `assemble`, its money `cost`
//! and `accounts`, what it knows of the provider's models `models`; the
//! window reads the API key (`key`) and hands it down, and stores one
//! from its File menu (`menu`) through the key dialog (`keydialog`), and
//! keeps its notes to the human for the Messages window (`notes`). The
//! conversation tools (DESIGN.md §3, §12) are `tools`, their reads of a
//! log `history` and their wake budget `wake`; the window routes the
//! messages they send between conversations through `post`. The tool
//! host (DESIGN.md §2, §12) is a third personality, `toolhost`, which
//! serves `host`'s protocol and performs the file tools (`files`) and
//! the process tools (`shell`). The git worker's outside half, admitted
//! remotes and the store (DESIGN.md §7, §9), is `git`; a workspace
//! repository's layout and the git a maintenance instance runs over it
//! (DESIGN.md §8, §9) are `repo`. `review` is a fourth personality, run
//! from the command line: one model's review of one commit, with no
//! window.
//!
//! `unsafe` is forbidden for the whole crate (DESIGN.md §2).

#![forbid(unsafe_code)]

/// `eprintln!` that does not panic: standard error is `serve.log` for the broker
/// and its conversations, on the state directory's filesystem, which can be full.
macro_rules! logged {
    ($($arg:tt)*) => {{
        use std::io::Write as _;
        let _ = writeln!(std::io::stderr().lock(), $($arg)*);
    }};
}

pub mod access;
pub mod accounts;
pub mod activity;
pub mod assemble;
pub mod bench;
pub mod book;
pub mod broker;
pub mod calibrate;
pub mod card;
pub mod chooser;
pub mod classifier;
pub mod client;
pub mod commands;
pub mod compact;
pub mod composer;
pub mod config;
pub mod confirm;
pub mod control;
pub mod conversation;
pub mod cost;
pub mod desktop_worker;
pub mod diagnostics;
pub mod egress;
mod ending;
pub mod files;
pub mod limit;
pub mod live;
// The declared Flathub runtimes' td names, which a template's `runtime`
// names (DESIGN.md §8, Runtime); td-jail is the authority at launch.
#[allow(dead_code, reason = "td-app's and td-jail's halves of the shared file")]
#[path = "../../engine/src/flathub_app.rs"]
pub(crate) mod flathub_app;
pub use td_remote::frame;
pub mod git;
pub mod history;
pub mod host;
#[path = "../../engine/src/host_path.rs"]
pub mod host_path;
pub mod intake;
pub mod jail;
pub mod key;
pub mod keydialog;
pub mod markdown;
pub mod mcp;
pub mod menu;
pub mod models;
pub mod notes;
pub mod output;
pub mod patch;
pub mod peer;
pub mod picker;
pub mod picture;
#[cfg(test)]
#[path = "../../td-fs/tests/support/pipe_parent.rs"]
mod pipe_parent;
pub mod post;
#[cfg(test)]
#[path = "../tests/support/program.rs"]
mod program;
pub mod prompt;
pub mod promptdialog;
pub mod prompts;
pub mod protocol;
pub mod proxy;
pub mod removal;
pub mod repo;
pub mod review;
mod review_analysis;
mod review_cargo;
mod review_context;
pub(crate) mod review_controls;
pub(crate) mod review_environment;
mod review_instructions;
pub mod review_inventory;
pub mod review_log;
pub mod review_metrics;
pub mod review_native;
pub(crate) mod review_routing;
mod review_rust;
pub mod review_session;
pub mod review_workspace;
pub mod rules;
pub mod scan;
pub mod schedule;
mod screen;
pub use screen::firefox::{firefox_host, firefox_tabs};
pub mod servers;
#[allow(dead_code, reason = "shared dependency-free SHA-256 implementation")]
#[path = "../../engine/src/sha256.rs"]
mod sha256;
pub mod shell;
pub mod skills;
pub mod span;
pub mod sse;
#[path = "../../td-svc-model/src/stat_fields.rs"]
mod stat_fields;
pub mod store;
pub mod supervisor;
pub mod system;
pub mod sysview;
pub mod tasks;
pub mod templatedialog;
pub mod toolhost;
pub mod tools;
pub mod ui;
pub mod upstream;
pub mod view;
pub mod wake;
pub mod web;
pub mod window;
pub mod window_wire;
pub mod wire;
pub mod workspace;
#[allow(
    dead_code,
    reason = "sandbox transport operations shared with td-sandbox"
)]
#[path = "../../engine/src/workspace_intake.rs"]
mod workspace_intake;
pub mod workspace_oracle;
pub mod workspace_slot;
// The grant table's format, for the sensitive trees of the home it and
// td-agent's workspace admission share, and the ledger's account kinds it
// keys rows by.
#[allow(dead_code, reason = "td-agent reads only the shared sensitive lists")]
#[path = "../../engine/src/workload_accounts.rs"]
mod workload_accounts;
#[allow(dead_code, reason = "td-agent reads only the shared sensitive lists")]
#[path = "../../engine/src/workload_grants.rs"]
mod workload_grants;
