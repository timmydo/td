use crate::cache::Cache;
use crate::config::{RetentionPolicyConfig, SpamConfig};
use crate::jmap::client::{Deletion, JmapClient, JmapError, Search};
use crate::jmap::types::{Email, Identity, Mailbox, MailboxEdit, Next};
use crate::regex::UserRegex;
use crate::rules::{self, CompiledRule};
use crate::spam::{self, SharedModel};
use crate::submit;
use std::collections::{HashMap, HashSet, VecDeque};
use std::path::{Path, PathBuf};
use std::sync::atomic::{AtomicU64, Ordering};
use std::sync::{mpsc, Arc};
use std::thread;
use std::time::{SystemTime, UNIX_EPOCH};
use td_json::{Json, ObjectBuilder, ToJson};

pub(crate) const CHANGED_EMAILS: &str = "mailbox state change";

/// In priority order: a queued write has a local projection, and a push hint
/// also invalidates message lists. Each account holds one outstanding refresh.
#[derive(Clone, Copy, PartialEq, Eq, PartialOrd, Ord)]
pub enum MailboxRefresh {
    Counts,
    QueuedCounts,
    Changes,
}

#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub enum WriteState {
    Confirmed,
    Queued,
}

/// Commands sent from the UI thread to the backend thread.
pub enum BackendCommand {
    DesktopSearch(String, std::time::Instant, mpsc::SyncSender<String>),
    RefreshMailboxes(MailboxRefresh),
    FetchMailboxes {
        origin: String,
    },
    CreateMailbox {
        name: String,
    },
    DeleteMailbox {
        id: String,
        name: String,
    },
    EditMailbox {
        id: String,
        edit: MailboxEdit,
        /// The folders that the account's settings name, beside its rules.
        named: Vec<String>,
    },
    QueryEmails {
        origin: String,
        mailbox_id: String,
        page_size: u32,
        position: u32,
        search_id: Option<u64>,
        search_query: Option<String>,
        /// Where the search goes on, and its first result is the one at
        /// `position`.
        search_from: Option<String>,
        received_after: Option<String>,
        received_before: Option<String>,
    },
    GetEmail {
        id: String,
    },
    GetEmailForReply {
        id: String,
    },
    MarkEmailRead {
        op_id: u64,
        id: String,
    },
    MarkEmailUnread {
        op_id: u64,
        id: String,
    },
    SetEmailFlagged {
        op_id: u64,
        id: String,
        flagged: bool,
    },
    MoveEmail {
        op_id: u64,
        id: String,
        to_mailbox_id: String,
    },
    DestroyEmail {
        op_id: u64,
        id: String,
        /// The folder the message must still be in, if it was asked in one.
        mailbox_id: Option<String>,
    },
    QueryThreadEmails {
        thread_id: String,
    },
    MarkMailboxRead {
        mailbox_id: String,
        mailbox_name: String,
    },
    GetEmailRawHeaders {
        id: String,
    },
    /// Fetch the full raw RFC822 message (headers + body), e.g. to forward it
    /// as a `message/rfc822` attachment.
    GetEmailRaw {
        id: String,
    },
    DownloadAttachment {
        blob_id: String,
        name: String,
        content_type: String,
        /// A name that is taken: with this, as when the window opens an
        /// attachment, a file of the same bytes under it is the one saved
        /// before, and past any other the next numbered name is tried;
        /// without it the save is refused, as the CLI promises.
        reopen: bool,
    },
    /// The bytes of a picture message `email_id` carries in its part
    /// `blob_id`, for its HTML's `cid:` URL: at most `limit` bytes, held
    /// in memory and answered, never written.
    FetchPicture {
        email_id: String,
        blob_id: String,
        content_type: String,
        limit: u64,
    },
    /// Submit the retained draft at `path` through the account's server
    /// (JMAP `EmailSubmission`); the file itself is not changed.
    SendDraft {
        path: PathBuf,
    },
    /// Copy the file at `source` into the draft's attachment sidecar and
    /// make its tag (`attach::attach_file`), off the window's thread, the
    /// file bounded by what the account's server takes when connected
    /// and by the fetch service's request bound offline; the draft itself
    /// is not changed.
    AttachFile {
        draft: PathBuf,
        sidecar: Option<PathBuf>,
        source: PathBuf,
    },
    PreviewRetentionExpiry {
        policies: Vec<RetentionPolicyConfig>,
    },
    ExecuteRetentionExpiry {
        policies: Vec<RetentionPolicyConfig>,
    },
    PreviewRulesForMailbox {
        origin: String,
        mailbox_id: String,
        mailbox_name: String,
    },
    RunRulesForMailbox {
        origin: String,
        mailbox_id: String,
        mailbox_name: String,
    },
    /// Train the spam classifier on a message (spam=true) or as ham (spam=false).
    TrainMessage {
        origin: String,
        id: String,
        spam: bool,
    },
    /// Bulk-train every message in a mailbox (up to `limit`, 0 = all).
    TrainMailbox {
        origin: String,
        mailbox_id: String,
        spam: bool,
        limit: u32,
    },
    /// Score a mailbox sample read-only (no actions) for validation.
    ClassifyMailbox {
        origin: String,
        mailbox_id: String,
        limit: u32,
    },
    /// Score a single message read-only (no actions), e.g. on-demand from the UI.
    ClassifyMessage {
        origin: String,
        id: String,
    },
    /// The account's connection, once the connector has it: a backend
    /// started connecting holds every command until this or the failure
    /// below decides where they are answered from, and goes online here,
    /// replaying what the cache queued.
    Connect(Box<JmapClient>),
    /// The connection could not be made, and why: the held commands are
    /// answered from the cache, as the rest are until a connection is
    /// made, and every answer the cache cannot give names the reason; a
    /// backend already online stays on the client it has.
    ConnectFailed(String),
    /// A connection is asked for again (a reconnect, or the account set
    /// up): a backend without a client holds every command until
    /// `Connect` or `ConnectFailed` decides it, as one started connecting
    /// does; one with a client goes on serving with it until `Connect`
    /// replaces it.
    Connecting,
    Shutdown,
}

/// A missing, refused or oversized picture is laid out without its bytes.
#[derive(Debug, PartialEq, Eq)]
pub struct PictureUnavailable;

/// Responses sent from the backend thread to the UI thread.
pub enum BackendResponse {
    MailboxStateChanged,
    RefreshedMailboxes(MailboxRefresh, Result<Vec<Mailbox>, String>),
    AccountReadOnly(bool),
    Mailboxes(Result<Vec<Mailbox>, String>),
    MailboxCreated {
        name: String,
        result: Result<(), String>,
    },
    MailboxDeleted {
        name: String,
        result: Result<(), String>,
    },
    /// Done, with the names in the rules and settings that no longer find
    /// their folder.
    MailboxEdited(Result<Vec<String>, String>),
    /// Incomplete first-page summaries for an empty interactive folder view.
    /// Never advances pagination or marks the mailbox cache refreshed.
    EmailListPreview {
        mailbox_id: String,
        emails: Vec<Email>,
        total: Option<u32>,
    },
    Emails {
        pushed: bool,
        mailbox_id: String,
        emails: Result<Vec<Email>, String>,
        total: Option<u32>,
        position: u32,
        loaded: u32,
        search_skipped: u32,
        /// What is behind the messages, if the server said so.
        search_next: Option<Next>,
        filtered: bool,
        search_id: Option<u64>,
        thread_counts: HashMap<String, (usize, usize)>,
    },
    ThreadEmails {
        thread_id: String,
        emails: Result<Vec<Email>, String>,
    },
    EmailBody {
        id: String,
        result: Box<Result<Email, String>>,
    },
    EmailForReply {
        id: String,
        result: Box<Result<Email, String>>,
    },
    EmailMutation {
        op_id: u64,
        id: String,
        action: EmailMutationAction,
        result: Result<WriteState, String>,
    },
    MailboxMarkedRead {
        mailbox_id: String,
        mailbox_name: String,
        updated: usize,
        result: Result<(), String>,
    },
    EmailRawHeaders {
        id: String,
        result: Result<String, String>,
    },
    EmailRaw {
        id: String,
        result: Result<String, String>,
    },
    AttachmentDownloaded {
        name: String,
        /// The part's declared media type, as the download was asked for
        /// it: what opens it as a PDF, with its bytes (td-ui's `viewer`).
        content_type: String,
        result: Result<std::path::PathBuf, String>,
    },
    PictureFetched {
        email_id: String,
        blob_id: String,
        result: Result<Vec<u8>, PictureUnavailable>,
    },
    DraftSent {
        path: PathBuf,
        result: Result<SentDraft, String>,
    },
    FileAttached {
        draft: PathBuf,
        source: PathBuf,
        result: Result<crate::attach::Attached, String>,
    },
    RetentionPreview {
        result: Result<RetentionPreviewResult, String>,
    },
    RetentionExecuted {
        result: Result<RetentionExecutionResult, String>,
    },
    RulesDryRun {
        mailbox_id: String,
        mailbox_name: String,
        result: Result<RulesDryRunResult, String>,
    },
    RulesRun {
        mailbox_id: String,
        mailbox_name: String,
        result: Result<RulesRunResult, String>,
    },
    MessageTrained {
        spam: bool,
        result: Result<(), String>,
    },
    MailboxTrained {
        spam: bool,
        /// Ok((trained, failed)) message counts, or an error.
        result: Result<(usize, usize), String>,
    },
    MailboxClassified {
        result: Result<Vec<ClassifyEntry>, String>,
    },
    MessageClassified {
        id: String,
        /// Ok((score, verdict)) or an error.
        result: Result<(f64, String), String>,
    },
}

/// One message's read-only classification result, used for validation.
#[derive(Clone, Debug)]
pub struct ClassifyEntry {
    pub id: String,
    pub from: String,
    pub subject: String,
    pub score: f64,
    pub verdict: String,
}

#[derive(Clone, Debug)]
pub struct RetentionCandidate {
    pub id: String,
    pub mailbox: String,
    pub mailbox_id: String,
    pub policy: String,
    pub received_at: String,
    pub from: String,
    pub subject: String,
}

#[derive(Clone, Debug)]
pub struct RetentionPreviewResult {
    pub candidates: Vec<RetentionCandidate>,
}

#[derive(Clone, Debug, Default)]
pub struct RetentionExecutionResult {
    pub deleted: usize,
    /// Moved out of their folder since they were found.
    pub kept: usize,
    pub failed_batches: Vec<String>,
}

#[derive(Clone, Debug)]
pub struct RulesRunResult {
    pub scanned: usize,
    pub matched_rules: usize,
    pub actions: usize,
}

#[derive(Clone, Debug)]
pub struct RulesDryRunEntry {
    pub received_at: String,
    pub from: String,
    pub subject: String,
    pub rule_name: String,
    pub actions: Vec<String>,
}

#[derive(Clone, Debug)]
pub struct RulesDryRunResult {
    pub scanned: usize,
    pub matched_rules: usize,
    pub actions: usize,
    pub entries: Vec<RulesDryRunEntry>,
}

#[derive(Clone, Copy, Debug, Eq, PartialEq)]
pub enum EmailMutationAction {
    MarkRead,
    MarkUnread,
    SetFlagged(bool),
    Move,
    Destroy,
}

/// The offline queue's entries. Written as one JSON object per operation
/// carrying a `kind` discriminator beside the variant's own fields, which is
/// the shape serde's internally-tagged representation wrote, so a queue
/// written by an older build still replays. Only an older build queued the
/// thread-wide variants; they are kept for that replay and never written.
#[derive(Clone, Debug)]
enum QueuedMutation {
    MarkRead {
        op_id: u64,
        id: String,
    },
    MarkUnread {
        op_id: u64,
        id: String,
    },
    SetFlagged {
        op_id: u64,
        id: String,
        flagged: bool,
    },
    MoveEmail {
        op_id: u64,
        id: String,
        to_mailbox_id: String,
    },
    MoveThread {
        op_id: u64,
        thread_id: String,
        to_mailbox_id: String,
    },
    DestroyEmail {
        op_id: u64,
        id: String,
        mailbox_id: Option<String>,
    },
    DestroyThread {
        op_id: u64,
        thread_id: String,
    },
    MarkThreadRead {
        thread_id: String,
        email_ids: Vec<String>,
    },
    MarkMailboxRead {
        mailbox_id: String,
        mailbox_name: String,
        email_ids: Option<Vec<String>>,
    },
    RuleActions {
        actions: Vec<QueuedMutation>,
    },
    RunRulesForMailbox {
        mailbox_id: String,
    },
    ExecuteRetentionExpiry {
        policies: Vec<RetentionPolicySnapshot>,
    },
}

impl ToJson for QueuedMutation {
    fn to_json(&self) -> Json {
        let tagged = |kind: &str, fields: ObjectBuilder| -> Json {
            let mut obj = ObjectBuilder::new().set("kind", kind);
            for (key, value) in fields.into_pairs() {
                obj = obj.set(key, value);
            }
            obj.build()
        };
        match self {
            QueuedMutation::MarkRead { op_id, id } => tagged(
                "mark_read",
                ObjectBuilder::new().set("op_id", *op_id).set("id", id),
            ),
            QueuedMutation::MarkUnread { op_id, id } => tagged(
                "mark_unread",
                ObjectBuilder::new().set("op_id", *op_id).set("id", id),
            ),
            QueuedMutation::SetFlagged { op_id, id, flagged } => tagged(
                "set_flagged",
                ObjectBuilder::new()
                    .set("op_id", *op_id)
                    .set("id", id)
                    .set("flagged", *flagged),
            ),
            QueuedMutation::MoveEmail {
                op_id,
                id,
                to_mailbox_id,
            } => tagged(
                "move_email",
                ObjectBuilder::new()
                    .set("op_id", *op_id)
                    .set("id", id)
                    .set("to_mailbox_id", to_mailbox_id),
            ),
            QueuedMutation::MoveThread {
                op_id,
                thread_id,
                to_mailbox_id,
            } => tagged(
                "move_thread",
                ObjectBuilder::new()
                    .set("op_id", *op_id)
                    .set("thread_id", thread_id)
                    .set("to_mailbox_id", to_mailbox_id),
            ),
            QueuedMutation::DestroyEmail {
                op_id,
                id,
                mailbox_id,
            } => tagged(
                "destroy_email",
                ObjectBuilder::new()
                    .set("op_id", *op_id)
                    .set("id", id)
                    .set("mailbox_id", mailbox_id),
            ),
            QueuedMutation::DestroyThread { op_id, thread_id } => tagged(
                "destroy_thread",
                ObjectBuilder::new()
                    .set("op_id", *op_id)
                    .set("thread_id", thread_id),
            ),
            QueuedMutation::MarkThreadRead {
                thread_id,
                email_ids,
            } => tagged(
                "mark_thread_read",
                ObjectBuilder::new()
                    .set("thread_id", thread_id)
                    .set("email_ids", email_ids),
            ),
            QueuedMutation::MarkMailboxRead {
                mailbox_id,
                mailbox_name,
                email_ids,
            } => tagged(
                "mark_mailbox_read",
                ObjectBuilder::new()
                    .set("mailbox_id", mailbox_id)
                    .set("mailbox_name", mailbox_name)
                    .set("email_ids", email_ids),
            ),
            QueuedMutation::RuleActions { actions } => {
                tagged("rule_actions", ObjectBuilder::new().set("actions", actions))
            }
            QueuedMutation::RunRulesForMailbox { mailbox_id } => tagged(
                "run_rules_for_mailbox",
                ObjectBuilder::new().set("mailbox_id", mailbox_id),
            ),
            QueuedMutation::ExecuteRetentionExpiry { policies } => tagged(
                "execute_retention_expiry",
                ObjectBuilder::new().set("policies", policies),
            ),
        }
    }
}

/// One queue entry's fields, named as serde named them in its message.
fn queue_str(obj: &Json, field: &str) -> Result<String, String> {
    obj.get(field)
        .and_then(Json::as_str)
        .map(str::to_string)
        .ok_or_else(|| format!("missing field `{}`", field))
}

fn queue_u64(obj: &Json, field: &str) -> Result<u64, String> {
    obj.get(field)
        .and_then(Json::as_u64)
        .ok_or_else(|| format!("missing field `{}`", field))
}

fn queue_bool(obj: &Json, field: &str) -> Result<bool, String> {
    obj.get(field)
        .and_then(Json::as_bool)
        .ok_or_else(|| format!("missing field `{}`", field))
}

fn queue_strs(obj: &Json, field: &str) -> Result<Vec<String>, String> {
    obj.get(field)
        .and_then(Json::as_arr)
        .ok_or_else(|| format!("missing field `{}`", field))?
        .iter()
        .map(|v| {
            v.as_str()
                .map(str::to_string)
                .ok_or_else(|| format!("invalid type for `{}`", field))
        })
        .collect()
}

impl QueuedMutation {
    fn from_json(value: &Json) -> Result<Self, String> {
        let kind = value
            .get("kind")
            .and_then(Json::as_str)
            .ok_or_else(|| "missing field `kind`".to_string())?;
        match kind {
            "mark_read" => Ok(QueuedMutation::MarkRead {
                op_id: queue_u64(value, "op_id")?,
                id: queue_str(value, "id")?,
            }),
            "mark_unread" => Ok(QueuedMutation::MarkUnread {
                op_id: queue_u64(value, "op_id")?,
                id: queue_str(value, "id")?,
            }),
            "set_flagged" => Ok(QueuedMutation::SetFlagged {
                op_id: queue_u64(value, "op_id")?,
                id: queue_str(value, "id")?,
                flagged: queue_bool(value, "flagged")?,
            }),
            "move_email" => Ok(QueuedMutation::MoveEmail {
                op_id: queue_u64(value, "op_id")?,
                id: queue_str(value, "id")?,
                to_mailbox_id: queue_str(value, "to_mailbox_id")?,
            }),
            "move_thread" => Ok(QueuedMutation::MoveThread {
                op_id: queue_u64(value, "op_id")?,
                thread_id: queue_str(value, "thread_id")?,
                to_mailbox_id: queue_str(value, "to_mailbox_id")?,
            }),
            "destroy_email" => Ok(QueuedMutation::DestroyEmail {
                op_id: queue_u64(value, "op_id")?,
                id: queue_str(value, "id")?,
                mailbox_id: match value.get("mailbox_id") {
                    // An entry an earlier td-mail queued names none.
                    None | Some(Json::Null) => None,
                    Some(_) => Some(queue_str(value, "mailbox_id")?),
                },
            }),
            "destroy_thread" => Ok(QueuedMutation::DestroyThread {
                op_id: queue_u64(value, "op_id")?,
                thread_id: queue_str(value, "thread_id")?,
            }),
            "mark_thread_read" => Ok(QueuedMutation::MarkThreadRead {
                thread_id: queue_str(value, "thread_id")?,
                email_ids: queue_strs(value, "email_ids")?,
            }),
            "mark_mailbox_read" => Ok(QueuedMutation::MarkMailboxRead {
                mailbox_id: queue_str(value, "mailbox_id")?,
                mailbox_name: queue_str(value, "mailbox_name")?,
                email_ids: match value.get("email_ids") {
                    None | Some(Json::Null) => None,
                    Some(_) => Some(queue_strs(value, "email_ids")?),
                },
            }),
            "rule_actions" => {
                let items = value
                    .get("actions")
                    .and_then(Json::as_arr)
                    .ok_or("missing actions")?;
                let mut actions = Vec::new();
                for item in items {
                    // Plans contain only concrete rule actions, never nested plans.
                    if !matches!(
                        item.get("kind").and_then(Json::as_str),
                        Some(
                            "mark_read"
                                | "mark_unread"
                                | "set_flagged"
                                | "move_email"
                                | "destroy_email"
                        )
                    ) {
                        return Err("invalid queued rule action".into());
                    }
                    actions.push(Self::from_json(item)?);
                }
                Ok(Self::RuleActions { actions })
            }
            "run_rules_for_mailbox" => Ok(QueuedMutation::RunRulesForMailbox {
                mailbox_id: queue_str(value, "mailbox_id")?,
            }),
            "execute_retention_expiry" => {
                let policies = value
                    .get("policies")
                    .and_then(Json::as_arr)
                    .ok_or_else(|| "missing field `policies`".to_string())?
                    .iter()
                    .map(RetentionPolicySnapshot::from_json)
                    .collect::<Result<Vec<_>, _>>()?;
                Ok(QueuedMutation::ExecuteRetentionExpiry { policies })
            }
            other => Err(format!("unknown variant `{}`", other)),
        }
    }
}

static GENERATED_OP_ID: AtomicU64 = AtomicU64::new(1);

#[derive(Clone, Debug)]
struct RetentionPolicySnapshot {
    name: String,
    folder: String,
    days: u32,
}

impl ToJson for RetentionPolicySnapshot {
    fn to_json(&self) -> Json {
        ObjectBuilder::new()
            .set("name", &self.name)
            .set("folder", &self.folder)
            .set("days", self.days)
            .build()
    }
}

impl RetentionPolicySnapshot {
    fn from_json(value: &Json) -> Result<Self, String> {
        let days = value
            .get("days")
            .and_then(Json::as_u64)
            .and_then(|n| u32::try_from(n).ok())
            .ok_or_else(|| "missing field `days`".to_string())?;
        Ok(RetentionPolicySnapshot {
            name: queue_str(value, "name")?,
            folder: queue_str(value, "folder")?,
            days,
        })
    }
}

impl From<&RetentionPolicyConfig> for RetentionPolicySnapshot {
    fn from(value: &RetentionPolicyConfig) -> Self {
        Self {
            name: value.name.clone(),
            folder: value.folder.clone(),
            days: value.days,
        }
    }
}

impl From<&RetentionPolicySnapshot> for RetentionPolicyConfig {
    fn from(value: &RetentionPolicySnapshot) -> Self {
        Self {
            name: value.name.clone(),
            folder: value.folder.clone(),
            days: value.days,
            // A queued expiry runs in the backend of the account it was
            // queued for, which had the account's policies alone.
            account: None,
        }
    }
}

fn queue_mutation(cache: Option<&Cache>, op: &QueuedMutation) -> Result<u64, String> {
    let cache = cache.ok_or_else(|| "cache unavailable".to_string())?;
    let seen_ids: std::collections::HashSet<&str> = match op {
        QueuedMutation::MarkRead { id, .. } | QueuedMutation::MarkUnread { id, .. } => {
            [id.as_str()].into_iter().collect()
        }
        QueuedMutation::MarkMailboxRead {
            email_ids: Some(ids),
            ..
        }
        | QueuedMutation::MarkThreadRead { email_ids: ids, .. } => {
            ids.iter().map(String::as_str).collect()
        }
        _ => std::collections::HashSet::new(),
    };
    let flagged_id = match op {
        QueuedMutation::SetFlagged { id, .. } => Some(id),
        _ => None,
    };
    let moved_id = match op {
        QueuedMutation::MoveEmail { id, .. } => Some(id),
        _ => None,
    };
    if seen_ids.is_empty() && flagged_id.is_none() && moved_id.is_none() {
        return cache.enqueue_operation(&op.to_json().to_vec());
    }
    let mut replacements = Vec::new();
    for (seq, payload) in cache.queued_operations() {
        let Ok(mut old) = td_json::parse_slice(&payload)
            .map_err(|e| e.to_string())
            .and_then(|value| QueuedMutation::from_json(&value))
        else {
            continue;
        };
        let mut changed = false;
        let remove = match &mut old {
            QueuedMutation::MarkRead { id, .. } | QueuedMutation::MarkUnread { id, .. } => {
                seen_ids.contains(&id.as_str())
            }
            QueuedMutation::SetFlagged { id, .. } => flagged_id == Some(id),
            QueuedMutation::MoveEmail { id, .. } => moved_id == Some(id),
            QueuedMutation::MoveThread { .. } | QueuedMutation::RunRulesForMailbox { .. }
                if moved_id.is_some() =>
            {
                return Err("Reconnect to resolve an older queued move selection first".into());
            }
            QueuedMutation::RuleActions { actions } => {
                let completed = cache.queued_progress(seq)?;
                if completed > actions.len() {
                    return Err("invalid queued action cursor".into());
                }
                actions.drain(..completed);
                if moved_id.is_some()
                    && actions.iter().any(|action| {
                        matches!(
                            action,
                            QueuedMutation::MoveThread { .. }
                                | QueuedMutation::RunRulesForMailbox { .. }
                        )
                    })
                {
                    return Err("Reconnect to resolve an older queued move selection first".into());
                }
                let before = actions.len();
                actions.retain(|action| match action {
                    QueuedMutation::MarkRead { id, .. } | QueuedMutation::MarkUnread { id, .. } => {
                        !seen_ids.contains(id.as_str())
                    }
                    QueuedMutation::SetFlagged { id, .. } => flagged_id != Some(id),
                    QueuedMutation::MoveEmail { id, .. } => moved_id != Some(id),
                    _ => true,
                });
                changed = completed != 0 || actions.len() != before;
                actions.is_empty()
            }
            QueuedMutation::MarkMailboxRead {
                email_ids: Some(ids),
                ..
            }
            | QueuedMutation::MarkThreadRead { email_ids: ids, .. } => {
                let before = ids.len();
                ids.retain(|id| !seen_ids.contains(&id.as_str()));
                changed = ids.len() != before;
                ids.is_empty()
            }
            QueuedMutation::MarkMailboxRead {
                email_ids: None, ..
            } if !seen_ids.is_empty() => {
                return Err("Reconnect to resolve an older queued mailbox selection first".into());
            }
            _ => false,
        };
        if !remove && !changed {
            continue;
        }
        let replacement = if remove {
            None
        } else {
            Some(old.to_json().to_vec())
        };
        if replacement.as_deref() != Some(payload.as_slice()) {
            replacements.push((seq, replacement));
        }
    }
    // Retire superseded assignments in the same commit that queues the new one.
    cache.enqueue_operation_replacing(&op.to_json().to_vec(), &replacements)
}

fn apply_local_mutation(cache: Option<&Cache>, op: &QueuedMutation) {
    let Some(cache) = cache else {
        return;
    };
    match op {
        QueuedMutation::MarkRead { id, .. } => {
            let _ = cache.apply_mark_seen(id, true);
        }
        QueuedMutation::MarkUnread { id, .. } => {
            let _ = cache.apply_mark_seen(id, false);
        }
        QueuedMutation::SetFlagged { id, flagged, .. } => {
            let _ = cache.apply_set_flagged(id, *flagged);
        }
        QueuedMutation::MoveEmail {
            id, to_mailbox_id, ..
        } => {
            let _ = cache.apply_move_email(id, to_mailbox_id);
        }
        QueuedMutation::DestroyEmail { id, .. } => {
            let _ = cache.apply_destroy_email(id);
        }
        QueuedMutation::MarkMailboxRead { mailbox_id, .. } => {
            let _ = cache.apply_mark_mailbox_read(mailbox_id);
        }
        // The thread-wide variants are only replayed, which applies nothing
        // locally.
        QueuedMutation::MoveThread { .. }
        | QueuedMutation::DestroyThread { .. }
        | QueuedMutation::MarkThreadRead { .. }
        | QueuedMutation::RuleActions { .. }
        | QueuedMutation::RunRulesForMailbox { .. }
        | QueuedMutation::ExecuteRetentionExpiry { .. } => {}
    }
}

#[allow(clippy::too_many_arguments)]
fn process_mutation_via_queue(
    client: &JmapClient,
    op: &QueuedMutation,
    cached_mailboxes: &mut Vec<Mailbox>,
    rules: &[CompiledRule],
    custom_headers: &[String],
    my_email_regex: &UserRegex,
    cache: Option<&Cache>,
) -> Result<WriteState, String> {
    process_online_mutation(
        client,
        op,
        cached_mailboxes,
        rules,
        custom_headers,
        my_email_regex,
        cache,
        true,
    )
    .and_then(|outcome| match outcome {
        Outcome::Confirmed => Ok(WriteState::Confirmed),
        Outcome::Deferred(_) => Ok(WriteState::Queued),
        Outcome::Kept => Err(LEFT_FOLDER.into()),
    })
}

/// What became of a change made while online.
enum Outcome {
    Confirmed,
    /// Its intent is retained, with what the server or the way there said.
    Deferred(String),
    /// A deletion that kept its message (`Applied::LeftFolder`).
    Kept,
}

#[allow(clippy::too_many_arguments)]
fn process_online_mutation(
    client: &JmapClient,
    op: &QueuedMutation,
    cached_mailboxes: &mut Vec<Mailbox>,
    rules: &[CompiledRule],
    custom_headers: &[String],
    my_email_regex: &UserRegex,
    cache: Option<&Cache>,
    optimistic: bool,
) -> Result<Outcome, String> {
    client
        .require_writable()
        .map_err(|error| error.to_string())?;
    let Some(cache) = cache else {
        log_warn!(
            "[Backend] cache unavailable; executing mutation without durable queue: {:?}",
            op
        );
        return execute_remote_mutation(
            client,
            op,
            cached_mailboxes,
            rules,
            custom_headers,
            my_email_regex,
            None,
        )
        .map(|applied| match applied {
            Applied::Done => Outcome::Confirmed,
            Applied::LeftFolder => Outcome::Kept,
        });
    };
    let seq = queue_mutation(Some(cache), op)?;
    // A deletion the server may refuse shows once it has answered, or once
    // its answer is waited for.
    let refusable = matches!(
        op,
        QueuedMutation::DestroyEmail {
            mailbox_id: Some(_),
            ..
        }
    );
    let early = optimistic && !refusable;
    if early {
        apply_local_mutation(Some(cache), op);
    }

    match execute_queued_mutation(
        seq,
        client,
        op,
        cached_mailboxes,
        rules,
        custom_headers,
        my_email_regex,
        Some(cache),
    ) {
        Ok(Applied::Done) => {
            if !early {
                apply_local_mutation(Some(cache), op);
            }
            let _ = cache.remove_queued_operation(seq);
            Ok(Outcome::Confirmed)
        }
        Ok(Applied::LeftFolder) => {
            let _ = cache.remove_queued_operation(seq);
            Ok(Outcome::Kept)
        }
        Err(e) => {
            log_warn!(
                "[Backend] queued op seq={} deferred for replay kind={:?}: {}",
                seq,
                op,
                e
            );
            if optimistic && !early {
                apply_local_mutation(Some(cache), op);
            }
            Ok(Outcome::Deferred(e))
        }
    }
}

fn list_mailboxes(
    cache: Option<&Cache>,
    refresh: Option<MailboxRefresh>,
    fetch: impl FnOnce() -> Result<Vec<Mailbox>, String>,
) -> Result<Vec<Mailbox>, String> {
    // Show a retained write's local effect immediately. A separate live
    // listing remains authoritative for every folder, as on manual refresh.
    if refresh == Some(MailboxRefresh::QueuedCounts) {
        if let Some(folders) = cache
            .filter(|c| c.has_queued_operations())
            .and_then(Cache::get_mailboxes)
        {
            return Ok(folders);
        }
    }
    let folders = fetch()?;
    if let Some(cache) = cache {
        cache.put_mailboxes(&folders);
    }
    Ok(folders)
}

/// Spawns the account's backend thread and returns the command sender and
/// response receiver. `connecting` says a connection is on its way
/// (`Connect` or `ConnectFailed` follows), and the backend holds every
/// command until it arrives; a backend started with a client, or without
/// one and not connecting, answers at once. `reopen` says a store another
/// handle holds at the start (a second td-mail on the same account) is to
/// be opened once it is free; the CLI keeps what it opened. `spam_model`
/// is the session's, which every account's backend shares. A thread the
/// system will not create (the jail caps its tasks) is an error, not a
/// panic.
#[allow(clippy::too_many_arguments)]
pub fn spawn(
    client: Option<JmapClient>,
    connecting: bool,
    reopen: bool,
    account_name: String,
    rules: Arc<Vec<CompiledRule>>,
    custom_headers: Arc<Vec<String>>,
    rules_mailbox_regex: Arc<UserRegex>,
    my_email_regex: Arc<UserRegex>,
    spam_config: SpamConfig,
    spam_model: SharedModel,
    watch_events: bool,
) -> Result<
    (
        mpsc::Sender<BackendCommand>,
        mpsc::Receiver<BackendResponse>,
    ),
    String,
> {
    let (cmd_tx, cmd_rx) = mpsc::channel::<BackendCommand>();
    let (resp_tx, resp_rx) = mpsc::channel::<BackendResponse>();
    let name = account_name.clone();

    let spawned = thread::Builder::new().spawn(move || {
        let cache = match Cache::open(&account_name) {
            Ok(c) => {
                log_info!("[Backend] Opened cache for account '{}'", account_name);
                Some(c)
            }
            Err(e) => {
                log_debug!(
                    "[Backend] Cache unavailable for '{}': {} (proceeding without cache)",
                    account_name,
                    e
                );
                None
            }
        };
        crate::jmap::events::during(watch_events, &resp_tx, |watcher| {
            backend_loop(
                client,
                connecting,
                cmd_rx,
                &resp_tx,
                watcher,
                rules,
                custom_headers,
                rules_mailbox_regex,
                my_email_regex,
                cache,
                reopen.then_some(account_name),
                spam_config,
                spam_model,
            );
        });
    });
    match spawned {
        Ok(_) => Ok((cmd_tx, resp_rx)),
        Err(e) => Err(format!("no thread for account {name}'s backend: {e}")),
    }
}

/// What a list says that has nothing to show offline: the server may have
/// messages, so it is not an empty folder.
const NOTHING_SAVED: &str = "no messages of this folder are saved here";

/// An answer that could not be served offline: `what`, and the reason
/// the backend is offline when a connection was tried and failed, so a
/// window shows why and not only that.
fn offline_error(what: &str, reason: Option<&str>) -> String {
    match reason {
        Some(reason) => format!("{what} (offline mode: {reason})"),
        None => format!("{what} (offline mode)"),
    }
}

/// Queues a mutation for the connection and applies its local projection;
/// a queue that refuses names why the backend is offline with the refusal.
fn queue_offline(
    cache: Option<&Cache>,
    op: &QueuedMutation,
    reason: Option<&str>,
) -> Result<(), String> {
    if cache.is_some_and(Cache::is_read_only) {
        return Err("This account is read-only; offline changes are not queued".into());
    }
    queue_mutation(cache, op)
        .map(|_| apply_local_mutation(cache, op))
        .map_err(|e| offline_error(&e, reason))
}

/// An attachment's `bytes` saved as `name` (its path separators and NULs
/// made `_`) in `dir`, never over another file. A name that is taken is
/// refused without `reopen`; with it, as when the window opens an
/// attachment, a regular file of the same bytes there, as the same
/// attachment opened before, is that file, and anything else leaves the
/// name to it and the next is tried (`attach::numbered`). A name of dots
/// and spaces alone, which would be a folder or hidden, is `attachment`
/// with `reopen`.
fn save_download(dir: &Path, name: &str, bytes: &[u8], reopen: bool) -> Result<PathBuf, String> {
    let safe_name = name.replace(['/', '\\', '\0'], "_");
    let unnamed = reopen && safe_name.trim_matches(['.', ' ']).is_empty();
    let safe_name = if unnamed {
        crate::attach::UNNAMED
    } else {
        safe_name.as_str()
    };
    let mut n = 1;
    let (path, mut file) = loop {
        let path = dir.join(crate::attach::numbered(safe_name, n));
        let e = match std::fs::OpenOptions::new()
            .write(true)
            .create_new(true)
            .open(&path)
        {
            Ok(file) => break (path, file),
            Err(e) => e,
        };
        let taken = reopen && e.kind() == std::io::ErrorKind::AlreadyExists;
        if taken && same_file(&path, bytes) {
            log_info!("[Backend] Attachment already saved: {}", path.display());
            return Ok(path);
        }
        if !taken || n >= crate::attach::NAME_TRIES {
            return Err(format!(
                "Cannot create download {}: {} (choose an unused name)",
                path.display(),
                e
            ));
        }
        n += 1;
    };
    if let Err(e) = std::io::Write::write_all(&mut file, bytes) {
        // The part written would hold the name at the next try.
        let _ = std::fs::remove_file(&path);
        return Err(format!("Failed to write file: {}", e));
    }
    log_info!(
        "[Backend] Attachment saved: {} ({} bytes)",
        path.display(),
        bytes.len()
    );
    Ok(path)
}

/// Whether `path` is a regular file, not a link, of exactly `bytes`: opened
/// as the file it was typed as (`td_fs::open_real_file`), and compared
/// through a fixed buffer only once its length is theirs.
fn same_file(path: &Path, bytes: &[u8]) -> bool {
    let Ok((mut file, meta)) = td_fs::open_real_file(path, "download") else {
        return false;
    };
    if meta.len() != bytes.len() as u64 {
        return false;
    }
    let mut buffer = [0u8; 8192];
    let mut rest = bytes;
    loop {
        match std::io::Read::read(&mut file, &mut buffer) {
            Ok(0) => return rest.is_empty(),
            Ok(n) => {
                let (Some(read), Some((want, after))) = (buffer.get(..n), rest.split_at_checked(n))
                else {
                    return false;
                };
                if read != want {
                    return false;
                }
                rest = after;
            }
            Err(e) if e.kind() == std::io::ErrorKind::Interrupted => {}
            Err(_) => return false,
        }
    }
}

/// Part `blob_id`'s bytes, a picture of `content_type`, from the account's
/// own download URL, on the account's own origin, as is every redirect
/// it follows, the fetch service asked to refuse a body past `limit`;
/// kept in memory, never written.
fn fetch_picture(
    client: &JmapClient,
    blob_id: &str,
    content_type: &str,
    limit: u64,
) -> Result<Vec<u8>, PictureUnavailable> {
    let bytes = client
        .download_picture(blob_id, content_type, limit)
        .map_err(|_| PictureUnavailable)?;
    if bytes.len() as u64 > limit {
        return Err(PictureUnavailable);
    }
    Ok(bytes)
}

/// Handle a command in offline mode. Returns true to continue, false to
/// break (shutdown). `reason` is why the connection failed, when one was
/// tried; none for a session that asked to be offline.
fn handle_offline_command(
    mut cmd: BackendCommand,
    resp_tx: &mpsc::Sender<BackendResponse>,
    cache: &Option<Cache>,
    cached_mailboxes: &mut Vec<Mailbox>,
    command_seq: u64,
    reason: Option<&str>,
) -> bool {
    match &mut cmd {
        BackendCommand::FetchMailboxes { .. } | BackendCommand::RefreshMailboxes(_) => {
            if let BackendCommand::FetchMailboxes { origin } = &cmd {
                log_info!(
                    "[Backend/offline] cmd#{} FetchMailboxes origin='{}'",
                    command_seq,
                    origin
                );
            }
            let result = if let Some(ref cache) = cache {
                if let Some(mboxes) = cache.get_mailboxes() {
                    if !mboxes.is_empty() {
                        *cached_mailboxes = mboxes.clone();
                        Ok(mboxes)
                    } else {
                        Err(offline_error("no cached mailboxes available", reason))
                    }
                } else {
                    Err(offline_error("no cached mailboxes available", reason))
                }
            } else {
                Err(offline_error("cache unavailable", reason))
            };
            let _ = resp_tx.send(if let BackendCommand::RefreshMailboxes(kind) = &cmd {
                BackendResponse::RefreshedMailboxes(*kind, result)
            } else {
                BackendResponse::Mailboxes(result)
            });
        }
        BackendCommand::QueryEmails {
            search_id,
            origin,
            mailbox_id,
            position,
            search_query,
            received_after,
            received_before,
            ..
        } => {
            log_info!(
                "[Backend/offline] cmd#{} QueryEmails origin='{}' mailbox_id='{}'",
                command_seq,
                origin,
                mailbox_id
            );
            // A push must check the live mailbox, even when a cache exists.
            let pushed = origin == CHANGED_EMAILS;
            if pushed
                || *position != 0
                || search_query.is_some()
                || received_after.is_some()
                || received_before.is_some()
            {
                let _ = resp_tx.send(BackendResponse::Emails {
                    pushed,
                    search_skipped: 0,
                    search_next: None,
                    filtered: search_query.is_some()
                        || received_after.is_some()
                        || received_before.is_some(),
                    search_id: *search_id,
                    mailbox_id: mailbox_id.clone(),
                    emails: Err(offline_error(
                        if pushed {
                            "live mailbox unavailable"
                        } else {
                            "search and pagination not available"
                        },
                        reason,
                    )),
                    total: None,
                    position: *position,
                    loaded: 0,
                    thread_counts: HashMap::new(),
                });
            } else if let Some(ref cache) = cache {
                if let Some(cached_emails) = cache.get_mailbox_emails(mailbox_id) {
                    let loaded = cached_emails.len() as u32;
                    let emails = if origin.starts_with("cli")
                        && origin != "cli.summaries"
                        && cached_emails.iter().any(Email::is_summary)
                    {
                        Err(offline_error(
                            "message bodies not cached; request headers_only for summaries",
                            reason,
                        ))
                    } else if loaded == 0 && !origin.starts_with("cli") {
                        Err(offline_error(NOTHING_SAVED, reason))
                    } else {
                        Ok(cached_emails)
                    };
                    let _ = resp_tx.send(BackendResponse::Emails {
                        pushed: false,
                        search_skipped: 0,
                        search_next: None,
                        filtered: false,
                        search_id: *search_id,
                        mailbox_id: mailbox_id.clone(),
                        emails,
                        total: None,
                        position: 0,
                        loaded,
                        thread_counts: HashMap::new(),
                    });
                } else {
                    let _ = resp_tx.send(BackendResponse::Emails {
                        pushed: false,
                        search_skipped: 0,
                        search_next: None,
                        filtered: false,
                        search_id: *search_id,
                        mailbox_id: mailbox_id.clone(),
                        emails: Err(offline_error(NOTHING_SAVED, reason)),
                        total: None,
                        position: 0,
                        loaded: 0,
                        thread_counts: HashMap::new(),
                    });
                }
            } else {
                let _ = resp_tx.send(BackendResponse::Emails {
                    pushed: false,
                    search_skipped: 0,
                    search_next: None,
                    filtered: false,
                    search_id: *search_id,
                    mailbox_id: mailbox_id.clone(),
                    emails: Err(offline_error("cache unavailable", reason)),
                    total: None,
                    position: 0,
                    loaded: 0,
                    thread_counts: HashMap::new(),
                });
            }
        }
        BackendCommand::GetEmail { id } => {
            let result = if let Some(ref cache) = cache {
                if let Some(email) = cache.get_email(id).filter(|email| !email.is_summary()) {
                    log_debug!("[Backend/offline] Cache hit for email {}", id);
                    Ok(email)
                } else {
                    Err(offline_error("email not cached", reason))
                }
            } else {
                Err(offline_error("cache unavailable", reason))
            };
            let _ = resp_tx.send(BackendResponse::EmailBody {
                id: id.clone(),
                result: Box::new(result),
            });
        }
        BackendCommand::GetEmailForReply { id } => {
            let result = if let Some(ref cache) = cache {
                if let Some(email) = cache.get_email(id).filter(|email| !email.is_summary()) {
                    Ok(email)
                } else {
                    Err(offline_error("email not cached", reason))
                }
            } else {
                Err(offline_error("cache unavailable", reason))
            };
            let _ = resp_tx.send(BackendResponse::EmailForReply {
                id: id.clone(),
                result: Box::new(result),
            });
        }
        BackendCommand::Shutdown => {
            return false;
        }
        // The loop takes the connection's decision before it gets here.
        BackendCommand::DesktopSearch(..)
        | BackendCommand::Connect(_)
        | BackendCommand::ConnectFailed(_)
        | BackendCommand::Connecting => {}
        // Offline mutations: queue and apply local projection.
        BackendCommand::MarkEmailRead { op_id, id, .. } => {
            let op = QueuedMutation::MarkRead {
                op_id: *op_id,
                id: id.clone(),
            };
            let result = queue_offline(cache.as_ref(), &op, reason);
            let _ = resp_tx.send(BackendResponse::EmailMutation {
                op_id: *op_id,
                id: id.clone(),
                action: EmailMutationAction::MarkRead,
                result: result.map(|_| WriteState::Queued),
            });
        }
        BackendCommand::MarkEmailUnread { op_id, id, .. } => {
            let op = QueuedMutation::MarkUnread {
                op_id: *op_id,
                id: id.clone(),
            };
            let result = queue_offline(cache.as_ref(), &op, reason);
            let _ = resp_tx.send(BackendResponse::EmailMutation {
                op_id: *op_id,
                id: id.clone(),
                action: EmailMutationAction::MarkUnread,
                result: result.map(|_| WriteState::Queued),
            });
        }
        BackendCommand::SetEmailFlagged {
            op_id, id, flagged, ..
        } => {
            let op = QueuedMutation::SetFlagged {
                op_id: *op_id,
                id: id.clone(),
                flagged: *flagged,
            };
            let result = queue_offline(cache.as_ref(), &op, reason);
            let _ = resp_tx.send(BackendResponse::EmailMutation {
                op_id: *op_id,
                id: id.clone(),
                action: EmailMutationAction::SetFlagged(*flagged),
                result: result.map(|_| WriteState::Queued),
            });
        }
        BackendCommand::MoveEmail {
            op_id,
            id,
            to_mailbox_id,
        } => {
            let op = QueuedMutation::MoveEmail {
                op_id: *op_id,
                id: id.clone(),
                to_mailbox_id: to_mailbox_id.clone(),
            };
            let result = queue_offline(cache.as_ref(), &op, reason);
            let _ = resp_tx.send(BackendResponse::EmailMutation {
                op_id: *op_id,
                id: id.clone(),
                action: EmailMutationAction::Move,
                result: result.map(|_| WriteState::Queued),
            });
        }
        BackendCommand::DestroyEmail {
            op_id,
            id,
            mailbox_id,
        } => {
            let op = QueuedMutation::DestroyEmail {
                op_id: *op_id,
                id: id.clone(),
                mailbox_id: mailbox_id.clone(),
            };
            let result = queue_offline(cache.as_ref(), &op, reason);
            let _ = resp_tx.send(BackendResponse::EmailMutation {
                op_id: *op_id,
                id: id.clone(),
                action: EmailMutationAction::Destroy,
                result: result.map(|_| WriteState::Queued),
            });
        }
        BackendCommand::CreateMailbox { name } => {
            let _ = resp_tx.send(BackendResponse::MailboxCreated {
                name: name.clone(),
                result: Err(offline_error("not available", reason)),
            });
        }
        BackendCommand::EditMailbox { .. } => {
            let result = Err(offline_error("not available", reason));
            let _ = resp_tx.send(BackendResponse::MailboxEdited(result));
        }
        BackendCommand::DeleteMailbox { name, .. } => {
            let _ = resp_tx.send(BackendResponse::MailboxDeleted {
                name: name.clone(),
                result: Err(offline_error("not available", reason)),
            });
        }
        BackendCommand::QueryThreadEmails { thread_id } => {
            let result = if let Some(cache) = cache {
                let emails = cache.get_thread_emails(thread_id);
                if emails.iter().any(Email::is_summary) {
                    Err(offline_error("message bodies not cached", reason))
                } else {
                    Ok(emails)
                }
            } else {
                Err(offline_error("cache unavailable", reason))
            };
            let _ = resp_tx.send(BackendResponse::ThreadEmails {
                thread_id: thread_id.clone(),
                emails: result,
            });
        }
        BackendCommand::MarkMailboxRead {
            mailbox_id,
            mailbox_name,
        } => {
            let op = QueuedMutation::MarkMailboxRead {
                mailbox_id: mailbox_id.clone(),
                mailbox_name: mailbox_name.clone(),
                email_ids: Some(
                    cache
                        .as_ref()
                        .and_then(|c| c.get_mailbox_emails(mailbox_id))
                        .unwrap_or_default()
                        .into_iter()
                        .map(|email| email.id)
                        .collect(),
                ),
            };
            let local_updated = cache
                .as_ref()
                .and_then(|c| c.get_mailbox_emails(mailbox_id))
                .map(|emails| {
                    emails
                        .iter()
                        .filter(|e| !e.keywords.contains_key("$seen"))
                        .count()
                })
                .unwrap_or(0);
            let result = queue_offline(cache.as_ref(), &op, reason);
            let _ = resp_tx.send(BackendResponse::MailboxMarkedRead {
                mailbox_id: mailbox_id.clone(),
                mailbox_name: mailbox_name.clone(),
                updated: local_updated,
                result: result.map(|_| ()),
            });
        }
        BackendCommand::GetEmailRawHeaders { id } => {
            let _ = resp_tx.send(BackendResponse::EmailRawHeaders {
                id: id.clone(),
                result: Err(offline_error("not available", reason)),
            });
        }
        BackendCommand::GetEmailRaw { id } => {
            let _ = resp_tx.send(BackendResponse::EmailRaw {
                id: id.clone(),
                result: Err(offline_error("not available", reason)),
            });
        }
        BackendCommand::DownloadAttachment {
            name, content_type, ..
        } => {
            let _ = resp_tx.send(BackendResponse::AttachmentDownloaded {
                name: name.clone(),
                content_type: std::mem::take(content_type),
                result: Err(offline_error("not available", reason)),
            });
        }
        BackendCommand::FetchPicture {
            email_id, blob_id, ..
        } => {
            let _ = resp_tx.send(BackendResponse::PictureFetched {
                email_id: std::mem::take(email_id),
                blob_id: std::mem::take(blob_id),
                result: Err(PictureUnavailable),
            });
        }
        BackendCommand::SendDraft { path } => {
            let _ = resp_tx.send(BackendResponse::DraftSent {
                path: path.clone(),
                result: Err(offline_error("cannot send", reason)),
            });
        }
        // Attaching is local: offline it is bounded by the fetch service's
        // request bound, the server's own not known.
        BackendCommand::AttachFile {
            draft,
            sidecar,
            source,
        } => {
            let _ = resp_tx.send(BackendResponse::FileAttached {
                draft: draft.clone(),
                source: source.clone(),
                result: attach_file(draft, sidecar.as_deref(), source, crate::attach::CEILING),
            });
        }
        BackendCommand::PreviewRetentionExpiry { .. } => {
            let _ = resp_tx.send(BackendResponse::RetentionPreview {
                result: Err(offline_error("not available", reason)),
            });
        }
        BackendCommand::ExecuteRetentionExpiry { policies } => {
            let op = QueuedMutation::ExecuteRetentionExpiry {
                policies: policies.iter().map(RetentionPolicySnapshot::from).collect(),
            };
            let result = queue_offline(cache.as_ref(), &op, reason);
            let _ = resp_tx.send(BackendResponse::RetentionExecuted {
                result: result.map(|_| RetentionExecutionResult {
                    deleted: 0,
                    kept: 0,
                    failed_batches: Vec::new(),
                }),
            });
        }
        BackendCommand::PreviewRulesForMailbox {
            mailbox_id,
            mailbox_name,
            ..
        } => {
            let _ = resp_tx.send(BackendResponse::RulesDryRun {
                mailbox_id: mailbox_id.clone(),
                mailbox_name: mailbox_name.clone(),
                result: Err(offline_error("not available", reason)),
            });
        }
        BackendCommand::RunRulesForMailbox {
            mailbox_id,
            mailbox_name,
            ..
        } => {
            let op = QueuedMutation::RunRulesForMailbox {
                mailbox_id: mailbox_id.clone(),
            };
            let result = queue_offline(cache.as_ref(), &op, reason);
            let _ = resp_tx.send(BackendResponse::RulesRun {
                mailbox_id: mailbox_id.clone(),
                mailbox_name: mailbox_name.clone(),
                result: result.map(|_| RulesRunResult {
                    scanned: 0,
                    matched_rules: 0,
                    actions: 0,
                }),
            });
        }
        BackendCommand::TrainMessage { spam, .. } => {
            // Training fetches the raw message over the network; unavailable offline.
            let _ = resp_tx.send(BackendResponse::MessageTrained {
                spam: *spam,
                result: Err(offline_error("training requires a connection", reason)),
            });
        }
        BackendCommand::TrainMailbox { spam, .. } => {
            let _ = resp_tx.send(BackendResponse::MailboxTrained {
                spam: *spam,
                result: Err(offline_error("training requires a connection", reason)),
            });
        }
        BackendCommand::ClassifyMailbox { .. } => {
            let _ = resp_tx.send(BackendResponse::MailboxClassified {
                result: Err(offline_error(
                    "classification requires a connection",
                    reason,
                )),
            });
        }
        BackendCommand::ClassifyMessage { id, .. } => {
            let _ = resp_tx.send(BackendResponse::MessageClassified {
                id: id.clone(),
                result: Err(offline_error(
                    "classification requires a connection",
                    reason,
                )),
            });
        }
    }
    true
}

#[allow(clippy::too_many_arguments)]
fn execute_remote_mutation(
    client: &JmapClient,
    op: &QueuedMutation,
    cached_mailboxes: &mut Vec<Mailbox>,
    rules: &[CompiledRule],
    custom_headers: &[String],
    my_email_regex: &UserRegex,
    cache: Option<&Cache>,
) -> Result<Applied, String> {
    let done = match op {
        QueuedMutation::MarkRead { id, .. } => {
            client.mark_email_read(id).map_err(|e| e.to_string())
        }
        QueuedMutation::MarkUnread { id, .. } => {
            client.mark_email_unread(id).map_err(|e| e.to_string())
        }
        QueuedMutation::SetFlagged { id, flagged, .. } => client
            .set_email_flagged(id, *flagged)
            .map_err(|e| e.to_string()),
        QueuedMutation::MoveEmail {
            id, to_mailbox_id, ..
        } => client
            .move_email(id, to_mailbox_id)
            .map_err(|e| e.to_string()),
        QueuedMutation::MoveThread {
            thread_id,
            to_mailbox_id,
            ..
        } => {
            let emails = client
                .query_thread_emails(thread_id)
                .map_err(|e| e.to_string())?;
            for email in emails {
                client
                    .move_email(&email.id, to_mailbox_id)
                    .map_err(|e| e.to_string())?;
            }
            Ok(())
        }
        QueuedMutation::DestroyEmail {
            id,
            mailbox_id: Some(mailbox_id),
            ..
        } => return destroy_in(client, cache, mailbox_id, id),
        QueuedMutation::DestroyEmail {
            id,
            mailbox_id: None,
            ..
        } => client
            .destroy_emails(std::slice::from_ref(id))
            .map_err(|e| e.to_string()),
        QueuedMutation::DestroyThread { thread_id, .. } => {
            let emails = client
                .query_thread_emails(thread_id)
                .map_err(|e| e.to_string())?;
            let ids: Vec<String> = emails.into_iter().map(|e| e.id).collect();
            client.destroy_emails(&ids).map_err(|e| e.to_string())
        }
        QueuedMutation::MarkThreadRead { email_ids, .. } => {
            if email_ids.is_empty() {
                Ok(())
            } else {
                client
                    .mark_emails_read(email_ids)
                    .map_err(|e| e.to_string())
            }
        }
        QueuedMutation::MarkMailboxRead {
            mailbox_id,
            email_ids,
            ..
        } => {
            let ids = match email_ids {
                Some(ids) => ids.clone(),
                None => fetch_all_mailbox_email_ids(client, mailbox_id)?,
            };
            if ids.is_empty() {
                Ok(())
            } else {
                client.mark_emails_read(&ids).map_err(|e| e.to_string())
            }
        }
        QueuedMutation::RuleActions { actions } => {
            for action in actions {
                execute_remote_mutation(
                    client,
                    action,
                    cached_mailboxes,
                    rules,
                    custom_headers,
                    my_email_regex,
                    cache,
                )?;
            }
            Ok(())
        }
        QueuedMutation::RunRulesForMailbox { mailbox_id } => {
            // Offline-replay path: skip spam scoring (None); the model and config
            // are only threaded into the live command handlers below.
            run_rules_for_mailbox(
                client,
                cached_mailboxes,
                rules,
                custom_headers,
                my_email_regex,
                mailbox_id,
                cache,
                None,
                None,
            )?;
            Ok(())
        }
        QueuedMutation::ExecuteRetentionExpiry { policies } => {
            let policies: Vec<RetentionPolicyConfig> =
                policies.iter().map(RetentionPolicyConfig::from).collect();
            let done = expire_mail(
                client,
                &policies,
                cached_mailboxes,
                rules,
                custom_headers,
                my_email_regex,
                cache,
            )?;
            done.failed_batches.into_iter().next().map_or(Ok(()), Err)
        }
    };
    done.map(|()| Applied::Done)
}

/// What became of a queued change. Either way its entry has done its work.
enum Applied {
    Done,
    /// Nothing was deleted: the message was no longer in the folder the
    /// deletion was asked in. The cache has it where it is now.
    LeftFolder,
}

const LEFT_FOLDER: &str = "the message was moved out of this folder, so it was kept";

/// Deletes the message if it is still in the folder. The cache may have
/// dropped it when the deletion was asked, so one that is kept is put back.
fn destroy_in(
    client: &JmapClient,
    cache: Option<&Cache>,
    mailbox_id: &str,
    id: &str,
) -> Result<Applied, String> {
    let kept = client
        .destroy_email_in(mailbox_id, id)
        .map_err(|e| e.to_string())?;
    let Some(email) = kept else {
        return Ok(Applied::Done);
    };
    if cache.is_some_and(|cache| !cache.place_email(email)) {
        return Err("the kept message could not be put back in the cache".into());
    }
    Ok(Applied::LeftFolder)
}

/// Deletes the mail the rules no longer keep. A message that is kept or
/// cannot be asked about does not hold up the others.
#[allow(clippy::too_many_arguments)]
fn expire_mail(
    client: &JmapClient,
    policies: &[RetentionPolicyConfig],
    cached_mailboxes: &mut Vec<Mailbox>,
    rules: &[CompiledRule],
    custom_headers: &[String],
    my_email_regex: &UserRegex,
    cache: Option<&Cache>,
) -> Result<RetentionExecutionResult, String> {
    let candidates = collect_retention_candidates(client, cached_mailboxes, policies)?;
    let mut done = RetentionExecutionResult::default();
    for op in &queued_mutations_for_retention(&candidates) {
        match process_online_mutation(
            client,
            op,
            cached_mailboxes,
            rules,
            custom_headers,
            my_email_regex,
            cache,
            true,
        ) {
            Ok(Outcome::Confirmed | Outcome::Deferred(_)) => done.deleted += 1,
            Ok(Outcome::Kept) => done.kept += 1,
            Err(e) => done.failed_batches.push(e),
        }
    }
    Ok(done)
}

#[allow(clippy::too_many_arguments)]
fn execute_queued_mutation(
    seq: u64,
    client: &JmapClient,
    op: &QueuedMutation,
    cached_mailboxes: &mut Vec<Mailbox>,
    rules: &[CompiledRule],
    custom_headers: &[String],
    my_email_regex: &UserRegex,
    cache: Option<&Cache>,
) -> Result<Applied, String> {
    let mut pending = op.clone();
    if let QueuedMutation::RunRulesForMailbox { mailbox_id } = &pending {
        let mut actions = Vec::new();
        run_rules_for_mailbox(
            client,
            cached_mailboxes,
            rules,
            custom_headers,
            my_email_regex,
            mailbox_id,
            cache,
            None,
            Some(&mut actions),
        )?;
        pending = QueuedMutation::RuleActions { actions };
        if let Some(cache) = cache {
            cache.replace_queued_operation(seq, &pending.to_json().to_vec())?;
        }
    }
    if let QueuedMutation::RuleActions { actions } = &pending {
        let completed = cache
            .map(|cache| cache.queued_progress(seq))
            .transpose()?
            .unwrap_or(0);
        let remaining = actions
            .get(completed..)
            .ok_or("invalid queued action cursor")?;
        for (offset, action) in remaining.iter().enumerate() {
            let result = execute_remote_mutation(
                client,
                action,
                cached_mailboxes,
                rules,
                custom_headers,
                my_email_regex,
                cache,
            );
            result?;
            if let Some(cache) = cache {
                let next = completed
                    .checked_add(offset)
                    .and_then(|value| value.checked_add(1))
                    .ok_or("queued progress overflow")?;
                cache.advance_queued_operation(seq, next)?;
            }
        }
        return Ok(Applied::Done);
    }
    if let QueuedMutation::MarkMailboxRead {
        mailbox_id,
        email_ids,
        ..
    } = &mut pending
    {
        if email_ids.is_none() {
            // Old queues have no selection. Freeze their first replay selection.
            *email_ids = Some(fetch_all_mailbox_email_ids(client, mailbox_id)?);
            if let Some(cache) = cache {
                cache.replace_queued_operation(seq, &pending.to_json().to_vec())?;
            }
        }
    }
    let ids = match &pending {
        QueuedMutation::MarkMailboxRead {
            email_ids: Some(ids),
            ..
        }
        | QueuedMutation::MarkThreadRead { email_ids: ids, .. } => Some(ids.clone()),
        _ => None,
    };
    if let Some(ids) = ids {
        return client
            .mark_emails_read_progress(&ids, |confirmed| {
                if confirmed.is_empty() {
                    return Ok(());
                }
                let confirmed: std::collections::HashSet<_> = confirmed.iter().collect();
                match &mut pending {
                    QueuedMutation::MarkMailboxRead {
                        email_ids: Some(ids),
                        ..
                    }
                    | QueuedMutation::MarkThreadRead { email_ids: ids, .. } => {
                        ids.retain(|id| !confirmed.contains(id));
                    }
                    _ => {}
                }
                if let Some(cache) = cache {
                    cache.replace_queued_operation(seq, &pending.to_json().to_vec())?;
                }
                Ok(())
            })
            .map(|()| Applied::Done)
            .map_err(|e| e.to_string());
    }
    execute_remote_mutation(
        client,
        op,
        cached_mailboxes,
        rules,
        custom_headers,
        my_email_regex,
        cache,
    )
}

#[allow(clippy::too_many_arguments)]
fn replay_queued_mutations(
    client: &JmapClient,
    cached_mailboxes: &mut Vec<Mailbox>,
    rules: &[CompiledRule],
    custom_headers: &[String],
    my_email_regex: &UserRegex,
    cache: &Cache,
) {
    if client.is_read_only() {
        log_info!("[Backend] read-only account: queued mutations retained without replay");
        return;
    }
    let queued = cache.queued_operations();
    if queued.is_empty() {
        return;
    }
    log_info!(
        "[Backend] Replaying {} queued offline operation(s)",
        queued.len()
    );

    for (seq, payload) in &queued {
        let Ok(mut op) = td_json::parse_slice(payload)
            .map_err(|e| e.to_string())
            .and_then(|value| QueuedMutation::from_json(&value))
        else {
            continue;
        };
        if let QueuedMutation::MarkMailboxRead {
            mailbox_id,
            email_ids,
            ..
        } = &mut op
        {
            if email_ids.is_none() {
                let result = fetch_all_mailbox_email_ids(client, mailbox_id).map(|ids| {
                    *email_ids = Some(ids);
                });
                let result = result
                    .and_then(|()| cache.replace_queued_operation(*seq, &op.to_json().to_vec()));
                if let Err(error) = result {
                    log_warn!("[Backend] legacy mailbox selection deferred: {}", error);
                    return;
                }
            }
        }
    }
    for (seq, _) in queued {
        let Some(payload) = cache.queued_operation(seq) else {
            continue;
        };
        let parsed = td_json::parse_slice(&payload)
            .map_err(|e| e.to_string())
            .and_then(|value| QueuedMutation::from_json(&value));
        let op = match parsed {
            Ok(op) => op,
            Err(e) => {
                log_warn!(
                    "[Backend] dropping malformed queued op seq={} parse error={}",
                    seq,
                    e
                );
                let _ = cache.remove_queued_operation(seq);
                continue;
            }
        };

        let result = execute_queued_mutation(
            seq,
            client,
            &op,
            cached_mailboxes,
            rules,
            custom_headers,
            my_email_regex,
            Some(cache),
        );

        match result {
            Ok(Applied::Done) => {
                if matches!(
                    op,
                    QueuedMutation::MoveEmail { .. }
                        | QueuedMutation::MarkRead { .. }
                        | QueuedMutation::MarkUnread { .. }
                        | QueuedMutation::SetFlagged { .. }
                        | QueuedMutation::DestroyEmail { .. }
                ) {
                    apply_local_mutation(Some(cache), &op);
                }
                let _ = cache.remove_queued_operation(seq);
            }
            Ok(Applied::LeftFolder) => {
                log_warn!(
                    "[Backend] queued deletion of seq={} kept its message: {}",
                    seq,
                    LEFT_FOLDER
                );
                let _ = cache.remove_queued_operation(seq);
            }
            Err(e) => {
                log_warn!(
                    "[Backend] queue replay stopped at seq={} kind={:?}: {}",
                    seq,
                    op,
                    e
                );
                break;
            }
        }
    }
}

const BACKGROUND_BODIES_MAX: usize = 1024;

#[derive(Default)]
struct BackgroundBodies(VecDeque<String>);

impl BackgroundBodies {
    fn queue(&mut self, emails: &[Email]) {
        for email in emails.iter().filter(|email| email.is_summary()) {
            if self.0.contains(&email.id) {
                continue;
            }
            if self.0.len() == BACKGROUND_BODIES_MAX {
                self.0.pop_front();
            }
            self.0.push_back(email.id.clone());
        }
    }

    fn warm_one(&mut self, client: &JmapClient, cache: &Cache) {
        let Some(id) = self.0.pop_front() else {
            return;
        };
        if !cache.get_email(&id).is_some_and(|email| email.is_summary()) {
            return;
        }
        let started = std::time::Instant::now();
        let result = client.get_email(&id).map_err(|error| error.to_string());
        let result = result.and_then(|email| match email {
            Some(email) if email.id == id => cache.fill_cached_body(&email),
            _ => Ok(false),
        });
        match result {
            Ok(stored) => log_debug!(
                "[Backend] offline_body stored={} elapsed_ms={} pending={}",
                stored,
                started.elapsed().as_millis(),
                self.0.len()
            ),
            Err(error) => {
                // A failing connection must not be retried for every queued ID.
                self.0.clear();
                log_warn!("[Backend] offline body caching paused: {}", error);
            }
        }
    }
}

fn account_access(
    client: Option<&JmapClient>,
    cache: Option<&Cache>,
    response: &mpsc::Sender<BackendResponse>,
    previous: bool,
) -> bool {
    let read_only = client.map_or_else(
        || cache.is_some_and(Cache::is_read_only),
        JmapClient::is_read_only,
    );
    if let (Some(_), Some(cache)) = (client, cache) {
        if let Err(error) = cache.put_read_only(read_only) {
            log_warn!("[Backend] {}", error);
        }
    }
    if read_only || read_only != previous {
        let _ = response.send(BackendResponse::AccountReadOnly(read_only));
    }
    read_only
}

#[allow(clippy::too_many_arguments)]
fn backend_loop(
    client: Option<JmapClient>,
    connecting: bool,
    cmd_rx: mpsc::Receiver<BackendCommand>,
    resp_tx: &mpsc::Sender<BackendResponse>,
    mut watcher: Option<&mut crate::jmap::events::Watch<'_, '_>>,
    rules: Arc<Vec<CompiledRule>>,
    custom_headers: Arc<Vec<String>>,
    rules_mailbox_regex: Arc<UserRegex>,
    my_email_regex: Arc<UserRegex>,
    cache: Option<Cache>,
    reopen: Option<String>,
    spam_config: SpamConfig,
    spam_model: SharedModel,
) {
    let mut cached_mailboxes: Vec<Mailbox> = Vec::new();
    let mut command_seq: u64 = 0;
    let mut client = client;
    if let Some(watcher) = watcher.as_deref_mut() {
        watcher.select(client.as_mut().and_then(|client| client.events.take()));
    }
    let mut connecting = connecting;
    let mut cache = cache;
    let mut read_only = account_access(client.as_ref(), cache.as_ref(), resp_tx, false);
    // What arrived while the connection was pending, answered in order
    // once it is decided: nothing is answered from the cache that the
    // connection then supersedes, and no fetch fails as offline while
    // the client is connecting.
    let mut held: VecDeque<BackendCommand> = VecDeque::new();
    let mut background_bodies = BackgroundBodies::default();
    // Why the loop is offline, when a connection was tried and failed:
    // named in every answer served from the cache until one is made.
    let mut offline_reason: Option<String> = None;
    if let Some(cache) = cache.as_ref() {
        if let Some(mboxes) = cache.get_mailboxes() {
            cached_mailboxes = mboxes;
        }
    }
    if let (Some(client), Some(cache)) = (client.as_ref(), cache.as_ref()) {
        replay_queued_mutations(
            client,
            &mut cached_mailboxes,
            &rules,
            &custom_headers,
            &my_email_regex,
            cache,
        );
    }

    loop {
        let cmd = match held.pop_front() {
            Some(cmd) if !connecting => cmd,
            Some(cmd) => {
                held.push_front(cmd);
                match cmd_rx.recv() {
                    Ok(cmd) => cmd,
                    Err(_) => break,
                }
            }
            None => {
                if !connecting && !background_bodies.0.is_empty() {
                    if let (Some(client), Some(cache)) = (client.as_ref(), cache.as_ref()) {
                        match cmd_rx.try_recv() {
                            Ok(cmd) => held.push_back(cmd),
                            Err(mpsc::TryRecvError::Disconnected) => break,
                            Err(mpsc::TryRecvError::Empty) => {
                                background_bodies.warm_one(client, cache);
                            }
                        }
                        continue;
                    }
                }
                match cmd_rx.recv() {
                    Ok(cmd) => cmd,
                    Err(_) => break,
                }
            }
        };
        command_seq = command_seq.wrapping_add(1);

        // A store another handle held when this backend started (a second
        // td-mail on the same account) is opened once it is free: tried
        // before each command, blocking nothing, until it is.
        if cache.is_none() {
            if let Some(name) = reopen.as_deref() {
                if let Ok(opened) = Cache::open(name) {
                    log_info!(
                        "[Backend] Opened cache for account '{}' once it was free",
                        name
                    );
                    if cached_mailboxes.is_empty() {
                        if let Some(mboxes) = opened.get_mailboxes() {
                            cached_mailboxes = mboxes;
                        }
                    }
                    // Online already: what the store queued (the previous
                    // backend's, on its way out) is replayed now, as it
                    // would have been had the store been there at connect.
                    if let Some(client) = client.as_ref() {
                        replay_queued_mutations(
                            client,
                            &mut cached_mailboxes,
                            &rules,
                            &custom_headers,
                            &my_email_regex,
                            &opened,
                        );
                    }
                    cache = Some(opened);
                    read_only = account_access(client.as_ref(), cache.as_ref(), resp_tx, read_only);
                }
            }
        }

        // The connection's decision lands here once the connector has it;
        // the loop is offline until a connection lands and online from
        // then on, replaying what the cache queued as a backend started
        // online replays it.
        match cmd {
            BackendCommand::DesktopSearch(query, until, reply) => {
                let mut out = td_ui::window::FrameText::default();
                let text = if let Some(cache) = cache.as_ref() {
                    cache.desktop_search(&query, &mut out, until);
                    out.as_str()
                } else {
                    "Cache unavailable"
                };
                let admission = td_alloc::Alloc::UNLIMITED;
                if let Ok(text) = td_alloc::string_in(&admission, text) {
                    let _ = reply.try_send(text);
                }
                continue;
            }
            BackendCommand::Connect(mut connected) => {
                if let Some(watcher) = watcher.as_deref_mut() {
                    watcher.select(connected.events.take());
                }
                background_bodies.0.clear();
                log_info!("[Backend] cmd#{} Connect", command_seq);
                read_only = account_access(Some(&connected), cache.as_ref(), resp_tx, read_only);
                if let Some(cache) = cache.as_ref() {
                    replay_queued_mutations(
                        &connected,
                        &mut cached_mailboxes,
                        &rules,
                        &custom_headers,
                        &my_email_regex,
                        cache,
                    );
                }
                // A reconnect over a client the views were served by
                // fetches the folders again, so what they show is the
                // new connection's.
                if client.is_some() {
                    held.push_back(BackendCommand::FetchMailboxes {
                        origin: "reconnected".to_string(),
                    });
                }
                client = Some(*connected);
                connecting = false;
                offline_reason = None;
                continue;
            }
            BackendCommand::ConnectFailed(reason) => {
                log_info!("[Backend] cmd#{} ConnectFailed: {}", command_seq, reason);
                connecting = false;
                if client.is_none() {
                    offline_reason = Some(reason);
                }
                continue;
            }
            // A backend with a client goes on serving with it while the
            // new connection is made, and swaps it in on `Connect`; one
            // without holds until the connection is decided.
            BackendCommand::Connecting => {
                log_info!("[Backend] cmd#{} Connecting", command_seq);
                connecting = client.is_none();
                continue;
            }
            BackendCommand::Shutdown if connecting => {
                // What was held is answered from the cache on the way out,
                // as it would have been had the connection failed: a
                // mutation is queued there, durably, rather than dropped.
                for cmd in held.drain(..) {
                    command_seq = command_seq.wrapping_add(1);
                    handle_offline_command(
                        cmd,
                        resp_tx,
                        &cache,
                        &mut cached_mailboxes,
                        command_seq,
                        offline_reason.as_deref(),
                    );
                }
                break;
            }
            BackendCommand::Shutdown => break,
            cmd if connecting => {
                // Numbered when served. A fetch of the mailboxes behind
                // another is the same fetch, so a burst holds one.
                command_seq = command_seq.wrapping_sub(1);
                let same_fetch = matches!(cmd, BackendCommand::FetchMailboxes { .. })
                    && matches!(held.back(), Some(BackendCommand::FetchMailboxes { .. }));
                if !same_fetch {
                    held.push_back(cmd);
                }
                continue;
            }
            _ => {}
        }

        if client.is_none() {
            if handle_offline_command(
                cmd,
                resp_tx,
                &cache,
                &mut cached_mailboxes,
                command_seq,
                offline_reason.as_deref(),
            ) {
                continue;
            } else {
                break; // Shutdown
            }
        }

        // Offline is `client.is_none()`, so this arm always has one. A `let
        // else` says that to the compiler; stopping is the graceful answer if
        // the two ever drift apart, since every command here needs a client.
        let Some(client) = client.as_ref() else {
            log_error!("[Backend] online loop reached without a client; stopping");
            break;
        };

        match cmd {
            BackendCommand::FetchMailboxes { .. } | BackendCommand::RefreshMailboxes(_) => {
                let origin = if let BackendCommand::FetchMailboxes { ref origin } = cmd {
                    origin.as_str()
                } else if matches!(
                    cmd,
                    BackendCommand::RefreshMailboxes(MailboxRefresh::Changes)
                ) {
                    if let Some(watcher) = watcher.as_deref_mut() {
                        watcher.refresh_started();
                    }
                    "mailbox change"
                } else {
                    "folder counts"
                };
                log_info!(
                    "[Backend] cmd#{} FetchMailboxes origin='{}'",
                    command_seq,
                    origin
                );

                // For TUI, serve cached mailboxes instantly then follow with live data.
                // CLI expects one response per command, so skip the cached pre-response there.
                if matches!(cmd, BackendCommand::FetchMailboxes { .. })
                    && !origin.starts_with("cli")
                {
                    if let Some(ref cache) = cache {
                        if let Some(cached_mboxes) = cache.get_mailboxes() {
                            if !cached_mboxes.is_empty() {
                                log_info!(
                                    "[Backend] Serving {} cached mailboxes",
                                    cached_mboxes.len()
                                );
                                cached_mailboxes = cached_mboxes.clone();
                                let _ = resp_tx.send(BackendResponse::Mailboxes(Ok(cached_mboxes)));
                            }
                        }
                    }
                }

                let refresh = match cmd {
                    BackendCommand::RefreshMailboxes(kind) => Some(kind),
                    _ => None,
                };
                let result = list_mailboxes(cache.as_ref(), refresh, || {
                    client.get_mailboxes().map_err(|error| error.to_string())
                });
                if let Ok(ref mailboxes) = result {
                    cached_mailboxes = mailboxes.clone();
                }
                let _ = resp_tx.send(if let BackendCommand::RefreshMailboxes(kind) = cmd {
                    BackendResponse::RefreshedMailboxes(kind, result)
                } else {
                    BackendResponse::Mailboxes(result)
                });
            }
            BackendCommand::CreateMailbox { name } => {
                let result = client
                    .create_mailbox(&name)
                    .map(|_| ())
                    .map_err(|e| e.to_string());
                if result.is_ok() {
                    if let Ok(mailboxes) = client.get_mailboxes() {
                        cached_mailboxes = mailboxes;
                        if let Some(ref cache) = cache {
                            cache.put_mailboxes(&cached_mailboxes);
                        }
                    }
                }
                let _ = resp_tx.send(BackendResponse::MailboxCreated { name, result });
            }
            BackendCommand::EditMailbox { id, edit, named } => {
                let result = edit_folder(
                    client,
                    cache.as_ref(),
                    &mut cached_mailboxes,
                    &rules,
                    (&id, &edit, named),
                );
                let _ = resp_tx.send(BackendResponse::MailboxEdited(result));
            }
            BackendCommand::DeleteMailbox { id, name } => {
                let result = client.delete_mailbox(&id).map_err(|e| e.to_string());
                if result.is_ok() {
                    if let Ok(mailboxes) = client.get_mailboxes() {
                        cached_mailboxes = mailboxes;
                        if let Some(ref cache) = cache {
                            cache.put_mailboxes(&cached_mailboxes);
                        }
                    }
                }
                let _ = resp_tx.send(BackendResponse::MailboxDeleted { name, result });
            }
            BackendCommand::QueryEmails {
                search_id,
                origin,
                mailbox_id,
                page_size,
                position,
                search_query,
                search_from,
                received_after,
                received_before,
            } => {
                log_info!(
                    "[Backend] cmd#{} QueryEmails origin='{}' mailbox_id='{}' page_size={} position={} search={} after={:?} before={:?}",
                    command_seq,
                    origin,
                    mailbox_id,
                    page_size,
                    position,
                    search_query.is_some(),
                    received_after,
                    received_before
                );

                // For TUI open flows, serve cached mailbox emails immediately so
                // folder open is instant. CLI expects one response per command.
                let can_serve_cached_first = origin != CHANGED_EMAILS
                    && !origin.starts_with("cli")
                    && position == 0
                    && search_query.is_none()
                    && received_after.is_none()
                    && received_before.is_none();
                if can_serve_cached_first {
                    if let Some(ref cache) = cache {
                        if let Some(cached_emails) = cache.get_mailbox_emails(&mailbox_id) {
                            let cached_total = cached_mailboxes
                                .iter()
                                .find(|m| m.id == mailbox_id)
                                .map(|m| m.total_emails);
                            let cached_loaded = cached_emails.len() as u32;
                            let _ = resp_tx.send(BackendResponse::Emails {
                                pushed: false,
                                search_skipped: 0,
                                search_next: None,
                                filtered: false,
                                search_id,
                                mailbox_id: mailbox_id.clone(),
                                emails: Ok(cached_emails),
                                total: cached_total,
                                position: 0,
                                loaded: cached_loaded,
                                thread_counts: HashMap::new(),
                            });
                        }
                    }
                }

                let mut rule_failure = None;
                let query_started = std::time::Instant::now();
                let result = (|| {
                    let ask = |limit, position, from: Option<&str>| {
                        let search = search_query.as_deref().map(|text| Search { text, from });
                        let received = (received_after.as_deref(), received_before.as_deref());
                        let total = origin == CHANGED_EMAILS;
                        client.query_emails(&mailbox_id, limit, position, search, received, total)
                    };
                    let page = || {
                        let admission = td_alloc::Alloc::UNLIMITED;
                        let mut query = ask(page_size, position, search_from.as_deref())?;
                        // The command line waits for the whole page, however long
                        // the search takes. A window shows what there is and asks on.
                        while origin.starts_with("cli") {
                            let loaded = query.ids.len() as u32;
                            let from = match query.search_next.take() {
                                Some(Next::At(from)) if loaded < page_size => from,
                                _ => break,
                            };
                            let at = query.position.saturating_add(loaded);
                            let more = ask(page_size - loaded, at, Some(&from))?;
                            for id in more.ids {
                                td_alloc::push_in(&admission, &mut query.ids, id)
                                    .map_err(|_| JmapError::Memory)?;
                            }
                            query.search_skipped =
                                query.search_skipped.saturating_add(more.search_skipped);
                            query.search_next = more.search_next;
                        }
                        Ok(query)
                    };
                    let query = page().map_err(|e: JmapError| e.to_string())?;
                    let total = query.total;
                    let search_skipped = query.search_skipped;
                    let search_next = query.search_next;
                    let position = query.position;
                    let loaded = query.ids.len() as u32;
                    let mailbox_name = cached_mailboxes
                        .iter()
                        .find(|m| m.id.as_str() == mailbox_id.as_str())
                        .map(|m| m.name.clone())
                        .unwrap_or_default();
                    let rule_scope = !client.is_read_only()
                        && !rules.is_empty()
                        && rules_mailbox_regex.is_match(&mailbox_name);
                    let pending_writes = cache.as_ref().is_some_and(Cache::has_queued_operations);
                    if rule_scope && pending_writes {
                        rule_failure = Some(
                            "Automatic filing paused: pending changes need reconnect replay"
                                .to_string(),
                        );
                    }
                    let apply_rules = rule_scope
                        && !pending_writes
                        && cache
                            .as_ref()
                            .is_none_or(|cache| !cache.filter_unprocessed(&query.ids).is_empty());
                    let mut emails = if query.ids.is_empty() {
                        Ok(Vec::new())
                    } else {
                        if (origin == "cli.summaries" || !origin.starts_with("cli")) && !apply_rules
                        {
                            let mut summaries = Vec::new();
                            let preview_size = if can_serve_cached_first {
                                query.ids.len().min(EMAIL_GET_CHUNK_SIZE)
                            } else {
                                0
                            };
                            let first = query
                                .ids
                                .get(..preview_size)
                                .ok_or("Invalid preview range")?;
                            let remaining = query
                                .ids
                                .get(preview_size..)
                                .ok_or("Invalid summary range")?;
                            for (index, chunk) in [first, remaining]
                                .into_iter()
                                .filter(|ids| !ids.is_empty())
                                .enumerate()
                            {
                                summaries.extend(
                                    client
                                        .get_email_summaries(chunk)
                                        .map_err(|e| e.to_string())?,
                                );
                                if index == 0
                                    && can_serve_cached_first
                                    && position == 0
                                    && !summaries.is_empty()
                                {
                                    let preview_count = summaries.len().min(EMAIL_GET_CHUNK_SIZE);
                                    let _ = resp_tx.send(BackendResponse::EmailListPreview {
                                        mailbox_id: mailbox_id.clone(),
                                        emails: summaries
                                            .iter()
                                            .take(preview_count)
                                            .cloned()
                                            .collect(),
                                        total,
                                    });
                                    log_info!(
                                        "[Backend] cmd#{} first_summaries={} elapsed_ms={}",
                                        command_seq,
                                        preview_count,
                                        query_started.elapsed().as_millis()
                                    );
                                }
                            }
                            Ok(summaries)
                        } else {
                            fetch_emails_chunked(client, &query.ids, &custom_headers)
                        }
                    }?;

                    // Cache fetched emails
                    if let Some(ref cache) = cache {
                        cache.put_emails(&emails);
                        // Update mailbox index for first-page non-search queries
                        if position == 0
                            && search_query.is_none()
                            && received_after.is_none()
                            && received_before.is_none()
                        {
                            let ids: Vec<String> = emails.iter().map(|e| e.id.clone()).collect();
                            cache.put_mailbox_index(&mailbox_id, &ids);
                        }
                    }

                    // Apply filtering rules (only to unprocessed emails)
                    if !rules.is_empty() {
                        if apply_rules {
                            let mut emails_for_rules = if let Some(ref cache) = cache {
                                let all_ids: Vec<String> =
                                    emails.iter().map(|e| e.id.clone()).collect();
                                let unprocessed_ids = cache.filter_unprocessed(&all_ids);
                                if unprocessed_ids.len() < emails.len() {
                                    log_info!(
                                        "[Rules] Filtered {}/{} emails as already processed",
                                        emails.len() - unprocessed_ids.len(),
                                        emails.len()
                                    );
                                }
                                let unprocessed_set: HashSet<&str> =
                                    unprocessed_ids.iter().map(|s| s.as_str()).collect();
                                emails
                                    .iter()
                                    .filter(|e| unprocessed_set.contains(e.id.as_str()))
                                    .cloned()
                                    .collect::<Vec<_>>()
                            } else {
                                emails.clone()
                            };

                            emails_for_rules.retain(|email| !email.is_unreadable());
                            let readable_ids: Vec<String> = emails_for_rules
                                .iter()
                                .map(|email| email.id.clone())
                                .collect();
                            let mut durable = true;
                            if !emails_for_rules.is_empty() {
                                let scorer = SpamScorer {
                                    config: &spam_config,
                                    model: &spam_model,
                                };
                                annotate_inbox_spam(
                                    client,
                                    Some(&scorer),
                                    &cached_mailboxes,
                                    &mailbox_id,
                                    &mut emails_for_rules,
                                );
                                let applications = rules::apply_rules(
                                    &rules,
                                    &emails_for_rules,
                                    &cached_mailboxes,
                                    &my_email_regex,
                                );
                                if !applications.is_empty() {
                                    log_info!(
                                        "[Rules] Applying {} rule action(s) to fetched emails in mailbox '{}' (query origin='{}')",
                                        applications.len(),
                                        mailbox_name,
                                        origin
                                    );
                                    let ops = queued_mutations_for_rule_actions(
                                        &applications,
                                        &cached_mailboxes,
                                    );
                                    let mut removed_ids = HashSet::new();
                                    for op in &ops {
                                        match process_online_mutation(
                                            client,
                                            op,
                                            &mut cached_mailboxes,
                                            &rules,
                                            &custom_headers,
                                            &my_email_regex,
                                            cache.as_ref(),
                                            false,
                                        ) {
                                            Ok(Outcome::Confirmed) => {
                                                if let QueuedMutation::MoveEmail { id, .. } = op {
                                                    removed_ids.insert(id.clone());
                                                }
                                            }
                                            Ok(Outcome::Deferred(error)) => {
                                                rule_failure.get_or_insert(format!("Automatic filing pending; reconnect to retry: {error}"));
                                            }
                                            Ok(Outcome::Kept) => {}
                                            Err(error) => {
                                                durable = false;
                                                rule_failure.get_or_insert(format!(
                                                    "Automatic filing failed: {error}"
                                                ));
                                            }
                                        }
                                    }
                                    if !removed_ids.is_empty() {
                                        log_info!(
                                            "[Rules] Filtering {} moved/deleted email(s) from response",
                                            removed_ids.len()
                                        );
                                        emails.retain(|e| !removed_ids.contains(&e.id));
                                    }
                                }
                            }

                            // Pending actions are durable; do not classify or plan them again.
                            if durable {
                                if let Some(ref cache) = cache {
                                    cache.mark_rules_processed(&readable_ids);
                                }
                            }
                        } else {
                            log_debug!(
                                "[Rules] Skipping auto-run for mailbox '{}' (does not match regex '{}')",
                                mailbox_name,
                                rules_mailbox_regex.as_str()
                            );
                        }
                    }

                    // Build thread counts map (unread, total) scoped to current mailbox
                    let mut thread_counts = HashMap::new();
                    let mut thread_ids: Vec<String> =
                        emails.iter().filter_map(|e| e.thread_id.clone()).collect();
                    thread_ids.sort_unstable();
                    thread_ids.dedup();
                    if !thread_ids.is_empty() {
                        if let Ok(threads) = client.get_threads(&thread_ids) {
                            let mut all_email_ids: Vec<String> =
                                threads.iter().flat_map(|t| t.email_ids.clone()).collect();
                            all_email_ids.sort_unstable();
                            all_email_ids.dedup();
                            let keyword_emails = client
                                .get_email_keywords(&all_email_ids)
                                .unwrap_or_default();
                            let email_info: HashMap<String, (bool, bool)> = keyword_emails
                                .iter()
                                .map(|e| {
                                    let seen = e.keywords.contains_key("$seen");
                                    let in_mailbox = e.mailbox_ids.contains_key(&mailbox_id);
                                    (e.id.clone(), (seen, in_mailbox))
                                })
                                .collect();
                            for thread in threads {
                                let in_folder: Vec<&String> = thread
                                    .email_ids
                                    .iter()
                                    .filter(|id| {
                                        email_info
                                            .get(*id)
                                            .map(|(_, in_mb)| *in_mb)
                                            .unwrap_or(false)
                                    })
                                    .collect();
                                let total_count = in_folder.len();
                                let unread_count = in_folder
                                    .iter()
                                    .filter(|id| {
                                        !email_info.get(**id).map(|(seen, _)| *seen).unwrap_or(true)
                                    })
                                    .count();
                                thread_counts
                                    .insert(thread.id.clone(), (unread_count, total_count));
                            }
                        }
                    }

                    Ok((
                        emails,
                        total,
                        position,
                        loaded,
                        thread_counts,
                        search_skipped,
                        search_next,
                    ))
                })();

                let (emails, total, position, loaded, thread_counts, search_skipped, search_next) =
                    match result {
                        Ok((
                            emails,
                            total,
                            position,
                            loaded,
                            thread_counts,
                            search_skipped,
                            search_next,
                        )) => (
                            Ok(emails),
                            total,
                            position,
                            loaded,
                            thread_counts,
                            search_skipped,
                            search_next,
                        ),
                        Err(e) => (Err(e), None, position, 0, HashMap::new(), 0, None),
                    };

                if !origin.starts_with("cli") && cache.is_some() {
                    if let Ok(emails) = &emails {
                        background_bodies.queue(emails);
                    }
                }

                let _ = resp_tx.send(BackendResponse::Emails {
                    pushed: origin == CHANGED_EMAILS,
                    filtered: search_query.is_some()
                        || received_after.is_some()
                        || received_before.is_some(),
                    search_id,
                    search_skipped,
                    search_next,
                    mailbox_id: mailbox_id.clone(),
                    emails,
                    total,
                    position,
                    loaded,
                    thread_counts,
                });
                if let Some(error) = rule_failure {
                    log_warn!("[Rules] {}", error);
                    if !origin.starts_with("cli") {
                        let _ = resp_tx.send(BackendResponse::RulesRun {
                            mailbox_id,
                            mailbox_name: String::new(),
                            result: Err(error),
                        });
                    }
                }
            }
            BackendCommand::QueryThreadEmails { thread_id } => {
                let result = client
                    .query_thread_emails(&thread_id)
                    .map_err(|e| e.to_string());
                let _ = resp_tx.send(BackendResponse::ThreadEmails {
                    thread_id,
                    emails: result,
                });
            }
            BackendCommand::GetEmail { id } => {
                // Check cache first
                let cached_email = cache
                    .as_ref()
                    .and_then(|c| c.get_email(&id))
                    .filter(|email| !email.is_unreadable() && !email.is_summary());
                let result = if let Some(email) = cached_email {
                    log_debug!("[Backend] Cache hit for email {}", id);
                    Ok(email)
                } else {
                    let r = client
                        .get_email(&id)
                        .map_err(|e| e.to_string())
                        .and_then(|opt| opt.ok_or_else(|| "Email not found".to_string()));
                    if let Ok(ref email) = r {
                        if let Some(ref cache) = cache {
                            cache.put_emails(std::slice::from_ref(email));
                        }
                    }
                    r
                };

                let _ = resp_tx.send(BackendResponse::EmailBody {
                    id,
                    result: Box::new(result),
                });
            }
            BackendCommand::GetEmailForReply { id } => {
                let result = client
                    .get_email_for_reply(&id)
                    .map_err(|e| e.to_string())
                    .and_then(|opt| opt.ok_or_else(|| "Email not found".to_string()));

                let _ = resp_tx.send(BackendResponse::EmailForReply {
                    id,
                    result: Box::new(result),
                });
            }
            BackendCommand::MarkEmailRead { op_id, id } => {
                let op = QueuedMutation::MarkRead {
                    op_id,
                    id: id.clone(),
                };
                let result = process_mutation_via_queue(
                    client,
                    &op,
                    &mut cached_mailboxes,
                    &rules,
                    &custom_headers,
                    &my_email_regex,
                    cache.as_ref(),
                )
                .map_err(|msg| {
                    log_warn!("Failed to mark email {} as read: {}", id, msg);
                    msg
                });
                let _ = resp_tx.send(BackendResponse::EmailMutation {
                    op_id,
                    id,
                    action: EmailMutationAction::MarkRead,
                    result,
                });
            }
            BackendCommand::MarkEmailUnread { op_id, id } => {
                let op = QueuedMutation::MarkUnread {
                    op_id,
                    id: id.clone(),
                };
                let result = process_mutation_via_queue(
                    client,
                    &op,
                    &mut cached_mailboxes,
                    &rules,
                    &custom_headers,
                    &my_email_regex,
                    cache.as_ref(),
                )
                .map_err(|msg| {
                    let msg = msg.to_string();
                    log_warn!("Failed to mark email {} as unread: {}", id, msg);
                    msg
                });
                let _ = resp_tx.send(BackendResponse::EmailMutation {
                    op_id,
                    id,
                    action: EmailMutationAction::MarkUnread,
                    result,
                });
            }
            BackendCommand::SetEmailFlagged { op_id, id, flagged } => {
                let op = QueuedMutation::SetFlagged {
                    op_id,
                    id: id.clone(),
                    flagged,
                };
                let result = process_mutation_via_queue(
                    client,
                    &op,
                    &mut cached_mailboxes,
                    &rules,
                    &custom_headers,
                    &my_email_regex,
                    cache.as_ref(),
                )
                .map_err(|msg| {
                    let msg = msg.to_string();
                    log_warn!("Failed to set email {} flagged={}: {}", id, flagged, msg);
                    msg
                });
                let _ = resp_tx.send(BackendResponse::EmailMutation {
                    op_id,
                    id,
                    action: EmailMutationAction::SetFlagged(flagged),
                    result,
                });
            }
            BackendCommand::MoveEmail {
                op_id,
                id,
                to_mailbox_id,
            } => {
                let op = QueuedMutation::MoveEmail {
                    op_id,
                    id: id.clone(),
                    to_mailbox_id: to_mailbox_id.clone(),
                };
                let result = process_mutation_via_queue(
                    client,
                    &op,
                    &mut cached_mailboxes,
                    &rules,
                    &custom_headers,
                    &my_email_regex,
                    cache.as_ref(),
                )
                .map_err(|msg| {
                    let msg = msg.to_string();
                    log_warn!("Failed to move email {}: {}", id, msg);
                    msg
                });
                let _ = resp_tx.send(BackendResponse::EmailMutation {
                    op_id,
                    id,
                    action: EmailMutationAction::Move,
                    result,
                });
            }
            BackendCommand::DestroyEmail {
                op_id,
                id,
                mailbox_id,
            } => {
                let op = QueuedMutation::DestroyEmail {
                    op_id,
                    id: id.clone(),
                    mailbox_id,
                };
                let result = process_mutation_via_queue(
                    client,
                    &op,
                    &mut cached_mailboxes,
                    &rules,
                    &custom_headers,
                    &my_email_regex,
                    cache.as_ref(),
                )
                .map_err(|msg| {
                    let msg = msg.to_string();
                    log_warn!("Failed to destroy email {}: {}", id, msg);
                    msg
                });
                let _ = resp_tx.send(BackendResponse::EmailMutation {
                    op_id,
                    id,
                    action: EmailMutationAction::Destroy,
                    result,
                });
            }
            BackendCommand::MarkMailboxRead {
                mailbox_id,
                mailbox_name,
            } => {
                log_info!(
                    "[Backend] cmd#{} MarkMailboxRead mailbox='{}' mailbox_id='{}'",
                    command_seq,
                    mailbox_name,
                    mailbox_id
                );
                let ids = fetch_all_mailbox_email_ids(client, &mailbox_id);
                let updated = ids.as_ref().map(Vec::len).unwrap_or(0);
                let result = ids.and_then(|ids| {
                    let op = QueuedMutation::MarkMailboxRead {
                        mailbox_id: mailbox_id.clone(),
                        mailbox_name: mailbox_name.clone(),
                        email_ids: Some(ids),
                    };
                    process_mutation_via_queue(
                        client,
                        &op,
                        &mut cached_mailboxes,
                        &rules,
                        &custom_headers,
                        &my_email_regex,
                        cache.as_ref(),
                    )
                });
                let _ = resp_tx.send(BackendResponse::MailboxMarkedRead {
                    mailbox_id,
                    mailbox_name,
                    updated,
                    result: result.map(drop),
                });
            }
            BackendCommand::GetEmailRawHeaders { id } => {
                let result = client
                    .get_email_raw(&id)
                    .map_err(|e| e.to_string())
                    .and_then(|opt| opt.ok_or_else(|| "Email not found".to_string()))
                    .map(|raw| {
                        // Extract just the headers (everything before the first blank line)
                        if let Some(pos) = raw.find("\r\n\r\n") {
                            raw[..pos].to_string()
                        } else if let Some(pos) = raw.find("\n\n") {
                            raw[..pos].to_string()
                        } else {
                            raw
                        }
                    });
                let _ = resp_tx.send(BackendResponse::EmailRawHeaders { id, result });
            }
            BackendCommand::GetEmailRaw { id } => {
                let result = client
                    .get_email_raw(&id)
                    .map_err(|e| e.to_string())
                    .and_then(|opt| opt.ok_or_else(|| "Email not found".to_string()));
                let _ = resp_tx.send(BackendResponse::EmailRaw { id, result });
            }
            BackendCommand::AttachFile {
                draft,
                sidecar,
                source,
            } => {
                log_info!(
                    "[Backend] cmd#{} AttachFile {} to {}",
                    command_seq,
                    source.display(),
                    draft.display()
                );
                let result =
                    attach_file(&draft, sidecar.as_deref(), &source, client.upload_ceiling());
                let _ = resp_tx.send(BackendResponse::FileAttached {
                    draft,
                    source,
                    result,
                });
            }
            BackendCommand::SendDraft { path } => {
                log_info!("[Backend] cmd#{} SendDraft {}", command_seq, path.display());
                let result = send_draft(client, &path);
                if let Err(e) = &result {
                    log_error!("[Backend] SendDraft {} failed: {}", path.display(), e);
                }
                let _ = resp_tx.send(BackendResponse::DraftSent { path, result });
            }
            BackendCommand::DownloadAttachment {
                blob_id,
                name,
                content_type,
                reopen,
            } => {
                let result = (|| {
                    let bytes = client
                        .download_blob(&blob_id, &name, &content_type, None)
                        .map_err(|e| e.to_string())?;

                    let dir = std::env::var("XDG_DOWNLOAD_DIR")
                        .map(std::path::PathBuf::from)
                        .unwrap_or_else(|_| {
                            std::env::var("HOME")
                                .map(std::path::PathBuf::from)
                                .unwrap_or_else(|_| std::env::temp_dir())
                                .join("Downloads")
                        });
                    std::fs::create_dir_all(&dir)
                        .map_err(|e| format!("Failed to create download dir: {}", e))?;
                    save_download(&dir, &name, &bytes, reopen)
                })();

                let _ = resp_tx.send(BackendResponse::AttachmentDownloaded {
                    name,
                    content_type,
                    result,
                });
            }
            BackendCommand::FetchPicture {
                email_id,
                blob_id,
                content_type,
                limit,
            } => {
                let result = fetch_picture(client, &blob_id, &content_type, limit);
                let _ = resp_tx.send(BackendResponse::PictureFetched {
                    email_id,
                    blob_id,
                    result,
                });
            }
            BackendCommand::PreviewRetentionExpiry { policies } => {
                let result = collect_retention_candidates(client, &cached_mailboxes, &policies)
                    .map(|candidates| RetentionPreviewResult { candidates });
                let _ = resp_tx.send(BackendResponse::RetentionPreview { result });
            }
            BackendCommand::ExecuteRetentionExpiry { policies } => {
                let result = expire_mail(
                    client,
                    &policies,
                    &mut cached_mailboxes,
                    &rules,
                    &custom_headers,
                    &my_email_regex,
                    cache.as_ref(),
                );
                let _ = resp_tx.send(BackendResponse::RetentionExecuted { result });
            }
            BackendCommand::PreviewRulesForMailbox {
                origin,
                mailbox_id,
                mailbox_name,
            } => {
                log_info!(
                    "[Backend] cmd#{} PreviewRulesForMailbox origin='{}' mailbox='{}' (full mailbox scan)",
                    command_seq,
                    origin,
                    mailbox_name
                );
                let scorer = SpamScorer {
                    config: &spam_config,
                    model: &spam_model,
                };
                let result = preview_rules_for_mailbox(
                    client,
                    &cached_mailboxes,
                    &rules,
                    &custom_headers,
                    &my_email_regex,
                    &mailbox_id,
                    Some(&scorer),
                );
                let _ = resp_tx.send(BackendResponse::RulesDryRun {
                    mailbox_id,
                    mailbox_name,
                    result,
                });
            }
            BackendCommand::RunRulesForMailbox {
                origin,
                mailbox_id,
                mailbox_name,
            } => {
                log_info!(
                    "[Backend] cmd#{} RunRulesForMailbox origin='{}' mailbox='{}' (full mailbox scan)",
                    command_seq,
                    origin,
                    mailbox_name
                );
                let scorer = SpamScorer {
                    config: &spam_config,
                    model: &spam_model,
                };
                let result = run_rules_for_mailbox(
                    client,
                    &cached_mailboxes,
                    &rules,
                    &custom_headers,
                    &my_email_regex,
                    &mailbox_id,
                    cache.as_ref(),
                    Some(&scorer),
                    None,
                );
                let _ = resp_tx.send(BackendResponse::RulesRun {
                    mailbox_id,
                    mailbox_name,
                    result,
                });
            }
            BackendCommand::TrainMessage {
                origin,
                id,
                spam: is_spam,
            } => {
                log_info!(
                    "[Backend] cmd#{} TrainMessage origin='{}' id={} spam={}",
                    command_seq,
                    origin,
                    id,
                    is_spam
                );
                let label = if is_spam {
                    spam::Label::Spam
                } else {
                    spam::Label::Ham
                };
                let result = train_message(client, &spam_model, &id, label);
                match &result {
                    Ok(()) => {
                        let (spam_count, ham_count) = spam::trained(&spam_model);
                        log_info!(
                            "[Spam] trained {} as {} (model now {} spam / {} ham)",
                            id,
                            if is_spam { "spam" } else { "ham" },
                            spam_count,
                            ham_count
                        )
                    }
                    Err(e) => log_warn!("[Spam] training failed for {}: {}", id, e),
                }
                let _ = resp_tx.send(BackendResponse::MessageTrained {
                    spam: is_spam,
                    result,
                });
            }
            BackendCommand::TrainMailbox {
                origin,
                mailbox_id,
                spam: is_spam,
                limit,
            } => {
                log_info!(
                    "[Backend] cmd#{} TrainMailbox origin='{}' mailbox={} spam={} limit={}",
                    command_seq,
                    origin,
                    mailbox_id,
                    is_spam,
                    limit
                );
                let label = if is_spam {
                    spam::Label::Spam
                } else {
                    spam::Label::Ham
                };
                let result = train_mailbox(client, &spam_model, &mailbox_id, label, limit);
                if let Ok((trained, failed)) = &result {
                    let (spam_count, ham_count) = spam::trained(&spam_model);
                    log_info!(
                        "[Spam] bulk-trained mailbox {}: {} as {}, {} failed (model now {} spam / {} ham)",
                        mailbox_id,
                        trained,
                        if is_spam { "spam" } else { "ham" },
                        failed,
                        spam_count,
                        ham_count
                    );
                }
                let _ = resp_tx.send(BackendResponse::MailboxTrained {
                    spam: is_spam,
                    result,
                });
            }
            BackendCommand::ClassifyMailbox {
                origin,
                mailbox_id,
                limit,
            } => {
                log_info!(
                    "[Backend] cmd#{} ClassifyMailbox origin='{}' mailbox={} limit={}",
                    command_seq,
                    origin,
                    mailbox_id,
                    limit
                );
                let result =
                    classify_mailbox(client, &spam_model, &spam_config, &mailbox_id, limit);
                let _ = resp_tx.send(BackendResponse::MailboxClassified { result });
            }
            BackendCommand::ClassifyMessage { origin, id } => {
                log_info!(
                    "[Backend] cmd#{} ClassifyMessage origin='{}' id={}",
                    command_seq,
                    origin,
                    id
                );
                let result = classify_message(client, &spam_model, &spam_config, &id);
                let _ = resp_tx.send(BackendResponse::MessageClassified { id, result });
            }
            // The loop takes the connection's decision before it gets here.
            BackendCommand::DesktopSearch(..)
            | BackendCommand::Connect(_)
            | BackendCommand::ConnectFailed(_)
            | BackendCommand::Connecting => {}
            BackendCommand::Shutdown => {
                break;
            }
        }
    }
}

/// What a sent draft became on the server.
#[derive(Debug, Clone)]
pub struct SentDraft {
    pub email_id: String,
    pub submission_id: String,
    /// Where the copy was left: the Sent mailbox's name, else the mailbox
    /// it was created in.
    pub kept_in: String,
}

fn sending_mailbox(role: &str, mailboxes: &[Mailbox]) -> Result<Option<(String, String)>, String> {
    if let Some(mailbox) = mailboxes
        .iter()
        .find(|mailbox| mailbox.role.as_deref() == Some(role))
    {
        return Ok(Some((mailbox.id.clone(), mailbox.name.clone())));
    }
    let mut named = mailboxes.iter().filter(|mailbox| {
        mailbox.role.is_none()
            && mailbox.parent_id.is_none()
            && mailbox.name.eq_ignore_ascii_case(role)
    });
    let selected = named.next();
    if named.next().is_some() {
        return Err(format!(
            "more than one root mailbox is named '{role}'; choose one destination before sending"
        ));
    }
    Ok(selected.map(|mailbox| (mailbox.id.clone(), mailbox.name.clone())))
}

type SendingMailbox = Option<(String, String)>;
fn sending_mailboxes(mailboxes: &[Mailbox]) -> Result<(SendingMailbox, SendingMailbox), String> {
    let drafts = sending_mailbox("drafts", mailboxes);
    let sent = sending_mailbox("sent", mailboxes);
    if drafts.as_ref().is_ok_and(Option::is_some) || sent.as_ref().is_ok_and(Option::is_some) {
        if let Err(error) = &sent {
            log_warn!("[Backend] Sending into Drafts because Sent is ambiguous: {error}");
        }
        return Ok((drafts.ok().flatten(), sent.ok().flatten()));
    }
    Ok((drafts?, sent?))
}

/// Sends the retained draft at `path`: parsed as `submit::parse_draft`
/// reads it, its From matched to one of the account's identities, its
/// attachments uploaded, then created and submitted in one request, the
/// server keeping the copy in the Sent mailbox (in Drafts until it goes,
/// and there if the account has no Sent). Roles precede unique root names;
/// a fresh send creates and confirms Sent when neither destination exists.
///
/// Before the request goes, the attempt (the Message-ID it carries,
/// when, under which identity, and its filing folder IDs) is recorded beside the draft
/// (`compose::lost_record_for`). A refusal the server answered removes
/// the record; a send that went keeps it until the draft is retired
/// (`compose::retire_draft` removes it), so td-mail ending before the
/// retire, or a retire that fails, still leaves it; and a send whose
/// answer was lost, to the network or to td-mail ending mid-request,
/// leaves it too. The next send of a draft with a record, in this
/// process or a later one, asks the server first through
/// `settle_lost_send`, so nothing is sent twice for want of an answer or
/// a retire. A record that cannot be kept refuses the send before
/// anything goes; one that cannot be read refuses it, named.
fn send_draft(client: &JmapClient, path: &Path) -> Result<SentDraft, String> {
    if !client.can_submit() {
        return Err(
            "the server's session lists no mail submission for this account \
                    (urn:ietf:params:jmap:submission)"
                .to_string(),
        );
    }
    let text = std::fs::read_to_string(path)
        .map_err(|e| format!("cannot read the draft {}: {e}", path.display()))?;
    let mut outgoing = submit::parse_draft(&text).map_err(|e| e.to_string())?;

    let from_email = outgoing
        .from
        .email
        .as_deref()
        .ok_or_else(|| "the draft's From has no address".to_string())?;
    let identities = client.get_identities().map_err(|e| e.to_string())?;
    let identity = Identity::sending_as(&identities, from_email).ok_or_else(|| {
        let known: Vec<&str> = identities.iter().map(|i| i.email.as_str()).collect();
        format!(
            "no identity of this account sends as {from_email}; the server lists: {}",
            if known.is_empty() {
                "none".to_string()
            } else {
                known.join(", ")
            }
        )
    })?;
    // The record holds the identity's id as a line of its own: a JMAP Id,
    // letters, digits, `-` and `_`.
    if !crate::jmap::client::valid_id(&identity.id) {
        return Err(format!(
            "the server's identity id {:?} is not a JMAP Id, so nothing was sent",
            identity.id
        ));
    }
    // A draft outside a `drafts` directory is never retired, so a send of
    // it that went removes its own record rather than leaving it to answer
    // every later send.
    let retired = submit::sent_dir_for(path).is_some();

    let lost = read_lost(path)?;
    let mut mailboxes = client.get_mailboxes().map_err(|e| e.to_string())?;
    if let Some(mut lost) = lost {
        let settled = settle_lost_send(client, &mut lost, &mailboxes, path)?;
        if let Some(sent) = settled {
            log_info!(
                "[Backend] The lost send of {} went: email {} submission {}, kept in {}",
                path.display(),
                sent.email_id,
                sent.submission_id,
                sent.kept_in
            );
            if !retired {
                clear_lost(path);
            }
            return Ok(sent);
        }
        clear_lost(path);
    }

    let ceiling = client.upload_ceiling();
    let read = submit::read_parts(&mut outgoing.parts, ceiling).map_err(|e| e.to_string())?;
    let (drafts, mut sent) = sending_mailboxes(&mailboxes)?;
    if drafts.is_none() && sent.is_none() {
        let created = client
            .create_mailbox("Sent")
            .map_err(|e| format!("creating Sent: {e}"))?;
        mailboxes = client
            .get_mailboxes()
            .map_err(|e| format!("confirming created Sent mailbox: {e}"))?;
        sent = sending_mailbox("sent", &mailboxes)?;
        if !sent.as_ref().is_some_and(|(id, _)| *id == created) {
            return Err("the created Sent mailbox was not confirmed as a reusable sending destination by Mailbox/get".to_string());
        }
    }
    let (create_in, create_in_name) =
        drafts.as_ref().or(sent.as_ref()).cloned().ok_or_else(|| {
            "the account has no confirmed Drafts or Sent mailbox to keep the message in".to_string()
        })?;
    for id in std::iter::once(create_in.as_str()).chain(sent.as_ref().map(|(id, _)| id.as_str())) {
        if !crate::jmap::client::valid_id(id) {
            return Err(
                "the server's filing mailbox ID is not a JMAP Id, so nothing was sent".to_string(),
            );
        }
    }
    let mut blob_ids = Vec::with_capacity(read.len());
    for (index, bytes) in &read {
        let part = outgoing
            .parts
            .get(*index)
            .ok_or_else(|| "attachment index out of range".to_string())?;
        let blob_id = client
            .upload_blob(bytes, &part.content_type)
            .map_err(|e| format!("uploading {}: {e}", part.name))?;
        blob_ids.push(blob_id);
    }

    let message_id = submit::new_message_id(&outgoing.from);
    let now = td_civil_std::now_unix();
    let email = submit::email_json(&outgoing, identity, &blob_ids, now, &message_id);
    let attempt = LostSend {
        message_id,
        since: now,
        identity_id: identity.id.clone(),
        create_in: Some(create_in.clone()),
        sent: sent.as_ref().map(|(id, _)| id.clone()),
        waits: None,
    };
    write_lost(path, &attempt).map_err(|e| {
        format!(
            "cannot keep the record of this send at {} ({e}), so nothing was sent",
            crate::compose::lost_record_for(path).display()
        )
    })?;
    let submitted = match client.submit_email(
        email,
        &identity.id,
        &create_in,
        sent.as_ref().map(|(id, _)| id.as_str()),
    ) {
        // Sent: the record stays until the draft is retired.
        Ok(submitted) => {
            if !retired {
                clear_lost(path);
            }
            submitted
        }
        // The server answered: the message went nowhere.
        Err(e @ JmapError::Api(_)) => {
            clear_lost(path);
            return Err(e.to_string());
        }
        // No answer, or one that says the server may have done part of
        // it: the message may have gone, and the record stays.
        Err(e) => {
            return Err(format!(
                "{e}; the answer was lost, so the next send of this draft asks the \
                 server whether the message went before sending it again"
            ));
        }
    };
    let kept_in = match (&submitted.filed, sent) {
        (Ok(()), Some((_, name))) => name,
        (Ok(()), None) => create_in_name,
        (Err(why), _) => format!("{create_in_name}, still a draft: {why}"),
    };
    log_info!(
        "[Backend] Sent {} as email {} submission {}, kept in {}",
        path.display(),
        submitted.email_id,
        submitted.submission_id,
        kept_in
    );
    Ok(SentDraft {
        email_id: submitted.email_id,
        submission_id: submitted.submission_id,
        kept_in,
    })
}

/// The file at `source` copied into the draft's sidecar under `ceiling`,
/// and its tag, or why not.
fn attach_file(
    draft: &Path,
    sidecar: Option<&Path>,
    source: &Path,
    ceiling: u64,
) -> Result<crate::attach::Attached, String> {
    crate::attach::attach_file(draft, sidecar, source, ceiling).map_err(|e| {
        log_warn!("[Backend] AttachFile {} refused: {}", source.display(), e);
        e.to_string()
    })
}

/// A send whose answer was lost: the Message-ID the attempt carried,
/// when it was made and the identity it was made under, so the server
/// can be asked about it, plus the original creation and filing folder IDs.
#[derive(Debug, Clone, PartialEq)]
struct LostSend {
    message_id: String,
    since: i64,
    identity_id: String,
    create_in: Option<String>,
    sent: Option<String>,
    /// When a wait for the server began that is not from `since`, because
    /// the clock was set back.
    waits: Option<i64>,
}

/// The most a lost send's record is read to.
const LOST_RECORD_BYTES: u64 = 4096;

impl LostSend {
    /// The record as kept: a `key value` line each.
    fn to_record(&self) -> String {
        let mut record = format!(
            "message-id {}\nsince {}\nidentity {}\n",
            self.message_id, self.since, self.identity_id
        );
        if let Some(id) = &self.create_in {
            record.push_str(&format!("create-in {id}\n"));
        }
        if let Some(id) = &self.sent {
            record.push_str(&format!("sent {id}\n"));
        }
        if let Some(at) = self.waits {
            use std::fmt::Write;
            // Writing into a String cannot fail.
            let _ = writeln!(record, "waits-since {at}");
        }
        record
    }

    /// Read current folder-pinned records and legacy three-key records.
    /// None when a line is not one of the known
    /// keys with a value free of controls, or a key is missing or given
    /// twice, or sent is present without create-in.
    fn from_record(text: &str) -> Option<Self> {
        let (mut message_id, mut since, mut identity_id) = (None, None, None);
        let (mut create_in, mut sent, mut waits) = (None, None, None);
        for line in text.lines() {
            let (key, value) = line.split_once(' ')?;
            if value.is_empty() || value.chars().any(char::is_control) {
                return None;
            }
            match key {
                "message-id" if message_id.is_none() => message_id = Some(value.to_string()),
                "since" if since.is_none() => since = Some(value.parse().ok()?),
                "identity" if identity_id.is_none() => identity_id = Some(value.to_string()),
                "create-in" if create_in.is_none() => create_in = Some(value.to_string()),
                "sent" if sent.is_none() => sent = Some(value.to_string()),
                "waits-since" if waits.is_none() => waits = Some(value.parse().ok()?),
                _ => return None,
            }
        }
        if sent.is_some() && create_in.is_none() {
            return None;
        }
        Some(LostSend {
            message_id: message_id?,
            since: since?,
            identity_id: identity_id?,
            create_in,
            sent,
            waits,
        })
    }
}

/// The record of a lost send of the draft at `path`, none when there is
/// none. One that cannot be read (not a regular file, too long, or not a
/// record) is an error naming it: without it nothing says whether the
/// message went.
fn read_lost(path: &Path) -> Result<Option<LostSend>, String> {
    let record = crate::compose::lost_record_for(path);
    let unreadable = |why: String| {
        format!(
            "the record of an earlier send at {} {why}; having checked the Sent \
             mailbox for that message, remove the record to send the draft",
            record.display()
        )
    };
    match std::fs::symlink_metadata(&record) {
        Ok(_) => {}
        Err(e) if e.kind() == std::io::ErrorKind::NotFound => return Ok(None),
        Err(e) => return Err(unreadable(format!("cannot be read ({e})"))),
    }
    let bytes = match submit::read_regular(&record, LOST_RECORD_BYTES) {
        Ok(bytes) => bytes,
        // Removed between the look and the read: settled elsewhere.
        Err(_)
            if std::fs::symlink_metadata(&record)
                .is_err_and(|e| e.kind() == std::io::ErrorKind::NotFound) =>
        {
            return Ok(None)
        }
        Err(e) => return Err(unreadable(format!("cannot be read ({e})"))),
    };
    std::str::from_utf8(&bytes)
        .ok()
        .and_then(LostSend::from_record)
        .map(Some)
        .ok_or_else(|| unreadable("is not a record td-mail keeps".to_string()))
}

/// The attempt recorded beside the draft at `path`, private and whole.
fn write_lost(path: &Path, lost: &LostSend) -> std::io::Result<()> {
    crate::compose::replace_draft(
        &crate::compose::lost_record_for(path),
        lost.to_record().as_bytes(),
    )
}

/// The record beside the draft at `path` removed, the send settled; one
/// that cannot be removed is logged, and asks the server again next time.
fn clear_lost(path: &Path) {
    let record = crate::compose::lost_record_for(path);
    if let Err(e) = std::fs::remove_file(&record) {
        if e.kind() != std::io::ErrorKind::NotFound {
            log_error!("[Backend] Could not remove {}: {}", record.display(), e);
        }
    }
}

/// Resolve submission history first, then inspect only the original recorded
/// creation/Sent IDs within the bounded time window. A non-draft copy settles;
/// a draft in its creation folder is removed before retry. A draft outside
/// that folder, a missing folder, or legacy IDs without a matching submission
/// refuses automatic retry. Current roles and names cannot redirect recovery.
/// Native td-mta submission history must durably preserve responsibility;
/// a server discarding history cannot distinguish a refused send from a sent
/// message whose filing failed and therefore left a draft behind.
fn settle_lost_send(
    client: &JmapClient,
    lost: &mut LostSend,
    mailboxes: &[Mailbox],
    path: &Path,
) -> Result<Option<SentDraft>, String> {
    let manual = |why: &str| {
        format!("{why}; the earlier send record is at {}; verify delivery before removing it to send again", crate::compose::lost_record_for(path).display())
    };
    let asking = |e: JmapError| format!("asking the server whether the last send went: {e}");
    const SLACK: i64 = 24 * 3600;
    /// How long a server may work on a request whose client is gone, in
    /// seconds: td-mta takes 60 once it has the request, which first has to
    /// arrive. td-mta's `a_message_comes_in_and_its_answer_goes_out` holds
    /// the two against each other.
    const WORKING: i64 = 120;
    let since = td_civil::format_rfc3339_utc(lost.since.saturating_sub(SLACK));
    let until = td_civil::format_rfc3339_utc(lost.since.saturating_add(SLACK));
    let identity_id = lost.identity_id.as_str();
    let filing = |copy: &Email| {
        let mut names: Vec<&str> = copy
            .mailbox_ids
            .iter()
            .filter(|(_, present)| **present)
            .filter_map(|(id, _)| mailboxes.iter().find(|m| &m.id == id))
            .map(|m| m.name.as_str())
            .collect();
        names.sort_unstable();
        let name = if names.is_empty() {
            "an unknown mailbox".to_string()
        } else {
            names.join(", ")
        };
        if copy.keywords.get("$draft").copied().unwrap_or(false) {
            format!("{name}, still a draft")
        } else {
            name
        }
    };

    let submissions = || {
        client
            .submissions_between(identity_id, &since, &until)
            .map_err(asking)
    };
    let known = submissions()?;
    let ids: Vec<String> = known.iter().map(|(_, id)| id.clone()).collect();
    let (emails, deleted) = client
        .get_known_filing(&ids, &lost.message_id)
        .map_err(asking)?;
    if let Some(email) = emails.first() {
        let submission_id = known
            .iter()
            .find(|(_, id)| *id == email.id)
            .map(|(submission_id, _)| submission_id.clone())
            .ok_or_else(|| {
                "asking the server whether the last send went: a submission's message is not its own".to_string()
            })?;
        return Ok(Some(SentDraft {
            email_id: email.id.clone(),
            submission_id,
            kept_in: filing(email),
        }));
    }

    let create_in = lost.create_in.as_deref().ok_or_else(|| {
        manual("the earlier send has no recorded filing folders and no matching submission; automatic retry cannot establish its outcome")
    })?;
    let sent = lost.sent.as_deref();
    for id in std::iter::once(create_in).chain(sent) {
        if !mailboxes.iter().any(|mailbox| mailbox.id == id) {
            return Err(manual(&format!("an earlier send's recorded folder is missing ({id}) and no matching submission establishes its outcome")));
        }
    }
    let still_draft = |copy: &Email| {
        copy.keywords.get("$draft").copied().unwrap_or(false)
            && copy.mailbox_ids.get(create_in).copied().unwrap_or(false)
    };
    let mut looked_in = vec![create_in];
    if let Some(sent) = sent.filter(|sent| *sent != create_in) {
        looked_in.push(sent);
    }
    let mut copies = Vec::new();
    for mailbox in looked_in {
        copies.extend(
            client
                .filing_between(mailbox, &since, &until, &lost.message_id)
                .map_err(asking)?,
        );
    }
    if let Some(went) = copies
        .iter()
        .find(|copy| !copy.keywords.get("$draft").copied().unwrap_or(false))
    {
        return Ok(Some(SentDraft {
            email_id: went.id.clone(),
            submission_id: "none on record".to_string(),
            kept_in: filing(went),
        }));
    }
    if copies.iter().any(|copy| !still_draft(copy)) {
        return Err(manual(
            "the earlier send has an unresolved draft outside its recorded creation folder",
        ));
    }
    if !copies.is_empty() {
        let ids: std::collections::BTreeSet<String> =
            copies.iter().map(|copy| copy.id.clone()).collect();
        let mut gone = false;
        for id in &ids {
            let filed = client.destroy_draft_in(create_in, id).map_err(|e| {
                format!(
                    "the copy the server made of the unsent draft, {id}, could not be removed: {e}"
                )
            })?;
            match filed {
                Deletion::Done => {}
                Deletion::Gone => gone = true,
                Deletion::Kept(went) if went.keywords.get("$draft") == Some(&true) => {
                    return Err(manual("the draft of the earlier send was moved meanwhile"));
                }
                // The earlier request was still at work, and has now sent it.
                Deletion::Kept(went) => {
                    return Ok(Some(SentDraft {
                        submission_id: "none on record".to_string(),
                        kept_in: filing(&went),
                        email_id: went.id,
                    }));
                }
            }
        }
        // The earlier request may have been at work until now. It cannot
        // send a copy that is gone, so this answer is final.
        let went = submissions()?.into_iter().find(|(_, id)| ids.contains(id));
        if went.is_none() && gone {
            // It may have been sent and then deleted, on a server that tells
            // of no submission. Without the folders the record says for good
            // that only a submission settles it.
            (lost.create_in, lost.sent) = (None, None);
            write_lost(path, lost).map_err(|_| {
                manual("the draft of the earlier send is gone, and its record cannot be renewed")
            })?;
            return Err(manual(
                "the draft of the earlier send was gone before it could be removed, so it may have been sent",
            ));
        }
        return Ok(went.map(|(submission_id, email_id)| SentDraft {
            email_id,
            submission_id,
            kept_in: "no mailbox: the copy was removed".to_string(),
        }));
    }
    if deleted > 0 {
        return Err(manual(
            "a message sent within a day of the earlier send was deleted since, and may be that one",
        ));
    }
    // Perhaps no copy was made yet. A clock that was set back does not tell
    // how long ago the send was, so the wait begins now.
    let now = td_civil_std::now_unix();
    let age = now.saturating_sub(lost.waits.unwrap_or(lost.since));
    if age < 0 {
        // The server is still asked about the time of the send.
        lost.waits = Some(now);
        write_lost(path, lost).map_err(|_| {
            manual("the clock was set back since the earlier send, whose record cannot be renewed")
        })?;
    }
    if age < WORKING {
        return Err(format!(
            "the server may still be at work on the earlier send; send again in {} seconds",
            WORKING - age.max(0)
        ));
    }
    Ok(None)
}

/// Fetch a message's raw source, train the model with the given label, and
/// persist the updated model to disk.
fn train_message(
    client: &JmapClient,
    model: &SharedModel,
    id: &str,
    label: spam::Label,
) -> Result<(), String> {
    let path = spam::model_path()?;
    let raw = client
        .get_email_raw(id)
        .map_err(|e| e.to_string())?
        .ok_or_else(|| "no raw message source available".to_string())?;
    let msg = spam::RawMessage::from_bytes(raw.as_bytes());
    let mut model = spam::lock(model);
    model.train(&msg, label);
    model.save(&path)
}

/// Bulk-train every message in a mailbox (up to `limit`, 0 = all) with one
/// label, saving the model once at the end. Returns (trained, failed) counts.
fn train_mailbox(
    client: &JmapClient,
    model: &SharedModel,
    mailbox_id: &str,
    label: spam::Label,
    limit: u32,
) -> Result<(usize, usize), String> {
    let path = spam::model_path()?;
    let mut ids = fetch_all_mailbox_email_ids(client, mailbox_id)?;
    if limit > 0 {
        ids.truncate(limit as usize);
    }
    let mut trained = 0usize;
    let mut failed = 0usize;
    for id in &ids {
        match client.get_email_raw(id) {
            Ok(Some(raw)) => {
                let msg = spam::RawMessage::from_bytes(raw.as_bytes());
                spam::lock(model).train(&msg, label);
                trained += 1;
            }
            Ok(None) => {
                log_debug!("[Spam] no raw source for {}; skipping", id);
                failed += 1;
            }
            Err(e) => {
                log_warn!("[Spam] failed to fetch raw {} for training: {}", id, e);
                failed += 1;
            }
        }
    }
    spam::lock(model).save(&path)?;
    Ok((trained, failed))
}

/// Score a single message read-only. Returns (score, verdict).
fn classify_message(
    client: &JmapClient,
    model: &SharedModel,
    config: &SpamConfig,
    id: &str,
) -> Result<(f64, String), String> {
    let raw = client
        .get_email_raw(id)
        .map_err(|e| e.to_string())?
        .ok_or_else(|| "no raw message source available".to_string())?;
    let msg = spam::RawMessage::from_bytes(raw.as_bytes());
    let (score, verdict) = spam::lock(model).classify(
        &msg,
        config.threshold,
        config.ham_threshold,
        config.min_training,
    );
    Ok((score, verdict.as_str().to_string()))
}

/// Score a mailbox sample read-only (no mutations), for validating the model.
fn classify_mailbox(
    client: &JmapClient,
    model: &SharedModel,
    config: &SpamConfig,
    mailbox_id: &str,
    limit: u32,
) -> Result<Vec<ClassifyEntry>, String> {
    let mut ids = fetch_all_mailbox_email_ids(client, mailbox_id)?;
    if limit > 0 {
        ids.truncate(limit as usize);
    }
    let emails = fetch_emails_chunked(client, &ids, &[])?;
    let mut out = Vec::with_capacity(emails.len());
    for email in &emails {
        let raw = match client.get_email_raw(&email.id) {
            Ok(Some(raw)) => raw,
            Ok(None) => continue,
            Err(e) => {
                log_warn!("[Spam] classify: failed to fetch raw {}: {}", email.id, e);
                continue;
            }
        };
        let msg = spam::RawMessage::from_bytes(raw.as_bytes());
        let (score, verdict) = spam::lock(model).classify(
            &msg,
            config.threshold,
            config.ham_threshold,
            config.min_training,
        );
        let from = email
            .from
            .as_ref()
            .and_then(|f| f.first())
            .and_then(|a| a.email.clone())
            .unwrap_or_default();
        out.push(ClassifyEntry {
            id: email.id.clone(),
            from,
            subject: email.subject.clone().unwrap_or_default(),
            score,
            verdict: verdict.as_str().to_string(),
        });
    }
    Ok(out)
}

const EMAIL_GET_CHUNK_SIZE: usize = 50;

fn fetch_emails_chunked(
    client: &JmapClient,
    ids: &[String],
    custom_headers: &[String],
) -> Result<Vec<Email>, String> {
    if ids.is_empty() {
        return Ok(Vec::new());
    }

    let mut out = Vec::with_capacity(ids.len());
    for chunk in ids.chunks(EMAIL_GET_CHUNK_SIZE) {
        let mut batch = if custom_headers.is_empty() {
            client.get_emails(chunk)
        } else {
            client.get_emails_with_extra_properties(chunk, custom_headers)
        }
        .map_err(|e| e.to_string())?;
        out.append(&mut batch);
    }
    Ok(out)
}

/// The messages that rules can judge. One the server cannot interpret is left
/// out, and is not marked processed: a later run tries it again.
fn fetch_rule_emails_chunked(
    client: &JmapClient,
    ids: &[String],
    custom_headers: &[String],
) -> Result<Vec<Email>, String> {
    if ids.is_empty() {
        return Ok(Vec::new());
    }

    let mut out = Vec::with_capacity(ids.len());
    for chunk in ids.chunks(EMAIL_GET_CHUNK_SIZE) {
        let mut batch = client
            .get_emails_for_rules(chunk, custom_headers)
            .map_err(|e| e.to_string())?;
        batch.retain(|email| !email.is_unreadable());
        out.append(&mut batch);
    }
    Ok(out)
}

/// Read-only bundle used to score messages during rule evaluation.
struct SpamScorer<'a> {
    config: &'a SpamConfig,
    model: &'a SharedModel,
}

fn mailbox_is_inbox(mailboxes: &[Mailbox], mailbox_id: &str) -> bool {
    mailboxes
        .iter()
        .any(|m| m.id == mailbox_id && m.role.as_deref() == Some("inbox"))
}

/// Score new INBOX messages and inject synthetic `X-Tmc-Spam-Score` /
/// `X-Tmc-Spam-Verdict` headers into `email.extra` so the rules engine can act
/// on them via rules.toml. The classifier itself never moves or deletes mail.
///
/// No-op unless: a scorer is present and enabled, the model is trained past its
/// cold-start gate, and `mailbox_id` is the INBOX. Skipping while untrained
/// avoids fetching raw message bodies before the filter can do anything useful.
fn annotate_inbox_spam(
    client: &JmapClient,
    scorer: Option<&SpamScorer>,
    mailboxes: &[Mailbox],
    mailbox_id: &str,
    emails: &mut [Email],
) {
    let Some(scorer) = scorer else {
        return;
    };
    if !scorer.config.enabled || !spam::lock(scorer.model).is_trained(scorer.config.min_training) {
        return;
    }
    if !mailbox_is_inbox(mailboxes, mailbox_id) {
        return;
    }

    log_info!(
        "[Spam] scoring {} INBOX message(s) in mailbox {}",
        emails.len(),
        mailbox_id
    );
    for email in emails.iter_mut() {
        let raw = match client.get_email_raw(&email.id) {
            Ok(Some(raw)) => raw,
            Ok(None) => {
                log_debug!("[Spam] no raw source for email {}; skipping", email.id);
                continue;
            }
            Err(e) => {
                log_warn!("[Spam] failed to fetch raw email {}: {}", email.id, e);
                continue;
            }
        };
        let msg = spam::RawMessage::from_bytes(raw.as_bytes());
        let (score, verdict) = spam::lock(scorer.model).classify(
            &msg,
            scorer.config.threshold,
            scorer.config.ham_threshold,
            scorer.config.min_training,
        );
        email.extra.insert(
            "header:X-Tmc-Spam-Score:asText".to_string(),
            Json::Str(format!("{:.4}", score)),
        );
        email.extra.insert(
            "header:X-Tmc-Spam-Verdict:asText".to_string(),
            Json::Str(verdict.as_str().to_string()),
        );
        log_info!(
            "[Spam] email {} score={:.4} verdict={}",
            email.id,
            score,
            verdict.as_str()
        );
    }
}

#[allow(clippy::too_many_arguments)]
fn run_rules_for_mailbox(
    client: &JmapClient,
    mailboxes: &[Mailbox],
    rules: &[CompiledRule],
    custom_headers: &[String],
    my_email_regex: &UserRegex,
    mailbox_id: &str,
    cache: Option<&Cache>,
    spam: Option<&SpamScorer>,
    plan: Option<&mut Vec<QueuedMutation>>,
) -> Result<RulesRunResult, String> {
    if rules.is_empty() {
        return Ok(RulesRunResult {
            scanned: 0,
            matched_rules: 0,
            actions: 0,
        });
    }

    let ids = fetch_all_mailbox_email_ids(client, mailbox_id)?;
    if ids.is_empty() {
        return Ok(RulesRunResult {
            scanned: 0,
            matched_rules: 0,
            actions: 0,
        });
    }

    let mut emails = fetch_rule_emails_chunked(client, &ids, custom_headers)?;
    let scanned = emails.len();
    annotate_inbox_spam(client, spam, mailboxes, mailbox_id, &mut emails);
    let applications = rules::apply_rules(rules, &emails, mailboxes, my_email_regex);
    let matched_rules = applications.len();
    let actions = applications.iter().map(|a| a.actions.len()).sum::<usize>();
    if !applications.is_empty() {
        let mut mailboxes_for_mutation = mailboxes.to_vec();
        let ops = queued_mutations_for_rule_actions(&applications, mailboxes);
        if let Some(plan) = plan {
            plan.extend(ops);
        } else {
            for op in &ops {
                process_mutation_via_queue(
                    client,
                    op,
                    &mut mailboxes_for_mutation,
                    rules,
                    custom_headers,
                    my_email_regex,
                    cache,
                )?;
            }
        }
    }

    // Mark all scanned emails as processed (explicit run bypasses processed check
    // but still marks them so future auto-runs skip them)
    if let Some(cache) = cache {
        let all_ids: Vec<String> = emails.iter().map(|e| e.id.clone()).collect();
        cache.mark_rules_processed(&all_ids);
    }

    Ok(RulesRunResult {
        scanned,
        matched_rules,
        actions,
    })
}

fn preview_rules_for_mailbox(
    client: &JmapClient,
    mailboxes: &[Mailbox],
    rules: &[CompiledRule],
    custom_headers: &[String],
    my_email_regex: &UserRegex,
    mailbox_id: &str,
    spam: Option<&SpamScorer>,
) -> Result<RulesDryRunResult, String> {
    if rules.is_empty() {
        return Ok(RulesDryRunResult {
            scanned: 0,
            matched_rules: 0,
            actions: 0,
            entries: Vec::new(),
        });
    }

    let ids = fetch_all_mailbox_email_ids(client, mailbox_id)?;
    if ids.is_empty() {
        return Ok(RulesDryRunResult {
            scanned: 0,
            matched_rules: 0,
            actions: 0,
            entries: Vec::new(),
        });
    }

    let mut emails = fetch_rule_emails_chunked(client, &ids, custom_headers)?;
    let scanned = emails.len();
    annotate_inbox_spam(client, spam, mailboxes, mailbox_id, &mut emails);
    let mut entries = Vec::new();
    let email_by_id: HashMap<String, &Email> = emails.iter().map(|e| (e.id.clone(), e)).collect();
    let applications = rules::apply_rules(rules, &emails, mailboxes, my_email_regex);
    let matched_rules = applications.len();
    let actions = applications.iter().map(|a| a.actions.len()).sum::<usize>();

    for app in applications {
        if let Some(email) = email_by_id.get(&app.email_id) {
            let from = email
                .from
                .as_ref()
                .and_then(|f| f.first())
                .map(|a| a.to_string())
                .unwrap_or_else(|| "(unknown)".to_string());
            let received_at = email
                .received_at
                .as_deref()
                .map(|d| d.chars().take(10).collect::<String>())
                .unwrap_or_else(|| "(unknown)".to_string());
            let subject = email
                .subject
                .clone()
                .unwrap_or_else(|| "(no subject)".to_string());
            let action_names = app.actions.iter().map(format_rule_action).collect();
            entries.push(RulesDryRunEntry {
                received_at,
                from,
                subject,
                rule_name: app.rule_name,
                actions: action_names,
            });
        }
    }

    Ok(RulesDryRunResult {
        scanned,
        matched_rules,
        actions,
        entries,
    })
}

const MAILBOX_QUERY_CHUNK_SIZE: u32 = 500;

fn fetch_all_mailbox_email_ids(
    client: &JmapClient,
    mailbox_id: &str,
) -> Result<Vec<String>, String> {
    let mut seen_ids = HashSet::new();
    let mut ids = Vec::new();
    let mut position = 0u32;

    loop {
        let query = client
            .query_emails_uncollapsed(mailbox_id, MAILBOX_QUERY_CHUNK_SIZE, position)
            .map_err(|e| e.to_string())?;
        if query.ids.is_empty() {
            break;
        }

        let loaded = query.ids.len() as u32;
        for id in query.ids {
            if seen_ids.insert(id.clone()) {
                ids.push(id);
            }
        }

        position = query.position.saturating_add(loaded);
        if loaded == 0 {
            break;
        }
        if let Some(total) = query.total {
            if position >= total {
                break;
            }
        }
    }

    Ok(ids)
}

/// Change a folder and answer with the names in `named` and in the rules that
/// no longer find their folder, this one or one inside it.
fn edit_folder(
    client: &JmapClient,
    cache: Option<&Cache>,
    folders: &mut Vec<Mailbox>,
    rules: &[CompiledRule],
    (id, edit, mut named): (&str, &MailboxEdit, Vec<String>),
) -> Result<Vec<String>, String> {
    let read = |folders: &mut Vec<Mailbox>| {
        *folders = client.get_mailboxes()?;
        if let Some(cache) = cache {
            cache.put_mailboxes(folders);
        }
        Ok::<_, JmapError>(())
    };
    let storage = td_alloc::Alloc::UNLIMITED;
    let worded = |error: JmapError| {
        let text = td_alloc::format_in(&storage, format_args!("{error}"));
        text.unwrap_or_else(|_| String::new())
    };
    // Without a list from before nothing can be said of the names.
    if folders.is_empty() {
        read(folders).map_err(worded)?;
    }
    client.edit_mailbox(id, edit).map_err(worded)?;
    let before = std::mem::take(folders);
    // The change is made, whatever becomes of the list.
    if read(folders).is_err() {
        *folders = before;
        return Ok(Vec::new());
    }
    for action in rules.iter().flat_map(|rule| &rule.actions) {
        if let rules::Action::Move { target } = action {
            let target = td_alloc::string_in(&storage, target);
            let kept = target.and_then(|target| td_alloc::push_in(&storage, &mut named, target));
            if kept.is_err() {
                break;
            }
        }
    }
    named.sort_unstable();
    named.dedup();
    named.retain(|name| rules::loses(name, &before, folders));
    Ok(named)
}

fn format_rule_action(action: &rules::Action) -> String {
    match action {
        rules::Action::MarkRead => "mark_read".to_string(),
        rules::Action::MarkUnread => "mark_unread".to_string(),
        rules::Action::Flag => "flag".to_string(),
        rules::Action::Unflag => "unflag".to_string(),
        rules::Action::Move { target } => format!("move_to={}", target),
        rules::Action::Delete => "delete".to_string(),
    }
}

fn next_generated_op_id() -> u64 {
    GENERATED_OP_ID.fetch_add(1, Ordering::Relaxed)
}

fn queued_mutations_for_rule_actions(
    applications: &[rules::RuleApplication],
    mailboxes: &[Mailbox],
) -> Vec<QueuedMutation> {
    let trash_id = mailboxes
        .iter()
        .find(|m| m.role.as_deref() == Some("trash"))
        .map(|m| m.id.clone());
    let mut out = Vec::new();

    for app in applications {
        for action in &app.actions {
            let op_id = next_generated_op_id();
            let queued =
                match action {
                    rules::Action::MarkRead => Some(QueuedMutation::MarkRead {
                        op_id,
                        id: app.email_id.clone(),
                    }),
                    rules::Action::MarkUnread => Some(QueuedMutation::MarkUnread {
                        op_id,
                        id: app.email_id.clone(),
                    }),
                    rules::Action::Flag => Some(QueuedMutation::SetFlagged {
                        op_id,
                        id: app.email_id.clone(),
                        flagged: true,
                    }),
                    rules::Action::Unflag => Some(QueuedMutation::SetFlagged {
                        op_id,
                        id: app.email_id.clone(),
                        flagged: false,
                    }),
                    rules::Action::Move { target } => rules::resolve_mailbox_id(target, mailboxes)
                        .map(|to_mailbox_id| QueuedMutation::MoveEmail {
                            op_id,
                            id: app.email_id.clone(),
                            to_mailbox_id,
                        }),
                    rules::Action::Delete => {
                        trash_id
                            .as_ref()
                            .map(|to_mailbox_id| QueuedMutation::MoveEmail {
                                op_id,
                                id: app.email_id.clone(),
                                to_mailbox_id: to_mailbox_id.clone(),
                            })
                    }
                };
            if let Some(queued) = queued {
                out.push(queued);
            }
        }
    }
    out
}

fn queued_mutations_for_retention(candidates: &[RetentionCandidate]) -> Vec<QueuedMutation> {
    candidates
        .iter()
        .map(|c| QueuedMutation::DestroyEmail {
            op_id: next_generated_op_id(),
            id: c.id.clone(),
            mailbox_id: Some(c.mailbox_id.clone()),
        })
        .collect()
}

fn collect_retention_candidates(
    client: &JmapClient,
    mailboxes: &[Mailbox],
    policies: &[RetentionPolicyConfig],
) -> Result<Vec<RetentionCandidate>, String> {
    if policies.is_empty() {
        return Ok(Vec::new());
    }

    let today_days = current_days_since_epoch()?;
    let mut candidates = Vec::new();
    let mut seen_email_ids = HashSet::new();

    for policy in policies {
        let Some(mailbox_id) = rules::resolve_mailbox_id(&policy.folder, mailboxes) else {
            log_warn!(
                "Retention policy '{}' skipped; cannot resolve folder '{}'",
                policy.name,
                policy.folder
            );
            continue;
        };
        let mailbox_name = mailboxes
            .iter()
            .find(|m| m.id == mailbox_id)
            .map(|m| m.name.clone())
            .unwrap_or_else(|| policy.folder.clone());
        let cutoff_days = today_days - (policy.days as i64);

        let mut position = 0u32;
        loop {
            let query = client
                .query_emails_uncollapsed(&mailbox_id, 500, position)
                .map_err(|e| e.to_string())?;
            if query.ids.is_empty() {
                break;
            }

            let emails = fetch_emails_chunked(client, &query.ids, &[])?;
            for email in emails {
                if !seen_email_ids.insert(email.id.clone()) {
                    continue;
                }
                let Some(days) = email.received_at.as_deref().and_then(received_days) else {
                    continue;
                };
                if days >= cutoff_days {
                    continue;
                }

                let from = email
                    .from
                    .as_ref()
                    .and_then(|f| f.first())
                    .map(|a| a.to_string())
                    .unwrap_or_else(|| "(unknown)".to_string());
                let received_at = email
                    .received_at
                    .as_deref()
                    .map(|d| d.chars().take(10).collect::<String>())
                    .unwrap_or_else(|| "(unknown)".to_string());

                candidates.push(RetentionCandidate {
                    id: email.id,
                    mailbox: mailbox_name.clone(),
                    mailbox_id: mailbox_id.clone(),
                    policy: policy.name.clone(),
                    received_at,
                    from,
                    subject: email.subject.unwrap_or_else(|| "(no subject)".to_string()),
                });
            }

            let loaded = query.ids.len() as u32;
            position = query.position.saturating_add(loaded);
            if loaded == 0 {
                break;
            }
            if let Some(total) = query.total {
                if position >= total {
                    break;
                }
            }
        }
    }

    candidates.sort_by(|a, b| {
        a.received_at
            .cmp(&b.received_at)
            .then_with(|| a.mailbox.cmp(&b.mailbox))
            .then_with(|| a.subject.cmp(&b.subject))
    });
    Ok(candidates)
}

fn current_days_since_epoch() -> Result<i64, String> {
    let now = SystemTime::now()
        .duration_since(UNIX_EPOCH)
        .map_err(|e| format!("system clock error: {}", e))?;
    Ok((now.as_secs() / 86_400) as i64)
}

/// The day index since the Unix epoch of the `YYYY-MM-DD` a `receivedAt`
/// opens with (RFC 8620's UTCDate), or `None` for any other shape or a
/// date that is not real: such an email is no retention candidate.
fn received_days(received: &str) -> Option<i64> {
    let date = received.get(..10)?;
    let shaped = date.bytes().enumerate().all(|(index, byte)| match index {
        4 | 7 => byte == b'-',
        _ => byte.is_ascii_digit(),
    });
    if !shaped {
        return None;
    }
    let day = td_civil::parse_ymd(date)?;
    Some(td_civil::civil_to_unix_utc(&day)?.div_euclid(td_civil::SECS_PER_DAY))
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::cache::Cache;

    /// An attachment is saved under its name, never over another file:
    /// opened again from the window (`reopen`), the same bytes are the file
    /// already saved, as when its picture is pressed twice; other bytes, or
    /// a link, under that name are left as they were and the attachment is
    /// saved beside them, there to be found again too; and without
    /// `reopen`, as the CLI asks, any file of that name refuses it.
    #[test]
    fn a_download_is_saved_once_and_never_over_another_file() {
        let dir = td_fs::TempDir::new("mail-download").unwrap();
        let open = |name: &str, bytes: &[u8]| save_download(dir.path(), name, bytes, true).unwrap();
        let saved = open("a/b.png", b"one");
        assert_eq!(saved, dir.path().join("a_b.png"));
        assert_eq!(std::fs::read(&saved).unwrap(), b"one");
        assert_eq!(open("a/b.png", b"one"), saved);
        let refused = save_download(dir.path(), "a/b.png", b"one", false).unwrap_err();
        assert!(refused.contains("choose an unused name"), "{refused}");
        for _ in 0..2 {
            let second = open("a/b.png", b"two");
            assert_eq!(second, dir.path().join("a_b-2.png"));
            assert_eq!(std::fs::read(&second).unwrap(), b"two");
        }
        assert_eq!(open("a/b.png", b"six"), dir.path().join("a_b-3.png"));
        assert_eq!(std::fs::read(&saved).unwrap(), b"one");
        let link = dir.path().join("link.png");
        std::os::unix::fs::symlink(&saved, &link).unwrap();
        assert_eq!(open("link.png", b"one"), dir.path().join("link-2.png"));
        assert!(link.is_symlink());
        // Past the comparison's buffer, the same bytes again are the file;
        // of that length but differing at its end, they are another.
        let long: Vec<u8> = (0..20_000u32).map(|n| (n % 251) as u8).collect();
        let saved = open("long.png", &long);
        assert_eq!(open("long.png", &long), saved);
        let mut other = long.clone();
        *other.last_mut().unwrap() ^= 1;
        assert_eq!(open("long.png", &other), dir.path().join("long-2.png"));
        assert_eq!(std::fs::read(&saved).unwrap(), long);
        // The last name tried is found again too; past it there is none.
        let tries = crate::attach::NAME_TRIES;
        for n in 1..tries {
            std::fs::write(dir.path().join(crate::attach::numbered("n.png", n)), b"").unwrap();
        }
        let last = dir.path().join(crate::attach::numbered("n.png", tries));
        for _ in 0..2 {
            assert_eq!(open("n.png", b"one"), last);
        }
        assert!(save_download(dir.path(), "n.png", b"two", true).is_err());
        // A name that is none is not made one by a number.
        for name in ["", ".", "..", " "] {
            assert_eq!(open(name, b"one"), dir.path().join("attachment"));
        }
        assert!(save_download(dir.path(), "..", b"one", false).is_err());
    }

    #[test]
    fn an_offline_list_with_nothing_saved_says_why_and_not_that_it_is_empty() {
        let _env = crate::testing::env_lock();
        let dir = td_fs::TempDir::new("mail-nothing-saved").unwrap();
        std::env::set_var("XDG_CACHE_HOME", dir.path());
        let cache = Some(Cache::open("nothing-saved").unwrap());
        let why = "mail.password: others can reach it (mode 644); run chmod 600 on it";
        let list = |origin: &str, mailbox: &str| {
            let (to, from) = mpsc::channel();
            let command = BackendCommand::QueryEmails {
                origin: origin.to_string(),
                mailbox_id: mailbox.to_string(),
                page_size: 50,
                position: 0,
                search_query: None,
                search_id: None,
                search_from: None,
                received_after: None,
                received_before: None,
            };
            assert!(handle_offline_command(
                command,
                &to,
                &cache,
                &mut Vec::new(),
                1,
                Some(why)
            ));
            match from.try_recv().unwrap() {
                BackendResponse::Emails { emails, total, .. } => (emails, total),
                _ => panic!("no list"),
            }
        };
        let (emails, total) = list("ui", "never-listed");
        let said = emails.unwrap_err();
        assert!(said.contains(why), "{said}");
        assert_eq!(total, None);
        // So does one whose last message has gone from what is saved.
        let email = Email::from_json(&td_json::json!({
            "id":"message", "keywords":{}, "mailboxIds":{"inbox":true}
        }))
        .unwrap();
        let saved = cache.as_ref().unwrap();
        saved.put_emails(&[email]);
        saved.put_mailbox_index("inbox", &["message".to_string()]);
        assert_eq!(list("ui", "inbox").0.unwrap().len(), 1);
        saved.put_mailbox_index("inbox", &[]);
        assert!(list("ui", "inbox").0.unwrap_err().contains(why));
        assert!(list("cli.list", "inbox").0.unwrap().is_empty());
    }

    #[test]
    fn a_deferred_read_refreshes_the_cached_count_without_contacting_the_server() {
        let _env = crate::testing::env_lock();
        let dir = td_fs::TempDir::new("mail-queued-folder-count").unwrap();
        std::env::set_var("XDG_CACHE_HOME", dir.path());
        std::env::set_var("XDG_RUNTIME_DIR", dir.path());
        let cache = Cache::open("queued-count").unwrap();
        let mailbox = Mailbox::from_json(&td_json::json!({
            "id":"inbox", "name":"Inbox", "role":"inbox", "totalEmails":1, "unreadEmails":1
        }))
        .unwrap();
        let email = Email::from_json(&td_json::json!({
            "id":"message", "keywords":{}, "mailboxIds":{"inbox":true}
        }))
        .unwrap();
        cache.put_mailboxes(&[mailbox]);
        cache.put_emails(&[email]);
        let op = QueuedMutation::MarkRead {
            op_id: 1,
            id: "message".into(),
        };
        let client = JmapClient::unreachable_for_tests();
        let pattern = UserRegex::compile(".*").unwrap();
        assert_eq!(
            process_mutation_via_queue(
                &client,
                &op,
                &mut Vec::new(),
                &[],
                &[],
                &pattern,
                Some(&cache)
            )
            .unwrap(),
            WriteState::Queued
        );
        let counts = list_mailboxes(Some(&cache), Some(MailboxRefresh::QueuedCounts), || {
            panic!("a locally queued read must use its saved projection")
        })
        .unwrap();
        assert_eq!(counts[0].unread_emails, 0);
        for kind in [MailboxRefresh::Counts, MailboxRefresh::Changes] {
            let other = Mailbox::from_json(&td_json::json!({
                "id":"other", "name":"New folder", "totalEmails":3, "unreadEmails":2
            }))
            .unwrap();
            list_mailboxes(Some(&cache), Some(kind), || Ok(vec![other])).unwrap();
            let saved = cache.get_mailboxes().unwrap();
            assert_eq!(saved[0].name, "New folder");
            assert_eq!(saved[0].unread_emails, 2);
        }
        assert!(cache.has_queued_operations());
    }

    #[test]
    fn failed_automatic_move_keeps_server_membership_and_durable_intent() {
        let _env = crate::testing::env_lock();
        let dir = td_fs::TempDir::new("mail-auto-rule-refusal").unwrap();
        std::env::set_var("XDG_CACHE_HOME", dir.path());
        std::env::set_var("XDG_RUNTIME_DIR", dir.path());
        let cache = Cache::open("rule-refusal").unwrap();
        let email = Email::from_json(&td_json::json!({
            "id":"message", "keywords":{}, "mailboxIds":{"inbox":true}
        }))
        .unwrap();
        cache.put_emails(&[email]);
        cache.put_mailbox_index("inbox", &["message".into()]);
        let op = QueuedMutation::MoveEmail {
            op_id: 1,
            id: "message".into(),
            to_mailbox_id: "archive".into(),
        };
        let pattern = UserRegex::compile(".*").unwrap();
        let result = process_online_mutation(
            &JmapClient::unreachable_for_tests(),
            &op,
            &mut Vec::new(),
            &[],
            &[],
            &pattern,
            Some(&cache),
            false,
        )
        .unwrap();
        assert!(
            matches!(result, Outcome::Deferred(_)),
            "queued is not remotely confirmed"
        );
        assert_eq!(cache.queued_operations().len(), 1);
        assert!(cache
            .get_email("message")
            .unwrap()
            .mailbox_ids
            .contains_key("inbox"));
        assert!(!cache
            .get_email("message")
            .unwrap()
            .mailbox_ids
            .contains_key("archive"));
        assert_eq!(cache.get_mailbox_emails("inbox").unwrap().len(), 1);
        cache.mark_rules_processed(&["message".into()]);
        assert!(cache.filter_unprocessed(&["message".into()]).is_empty());
        assert_eq!(
            cache.queued_operations().len(),
            1,
            "classification never retires intent"
        );
        use std::io::{BufRead, Read, Write};
        use std::os::unix::net::UnixListener;
        use std::time::{Duration, Instant};
        std::fs::create_dir(dir.join("td-fetch")).unwrap();
        let listener = UnixListener::bind(dir.join("td-fetch/socket")).unwrap();
        listener.set_nonblocking(true).unwrap();
        let server = thread::spawn(move || {
            let deadline = Instant::now() + Duration::from_secs(5);
            let mut socket = loop {
                match listener.accept() {
                    Ok((socket, _)) => break socket,
                    Err(error) if error.kind() == std::io::ErrorKind::WouldBlock => {
                        assert!(Instant::now() < deadline);
                        thread::sleep(Duration::from_millis(5));
                    }
                    Err(error) => panic!("accept: {error}"),
                }
            };
            socket
                .set_read_timeout(Some(Duration::from_secs(5)))
                .unwrap();
            socket
                .set_write_timeout(Some(Duration::from_secs(5)))
                .unwrap();
            let mut reader = std::io::BufReader::new(socket.try_clone().unwrap());
            let mut length = None;
            loop {
                let mut line = String::new();
                assert!(reader.read_line(&mut line).unwrap() > 0);
                if line == "\n" {
                    break;
                }
                if let Some(value) = line.strip_prefix("body ") {
                    length = Some(value.trim().parse::<usize>().unwrap());
                }
            }
            let mut bytes = vec![0; length.unwrap()];
            reader.read_exact(&mut bytes).unwrap();
            let request = td_json::parse_slice(&bytes).unwrap();
            let call = &request["methodCalls"][0];
            assert_eq!(call[0].as_str(), Some("Email/set"));
            assert_eq!(
                call[1]["update"]["message"]["mailboxIds"],
                td_json::json!({"archive":true})
            );
            let reply = td_json::json!({"methodResponses":[["Email/set",{
                "accountId":"account", "updated":{"message":null}
            },call[2].clone()]]})
            .to_string();
            write!(
                socket,
                "td-fetch 1\nstatus 200\nbody {}\n\n{}",
                reply.len(),
                reply
            )
            .unwrap();
        });
        replay_queued_mutations(
            &JmapClient::unreachable_for_tests(),
            &mut Vec::new(),
            &[],
            &[],
            &pattern,
            &cache,
        );
        server.join().unwrap();
        assert!(cache.queued_operations().is_empty());
        assert!(cache
            .get_email("message")
            .unwrap()
            .mailbox_ids
            .contains_key("archive"));
        assert!(!cache
            .get_email("message")
            .unwrap()
            .mailbox_ids
            .contains_key("inbox"));
        assert!(cache.get_mailbox_emails("inbox").unwrap().is_empty());
        assert_eq!(cache.get_mailbox_emails("archive").unwrap().len(), 1);
    }

    /// Answers one request with each of `replies`, whose method names it
    /// checks, and gives back the requests' arguments.
    fn answering(
        listener: std::os::unix::net::UnixListener,
        replies: Vec<(&'static str, Json)>,
    ) -> thread::JoinHandle<Vec<Json>> {
        use std::io::{BufRead, Read, Write};
        listener.set_nonblocking(true).unwrap();
        thread::spawn(move || {
            let wait = std::time::Duration::from_secs(5);
            let mut asked = Vec::new();
            for (method, reply) in replies {
                let deadline = std::time::Instant::now() + wait;
                let mut socket = loop {
                    match listener.accept() {
                        Ok((socket, _)) => break socket,
                        Err(error) if error.kind() == std::io::ErrorKind::WouldBlock => {
                            assert!(std::time::Instant::now() < deadline, "no {method}");
                            thread::sleep(std::time::Duration::from_millis(5));
                        }
                        Err(error) => panic!("accept: {error}"),
                    }
                };
                socket.set_nonblocking(false).unwrap();
                socket.set_read_timeout(Some(wait)).unwrap();
                let mut reader = std::io::BufReader::new(socket.try_clone().unwrap());
                let mut length = 0;
                loop {
                    let mut line = String::new();
                    assert!(reader.read_line(&mut line).unwrap() > 0);
                    if line == "\n" {
                        break;
                    }
                    if let Some(value) = line.strip_prefix("body ") {
                        length = value.trim().parse::<usize>().unwrap();
                    }
                }
                let mut bytes = vec![0; length];
                reader.read_exact(&mut bytes).unwrap();
                let request = td_json::parse_slice(&bytes).unwrap();
                let call = &request["methodCalls"][0];
                assert_eq!(call[0].as_str(), Some(method));
                asked.push(call[1].clone());
                let name = if reply.get("type").is_some() {
                    "error"
                } else {
                    method
                };
                let id = match reply.get("answers") {
                    Some(_) => td_json::json!("1"),
                    None => call[2].clone(),
                };
                let body = td_json::json!({"methodResponses": [[name, reply, id]]}).to_string();
                write!(
                    socket,
                    "td-fetch 1\nstatus 200\nbody {}\n\n{body}",
                    body.len()
                )
                .unwrap();
            }
            asked
        })
    }

    /// Message `id` in `folder`, as td-mail reads it from the server.
    fn message(id: &str, folder: &str, received: &str) -> Json {
        td_json::json!({
            "id": id, "subject": "about", "receivedAt": received, "preview": "text",
            "keywords": {}, "mailboxIds": {folder: true}
        })
    }

    /// The server's answer that `messages` are there, in `state`.
    fn found(state: &str, messages: &[Json]) -> (&'static str, Json) {
        (
            "Email/get",
            td_json::json!({"accountId": "account", "state": state, "list": messages, "notFound": []}),
        )
    }

    /// The server's refusal of a deletion in a state now past.
    fn mismatch() -> (&'static str, Json) {
        ("Email/set", td_json::json!({"type": "stateMismatch"}))
    }

    fn destroyed(id: &str) -> (&'static str, Json) {
        (
            "Email/set",
            td_json::json!({"accountId": "account", "destroyed": [id]}),
        )
    }

    fn delete_in_trash(id: &str) -> QueuedMutation {
        QueuedMutation::DestroyEmail {
            op_id: 1,
            id: id.into(),
            mailbox_id: Some("trash".into()),
        }
    }

    /// The folders "trash" and "inbox", as a cache holds them.
    fn trash_and_inbox(trash: u32, inbox: u32) -> [Mailbox; 2] {
        [("trash", trash, trash), ("inbox", inbox, 0)].map(|(id, total, unread)| {
            Mailbox::from_json(&td_json::json!({
                "id": id, "name": id, "role": id, "totalEmails": total, "unreadEmails": unread
            }))
            .unwrap()
        })
    }

    /// Runs `work` with `replies` for the server's answers, and gives its
    /// requests' arguments back.
    fn answered(
        dir: &Path,
        replies: Vec<(&'static str, Json)>,
        work: impl FnOnce(&JmapClient),
    ) -> Vec<Json> {
        let socket = dir.join("td-fetch/socket");
        let listener = std::os::unix::net::UnixListener::bind(&socket).unwrap();
        let server = answering(listener, replies);
        work(&JmapClient::unreachable_for_tests());
        std::fs::remove_file(&socket).unwrap();
        server.join().unwrap()
    }

    /// Deleting for good reaches only a message still in the folder it was
    /// asked in, also when another device moves it while it is asked. One
    /// that is kept leaves nothing queued, and the cache has it in the
    /// folder it is in: asked online, offline, or as the connection drops.
    #[test]
    fn deleting_for_good_keeps_a_message_moved_elsewhere() {
        let _env = crate::testing::env_lock();
        let dir = td_fs::TempDir::new("mail-destroy-in").unwrap();
        std::env::set_var("XDG_CACHE_HOME", dir.path());
        std::env::set_var("XDG_RUNTIME_DIR", dir.path());
        std::fs::create_dir(dir.join("td-fetch")).unwrap();
        let cache = Cache::open("destroy-in").unwrap();
        let pattern = UserRegex::compile(".*").unwrap();
        let held = |state: &str, folder: &str| found(state, &[message("m", folder, "2026-02-01")]);
        let gone = || {
            (
                "Email/get",
                td_json::json!({"accountId": "account", "state": "s1", "list": [], "notFound": ["m"]}),
            )
        };
        let op = delete_in_trash("m");
        let ask = |client: &JmapClient| {
            process_mutation_via_queue(
                client,
                &op,
                &mut Vec::new(),
                &[],
                &[],
                &pattern,
                Some(&cache),
            )
        };
        let listed = |folder: &str| -> Vec<String> {
            let emails = cache.get_mailbox_emails(folder).unwrap();
            emails.into_iter().map(|email| email.id).collect()
        };
        for (replies, deleted, states) in [
            (
                vec![held("s1", "inbox"), held("s1", "inbox")],
                false,
                &[][..],
            ),
            (
                vec![
                    held("s1", "trash"),
                    mismatch(),
                    held("s2", "inbox"),
                    held("s2", "inbox"),
                ],
                false,
                &["s1"][..],
            ),
            (
                vec![
                    held("s1", "trash"),
                    mismatch(),
                    held("s2", "trash"),
                    destroyed("m"),
                ],
                true,
                &["s1", "s2"][..],
            ),
            (vec![gone()], true, &[][..]),
        ] {
            for way in ["online", "offline", "dropped"] {
                cache.put_mailboxes(&trash_and_inbox(1, 2));
                for (id, folder, received) in [
                    ("new", "inbox", "2026-03-01"),
                    ("m", "trash", "2026-02-01"),
                    ("old", "inbox", "2026-01-01"),
                ] {
                    let email = Email::from_json(&message(id, folder, received)).unwrap();
                    cache.put_emails(&[email]);
                }
                cache.put_mailbox_index("trash", &["m".into()]);
                cache.put_mailbox_index("inbox", &["new".into(), "old".into()]);
                match way {
                    "offline" => queue_offline(Some(&cache), &op, None).unwrap(),
                    "dropped" => {
                        let asked = ask(&JmapClient::unreachable_for_tests());
                        assert_eq!(asked, Ok(WriteState::Queued));
                    }
                    _ => {}
                }
                if way != "online" {
                    assert!(listed("trash").is_empty(), "shown as deleted at once");
                }
                let asked = answered(dir.path(), replies.clone(), |client| {
                    if way != "online" {
                        replay_queued_mutations(
                            client,
                            &mut Vec::new(),
                            &[],
                            &[],
                            &pattern,
                            &cache,
                        );
                        return;
                    }
                    match ask(client) {
                        Ok(state) => assert!(deleted && state == WriteState::Confirmed),
                        Err(error) => assert!(!deleted && error == LEFT_FOLDER, "{error}"),
                    }
                });
                let named: Vec<_> = asked
                    .iter()
                    .filter(|args| args.get("destroy").is_some())
                    .map(|args| args["ifInState"].as_str().unwrap())
                    .collect();
                assert_eq!(named, states);
                assert!(!cache.has_queued_operations());

                assert!(listed("trash").is_empty(), "{way}");
                let counts = cache.get_mailboxes().unwrap();
                let counts = [&counts[0], &counts[1]].map(|m| (m.total_emails, m.unread_emails));
                let email = cache.get_email("m");
                if deleted {
                    assert_eq!(listed("inbox"), ["new", "old"], "{way}");
                    assert_eq!(counts, [(0, 0), (2, 0)], "{way}");
                    assert!(email.is_none(), "{way}");
                } else {
                    assert_eq!(listed("inbox"), ["new", "m", "old"], "{way}");
                    assert_eq!(counts, [(0, 0), (3, 1)], "{way}");
                    let email = email.unwrap();
                    assert_eq!(email.subject.as_deref(), Some("about"));
                    // What was read of it online is still there.
                    assert_eq!(email.is_summary(), way != "online");
                }
            }
        }
    }

    /// The rules' deletions go on past a message that has left its folder,
    /// and so does what was queued after them.
    #[test]
    fn expiry_goes_on_past_a_message_moved_elsewhere() {
        let _env = crate::testing::env_lock();
        let dir = td_fs::TempDir::new("mail-expiry-kept").unwrap();
        std::env::set_var("XDG_CACHE_HOME", dir.path());
        std::env::set_var("XDG_RUNTIME_DIR", dir.path());
        std::fs::create_dir(dir.join("td-fetch")).unwrap();
        let cache = Cache::open("expiry-kept").unwrap();
        let pattern = UserRegex::compile(".*").unwrap();
        let policies = [RetentionPolicyConfig {
            name: "old".into(),
            folder: "trash".into(),
            days: 30,
            account: None,
        }];
        let moved = || found("s1", &[message("moved", "inbox", "2020-01-01")]);
        let still = || message("still", "trash", "2020-01-02");
        let mut replies = vec![
            (
                "Email/query",
                td_json::json!({
                    "accountId": "account", "queryState": "q", "position": 0,
                    "ids": ["moved", "still"], "total": 2
                }),
            ),
            found("s1", &[message("moved", "trash", "2020-01-01"), still()]),
            moved(),
            moved(),
            found("s1", &[still()]),
            destroyed("still"),
        ];
        let mut mailboxes = trash_and_inbox(2, 0).into();
        for cache in [None, Some(&cache)] {
            answered(dir.path(), replies.clone(), |client| {
                let done =
                    expire_mail(client, &policies, &mut mailboxes, &[], &[], &pattern, cache)
                        .unwrap();
                assert_eq!((done.deleted, done.kept), (1, 1));
                assert!(done.failed_batches.is_empty());
            });
        }

        let op = QueuedMutation::ExecuteRetentionExpiry {
            policies: policies.iter().map(RetentionPolicySnapshot::from).collect(),
        };
        queue_mutation(Some(&cache), &op).unwrap();
        queue_mutation(Some(&cache), &delete_in_trash("later")).unwrap();
        replies.push(found("s1", &[message("later", "trash", "2020-01-03")]));
        replies.push(destroyed("later"));
        answered(dir.path(), replies, |client| {
            replay_queued_mutations(client, &mut mailboxes, &[], &[], &pattern, &cache);
        });
        assert!(!cache.has_queued_operations());
        assert!(cache.get_email("moved").is_some());
    }

    /// A deletion that cannot be settled now stays queued, and one from a
    /// read-only account asks the server nothing.
    #[test]
    fn a_deletion_the_server_does_not_settle_stays_queued() {
        let _env = crate::testing::env_lock();
        let dir = td_fs::TempDir::new("mail-destroy-unsettled").unwrap();
        std::env::set_var("XDG_CACHE_HOME", dir.path());
        std::env::set_var("XDG_RUNTIME_DIR", dir.path());
        std::fs::create_dir(dir.join("td-fetch")).unwrap();
        let cache = Cache::open("destroy-unsettled").unwrap();
        let pattern = UserRegex::compile(".*").unwrap();
        let held = || found("s1", &[message("m", "trash", "2026-02-01")]);
        let malformed = || {
            (
                "Email/get",
                td_json::json!({"accountId": "account", "state": "s1", "list": [{"id": "m"}]}),
            )
        };
        let another = || {
            (
                "Email/set",
                td_json::json!({"type": "stateMismatch", "answers": "another call"}),
            )
        };
        queue_offline(Some(&cache), &delete_in_trash("m"), None).unwrap();
        for replies in [
            (0..4).flat_map(|_| [held(), mismatch()]).collect(),
            vec![held(), another()],
            vec![malformed()],
        ] {
            answered(dir.path(), replies, |client| {
                replay_queued_mutations(client, &mut Vec::new(), &[], &[], &pattern, &cache);
            });
            assert!(cache.has_queued_operations());
        }
        let refused = JmapClient::read_only_for_tests().destroy_email_in("trash", "m");
        assert!(refused.unwrap_err().to_string().contains("read-only"));
    }

    /// A draft that the server finds gone when it is to delete it, state or
    /// not, may have been sent: this did not delete it.
    #[test]
    fn a_draft_gone_at_its_deletion_is_not_one_this_deleted() {
        let _env = crate::testing::env_lock();
        let dir = td_fs::TempDir::new("mail-destroy-gone").unwrap();
        std::env::set_var("XDG_RUNTIME_DIR", dir.path());
        std::fs::create_dir(dir.join("td-fetch")).unwrap();
        let draft = td_json::json!({
            "id": "m", "keywords": {"$draft": true}, "mailboxIds": {"drafts": true}
        });
        let gone = (
            "Email/set",
            td_json::json!({"accountId": "account", "notDestroyed": {"m": {"type": "notFound"}}}),
        );
        for (answer, done) in [(gone, false), (destroyed("m"), true)] {
            let replies = vec![found("s1", std::slice::from_ref(&draft)), answer];
            answered(dir.path(), replies, |client| {
                let filed = client.destroy_draft_in("drafts", "m").unwrap();
                assert_eq!(matches!(filed, Deletion::Done), done);
                assert_eq!(matches!(filed, Deletion::Gone), !done);
            });
        }
    }

    /// A deletion an earlier td-mail queued names no folder.
    #[test]
    fn a_queued_deletion_keeps_its_folder() {
        for mailbox_id in [None, Some("trash".to_string())] {
            let op = QueuedMutation::DestroyEmail {
                op_id: 1,
                id: "m".into(),
                mailbox_id,
            };
            let read = QueuedMutation::from_json(&op.to_json()).unwrap();
            assert_eq!(read.to_json().to_string(), op.to_json().to_string());
        }
        let old = td_json::json!({"kind": "destroy_email", "op_id": 1, "id": "m"});
        assert!(matches!(
            QueuedMutation::from_json(&old),
            Ok(QueuedMutation::DestroyEmail {
                mailbox_id: None,
                ..
            })
        ));
    }

    #[test]
    fn read_only_connection_does_not_queue_project_or_replay_mutations() {
        let _env = crate::testing::env_lock();
        let dir = td_fs::TempDir::new("mail-read-only-queue").unwrap();
        std::env::set_var("XDG_CACHE_HOME", dir.path());
        let cache = Cache::open("read-only").unwrap();
        let email =
            Email::from_json(&td_json::json!({"id":"message","keywords":{},"mailboxIds":{}}))
                .unwrap();
        cache.put_emails(&[email]);
        let client = JmapClient::read_only_for_tests();
        let op = QueuedMutation::MarkRead {
            op_id: 1,
            id: "message".into(),
        };
        let pattern = UserRegex::compile(".*").unwrap();
        let mut mailboxes = Vec::new();
        assert!(process_mutation_via_queue(
            &client,
            &op,
            &mut mailboxes,
            &[],
            &[],
            &pattern,
            Some(&cache)
        )
        .unwrap_err()
        .contains("read-only"));
        assert!(cache.queued_operations().is_empty());
        assert!(!cache
            .get_email("message")
            .unwrap()
            .keywords
            .contains_key("$seen"));
        queue_mutation(Some(&cache), &op).unwrap();
        let before = cache.queued_operations();
        replay_queued_mutations(&client, &mut mailboxes, &[], &[], &pattern, &cache);
        assert_eq!(cache.queued_operations(), before);
        assert!(!cache
            .get_email("message")
            .unwrap()
            .keywords
            .contains_key("$seen"));
    }

    #[test]
    fn background_body_queue_is_bounded_and_stops_after_transport_failure() {
        let _env = crate::testing::env_lock();
        let dir = td_fs::TempDir::new("mail-background-failure").unwrap();
        std::env::set_var("XDG_CACHE_HOME", dir.path());
        std::env::set_var("XDG_RUNTIME_DIR", dir.path());
        let emails = (0..=BACKGROUND_BODIES_MAX)
            .map(|id| {
                Email::from_json(&td_json::json!({
                    "id":format!("m{id}"),"tdMailSummary":true,"keywords":{},"mailboxIds":{}
                }))
                .unwrap()
            })
            .collect::<Vec<_>>();
        let cache = Cache::open("failure").unwrap();
        cache.put_emails(&emails);
        let mut pending = BackgroundBodies::default();
        pending.queue(&emails);
        assert_eq!(pending.0.len(), BACKGROUND_BODIES_MAX);
        assert_eq!(pending.0.front().map(String::as_str), Some("m1"));
        pending.queue(emails.get(1..).unwrap());
        assert_eq!(pending.0.len(), BACKGROUND_BODIES_MAX);
        pending.warm_one(&JmapClient::unreachable_for_tests(), &cache);
        assert!(
            pending.0.is_empty(),
            "do not try every ID against a failed transport"
        );
        assert!(cache.get_email("m1").unwrap().is_summary());
        pending.queue(emails.get(..1).unwrap());
        cache.remove_email("m0");
        pending.warm_one(&JmapClient::unreachable_for_tests(), &cache);
        assert!(cache.get_email("m0").is_none());
    }

    #[test]
    fn interactive_listing_warms_offline_body_then_yields_to_shutdown() {
        use std::io::{BufRead, Read, Write};
        use std::os::unix::net::UnixListener;
        use std::time::{Duration, Instant};

        let _env = crate::testing::env_lock();
        let dir = td_fs::TempDir::new("mail-background-bodies").unwrap();
        std::env::set_var("XDG_CACHE_HOME", dir.path());
        std::env::set_var("XDG_RUNTIME_DIR", dir.path());
        std::fs::create_dir(dir.join("td-fetch")).unwrap();
        let listener = UnixListener::bind(dir.join("td-fetch/socket")).unwrap();
        listener.set_nonblocking(true).unwrap();
        let (body_started, body_wait) = mpsc::channel();
        let (release, released) = mpsc::channel();
        let server = thread::spawn(move || {
            for step in 0..3 {
                let deadline = Instant::now() + Duration::from_secs(10);
                let mut socket = loop {
                    match listener.accept() {
                        Ok((socket, _)) => break socket,
                        Err(error) if error.kind() == std::io::ErrorKind::WouldBlock => {
                            assert!(Instant::now() < deadline, "missing fetch step {step}");
                            thread::sleep(Duration::from_millis(5));
                        }
                        Err(error) => panic!("accept: {error}"),
                    }
                };
                socket
                    .set_read_timeout(Some(Duration::from_secs(5)))
                    .unwrap();
                socket
                    .set_write_timeout(Some(Duration::from_secs(5)))
                    .unwrap();
                let mut reader = std::io::BufReader::new(socket.try_clone().unwrap());
                let mut length = None;
                loop {
                    let mut line = String::new();
                    assert!(reader.read_line(&mut line).unwrap() > 0);
                    if line == "\n" {
                        break;
                    }
                    if let Some(value) = line.strip_prefix("body ") {
                        length = Some(value.trim().parse::<usize>().unwrap());
                    }
                }
                let mut bytes = vec![0; length.unwrap()];
                reader.read_exact(&mut bytes).unwrap();
                let request = td_json::parse(std::str::from_utf8(&bytes).unwrap()).unwrap();
                let call = &request["methodCalls"][0];
                let expected = if step == 0 {
                    "Email/query"
                } else {
                    "Email/get"
                };
                assert_eq!(call[0].as_str(), Some(expected));
                let result = match step {
                    0 => {
                        td_json::json!({"accountId":"account","ids":["a","b"],"position":0,"total":2,"queryState":"q"})
                    }
                    1 => {
                        assert_ne!(call[1]["fetchTextBodyValues"].as_bool(), Some(true));
                        td_json::json!({"accountId":"account","state":"s","notFound":[],"list":[
                            {"id":"a","subject":"first","keywords":{},"mailboxIds":{"inbox":true}},
                            {"id":"b","subject":"second","keywords":{},"mailboxIds":{"inbox":true}}
                        ]})
                    }
                    _ => {
                        assert_eq!(call[1]["ids"], td_json::json!(["a"]));
                        assert_eq!(call[1]["fetchTextBodyValues"].as_bool(), Some(true));
                        body_started.send(()).unwrap();
                        released.recv_timeout(Duration::from_secs(5)).unwrap();
                        td_json::json!({"accountId":"account","state":"s","notFound":[],"list":[
                            {"id":"a","subject":"stale","keywords":{},"mailboxIds":{"inbox":true},
                            "textBody":[{"partId":"1"}],"bodyValues":{"1":{"value":"available offline","isTruncated":false,"isEncodingProblem":false}}}
                        ]})
                    }
                };
                let reply = td_json::json!({"methodResponses":[[expected,result,call[2].clone()]]})
                    .to_string();
                write!(
                    socket,
                    "td-fetch 1\nstatus 200\nbody {}\n\n{}",
                    reply.len(),
                    reply
                )
                .unwrap();
            }
            listener
        });
        let cache = Cache::open("background").unwrap();
        let (commands, cmd_rx) = mpsc::channel();
        let (resp_tx, responses) = mpsc::channel();
        let backend = thread::spawn(move || {
            backend_loop(
                Some(JmapClient::unreachable_for_tests()),
                false,
                cmd_rx,
                &resp_tx,
                None,
                Arc::new(Vec::new()),
                Arc::new(Vec::new()),
                Arc::new(UserRegex::compile(".*").unwrap()),
                Arc::new(UserRegex::compile(".*").unwrap()),
                Some(cache),
                None,
                SpamConfig {
                    enabled: false,
                    threshold: 0.9,
                    ham_threshold: 0.1,
                    min_training: 1,
                },
                Arc::new(std::sync::Mutex::new(crate::spam::SpamModel::default())),
            )
        });
        commands
            .send(BackendCommand::QueryEmails {
                origin: "interactive".into(),
                mailbox_id: "inbox".into(),
                page_size: 50,
                position: 0,
                search_id: None,
                search_query: None,
                search_from: None,
                received_after: None,
                received_before: None,
            })
            .unwrap();
        assert!(matches!(
            responses.recv_timeout(Duration::from_secs(5)).unwrap(),
            BackendResponse::EmailListPreview { .. }
        ));
        assert!(matches!(
            responses.recv_timeout(Duration::from_secs(5)).unwrap(),
            BackendResponse::Emails { emails: Ok(_), .. }
        ));
        body_wait.recv_timeout(Duration::from_secs(5)).unwrap();
        commands.send(BackendCommand::Shutdown).unwrap();
        release.send(()).unwrap();
        let listener = server.join().unwrap();
        backend.join().unwrap();
        assert!(
            listener.accept().is_err(),
            "shutdown must precede the second body request"
        );
        assert!(
            responses.try_recv().is_err(),
            "hydration emits no UI response"
        );
        let cache = Cache::open("background").unwrap();
        assert!(!cache.get_email("a").unwrap().is_summary());
        assert!(cache.get_email("b").unwrap().is_summary());
        assert_eq!(
            cache.get_email("a").unwrap().subject.as_deref(),
            Some("first")
        );
        assert_eq!(cache.filter_unprocessed(&["a".into()]), vec!["a"]);
        let (tx, rx) = mpsc::channel();
        handle_offline_command(
            BackendCommand::GetEmail { id: "a".into() },
            &tx,
            &Some(cache),
            &mut Vec::new(),
            1,
            Some("offline"),
        );
        match rx.recv().unwrap() {
            BackendResponse::EmailBody { result, .. } => {
                assert_eq!(result.unwrap().body_values["1"].value, "available offline")
            }
            _ => panic!("offline body response"),
        }
    }

    /// Online, a picture is fetched from the account's download URL with
    /// its part's blob, the fetch service asked to refuse a body past the
    /// picture's limit; one within it comes, one past it does not.
    #[test]
    fn a_picture_is_fetched_within_its_limit() {
        use std::io::{BufRead, Write};
        use std::os::unix::net::UnixListener;
        use std::time::{Duration, Instant};
        let _env = crate::testing::env_lock();
        let dir = td_fs::TempDir::new("mail-picture-fetch").unwrap();
        std::env::set_var("XDG_RUNTIME_DIR", dir.path());
        std::fs::create_dir(dir.join("td-fetch")).unwrap();
        let listener = UnixListener::bind(dir.join("td-fetch/socket")).unwrap();
        listener.set_nonblocking(true).unwrap();
        // Answers one request with `body`, and says what it was asked.
        let serve = |listener: &UnixListener, body: Vec<u8>| {
            let listener = listener.try_clone().unwrap();
            thread::spawn(move || {
                let deadline = Instant::now() + Duration::from_secs(5);
                let mut socket = loop {
                    match listener.accept() {
                        Ok((socket, _)) => break socket,
                        Err(error) if error.kind() == std::io::ErrorKind::WouldBlock => {
                            assert!(Instant::now() < deadline);
                            thread::sleep(Duration::from_millis(5));
                        }
                        Err(error) => panic!("accept: {error}"),
                    }
                };
                socket
                    .set_read_timeout(Some(Duration::from_secs(5)))
                    .unwrap();
                let mut reader = std::io::BufReader::new(socket.try_clone().unwrap());
                // The request's head ends at its body's length; a GET's is 0.
                let mut head = String::new();
                loop {
                    let mut line = String::new();
                    assert!(reader.read_line(&mut line).unwrap() > 0);
                    head.push_str(&line);
                    if line.starts_with("body ") {
                        break;
                    }
                }
                let _ = write!(socket, "td-fetch 1\nstatus 200\nbody {}\n\n", body.len());
                let _ = socket.write_all(&body);
                head
            })
        };
        let client = JmapClient::downloading_for_tests(
            "https://mail.invalid/download/{accountId}/{blobId}/{name}?type={type}",
        );
        let server = serve(&listener, b"\x89PNG within".to_vec());
        let fetched = fetch_picture(&client, "blob 2", "image/png", 64);
        let head = server.join().unwrap();
        assert_eq!(fetched.as_deref(), Ok(&b"\x89PNG within"[..]));
        assert!(head.contains("limit 64\n"), "{head}");
        assert!(
            head.contains(
                "url https://mail.invalid/download/account/blob%202/picture?type=image%2Fpng\n"
            ),
            "{head}"
        );
        let server = serve(&listener, vec![0; 65]);
        assert_eq!(
            fetch_picture(&client, "blob-2", "image/png", 64),
            Err(PictureUnavailable)
        );
        assert!(server.join().unwrap().contains("limit 64\n"));
    }

    /// A picture is fetched only from the account's own origin, its
    /// scheme, host and port: a redirect within it is followed, and one
    /// to any other origin is refused before any request goes there, so
    /// the picture is not shown and the fetch service is asked nothing
    /// more; a download URL elsewhere is not asked at all.
    #[test]
    fn a_picture_is_fetched_only_from_the_accounts_origin() {
        use std::io::{BufRead, Write};
        use std::os::unix::net::UnixListener;
        use std::time::{Duration, Instant};
        let _env = crate::testing::env_lock();
        let dir = td_fs::TempDir::new("mail-picture-origin").unwrap();
        std::env::set_var("XDG_RUNTIME_DIR", dir.path());
        std::fs::create_dir(dir.join("td-fetch")).unwrap();
        let listener = UnixListener::bind(dir.join("td-fetch/socket")).unwrap();
        listener.set_nonblocking(true).unwrap();
        // Answers the requests `replies` come for, in turn, within a
        // second each: the head of each request asked.
        let serve = |listener: &UnixListener, replies: Vec<Vec<u8>>| {
            let listener = listener.try_clone().unwrap();
            thread::spawn(move || {
                let mut heads = Vec::new();
                for reply in replies {
                    let deadline = Instant::now() + Duration::from_secs(1);
                    let mut socket = loop {
                        match listener.accept() {
                            Ok((socket, _)) => break Some(socket),
                            Err(error) if error.kind() == std::io::ErrorKind::WouldBlock => {
                                if Instant::now() > deadline {
                                    break None;
                                }
                                thread::sleep(Duration::from_millis(5));
                            }
                            Err(error) => panic!("accept: {error}"),
                        }
                    };
                    let Some(socket) = socket.as_mut() else {
                        break;
                    };
                    socket
                        .set_read_timeout(Some(Duration::from_secs(5)))
                        .unwrap();
                    let mut reader = std::io::BufReader::new(socket.try_clone().unwrap());
                    let mut head = String::new();
                    loop {
                        let mut line = String::new();
                        assert!(reader.read_line(&mut line).unwrap() > 0);
                        head.push_str(&line);
                        if line.starts_with("body ") {
                            break;
                        }
                    }
                    let _ = socket.write_all(&reply);
                    heads.push(head);
                }
                heads
            })
        };
        let moved = |location: &str| {
            format!("td-fetch 1\nstatus 302\nheader location: {location}\nbody 0\n\n").into_bytes()
        };
        let png = b"td-fetch 1\nstatus 200\nbody 4\n\n\x89PNG".to_vec();
        let client = JmapClient::downloading_for_tests(
            "https://mail.invalid/download/{accountId}/{blobId}/{name}?type={type}",
        );
        // Within the origin, its port the scheme's own spelled out.
        let server = serve(
            &listener,
            vec![moved("https://MAIL.invalid:443/elsewhere/p"), png.clone()],
        );
        let fetched = fetch_picture(&client, "b1", "image/png", 64);
        let heads = server.join().unwrap();
        assert_eq!(fetched.as_deref(), Ok(&b"\x89PNG"[..]));
        assert_eq!(heads.len(), 2);
        assert!(heads[1].contains("url https://MAIL.invalid:443/elsewhere/p\n"));
        for elsewhere in [
            "https://other.invalid/p",
            "http://mail.invalid/p",
            "https://mail.invalid:8443/p",
            "//other.invalid/p",
        ] {
            let server = serve(&listener, vec![moved(elsewhere), png.clone()]);
            let fetched = fetch_picture(&client, "b1", "image/png", 64);
            let heads = server.join().unwrap();
            assert_eq!(fetched, Err(PictureUnavailable), "{elsewhere}");
            assert_eq!(heads.len(), 1, "{elsewhere}");
        }
        let off = JmapClient::downloading_for_tests(
            "https://cdn.invalid/download/{accountId}/{blobId}/{name}?type={type}",
        );
        let server = serve(&listener, vec![png.clone()]);
        {
            let error = off.download_picture("b1", "image/png", 64).unwrap_err();
            assert!(matches!(error, JmapError::PictureOrigin));
            assert_eq!(error.to_string(), "picture is outside the account origin");
            assert_eq!(
                fetch_picture(&off, "b1", "image/png", 64),
                Err(PictureUnavailable)
            );
        }
        assert!(server.join().unwrap().is_empty());
    }

    /// Offline, a picture asked for is answered at once as not
    /// available, so the page lays the `img` without it.
    #[test]
    fn an_offline_picture_is_answered_not_available() {
        let (tx, rx) = mpsc::channel();
        handle_offline_command(
            BackendCommand::FetchPicture {
                email_id: "e1".into(),
                blob_id: "b2".into(),
                content_type: "image/png".into(),
                limit: 1 << 20,
            },
            &tx,
            &None,
            &mut Vec::new(),
            1,
            Some("offline"),
        );
        match rx.recv().unwrap() {
            BackendResponse::PictureFetched {
                email_id,
                blob_id,
                result,
            } => {
                assert_eq!((email_id.as_str(), blob_id.as_str()), ("e1", "b2"));
                assert_eq!(result, Err(PictureUnavailable));
            }
            _ => panic!("offline picture response"),
        }
    }

    #[test]
    fn newer_moves_supersede_pending_rule_destinations_and_refuse_legacy_selections() {
        let _env = crate::testing::env_lock();
        let dir = crate::testing::tempdir().unwrap();
        std::env::set_var("XDG_CACHE_HOME", dir.path());
        let cache = Cache::open("move-queue").unwrap();
        let movement = |id: &str, target: &str| QueuedMutation::MoveEmail {
            op_id: 1,
            id: id.into(),
            to_mailbox_id: target.into(),
        };
        let plan = QueuedMutation::RuleActions {
            actions: vec![
                movement("done", "archive"),
                movement("a", "archive"),
                QueuedMutation::MarkRead {
                    op_id: 2,
                    id: "a".into(),
                },
            ],
        };
        let seq = queue_mutation(Some(&cache), &plan).unwrap();
        cache.advance_queued_operation(seq, 1).unwrap();
        let old = queue_mutation(Some(&cache), &movement("a", "trash")).unwrap();
        let latest = queue_mutation(Some(&cache), &movement("a", "inbox")).unwrap();
        assert!(cache.queued_operation(old).is_none());
        assert!(cache.queued_operation(latest).is_some());
        assert_eq!(cache.queued_progress(seq).unwrap(), 0);
        let value = td_json::parse_slice(&cache.queued_operation(seq).unwrap()).unwrap();
        let QueuedMutation::RuleActions { actions } = QueuedMutation::from_json(&value).unwrap()
        else {
            panic!("plan")
        };
        assert!(matches!(actions.as_slice(), [QueuedMutation::MarkRead { id, .. }] if id == "a"));
        for legacy in [
            QueuedMutation::MoveThread {
                op_id: 3,
                thread_id: "thread".into(),
                to_mailbox_id: "archive".into(),
            },
            QueuedMutation::RunRulesForMailbox {
                mailbox_id: "inbox".into(),
            },
        ] {
            let seq = queue_mutation(Some(&cache), &legacy).unwrap();
            let before = cache.queued_operations();
            assert!(queue_mutation(Some(&cache), &movement("a", "trash")).is_err());
            assert_eq!(cache.queued_operations(), before);
            assert!(cache.remove_queued_operation(seq));
        }
    }

    #[test]
    fn queued_flags_supersede_only_the_same_flag_and_preserve_legacy_entries() {
        let _env = crate::testing::env_lock();
        let dir = crate::testing::tempdir().unwrap();
        std::env::set_var("XDG_CACHE_HOME", dir.path());
        let cache = Cache::open("flag-queue").unwrap();
        let bulk = QueuedMutation::MarkMailboxRead {
            mailbox_id: "inbox".into(),
            mailbox_name: "Inbox".into(),
            email_ids: Some(vec!["a".into(), "b".into()]),
        };
        let seq = queue_mutation(Some(&cache), &bulk).unwrap();
        let star = QueuedMutation::SetFlagged {
            op_id: 1,
            id: "a".into(),
            flagged: true,
        };
        let star_seq = queue_mutation(Some(&cache), &star).unwrap();
        let unread = QueuedMutation::MarkUnread {
            op_id: 2,
            id: "a".into(),
        };
        queue_mutation(Some(&cache), &unread).unwrap();
        let persisted = td_json::parse_slice(&cache.queued_operation(seq).unwrap()).unwrap();
        assert_eq!(queue_strs(&persisted, "email_ids").unwrap(), ["b"]);
        assert!(cache.queued_operation(star_seq).is_some());
        let legacy = td_json::parse_slice(
            br#"{"kind":"mark_mailbox_read","mailbox_id":"inbox","mailbox_name":"Inbox"}"#,
        )
        .unwrap();
        let legacy = QueuedMutation::from_json(&legacy).unwrap();
        let legacy_seq = queue_mutation(Some(&cache), &legacy).unwrap();
        assert!(queue_mutation(Some(&cache), &unread).is_err());
        assert!(cache.queued_operation(legacy_seq).is_some());
    }

    #[test]
    fn rule_progress_is_a_small_cursor_and_supersession_rebases_it_atomically() {
        let _env = crate::testing::env_lock();
        let dir = crate::testing::tempdir().unwrap();
        std::env::set_var("XDG_CACHE_HOME", dir.path());
        let cache = Cache::open("rule-cursor").unwrap();
        let plan = QueuedMutation::RuleActions {
            actions: vec![
                QueuedMutation::MoveEmail {
                    op_id: 1,
                    id: "a".into(),
                    to_mailbox_id: "archive".into(),
                },
                QueuedMutation::MarkRead {
                    op_id: 2,
                    id: "a".into(),
                },
                QueuedMutation::SetFlagged {
                    op_id: 3,
                    id: "b".into(),
                    flagged: true,
                },
            ],
        };
        let seq = queue_mutation(Some(&cache), &plan).unwrap();
        let payload = cache.queued_operation(seq).unwrap();
        cache.advance_queued_operation(seq, 1).unwrap();
        assert_eq!(cache.queued_operation(seq).unwrap(), payload);
        queue_mutation(
            Some(&cache),
            &QueuedMutation::MarkUnread {
                op_id: 4,
                id: "a".into(),
            },
        )
        .unwrap();
        assert_eq!(cache.queued_progress(seq).unwrap(), 0);
        let plan = td_json::parse_slice(&cache.queued_operation(seq).unwrap()).unwrap();
        let QueuedMutation::RuleActions { actions } = QueuedMutation::from_json(&plan).unwrap()
        else {
            panic!("plan")
        };
        assert!(matches!(actions.as_slice(), [QueuedMutation::SetFlagged { id, .. }] if id == "b"));
        cache.advance_queued_operation(seq, 1).unwrap();
        assert!(cache.remove_queued_operation(seq));
        assert_eq!(cache.queued_progress(seq).unwrap(), 0);
    }

    /// A lost send's record reads back as written, beside the draft and
    /// private; one that is not a record, too long, or not a regular
    /// file is an error naming it; none is none; cleared, it is gone.
    #[test]
    fn a_lost_sends_record_is_kept_beside_the_draft() {
        use std::os::unix::fs::PermissionsExt;
        let dir = crate::testing::tempdir().unwrap();
        let draft = dir.path().join("td-mail-draft-1-1.eml");
        let record = dir.path().join("td-mail-draft-1-1.eml.lost");
        assert_eq!(crate::compose::lost_record_for(&draft), record);
        assert_eq!(read_lost(&draft), Ok(None));
        let lost = LostSend {
            message_id: "<a.b@example.com>".to_string(),
            since: 1_700_000_000,
            identity_id: "id-1".to_string(),
            create_in: Some("drafts-1".to_string()),
            sent: Some("sent-1".to_string()),
            waits: Some(1_600_000_000),
        };
        write_lost(&draft, &lost).unwrap();
        assert_eq!(
            std::fs::metadata(&record).unwrap().permissions().mode() & 0o777,
            0o600
        );
        assert_eq!(read_lost(&draft), Ok(Some(lost.clone())));
        for junk in [
            "message-id <a@b>\nsince 1\n",
            "message-id <a@b>\nsince soon\nidentity i\n",
            "message-id <a@b>\nsince 1\nidentity i\nextra x\n",
            "message-id <a@b>\nsince 1\nidentity i\nsent s\n",
            "message-id <a@b>\nsince 1\nidentity i\ncreate-in d\ncreate-in x\n",
            "message-id <a@b>\nsince 1\nidentity i\ncreate-in d\nsent s\nsent x\n",
            "message-id \nsince 1\nidentity i\n",
            "message-id <a@b>\nsince 1\nidentity i\nmessage-id <c@d>\n",
        ] {
            std::fs::write(&record, junk).unwrap();
            let err = read_lost(&draft).unwrap_err();
            assert!(err.contains("td-mail-draft-1-1.eml.lost"), "{err}");
        }
        std::fs::write(&record, "x".repeat(5000)).unwrap();
        assert!(read_lost(&draft).is_err());
        std::fs::remove_file(&record).unwrap();
        std::fs::create_dir(&record).unwrap();
        assert!(read_lost(&draft).is_err(), "a directory is not a record");
        std::fs::remove_dir(&record).unwrap();
        write_lost(&draft, &lost).unwrap();
        clear_lost(&draft);
        assert!(!record.exists());
        clear_lost(&draft);
    }

    /// Offline, an attach is still made, bounded by the fetch service's
    /// request bound since the server's is not known.
    #[test]
    fn an_offline_backend_attaches_under_the_fetch_bound() {
        let dir = crate::testing::tempdir().unwrap();
        let drafts = dir.path().join("td-mail/drafts");
        std::fs::create_dir_all(&drafts).unwrap();
        let draft = drafts.join("td-mail-draft-1-1.eml");
        std::fs::write(&draft, "From: me@example.com\n").unwrap();
        let source = dir.path().join("notes.txt");
        std::fs::write(&source, "n").unwrap();
        let (resp_tx, resp_rx) = mpsc::channel();
        let command = BackendCommand::AttachFile {
            draft: draft.clone(),
            sidecar: None,
            source: source.clone(),
        };
        assert!(handle_offline_command(
            command,
            &resp_tx,
            &None,
            &mut Vec::new(),
            1,
            Some("no network")
        ));
        let Ok(BackendResponse::FileAttached {
            draft: answered,
            source: from,
            result: Ok(attached),
        }) = resp_rx.try_recv()
        else {
            panic!("no attach answered");
        };
        assert_eq!((answered, from), (draft, source));
        assert!(attached.created);
        assert_eq!(attached.path, drafts.join("td-mail-att-1-1/notes.txt"));
        assert_eq!(std::fs::read_to_string(&attached.path).unwrap(), "n");
    }

    /// A backend started connecting holds a fetch until the connection is
    /// decided: a failure answers it from the (absent) cache with the
    /// offline diagnostic naming the failure, as it answers a mutation,
    /// a training request and a retention run; a connection that then
    /// lands takes the loop
    /// online, and the next fetch goes to the server, which is not there,
    /// so the answer is the fetch service's, not the cache's.
    #[test]
    fn a_connecting_backend_holds_commands_until_the_connection_is_decided() {
        let _env = crate::testing::env_lock();
        let runtime = crate::testing::tempdir().unwrap();
        std::env::set_var("XDG_RUNTIME_DIR", runtime.path());
        let (cmd_tx, cmd_rx) = mpsc::channel();
        let (resp_tx, resp_rx) = mpsc::channel();
        let regex = || Arc::new(UserRegex::compile(".*").unwrap());
        let spam_config = SpamConfig {
            enabled: false,
            threshold: 0.9,
            ham_threshold: 0.1,
            min_training: 1,
        };
        let backend = thread::spawn(move || {
            backend_loop(
                None,
                true,
                cmd_rx,
                &resp_tx,
                None,
                Arc::new(Vec::new()),
                Arc::new(Vec::new()),
                regex(),
                regex(),
                None,
                None,
                spam_config,
                Arc::new(std::sync::Mutex::new(crate::spam::SpamModel::default())),
            );
        });
        let fetch = |origin: &str| BackendCommand::FetchMailboxes {
            origin: origin.to_string(),
        };
        let answer = |resp_rx: &mpsc::Receiver<BackendResponse>| match resp_rx.recv() {
            Ok(BackendResponse::Mailboxes(Err(e))) => e,
            Ok(_) => panic!("expected a failed mailbox fetch, got another response"),
            Err(_) => panic!("expected a failed mailbox fetch, the backend is gone"),
        };
        let silent = |resp_rx: &mpsc::Receiver<BackendResponse>| {
            resp_rx
                .recv_timeout(std::time::Duration::from_millis(200))
                .is_err()
        };
        // A burst of the same fetch holds one.
        cmd_tx.send(fetch("startup")).unwrap();
        cmd_tx.send(fetch("refresh")).unwrap();
        assert!(
            silent(&resp_rx),
            "a held fetch was answered before the connection was decided"
        );
        cmd_tx
            .send(BackendCommand::ConnectFailed("no route to host".into()))
            .unwrap();
        // The reason is in every answer served offline, so the window
        // shows why it is on the cache and not only that it is.
        assert_eq!(
            answer(&resp_rx),
            "cache unavailable (offline mode: no route to host)"
        );
        cmd_tx
            .send(BackendCommand::MarkEmailRead {
                op_id: 7,
                id: "m1".to_string(),
            })
            .unwrap();
        match resp_rx.recv() {
            Ok(BackendResponse::EmailMutation { result, .. }) => assert_eq!(
                result,
                Err("cache unavailable (offline mode: no route to host)".to_string())
            ),
            _ => panic!("expected the mutation's answer"),
        }
        cmd_tx
            .send(BackendCommand::TrainMessage {
                origin: "test".to_string(),
                id: "m1".to_string(),
                spam: true,
            })
            .unwrap();
        match resp_rx.recv() {
            Ok(BackendResponse::MessageTrained { result, .. }) => assert_eq!(
                result,
                Err("training requires a connection (offline mode: no route to host)".to_string())
            ),
            _ => panic!("expected the training answer"),
        }
        cmd_tx
            .send(BackendCommand::ExecuteRetentionExpiry {
                policies: Vec::new(),
            })
            .unwrap();
        match resp_rx.recv() {
            Ok(BackendResponse::RetentionExecuted { result }) => assert_eq!(
                result.map(|_| ()),
                Err("cache unavailable (offline mode: no route to host)".to_string())
            ),
            _ => panic!("expected the retention answer"),
        }
        assert!(silent(&resp_rx), "the burst was held as two fetches");
        cmd_tx
            .send(BackendCommand::Connect(Box::new(
                JmapClient::unreachable_for_tests(),
            )))
            .unwrap();
        cmd_tx.send(fetch("connect")).unwrap();
        let online = answer(&resp_rx);
        assert!(!online.contains("offline mode"), "{online}");
        // A reconnect over a client goes on serving with it, and one that
        // fails leaves the backend on the client it had.
        cmd_tx.send(BackendCommand::Connecting).unwrap();
        cmd_tx.send(fetch("reconnect")).unwrap();
        let serving = answer(&resp_rx);
        assert!(!serving.contains("offline mode"), "{serving}");
        cmd_tx
            .send(BackendCommand::ConnectFailed("timed out".into()))
            .unwrap();
        cmd_tx.send(fetch("after")).unwrap();
        let still = answer(&resp_rx);
        assert!(!still.contains("offline mode"), "{still}");
        cmd_tx
            .send(BackendCommand::Connect(Box::new(
                JmapClient::unreachable_for_tests(),
            )))
            .unwrap();
        // The new client fetches the folders the views show, unasked.
        let refetched = answer(&resp_rx);
        assert!(!refetched.contains("offline mode"), "{refetched}");
        cmd_tx.send(fetch("replaced")).unwrap();
        let replaced = answer(&resp_rx);
        assert!(!replaced.contains("offline mode"), "{replaced}");
        cmd_tx.send(BackendCommand::Shutdown).unwrap();
        backend.join().unwrap();
        std::env::remove_var("XDG_RUNTIME_DIR");
    }

    /// A shutdown while the connection is pending answers what was held
    /// from the cache on the way out, as a failed connection would have.
    #[test]
    fn a_shutdown_while_connecting_answers_the_held_commands_offline() {
        let (cmd_tx, cmd_rx) = mpsc::channel();
        let (resp_tx, resp_rx) = mpsc::channel();
        let regex = || Arc::new(UserRegex::compile(".*").unwrap());
        let spam_config = SpamConfig {
            enabled: false,
            threshold: 0.9,
            ham_threshold: 0.1,
            min_training: 1,
        };
        let backend = thread::spawn(move || {
            backend_loop(
                None,
                true,
                cmd_rx,
                &resp_tx,
                None,
                Arc::new(Vec::new()),
                Arc::new(Vec::new()),
                regex(),
                regex(),
                None,
                None,
                spam_config,
                Arc::new(std::sync::Mutex::new(crate::spam::SpamModel::default())),
            );
        });
        cmd_tx
            .send(BackendCommand::CreateMailbox {
                name: "held".to_string(),
            })
            .unwrap();
        cmd_tx.send(BackendCommand::Shutdown).unwrap();
        backend.join().unwrap();
        match resp_rx.recv() {
            Ok(BackendResponse::MailboxCreated { name, result }) => {
                assert_eq!(name, "held");
                assert!(result.is_err());
            }
            Ok(_) => panic!("expected the held creation's answer, got another response"),
            Err(_) => panic!("the held creation was dropped"),
        }
    }

    /// A backend whose store another handle held when it started (the
    /// account's previous backend, finishing a request) opens it once it
    /// is free, before the next command: the first fetch has no cache at
    /// all, the one after the release has the (empty) cache.
    #[test]
    fn a_backend_opens_the_cache_once_the_lock_is_released() {
        let _env = crate::testing::env_lock();
        let dir = crate::testing::tempdir().unwrap();
        std::env::set_var("XDG_CACHE_HOME", dir.path());
        let held = Cache::open("backend_late_open").unwrap();
        let (cmd_tx, cmd_rx) = mpsc::channel();
        let (resp_tx, resp_rx) = mpsc::channel();
        let regex = || Arc::new(UserRegex::compile(".*").unwrap());
        let spam_config = SpamConfig {
            enabled: false,
            threshold: 0.9,
            ham_threshold: 0.1,
            min_training: 1,
        };
        let backend = thread::spawn(move || {
            backend_loop(
                None,
                false,
                cmd_rx,
                &resp_tx,
                None,
                Arc::new(Vec::new()),
                Arc::new(Vec::new()),
                regex(),
                regex(),
                None,
                Some("backend_late_open".to_string()),
                spam_config,
                Arc::new(std::sync::Mutex::new(crate::spam::SpamModel::default())),
            );
        });
        let fetch = |origin: &str| BackendCommand::FetchMailboxes {
            origin: origin.to_string(),
        };
        let answer = |resp_rx: &mpsc::Receiver<BackendResponse>| match resp_rx.recv() {
            Ok(BackendResponse::Mailboxes(Err(e))) => e,
            Ok(_) => panic!("expected a failed mailbox fetch, got another response"),
            Err(_) => panic!("expected a failed mailbox fetch, the backend is gone"),
        };
        cmd_tx.send(fetch("held")).unwrap();
        assert_eq!(answer(&resp_rx), "cache unavailable (offline mode)");
        drop(held);
        cmd_tx.send(fetch("released")).unwrap();
        assert_eq!(
            answer(&resp_rx),
            "no cached mailboxes available (offline mode)"
        );
        cmd_tx.send(BackendCommand::Shutdown).unwrap();
        backend.join().unwrap();
        std::env::remove_var("XDG_CACHE_HOME");
    }

    #[test]
    fn queued_rule_actions_compile_to_email_mutations() {
        let mailboxes = vec![
            Mailbox {
                id: "inbox".to_string(),
                name: "INBOX".to_string(),
                parent_id: None,
                role: Some("inbox".to_string()),
                total_emails: 1,
                unread_emails: 1,
                sort_order: 0,
            },
            Mailbox {
                id: "archive".to_string(),
                name: "Archive".to_string(),
                parent_id: None,
                role: Some("archive".to_string()),
                total_emails: 0,
                unread_emails: 0,
                sort_order: 1,
            },
            Mailbox {
                id: "trash".to_string(),
                name: "Trash".to_string(),
                parent_id: None,
                role: Some("trash".to_string()),
                total_emails: 0,
                unread_emails: 0,
                sort_order: 2,
            },
        ];
        let apps = vec![rules::RuleApplication {
            email_id: "e1".to_string(),
            rule_name: "r1".to_string(),
            actions: vec![
                rules::Action::MarkRead,
                rules::Action::Flag,
                rules::Action::Move {
                    target: "Archive".to_string(),
                },
                rules::Action::Delete,
            ],
        }];

        let ops = queued_mutations_for_rule_actions(&apps, &mailboxes);
        assert_eq!(ops.len(), 4);
        assert!(ops
            .iter()
            .any(|op| matches!(op, QueuedMutation::MarkRead { id, .. } if id == "e1")));
        assert!(ops.iter().any(
            |op| matches!(op, QueuedMutation::SetFlagged { id, flagged, .. } if id == "e1" && *flagged)
        ));
        let move_targets: Vec<String> = ops
            .iter()
            .filter_map(|op| match op {
                QueuedMutation::MoveEmail {
                    id, to_mailbox_id, ..
                } if id == "e1" => Some(to_mailbox_id.clone()),
                _ => None,
            })
            .collect();
        assert_eq!(move_targets.len(), 2);
        assert!(move_targets.contains(&"archive".to_string()));
        assert!(move_targets.contains(&"trash".to_string()));
    }

    /// A real date is its day index; an impossible one (the old arithmetic
    /// took 02-31 as a day in March) or a short one is no date at all.
    #[test]
    fn received_dates_are_day_indices_or_nothing() {
        assert_eq!(received_days("1970-01-01T00:00:00Z"), Some(0));
        assert_eq!(received_days("2024-02-29T23:59:59Z"), Some(19_782));
        assert_eq!(received_days("1969-12-31T12:00:00Z"), Some(-1));
        assert_eq!(received_days("2023-02-29T00:00:00Z"), None);
        assert_eq!(received_days("2024-02-31T00:00:00Z"), None);
        assert_eq!(received_days("2024-02"), None);
        // Exactly the UTCDate shape: no padding, sign or other separator.
        for bad in [
            "2024-1-5  T",
            " 2024-1-05",
            "2024x01x05",
            "+024-01-05",
            "-001-01-01",
        ] {
            assert_eq!(received_days(bad), None, "{bad:?}");
        }
    }

    #[test]
    fn queued_retention_actions_map_to_destroy_email_ops() {
        let candidates = vec![
            RetentionCandidate {
                id: "e1".to_string(),
                mailbox: "Trash".to_string(),
                mailbox_id: "trash".to_string(),
                policy: "p".to_string(),
                received_at: "2024-01-01".to_string(),
                from: "a@example.com".to_string(),
                subject: "s1".to_string(),
            },
            RetentionCandidate {
                id: "e2".to_string(),
                mailbox: "Trash".to_string(),
                mailbox_id: "trash".to_string(),
                policy: "p".to_string(),
                received_at: "2024-01-02".to_string(),
                from: "b@example.com".to_string(),
                subject: "s2".to_string(),
            },
        ];
        let ops = queued_mutations_for_retention(&candidates);
        assert_eq!(ops.len(), 2);
        assert!(matches!(
            &ops[0],
            QueuedMutation::DestroyEmail { id, .. } if id == "e1"
        ));
        assert!(matches!(
            &ops[1],
            QueuedMutation::DestroyEmail { id, .. } if id == "e2"
        ));
    }
}
