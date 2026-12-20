//! How often an endpoint holding a job reads whether its attempt is still
//! open. Each poll takes a short-lived connection: a connection held for
//! the hours a job runs would pin one of the forge's few td-db connections.
use std::time::Duration;

pub(crate) const CANCEL_POLL: Duration = Duration::from_secs(12);
