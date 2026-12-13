//! The storage backend, by role. Callers outside the backend's own modules
//! name `storage::X`, so a backend change edits this file alone.

pub use crate::postgres_body as body;
pub(crate) use crate::postgres_header_cache as header_cache;
pub use crate::postgres_http_cancellations as http_cancellations;
pub use crate::postgres_http_submissions as http_submissions;
pub use crate::postgres_http_updates as http_updates;
pub use crate::postgres_mailboxes as mailboxes;
pub(crate) use crate::postgres_mime_evidence as mime_evidence;
pub use crate::postgres_probe as probe;
pub use crate::postgres_read as read;
pub use crate::postgres_replica_apply as replica_apply;
pub use crate::postgres_replica_source as replica_source;
pub use crate::postgres_route_owners as route_owners;
pub(crate) use crate::postgres_search as search;
pub use crate::postgres_submission_cancel as submission_cancel;
pub use crate::postgres_submission_input as submission_input;
pub use crate::postgres_submissions as submissions;
pub(crate) use crate::postgres_summaries as summaries;
