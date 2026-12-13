//! The storage backend, by role. Callers outside the backend's own modules
//! name `storage::X`, so a backend change edits this file alone.

pub use crate::postgres_acme as acme;
pub use crate::postgres_body as body;
pub use crate::postgres_failure_notice as failure_notice;
pub(crate) use crate::postgres_header_cache as header_cache;
pub use crate::postgres_http_api as http_api;
pub use crate::postgres_http_auth as http_auth;
pub use crate::postgres_http_cancellations as http_cancellations;
pub use crate::postgres_http_submissions as http_submissions;
pub use crate::postgres_http_updates as http_updates;
pub use crate::postgres_imports as imports;
pub use crate::postgres_input as input;
pub use crate::postgres_logs as logs;
pub use crate::postgres_mailboxes as mailboxes;
pub(crate) use crate::postgres_mime_evidence as mime_evidence;
pub use crate::postgres_probe as probe;
pub use crate::postgres_read as read;
pub use crate::postgres_relay_connect as relay_connect;
pub use crate::postgres_relay_worker as relay_worker;
pub use crate::postgres_replica_apply as replica_apply;
pub use crate::postgres_replica_source as replica_source;
pub use crate::postgres_route_owners as route_owners;
pub use crate::postgres_runtime_profile as runtime_profile;
pub use crate::postgres_schema as schema;
pub(crate) use crate::postgres_search as search;
pub use crate::postgres_selection as selection;
pub use crate::postgres_smtp_receiving as smtp_receiving;
pub use crate::postgres_smtp_storage as smtp_storage;
pub use crate::postgres_submission_cancel as submission_cancel;
pub use crate::postgres_submission_input as submission_input;
pub use crate::postgres_submissions as submissions;
pub(crate) use crate::postgres_summaries as summaries;
