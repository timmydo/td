use std::collections::HashMap;
use td_json::{Json, ObjectBuilder, ToJson};

/// A JSON document did not have the shape a type needs. The text follows
/// serde's, so a diagnostic a user has seen before still reads the same.
pub type JsonError = String;

fn missing(field: &str) -> JsonError {
    format!("missing field `{}`", field)
}

fn wrong_type(field: &str, expected: &str) -> JsonError {
    format!("invalid type for `{}`: expected {}", field, expected)
}

/// The object a type reads its fields from.
fn object<'a>(value: &'a Json, what: &str) -> Result<&'a [(String, Json)], JsonError> {
    value.as_obj().ok_or_else(|| wrong_type(what, "an object"))
}

fn field<'a>(obj: &'a [(String, Json)], name: &str) -> Option<&'a Json> {
    obj.iter().find(|(k, _)| k == name).map(|(_, v)| v)
}

/// A present, non-null field. serde reads an explicit `null` for an `Option`
/// field as `None` and for a `#[serde(default)]` scalar as the default, so
/// absent and null are treated alike throughout.
fn present<'a>(obj: &'a [(String, Json)], name: &str) -> Option<&'a Json> {
    field(obj, name).filter(|v| !v.is_null())
}

fn req_str(obj: &[(String, Json)], name: &str) -> Result<String, JsonError> {
    match present(obj, name) {
        None => Err(missing(name)),
        Some(v) => v
            .as_str()
            .map(str::to_string)
            .ok_or_else(|| wrong_type(name, "a string")),
    }
}

fn opt_str(obj: &[(String, Json)], name: &str) -> Result<Option<String>, JsonError> {
    match present(obj, name) {
        None => Ok(None),
        Some(v) => v
            .as_str()
            .map(|s| Some(s.to_string()))
            .ok_or_else(|| wrong_type(name, "a string")),
    }
}

/// A `#[serde(default)]` string: absent or null reads as empty.
fn def_str(obj: &[(String, Json)], name: &str) -> Result<String, JsonError> {
    Ok(opt_str(obj, name)?.unwrap_or_default())
}

fn def_bool(obj: &[(String, Json)], name: &str) -> Result<bool, JsonError> {
    match present(obj, name) {
        None => Ok(false),
        Some(v) => v.as_bool().ok_or_else(|| wrong_type(name, "a boolean")),
    }
}

fn def_u32(obj: &[(String, Json)], name: &str) -> Result<u32, JsonError> {
    match present(obj, name) {
        None => Ok(0),
        Some(v) => v
            .as_u64()
            .and_then(|n| u32::try_from(n).ok())
            .ok_or_else(|| wrong_type(name, "a u32")),
    }
}

fn opt_u32(obj: &[(String, Json)], name: &str) -> Result<Option<u32>, JsonError> {
    match present(obj, name) {
        None => Ok(None),
        Some(v) => v
            .as_u64()
            .and_then(|n| u32::try_from(n).ok())
            .map(Some)
            .ok_or_else(|| wrong_type(name, "a u32")),
    }
}

fn opt_u64(obj: &[(String, Json)], name: &str) -> Result<Option<u64>, JsonError> {
    match present(obj, name) {
        None => Ok(None),
        Some(v) => v
            .as_u64()
            .map(Some)
            .ok_or_else(|| wrong_type(name, "a u64")),
    }
}

fn req_arr<'a>(obj: &'a [(String, Json)], name: &str) -> Result<&'a [Json], JsonError> {
    match present(obj, name) {
        None => Err(missing(name)),
        Some(v) => v.as_arr().ok_or_else(|| wrong_type(name, "an array")),
    }
}

fn strs(value: &Json, name: &str) -> Result<Vec<String>, JsonError> {
    let items = value.as_arr().ok_or_else(|| wrong_type(name, "an array"))?;
    items
        .iter()
        .map(|v| {
            v.as_str()
                .map(str::to_string)
                .ok_or_else(|| wrong_type(name, "an array of strings"))
        })
        .collect()
}

/// A `#[serde(default)]` `Vec<String>`.
fn def_strs(obj: &[(String, Json)], name: &str) -> Result<Vec<String>, JsonError> {
    match present(obj, name) {
        None => Ok(Vec::new()),
        Some(v) => strs(v, name),
    }
}

fn opt_strs(obj: &[(String, Json)], name: &str) -> Result<Option<Vec<String>>, JsonError> {
    match present(obj, name) {
        None => Ok(None),
        Some(v) => strs(v, name).map(Some),
    }
}

/// A `#[serde(default)]` `HashMap<String, bool>`; JMAP writes `true` for a set
/// keyword or for mailbox membership.
fn def_flags(obj: &[(String, Json)], name: &str) -> Result<HashMap<String, bool>, JsonError> {
    let Some(value) = present(obj, name) else {
        return Ok(HashMap::new());
    };
    let entries = object(value, name)?;
    let mut out = HashMap::with_capacity(entries.len());
    for (key, v) in entries {
        let flag = v.as_bool().ok_or_else(|| wrong_type(name, "a boolean"))?;
        out.insert(key.clone(), flag);
    }
    Ok(out)
}

/// A `#[serde(default)]` `HashMap<String, String>`.
fn def_string_map(
    obj: &[(String, Json)],
    name: &str,
) -> Result<HashMap<String, String>, JsonError> {
    let Some(value) = present(obj, name) else {
        return Ok(HashMap::new());
    };
    let entries = object(value, name)?;
    let mut out = HashMap::with_capacity(entries.len());
    for (key, v) in entries {
        let text = v.as_str().ok_or_else(|| wrong_type(name, "a string"))?;
        out.insert(key.clone(), text.to_string());
    }
    Ok(out)
}

fn read_list<T>(
    items: &[Json],
    read: fn(&Json) -> Result<T, JsonError>,
) -> Result<Vec<T>, JsonError> {
    items.iter().map(read).collect()
}

fn opt_list<T>(
    obj: &[(String, Json)],
    name: &str,
    read: fn(&Json) -> Result<T, JsonError>,
) -> Result<Option<Vec<T>>, JsonError> {
    match present(obj, name) {
        None => Ok(None),
        Some(v) => {
            let items = v.as_arr().ok_or_else(|| wrong_type(name, "an array"))?;
            read_list(items, read).map(Some)
        }
    }
}

/// The capability an account that sends mail carries (RFC 8621 §7).
pub const SUBMISSION_CAPABILITY: &str = "urn:ietf:params:jmap:submission";
pub const PARTIAL_SEARCH_CAPABILITY: &str = "https://timmydouglas.com/ns/mail-search-partial";
/// A search may be answered in parts: `searchNext` says where it goes on.
pub const SEARCH_STEPS_CAPABILITY: &str = "https://timmydouglas.com/ns/mail-search-steps";
const CORE_CAPABILITY: &str = "urn:ietf:params:jmap:core";

// JMAP Session (from .well-known/jmap)
#[derive(Debug)]
pub struct JmapSession {
    pub username: String,
    pub api_url: String,
    pub download_url: Option<String>,
    pub upload_url: Option<String>,
    pub event_source_url: Option<String>,
    /// The core capability's `maxSizeUpload`, when the session names it.
    pub max_size_upload: Option<u64>,
    pub max_objects_in_set: Option<u64>,
    pub max_objects_in_get: Option<u64>,
    pub primary_accounts: HashMap<String, String>,
    pub accounts: HashMap<String, JmapAccount>,
}

impl JmapSession {
    pub fn from_json(admission: &td_alloc::Alloc, value: &Json) -> Result<Self, JsonError> {
        let obj = object(value, "JmapSession")?;
        let accounts = match present(obj, "accounts") {
            None => HashMap::new(),
            Some(v) => {
                let entries = object(v, "accounts")?;
                let mut out = HashMap::with_capacity(entries.len());
                for (key, account) in entries {
                    out.insert(key.clone(), JmapAccount::from_json(account)?);
                }
                out
            }
        };
        let (max_size_upload, max_objects_in_set, max_objects_in_get) =
            match present(obj, "capabilities") {
                None => (None, None, None),
                Some(capabilities) => {
                    match present(object(capabilities, "capabilities")?, CORE_CAPABILITY) {
                        None => (None, None, None),
                        Some(core) => {
                            let core = object(core, CORE_CAPABILITY)?;
                            (
                                opt_u64(core, "maxSizeUpload")?,
                                opt_u64(core, "maxObjectsInSet")?,
                                opt_u64(core, "maxObjectsInGet")?,
                            )
                        }
                    }
                }
            };
        if max_objects_in_set == Some(0) {
            return Err("maxObjectsInSet must be positive".into());
        }
        if max_objects_in_get == Some(0) {
            return Err("maxObjectsInGet must be positive".into());
        }
        Ok(JmapSession {
            username: req_str(obj, "username")?,
            api_url: req_str(obj, "apiUrl")?,
            download_url: opt_str(obj, "downloadUrl")?,
            upload_url: opt_str(obj, "uploadUrl")?,
            event_source_url: present(obj, "eventSourceUrl")
                .and_then(Json::as_str)
                .filter(|url| url.len() <= super::events::MAX_URL)
                .and_then(|url| td_alloc::string_in(admission, url).ok()),
            max_size_upload,
            max_objects_in_set,
            max_objects_in_get,
            primary_accounts: def_string_map(obj, "primaryAccounts")?,
            accounts,
        })
    }

    /// Whether the session lists mail submission for `account_id`.
    pub fn submits(&self, account_id: &str) -> bool {
        self.accounts.get(account_id).is_some_and(|account| {
            account
                .capabilities
                .iter()
                .any(|uri| uri == SUBMISSION_CAPABILITY)
        })
    }
}

#[derive(Debug)]
pub struct JmapAccount {
    pub name: String,
    pub is_personal: bool,
    pub is_read_only: bool,
    /// The URIs of `accountCapabilities`.
    pub capabilities: Vec<String>,
}

impl JmapAccount {
    pub fn from_json(value: &Json) -> Result<Self, JsonError> {
        let obj = object(value, "JmapAccount")?;
        let capabilities = match present(obj, "accountCapabilities") {
            None => Vec::new(),
            Some(v) => object(v, "accountCapabilities")?
                .iter()
                .map(|(uri, _)| uri.clone())
                .collect(),
        };
        Ok(JmapAccount {
            name: req_str(obj, "name")?,
            is_personal: def_bool(obj, "isPersonal")?,
            is_read_only: def_bool(obj, "isReadOnly")?,
            capabilities,
        })
    }
}

/// An address the account may send as, `Identity/get`'s object.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct Identity {
    pub id: String,
    pub name: String,
    pub email: String,
}

impl Identity {
    pub fn from_json(value: &Json) -> Result<Self, JsonError> {
        let obj = object(value, "Identity")?;
        Ok(Identity {
            id: req_str(obj, "id")?,
            name: def_str(obj, "name")?,
            email: req_str(obj, "email")?,
        })
    }

    /// Whether the identity is `email`, case aside.
    pub fn is_address(&self, email: &str) -> bool {
        self.email.eq_ignore_ascii_case(email)
    }

    /// Whether the identity sends as `email`: the same address, case
    /// aside, or a `*@domain` identity for an address at that domain.
    pub fn matches(&self, email: &str) -> bool {
        if self.is_address(email) {
            return true;
        }
        match (self.email.strip_prefix("*@"), email.rsplit_once('@')) {
            (Some(wild), Some((_, domain))) => wild.eq_ignore_ascii_case(domain),
            _ => false,
        }
    }

    /// The identity among `identities` that sends as `email`: the one
    /// that is the address before a wildcard for its domain, whatever
    /// order the server lists them in.
    pub fn sending_as<'a>(identities: &'a [Identity], email: &str) -> Option<&'a Identity> {
        identities
            .iter()
            .find(|identity| identity.is_address(email))
            .or_else(|| identities.iter().find(|identity| identity.matches(email)))
    }
}

/// What `EmailSubmission/set` created, with the message it sent, and
/// whether the filing asked for on success (out of Drafts, into Sent)
/// was done, the server's reason when it was not.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct Submitted {
    pub email_id: String,
    pub submission_id: String,
    pub filed: Result<(), String>,
}

impl JmapSession {
    pub fn mail_account_id(&self) -> Option<&str> {
        // First try the standard primaryAccounts lookup
        if let Some(id) = self.primary_accounts.get("urn:ietf:params:jmap:mail") {
            return Some(id.as_str());
        }

        // Fallback: if there's exactly one account, use that
        if self.accounts.len() == 1 {
            return self.accounts.keys().next().map(|s| s.as_str());
        }

        None
    }
}

// JMAP Request/Response
#[derive(Debug)]
pub struct JmapRequest {
    pub using: Vec<&'static str>,
    pub method_calls: Vec<MethodCall>,
}

impl ToJson for JmapRequest {
    fn to_json(&self) -> Json {
        ObjectBuilder::new()
            .set("using", &self.using)
            .set("methodCalls", &self.method_calls)
            .build()
    }
}

#[derive(Debug)]
pub struct MethodCall(pub &'static str, pub Json, pub String);

impl ToJson for MethodCall {
    fn to_json(&self) -> Json {
        Json::Arr(vec![
            Json::Str(self.0.to_string()),
            self.1.clone(),
            Json::Str(self.2.clone()),
        ])
    }
}

#[derive(Debug)]
pub struct JmapResponse {
    pub method_responses: Vec<MethodResponse>,
    #[allow(dead_code)]
    pub session_state: String,
}

impl JmapResponse {
    pub fn from_json(value: &Json) -> Result<Self, JsonError> {
        let obj = object(value, "JmapResponse")?;
        let calls = req_arr(obj, "methodResponses")?;
        Ok(JmapResponse {
            method_responses: read_list(calls, MethodResponse::from_json)?,
            session_state: def_str(obj, "sessionState")?,
        })
    }
}

#[derive(Debug)]
pub struct MethodResponse(pub String, pub Json, #[allow(dead_code)] pub String);

impl MethodResponse {
    fn from_json(value: &Json) -> Result<Self, JsonError> {
        let items = value
            .as_arr()
            .ok_or_else(|| wrong_type("MethodResponse", "an array"))?;
        let name = items
            .first()
            .and_then(Json::as_str)
            .ok_or_else(|| wrong_type("MethodResponse", "a name"))?;
        let arguments = items
            .get(1)
            .ok_or_else(|| wrong_type("MethodResponse", "arguments"))?;
        let call_id = items
            .get(2)
            .and_then(Json::as_str)
            .ok_or_else(|| wrong_type("MethodResponse", "a call id"))?;
        Ok(MethodResponse(
            name.to_string(),
            arguments.clone(),
            call_id.to_string(),
        ))
    }
}

// Mailbox types
#[derive(Debug, Clone)]
pub struct Mailbox {
    pub id: String,
    pub name: String,
    pub parent_id: Option<String>,
    pub role: Option<String>,
    pub total_emails: u32,
    pub unread_emails: u32,
    pub sort_order: u32,
}

impl Mailbox {
    /// Its name behind those of the folders around it, which is also how a
    /// rule or a setting names it.
    pub fn path(
        &self,
        all: &[Mailbox],
        storage: &td_alloc::Alloc,
    ) -> Result<String, td_alloc::Error> {
        let mut around = Vec::new();
        let mut next = self.parent_id.as_deref();
        while let Some(outer) = next.and_then(|id| all.iter().find(|one| one.id == id)) {
            // No more than all of them, should a server let them go in a circle.
            if around.len() == all.len() {
                break;
            }
            td_alloc::push_in(storage, &mut around, outer.name.as_str())?;
            next = outer.parent_id.as_deref();
        }
        let mut path = String::new();
        for name in around.iter().rev() {
            td_alloc::push_str_in(storage, &mut path, name)?;
            td_alloc::push_str_in(storage, &mut path, "/")?;
        }
        td_alloc::push_str_in(storage, &mut path, &self.name)?;
        Ok(path)
    }

    pub fn from_json(value: &Json) -> Result<Self, JsonError> {
        let obj = object(value, "Mailbox")?;
        Ok(Mailbox {
            id: req_str(obj, "id")?,
            name: req_str(obj, "name")?,
            parent_id: opt_str(obj, "parentId")?,
            role: opt_str(obj, "role")?,
            total_emails: def_u32(obj, "totalEmails")?,
            unread_emails: def_u32(obj, "unreadEmails")?,
            sort_order: def_u32(obj, "sortOrder")?,
        })
    }
}

impl ToJson for Mailbox {
    fn to_json(&self) -> Json {
        ObjectBuilder::new()
            .set("id", &self.id)
            .set("name", &self.name)
            .set("parentId", &self.parent_id)
            .set("role", &self.role)
            .set("totalEmails", self.total_emails)
            .set("unreadEmails", self.unread_emails)
            .set("sortOrder", self.sort_order)
            .build()
    }
}

/// What to change of a folder.
#[derive(Debug, PartialEq, Eq)]
pub enum MailboxEdit {
    Name(String),
    /// Into this folder, or into none.
    Parent(Option<String>),
}

#[derive(Debug)]
pub struct MailboxGetResponse {
    #[allow(dead_code)]
    pub account_id: String,
    #[allow(dead_code)]
    pub state: String,
    pub list: Vec<Mailbox>,
    #[allow(dead_code)]
    pub not_found: Vec<String>,
}

impl MailboxGetResponse {
    pub fn from_json(value: &Json) -> Result<Self, JsonError> {
        let obj = object(value, "MailboxGetResponse")?;
        Ok(MailboxGetResponse {
            account_id: req_str(obj, "accountId")?,
            state: req_str(obj, "state")?,
            list: read_list(req_arr(obj, "list")?, Mailbox::from_json)?,
            not_found: def_strs(obj, "notFound")?,
        })
    }
}

// Email types
#[derive(Debug)]
pub struct EmailQueryResponse {
    #[allow(dead_code)]
    pub account_id: String,
    #[allow(dead_code)]
    pub query_state: String,
    pub ids: Vec<String>,
    pub position: u32,
    pub total: Option<u32>,
    pub limit: Option<u32>,
    pub search_skipped: u32,
    pub search_next: Option<String>,
}

impl EmailQueryResponse {
    /// An uncapped or server-capped short first page exhausted the query.
    /// What is behind the page, where the search was asked for in `steps`.
    pub fn next(&mut self, steps: bool, limit: u32) -> Option<Next> {
        match self.search_next.take() {
            Some(place) => Some(Next::At(place)),
            // A page for no messages says nothing of what there is.
            None => (steps && limit > 0).then_some(Next::End),
        }
    }

    pub fn prefix_total(&self, requested: u32) -> Option<u32> {
        self.total.or_else(|| {
            let loaded = u32::try_from(self.ids.len()).ok()?;
            let limit = self.limit.unwrap_or(requested).min(requested);
            let whole = self.search_skipped == 0 && self.search_next.is_none();
            (self.position == 0 && whole && loaded < limit).then_some(loaded)
        })
    }

    pub fn from_json(value: &Json) -> Result<Self, JsonError> {
        let obj = object(value, "EmailQueryResponse")?;
        let ids = present(obj, "ids").ok_or_else(|| missing("ids"))?;
        let search_skipped = def_u32(obj, "searchSkipped")?;
        let total = opt_u32(obj, "total")?;
        if search_skipped != 0 && total.is_some() {
            return Err("Incomplete search cannot claim an exact total".into());
        }
        Ok(EmailQueryResponse {
            account_id: req_str(obj, "accountId")?,
            query_state: req_str(obj, "queryState")?,
            ids: strs(ids, "ids")?,
            position: def_u32(obj, "position")?,
            total,
            limit: opt_u32(obj, "limit")?,
            search_skipped,
            search_next: opt_str(obj, "searchNext")?,
        })
    }
}

/// What a server that takes a search in steps says is behind its answer.
#[derive(Clone, Debug, PartialEq, Eq)]
pub enum Next {
    /// The search goes on from this place.
    At(String),
    /// It has looked at everything.
    End,
}

#[derive(Debug)]
pub struct EmailQueryResult {
    pub ids: Vec<String>,
    pub total: Option<u32>,
    pub search_skipped: u32,
    pub search_next: Option<Next>,
    pub position: u32,
}

/// The JMAP properties `Email` reads into named fields. Anything else the
/// server sends is kept in `extra` and written back out unchanged, which is
/// what `#[serde(flatten)]` did.
const EMAIL_KNOWN: &[&str] = &[
    "id",
    "threadId",
    "from",
    "to",
    "cc",
    "replyTo",
    "subject",
    "receivedAt",
    "sentAt",
    "preview",
    "textBody",
    "htmlBody",
    "bodyValues",
    "keywords",
    "mailboxIds",
    "messageId",
    "references",
    "attachments",
];

#[derive(Debug, Clone)]
pub struct Email {
    pub id: String,
    pub thread_id: Option<String>,
    pub from: Option<Vec<EmailAddress>>,
    pub to: Option<Vec<EmailAddress>>,
    pub cc: Option<Vec<EmailAddress>>,
    pub reply_to: Option<Vec<EmailAddress>>,
    pub subject: Option<String>,
    pub received_at: Option<String>,
    pub sent_at: Option<String>,
    pub preview: Option<String>,
    pub text_body: Option<Vec<BodyPart>>,
    pub html_body: Option<Vec<BodyPart>>,
    pub body_values: HashMap<String, BodyValue>,
    pub keywords: HashMap<String, bool>,
    pub mailbox_ids: HashMap<String, bool>,
    pub message_id: Option<Vec<String>>,
    pub references: Option<Vec<String>>,
    pub attachments: Option<Vec<BodyPart>>,
    /// Every property above is not one of; kept so a cache round-trip and a
    /// custom-header rule both see what the server actually sent.
    pub extra: HashMap<String, Json>,
}

impl Email {
    pub fn is_summary(&self) -> bool {
        self.extra.get("tdMailSummary").and_then(Json::as_bool) == Some(true)
    }

    pub fn retain_cached_body(&mut self, cached: &Self) {
        if !self.is_summary() || cached.is_summary() || cached.is_unreadable() {
            return;
        }
        self.preview = cached.preview.clone();
        self.text_body = cached.text_body.clone();
        self.html_body = cached.html_body.clone();
        self.body_values = cached.body_values.clone();
        self.attachments = cached.attachments.clone();
        self.reply_to = cached.reply_to.clone();
        self.message_id = cached.message_id.clone();
        self.references = cached.references.clone();
        self.sent_at = cached.sent_at.clone();
        self.extra.remove("tdMailSummary");
    }

    pub fn is_unreadable(&self) -> bool {
        self.extra.get("tdMailUnreadable").and_then(Json::as_bool) == Some(true)
    }

    pub fn mark_unreadable(&mut self) {
        self.extra
            .insert("tdMailUnreadable".into(), Json::Bool(true));
    }

    pub fn display_subject(&self) -> &str {
        if self.is_unreadable() {
            "[Unreadable message]"
        } else {
            self.subject.as_deref().unwrap_or("(no subject)")
        }
    }

    pub fn from_json(value: &Json) -> Result<Self, JsonError> {
        let obj = object(value, "Email")?;
        let body_values = match present(obj, "bodyValues") {
            None => HashMap::new(),
            Some(v) => {
                let entries = object(v, "bodyValues")?;
                let mut out = HashMap::with_capacity(entries.len());
                for (key, body) in entries {
                    out.insert(key.clone(), BodyValue::from_json(body)?);
                }
                out
            }
        };
        let mut extra = HashMap::new();
        for (key, v) in obj {
            if !EMAIL_KNOWN.contains(&key.as_str()) {
                extra.insert(key.clone(), v.clone());
            }
        }
        Ok(Email {
            id: req_str(obj, "id")?,
            thread_id: opt_str(obj, "threadId")?,
            from: opt_list(obj, "from", EmailAddress::from_json)?,
            to: opt_list(obj, "to", EmailAddress::from_json)?,
            cc: opt_list(obj, "cc", EmailAddress::from_json)?,
            reply_to: opt_list(obj, "replyTo", EmailAddress::from_json)?,
            subject: opt_str(obj, "subject")?,
            received_at: opt_str(obj, "receivedAt")?,
            sent_at: opt_str(obj, "sentAt")?,
            preview: opt_str(obj, "preview")?,
            text_body: opt_list(obj, "textBody", BodyPart::from_json)?,
            html_body: opt_list(obj, "htmlBody", BodyPart::from_json)?,
            body_values,
            keywords: def_flags(obj, "keywords")?,
            mailbox_ids: def_flags(obj, "mailboxIds")?,
            message_id: opt_strs(obj, "messageId")?,
            references: opt_strs(obj, "references")?,
            attachments: opt_list(obj, "attachments", BodyPart::from_json)?,
            extra,
        })
    }
}

impl ToJson for Email {
    fn to_json(&self) -> Json {
        let mut obj = ObjectBuilder::new()
            .set("id", &self.id)
            .set("threadId", &self.thread_id)
            .set("from", &self.from)
            .set("to", &self.to)
            .set("cc", &self.cc)
            .set("replyTo", &self.reply_to)
            .set("subject", &self.subject)
            .set("receivedAt", &self.received_at)
            .set("sentAt", &self.sent_at)
            .set("preview", &self.preview)
            .set("textBody", &self.text_body)
            .set("htmlBody", &self.html_body)
            .set("bodyValues", sorted_object(&self.body_values))
            .set("keywords", sorted_object(&self.keywords))
            .set("mailboxIds", sorted_object(&self.mailbox_ids))
            .set("messageId", &self.message_id)
            .set("references", &self.references)
            .set("attachments", &self.attachments);
        // Sorted, because a `HashMap`'s own order is not reproducible and a
        // cache entry must re-serialise to the same bytes.
        let mut names: Vec<&String> = self.extra.keys().collect();
        names.sort();
        for name in names {
            if let Some(value) = self.extra.get(name) {
                obj = obj.set(name.clone(), value);
            }
        }
        obj.build()
    }
}

#[derive(Debug, Clone, PartialEq, Eq)]
pub struct EmailAddress {
    pub name: Option<String>,
    pub email: Option<String>,
}

impl EmailAddress {
    pub fn from_json(value: &Json) -> Result<Self, JsonError> {
        let obj = object(value, "EmailAddress")?;
        Ok(EmailAddress {
            name: opt_str(obj, "name")?,
            email: opt_str(obj, "email")?,
        })
    }
}

impl ToJson for EmailAddress {
    fn to_json(&self) -> Json {
        ObjectBuilder::new()
            .set("name", &self.name)
            .set("email", &self.email)
            .build()
    }
}

impl EmailAddress {
    /// The address as a draft header carries it, on one line: `Name
    /// <box@host>` with the name quoted, `"` and `\` escaped, when it
    /// carries anything but RFC 5322 atext and spaces, so a name with a
    /// comma or angle brackets reads back as one address; `box@host`
    /// alone without a name. A control character in either, the newline
    /// a decoded header may hold included, is a space in the name and
    /// dropped from the address, so neither begins another header line.
    pub fn header_form(&self) -> String {
        let quoted_name = self.name.as_deref().filter(|n| !n.is_empty()).map(|name| {
            let name: String = name
                .chars()
                .map(|c| if c.is_control() { ' ' } else { c })
                .collect();
            let plain = name.chars().all(|c| {
                c == ' ' || c.is_ascii_alphanumeric() || "!#$%&'*+-/=?^_`{|}~".contains(c)
            });
            if plain {
                name
            } else {
                let mut quoted = String::with_capacity(name.len() + 2);
                quoted.push('"');
                for c in name.chars() {
                    if c == '"' || c == '\\' {
                        quoted.push('\\');
                    }
                    quoted.push(c);
                }
                quoted.push('"');
                quoted
            }
        });
        let email = self.email.as_deref().map(|email| {
            email
                .chars()
                .filter(|c| !c.is_control())
                .collect::<String>()
        });
        match (quoted_name, email) {
            (Some(name), Some(email)) => format!("{name} <{email}>"),
            (None, Some(email)) => email,
            (Some(name), None) => name,
            (None, None) => String::new(),
        }
    }
}

impl std::fmt::Display for EmailAddress {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        match (&self.name, &self.email) {
            (Some(name), Some(email)) => write!(f, "{} <{}>", name, email),
            (None, Some(email)) => write!(f, "{}", email),
            (Some(name), None) => write!(f, "{}", name),
            (None, None) => write!(f, "(unknown)"),
        }
    }
}

#[derive(Debug, Clone)]
pub struct BodyPart {
    pub part_id: String,
    pub blob_id: Option<String>,
    pub r#type: Option<String>,
    pub name: Option<String>,
    pub size: Option<u64>,
    /// The part's Content-ID, its angle brackets gone (RFC 8621 §4.1.4):
    /// what an HTML body's `cid:` URL names it by.
    pub cid: Option<String>,
}

impl BodyPart {
    pub fn from_json(value: &Json) -> Result<Self, JsonError> {
        let obj = object(value, "BodyPart")?;
        Ok(BodyPart {
            part_id: req_str(obj, "partId")?,
            blob_id: opt_str(obj, "blobId")?,
            r#type: opt_str(obj, "type")?,
            name: opt_str(obj, "name")?,
            size: opt_u64(obj, "size")?,
            cid: opt_str(obj, "cid")?,
        })
    }
}

impl ToJson for BodyPart {
    fn to_json(&self) -> Json {
        ObjectBuilder::new()
            .set("partId", &self.part_id)
            .set("blobId", &self.blob_id)
            .set("type", &self.r#type)
            .set("name", &self.name)
            .set("size", self.size)
            .set("cid", &self.cid)
            .build()
    }
}

#[derive(Debug, Clone)]
pub struct BodyValue {
    pub value: String,
    pub is_encoding_problem: bool,
    pub is_truncated: bool,
}

impl BodyValue {
    pub fn from_json(value: &Json) -> Result<Self, JsonError> {
        let obj = object(value, "BodyValue")?;
        Ok(BodyValue {
            value: req_str(obj, "value")?,
            is_encoding_problem: def_bool(obj, "isEncodingProblem")?,
            is_truncated: def_bool(obj, "isTruncated")?,
        })
    }
}

/// A map as a JSON object with its keys sorted: a `HashMap`'s own order is
/// not reproducible, and a cache entry must re-serialise to the same bytes.
pub(crate) fn sorted_object<V: ToJson>(map: &HashMap<String, V>) -> Json {
    let mut pairs: Vec<(String, Json)> = map
        .iter()
        .map(|(key, value)| (key.clone(), value.to_json()))
        .collect();
    pairs.sort_by(|a, b| a.0.cmp(&b.0));
    Json::Obj(pairs)
}

impl ToJson for BodyValue {
    fn to_json(&self) -> Json {
        ObjectBuilder::new()
            .set("value", &self.value)
            .set("isEncodingProblem", self.is_encoding_problem)
            .set("isTruncated", self.is_truncated)
            .build()
    }
}

#[derive(Debug)]
pub struct EmailGetResponse {
    #[allow(dead_code)]
    pub account_id: String,
    #[allow(dead_code)]
    pub state: String,
    pub list: Vec<Email>,
    #[allow(dead_code)]
    pub not_found: Vec<String>,
}

impl EmailGetResponse {
    pub fn from_json(value: &Json) -> Result<Self, JsonError> {
        let obj = object(value, "EmailGetResponse")?;
        Ok(EmailGetResponse {
            account_id: req_str(obj, "accountId")?,
            state: req_str(obj, "state")?,
            list: read_list(req_arr(obj, "list")?, Email::from_json)?,
            not_found: def_strs(obj, "notFound")?,
        })
    }
}

// Thread types
#[derive(Debug)]
pub struct Thread {
    pub id: String,
    pub email_ids: Vec<String>,
}

impl Thread {
    pub fn from_json(value: &Json) -> Result<Self, JsonError> {
        let obj = object(value, "Thread")?;
        let ids = present(obj, "emailIds").ok_or_else(|| missing("emailIds"))?;
        Ok(Thread {
            id: req_str(obj, "id")?,
            email_ids: strs(ids, "emailIds")?,
        })
    }
}

#[derive(Debug)]
pub struct ThreadGetResponse {
    #[allow(dead_code)]
    pub account_id: String,
    #[allow(dead_code)]
    pub state: String,
    pub list: Vec<Thread>,
    #[allow(dead_code)]
    pub not_found: Vec<String>,
}

impl ThreadGetResponse {
    pub fn from_json(value: &Json) -> Result<Self, JsonError> {
        let obj = object(value, "ThreadGetResponse")?;
        Ok(ThreadGetResponse {
            account_id: req_str(obj, "accountId")?,
            state: req_str(obj, "state")?,
            list: read_list(req_arr(obj, "list")?, Thread::from_json)?,
            not_found: def_strs(obj, "notFound")?,
        })
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use td_json::json;

    /// A part's Content-ID is read as the server sends it and written
    /// back for the cache, so a cached message's `cid:` pictures are
    /// still found; a part without one has none.
    #[test]
    fn a_parts_content_id_survives_the_cache() {
        let part = BodyPart::from_json(&json!({
            "partId": "2", "blobId": "b2", "type": "image/png", "cid": "logo@e.example"
        }))
        .unwrap();
        assert_eq!(part.cid.as_deref(), Some("logo@e.example"));
        let again = BodyPart::from_json(&part.to_json()).unwrap();
        assert_eq!(again.cid.as_deref(), Some("logo@e.example"));
        let bare = BodyPart::from_json(&json!({"partId": "1"})).unwrap();
        assert_eq!(bare.cid, None);
        assert_eq!(BodyPart::from_json(&bare.to_json()).unwrap().cid, None);
    }

    #[test]
    fn get_object_limit_is_optional_but_positive_when_supplied() {
        for (limit, expected) in [
            (Json::Null, None),
            (json!(1), Some(1)),
            (json!(256), Some(256)),
            (json!(u64::MAX), Some(u64::MAX)),
        ] {
            let session = JmapSession::from_json(
                &td_alloc::Alloc::new(usize::MAX),
                &json!({
                    "username":"test", "apiUrl":"https://example.test/api",
                    "capabilities": {CORE_CAPABILITY: {"maxObjectsInGet": limit}}
                }),
            )
            .unwrap();
            assert_eq!(session.max_objects_in_get, expected);
        }
        for limit in [json!(0), json!(-1), json!(1.5), json!("256"), json!(true)] {
            assert!(JmapSession::from_json(
                &td_alloc::Alloc::new(usize::MAX),
                &json!({
                    "username":"test", "apiUrl":"https://example.test/api",
                    "capabilities": {CORE_CAPABILITY: {"maxObjectsInGet": limit}}
                })
            )
            .is_err());
        }
    }

    #[test]
    fn set_object_limit_is_optional_but_positive_when_supplied() {
        for (limit, expected) in [
            (Json::Null, None),
            (json!(1), Some(1)),
            (json!(64), Some(64)),
            (json!(u64::MAX), Some(u64::MAX)),
        ] {
            let session = JmapSession::from_json(
                &td_alloc::Alloc::new(usize::MAX),
                &json!({
                    "username":"test", "apiUrl":"https://example.test/api",
                    "capabilities": {CORE_CAPABILITY: {"maxObjectsInSet": limit}}
                }),
            )
            .unwrap();
            assert_eq!(session.max_objects_in_set, expected);
        }
        for limit in [json!(0), json!(-1), json!(1.5), json!("64"), json!(true)] {
            assert!(JmapSession::from_json(
                &td_alloc::Alloc::new(usize::MAX),
                &json!({
                    "username":"test", "apiUrl":"https://example.test/api",
                    "capabilities": {CORE_CAPABILITY: {"maxObjectsInSet": limit}}
                })
            )
            .is_err());
        }
    }

    #[test]
    fn test_deserialize_minimal_jmap_session() {
        let data = json!({
            "username": "user@example.com",
            "apiUrl": "https://api.example.com/jmap"
        });
        let session = JmapSession::from_json(&td_alloc::Alloc::new(usize::MAX), &data).unwrap();
        assert_eq!(session.username, "user@example.com");
        assert_eq!(session.api_url, "https://api.example.com/jmap");
        assert!(session.download_url.is_none());
        assert!(session.primary_accounts.is_empty());
        assert!(session.accounts.is_empty());
    }

    #[test]
    fn test_deserialize_full_jmap_session() {
        let data = json!({
            "username": "user@example.com",
            "apiUrl": "https://api.example.com/jmap",
            "downloadUrl": "https://api.example.com/download/{blobId}",
            "primaryAccounts": {
                "urn:ietf:params:jmap:mail": "acc-001"
            },
            "accounts": {
                "acc-001": {
                    "name": "Personal",
                    "isPersonal": true,
                    "isReadOnly": false
                }
            }
        });
        let session = JmapSession::from_json(&td_alloc::Alloc::new(usize::MAX), &data).unwrap();
        assert_eq!(
            session.download_url.as_deref(),
            Some("https://api.example.com/download/{blobId}")
        );
        assert_eq!(session.primary_accounts.len(), 1);
        assert_eq!(session.accounts.len(), 1);
        let acc = &session.accounts["acc-001"];
        assert_eq!(acc.name, "Personal");
        assert!(acc.is_personal);
        assert!(!acc.is_read_only);
    }

    /// The upload URL, the core capability's upload ceiling and the
    /// account's submission capability are read from the session; an
    /// account without the capability, or a session without the tables,
    /// does not submit. An identity matches its own address, case aside,
    /// and a `*@domain` identity matches any address at its domain.
    #[test]
    fn the_session_says_whether_and_how_an_account_submits() {
        let data = json!({
            "username": "u@e.com",
            "apiUrl": "https://api.e.com/jmap",
            "uploadUrl": "https://api.e.com/upload/{accountId}/",
            "capabilities": {
                "urn:ietf:params:jmap:core": { "maxSizeUpload": 50000000 },
                "urn:ietf:params:jmap:mail": {},
                "urn:ietf:params:jmap:submission": { "maxDelayedSend": 0 }
            },
            "primaryAccounts": { "urn:ietf:params:jmap:mail": "a" },
            "accounts": {
                "a": {
                    "name": "Main",
                    "isPersonal": true,
                    "accountCapabilities": {
                        "urn:ietf:params:jmap:mail": {},
                        "urn:ietf:params:jmap:submission": { "maxDelayedSend": 0 }
                    }
                },
                "b": {
                    "name": "Shared",
                    "isPersonal": false,
                    "accountCapabilities": { "urn:ietf:params:jmap:mail": {} }
                }
            }
        });
        let session = JmapSession::from_json(&td_alloc::Alloc::new(usize::MAX), &data).unwrap();
        assert_eq!(
            session.upload_url.as_deref(),
            Some("https://api.e.com/upload/{accountId}/")
        );
        assert_eq!(session.max_size_upload, Some(50_000_000));
        assert!(session.submits("a"));
        assert!(!session.submits("b"));
        assert!(!session.submits("nobody"));
        let bare = json!({ "username": "u", "apiUrl": "https://api.e.com/jmap" });
        let session = JmapSession::from_json(&td_alloc::Alloc::new(usize::MAX), &bare).unwrap();
        assert!(session.upload_url.is_none());
        assert!(session.max_size_upload.is_none());
        assert!(!session.submits("a"));

        let identity = Identity::from_json(&json!({
            "id": "i1", "name": "Me", "email": "Me@Example.com"
        }))
        .unwrap();
        assert!(identity.matches("me@example.com"));
        assert!(!identity.matches("you@example.com"));
        let wild = Identity::from_json(&json!({ "id": "i2", "email": "*@example.com" })).unwrap();
        assert_eq!(wild.name, "");
        assert!(wild.matches("anyone@EXAMPLE.com"));
        assert!(!wild.matches("anyone@other.com"));
        assert!(!wild.matches("no-at-sign"));
        assert!(Identity::from_json(&json!({ "id": "i3" })).is_err());
        // The address itself outranks the wildcard listed before it.
        let listed = [wild.clone(), identity.clone()];
        assert_eq!(
            Identity::sending_as(&listed, "me@example.com").map(|i| i.id.as_str()),
            Some("i1")
        );
        assert_eq!(
            Identity::sending_as(&listed, "other@example.com").map(|i| i.id.as_str()),
            Some("i2")
        );
        assert!(Identity::sending_as(&listed, "x@other.com").is_none());
    }

    #[test]
    fn test_mail_account_id_primary() {
        let data = json!({
            "username": "u@e.com",
            "apiUrl": "https://api.e.com/jmap",
            "primaryAccounts": {
                "urn:ietf:params:jmap:mail": "primary-id"
            },
            "accounts": {
                "primary-id": { "name": "Main", "isPersonal": true },
                "other-id": { "name": "Other", "isPersonal": false }
            }
        });
        let session = JmapSession::from_json(&td_alloc::Alloc::new(usize::MAX), &data).unwrap();
        assert_eq!(session.mail_account_id(), Some("primary-id"));
    }

    #[test]
    fn test_mail_account_id_fallback_single() {
        let data = json!({
            "username": "u@e.com",
            "apiUrl": "https://api.e.com/jmap",
            "accounts": {
                "only-one": { "name": "Solo", "isPersonal": true }
            }
        });
        let session = JmapSession::from_json(&td_alloc::Alloc::new(usize::MAX), &data).unwrap();
        assert_eq!(session.mail_account_id(), Some("only-one"));
    }

    #[test]
    fn test_mail_account_id_none_multiple_no_primary() {
        let data = json!({
            "username": "u@e.com",
            "apiUrl": "https://api.e.com/jmap",
            "accounts": {
                "acc-1": { "name": "A", "isPersonal": false },
                "acc-2": { "name": "B", "isPersonal": false }
            }
        });
        let session = JmapSession::from_json(&td_alloc::Alloc::new(usize::MAX), &data).unwrap();
        assert_eq!(session.mail_account_id(), None);
    }

    #[test]
    fn test_deserialize_email_minimal() {
        let data = json!({
            "id": "email-001"
        });
        let email = Email::from_json(&data).unwrap();
        assert_eq!(email.id, "email-001");
        assert!(email.thread_id.is_none());
        assert!(email.from.is_none());
        assert!(email.to.is_none());
        assert!(email.cc.is_none());
        assert!(email.reply_to.is_none());
        assert!(email.subject.is_none());
        assert!(email.received_at.is_none());
        assert!(email.sent_at.is_none());
        assert!(email.preview.is_none());
        assert!(email.text_body.is_none());
        assert!(email.body_values.is_empty());
        assert!(email.keywords.is_empty());
        assert!(email.mailbox_ids.is_empty());
        assert!(email.message_id.is_none());
        assert!(email.references.is_none());
        assert!(email.attachments.is_none());
    }

    #[test]
    fn test_deserialize_email_full() {
        let data = json!({
            "id": "email-002",
            "threadId": "thread-001",
            "from": [{"name": "Alice", "email": "alice@example.com"}],
            "to": [{"name": "Bob", "email": "bob@example.com"}],
            "cc": [{"email": "cc@example.com"}],
            "replyTo": [{"name": "Alice", "email": "alice@example.com"}],
            "subject": "Hello World",
            "receivedAt": "2025-01-01T00:00:00Z",
            "sentAt": "2025-01-01T00:00:00Z",
            "preview": "This is a preview",
            "textBody": [{"partId": "1"}],
            "bodyValues": {"1": {"value": "body text", "isEncodingProblem": false, "isTruncated": false}},
            "keywords": {"$seen": true, "$flagged": true},
            "mailboxIds": {"mbox-1": true},
            "messageId": ["<msg-id@example.com>"],
            "references": ["<ref-1@example.com>"],
            "attachments": [{"partId": "2", "blobId": "blob-1", "type": "application/pdf", "name": "doc.pdf", "size": 1024}]
        });
        let email = Email::from_json(&data).unwrap();
        assert_eq!(email.id, "email-002");
        assert_eq!(email.thread_id.as_deref(), Some("thread-001"));
        assert_eq!(email.subject.as_deref(), Some("Hello World"));
        assert_eq!(email.from.as_ref().unwrap().len(), 1);
        assert_eq!(email.keywords.len(), 2);
        assert_eq!(email.attachments.as_ref().unwrap().len(), 1);
        assert_eq!(
            email.attachments.as_ref().unwrap()[0].name.as_deref(),
            Some("doc.pdf")
        );
    }

    #[test]
    fn unknown_email_properties_survive_a_round_trip() {
        let data = json!({
            "id": "email-003",
            "header:X-Spam-Score:asText": "5.5",
            "size": 4096
        });
        let email = Email::from_json(&data).unwrap();
        assert_eq!(email.extra.len(), 2);
        let written = email.to_json();
        assert_eq!(
            written
                .get("header:X-Spam-Score:asText")
                .and_then(Json::as_str),
            Some("5.5")
        );
        assert_eq!(written.get("size").and_then(Json::as_u64), Some(4096));
        // And re-reading the written form gives the same extras back.
        let again = Email::from_json(&written).unwrap();
        assert_eq!(again.extra.len(), 2);
    }

    #[test]
    fn an_email_re_serialises_to_the_same_bytes() {
        let data = json!({
            "id": "email-004",
            "keywords": {"$seen": true},
            "mailboxIds": {"mbox-1": true},
            "zzz": 1,
            "aaa": 2
        });
        let email = Email::from_json(&data).unwrap();
        let once = email.to_json().to_string();
        let twice = Email::from_json(&email.to_json())
            .unwrap()
            .to_json()
            .to_string();
        assert_eq!(once, twice);
    }

    #[test]
    fn test_deserialize_mailbox_defaults() {
        let data = json!({
            "id": "mbox-1",
            "name": "Inbox"
        });
        let mbox = Mailbox::from_json(&data).unwrap();
        assert_eq!(mbox.id, "mbox-1");
        assert_eq!(mbox.name, "Inbox");
        assert!(mbox.parent_id.is_none());
        assert!(mbox.role.is_none());
        assert_eq!(mbox.total_emails, 0);
        assert_eq!(mbox.unread_emails, 0);
        assert_eq!(mbox.sort_order, 0);
    }

    #[test]
    fn test_deserialize_thread() {
        let data = json!({
            "id": "thread-001",
            "emailIds": ["email-1", "email-2", "email-3"]
        });
        let thread = Thread::from_json(&data).unwrap();
        assert_eq!(thread.id, "thread-001");
        assert_eq!(thread.email_ids, vec!["email-1", "email-2", "email-3"]);
    }

    #[test]
    fn test_deserialize_email_query_response_with_total() {
        let data = json!({
            "accountId": "acc-1",
            "queryState": "state-1",
            "ids": ["e1", "e2"],
            "position": 0,
            "total": 42
        });
        let resp = EmailQueryResponse::from_json(&data).unwrap();
        assert_eq!(resp.ids, vec!["e1", "e2"]);
        assert_eq!(resp.total, Some(42));
        assert_eq!(resp.position, 0);
    }

    #[test]
    fn test_deserialize_email_query_response_without_total() {
        let data = json!({
            "accountId": "acc-1",
            "queryState": "state-1",
            "ids": [],
            "position": 10
        });
        let resp = EmailQueryResponse::from_json(&data).unwrap();
        assert!(resp.ids.is_empty());
        assert_eq!(resp.total, None);
        assert_eq!(resp.position, 10);
    }

    #[test]
    fn a_missing_required_field_reads_as_serde_worded_it() {
        let data = json!({ "name": "Inbox" });
        assert_eq!(
            Mailbox::from_json(&data).unwrap_err(),
            "missing field `id`".to_string()
        );
    }

    #[test]
    fn test_email_address_display_name_and_email() {
        let addr = EmailAddress {
            name: Some("Alice".to_string()),
            email: Some("alice@example.com".to_string()),
        };
        assert_eq!(format!("{}", addr), "Alice <alice@example.com>");
    }

    #[test]
    fn test_email_address_display_email_only() {
        let addr = EmailAddress {
            name: None,
            email: Some("alice@example.com".to_string()),
        };
        assert_eq!(format!("{}", addr), "alice@example.com");
    }

    #[test]
    fn test_email_address_display_name_only() {
        let addr = EmailAddress {
            name: Some("Alice".to_string()),
            email: None,
        };
        assert_eq!(format!("{}", addr), "Alice");
    }

    #[test]
    fn test_email_address_display_unknown() {
        let addr = EmailAddress {
            name: None,
            email: None,
        };
        assert_eq!(format!("{}", addr), "(unknown)");
    }
    #[test]
    fn no_place_to_go_on_from_is_the_end_of_a_search_in_steps() {
        let page = |next: Json| {
            let value =
                json!({"accountId":"a", "queryState":"q", "ids":["one"], "searchNext":next});
            EmailQueryResponse::from_json(&value).unwrap()
        };
        let place = Some(Next::At("place".into()));
        assert_eq!(page(json!("place")).next(true, 1), place);
        assert_eq!(page(json!(null)).next(true, 1), Some(Next::End));
        assert_eq!(page(json!(null)).next(true, 0), None);
        assert_eq!(page(json!(null)).next(false, 1), None);
    }

    #[test]
    fn a_short_page_that_is_not_finished_is_no_total() {
        let page = |next: Json| {
            let value =
                json!({"accountId":"a", "queryState":"q", "ids":["one"], "searchNext":next});
            EmailQueryResponse::from_json(&value)
        };
        assert_eq!(page(json!(null)).unwrap().prefix_total(5), Some(1));
        let unfinished = page(json!("place")).unwrap();
        assert_eq!(unfinished.prefix_total(5), None);
        assert_eq!(unfinished.search_next.as_deref(), Some("place"));
        assert!(page(json!(1)).is_err());
    }

    #[test]
    fn incomplete_query_reports_are_typed_and_cannot_claim_a_total() {
        let base = json!({"accountId":"a", "queryState":"q", "ids":["one"], "position":0});
        assert_eq!(
            EmailQueryResponse::from_json(&base).unwrap().search_skipped,
            0
        );
        for count in [0, 3] {
            let value = json!({"accountId":"a", "queryState":"q", "ids":["one"], "position":0, "searchSkipped":count});
            assert_eq!(
                EmailQueryResponse::from_json(&value)
                    .unwrap()
                    .search_skipped,
                count
            );
        }
        for value in [
            json!({"accountId":"a", "queryState":"q", "ids":[], "searchSkipped":1, "total":0}),
            json!({"accountId":"a", "queryState":"q", "ids":[], "searchSkipped":-1}),
            json!({"accountId":"a", "queryState":"q", "ids":[], "searchSkipped":"3"}),
        ] {
            assert!(EmailQueryResponse::from_json(&value).is_err());
        }
    }

    #[test]
    fn a_hash_map_serialises_with_its_keys_sorted() {
        let mut map = HashMap::new();
        for key in ["m", "b", "z", "a", "q"] {
            map.insert(key.to_string(), true);
        }
        assert_eq!(
            sorted_object(&map).to_string(),
            r#"{"a":true,"b":true,"m":true,"q":true,"z":true}"#
        );
    }
}
