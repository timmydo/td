//! The td-mail window under the real headless td-compositor. `ready`
//! supplies the disposable compositor through `TD_TEST_COMPOSITOR`; the
//! native cases launch td-mail as an ordinary client, type into it
//! through the compositor's seat, and read what it did back from the
//! files it retains, since td-mail has no control socket, or from the
//! compositor's capture.
//!
//! The file is named `control_process` and mounts `native_compositor` so the
//! gate's native runner (`builder/src/native_tests.rs`), which hardcodes
//! `--test control_process` filtered to `native_compositor::`, discovers it.
#![forbid(unsafe_code)]
#![allow(clippy::unwrap_used, clippy::expect_used, clippy::indexing_slicing)]

use std::path::{Path, PathBuf};
use std::process::{Child, Command, Stdio};
use std::time::{Duration, Instant};

use td_test_compositor::Directory;

const TIMEOUT: Duration = Duration::from_secs(10);

// The mail server and fetch service an online case reads from, the CLI
// tests' own; this binary uses only some of what they offer.
#[allow(dead_code)]
mod mock_fetch;
#[allow(dead_code)]
mod mock_jmap;

#[path = "support/native_compositor.rs"]
mod native_compositor;
