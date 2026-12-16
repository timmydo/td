//! `$XDG_CONFIG_HOME/td-agent/config`, TOML (DESIGN.md §15). Every key the
//! design lists is known here: most are parsed and checked, one not read
//! yet is accepted by name and said not to be, a retired one is accepted
//! and said to be read no more, and an unknown key, `limits` included, is
//! refused by name. A missing file is every default.

use std::path::{Path, PathBuf};

use crate::cost::{self, Limits};
use crate::workspace::{Shared, Workspace};
use td_json::Json;
use td_toml::Toml;

pub use td_url::Destination;

/// Where models are asked for (DESIGN.md §5).
pub const DEFAULT_BASE_URL: &str = "https://openrouter.ai/api/v1";
/// The model a conversation uses by default.
pub const DEFAULT_MODEL: &str = "~deepseek/deepseek-flash-latest";
/// The cheap model titles come from (DESIGN.md §13).
pub const DEFAULT_TITLE_MODEL: &str = "anthropic/claude-haiku-4.5";
/// The model that writes conversation summaries (DESIGN.md §14).
pub const DEFAULT_COMPACT_MODEL: &str = "~anthropic/claude-haiku-latest";
/// The classifier's two stages' models (DESIGN.md §11): Jev, and the
/// reasoning stage's bring-your-own-policy safety model.
pub const DEFAULT_JEV_MODEL: &str = "typesafe/jev-1.13";
pub const DEFAULT_CLASSIFIER_MODEL: &str = "openai/gpt-oss-safeguard-20b";
/// OpenRouter's reasoning efforts, `reasoning.effort`.
pub const EFFORTS: &[&str] = &["none", "minimal", "low", "medium", "high", "xhigh"];
const DEFAULT_EFFORT: &str = "medium";
/// OpenRouter's routing modes a conversation or review may ask for
/// (DESIGN.md §5, Routing): balanced is its default; cheapest, fastest
/// and latency sort providers; floor and nitro ask for the model's flex
/// and priority service tiers.
pub const ROUTINGS: &[&str] = &[
    "balanced", "cheapest", "floor", "fastest", "nitro", "latency",
];
/// The routing a conversation takes unless configured or chosen.
pub const DEFAULT_ROUTING: &str = "balanced";
/// The longest base URL or model id taken.
pub(crate) const MAX_NAME: usize = 2048;

/// What the model client reads of the configuration: the broker
/// parses it and hands it to every conversation process (DESIGN.md §2).
#[derive(Clone, Debug, Eq, PartialEq)]
pub struct Client {
    /// The API's root, `https://` and no trailing slash: the requests go
    /// to its `/chat/completions`, `/models` and `/key`.
    pub base_url: String,
    pub model: String,
    pub title_model: String,
    pub reasoning_effort: String,
    /// The routing a conversation with none of its own takes, one of
    /// `ROUTINGS`.
    pub routing: String,
    /// `provider.data_collection`: whether providers that may keep or
    /// train on prompts may serve a request; `deny` by default.
    pub allow_data_collection: bool,
    /// The classifier's models (DESIGN.md §11): Jev, and the reasoning
    /// stage's.
    pub classifier_fast_model: String,
    pub classifier_model: String,
    /// The probability Jev's answers must reach, in thousandths;
    /// `JEV_THRESHOLD_SHIPPED` by default.
    pub jev_threshold: u16,
    /// Whether the classifier allows nothing without Jev; `true` by
    /// default.
    pub jev_required: bool,
    pub limits: Limits,
    /// The shared directories the window admitted (DESIGN.md §8),
    /// resolved and absolute: what every workspace instance binds.
    pub shared: Vec<Shared>,
    /// Every configured template, with the shared directories of its
    /// own its workspaces bind in place of `shared`, admitted as it is.
    pub template_shared: Vec<TemplateShared>,
    /// The most background processes a conversation runs at once.
    pub max_background: u32,
    /// Enable per-command, human-approved execution outside filesystem confinement.
    pub host_commands: bool,
    /// Whether a conversation past `compact_at` is compacted, or its turn
    /// stopped (DESIGN.md §14).
    pub auto_compact: bool,
    /// The share of a model's context, in percent, past which a request
    /// compacts first.
    pub compact_at: u8,
    /// The most tokens of a compacted conversation's recent tail.
    pub compact_keep_tokens: u64,
    /// The model that writes a compaction's summary; the conversation's
    /// own when none.
    pub compact_model: Option<String>,
    /// The model and routing an explore sub-agent runs on (DESIGN.md
    /// §12, `task`); the conversation's own when none.
    pub explore_model: Option<String>,
    pub explore_routing: Option<String>,
    /// The model a `/review` runs on (DESIGN.md §15, `/review`); the
    /// conversation's own when none.
    pub review_model: Option<String>,
    /// The most one `/review` may spend, its whole run.
    pub review_max_cost: u64,
    /// How long, in seconds, a provider's prompt cache is taken to last
    /// (DESIGN.md §14).
    pub cache_ttl: u64,
    /// The estimated prompt past which a turn resuming after `cache_ttl`
    /// first asks the human; none never asks.
    pub cold_resume_tokens: Option<u64>,
    /// The bytes of each background process's output kept.
    pub background_output_bytes: u64,
    /// The branches a push to which is always the person's (DESIGN.md
    /// §9, Pushing), beside each workspace's bases.
    pub protected_branches: Vec<String>,
    /// The network policy of a workspace whose template sets none
    /// (DESIGN.md §10).
    pub network: Network,
    /// The destinations every workspace's allowlist starts from.
    pub network_allowlist: Vec<Destination>,
}

/// A configured template and its own shared directories, admitted; none
/// when it names none and its workspaces bind `shared`; and its own
/// network policy, none when its workspaces take `network`; and whether
/// its conversations have the system view (DESIGN.md §8, System view).
#[derive(Clone, Debug, Eq, PartialEq)]
pub struct TemplateShared {
    pub name: String,
    pub shared: Option<Vec<Shared>>,
    pub network: Option<Network>,
    pub system: bool,
    /// Its MCP servers (DESIGN.md §12, MCP servers).
    pub mcp: Vec<McpServer>,
    /// The Flathub runtime its instances bind at `/usr`, by td name
    /// (DESIGN.md §8, Runtime).
    pub runtime: Option<String>,
    /// An existing td-sandbox profile, replacing the agent workspace.
    pub sandbox: Option<String>,
}

/// A workspace's network policy (DESIGN.md §10).
#[derive(Clone, Copy, Debug, Default, Eq, PartialEq)]
pub enum Network {
    /// No proxy: nothing leaves the jail.
    Off,
    /// The proxy admits the workspace's allowlist.
    #[default]
    Allowlist,
    /// The proxy admits any destination the relay reaches; only the
    /// human sets it, in a template.
    Open,
}

impl Network {
    pub fn name(self) -> &'static str {
        match self {
            Self::Off => "off",
            Self::Allowlist => "allowlist",
            Self::Open => "open",
        }
    }

    pub fn parse(text: &str) -> Option<Self> {
        match text {
            "off" => Some(Self::Off),
            "allowlist" => Some(Self::Allowlist),
            "open" => Some(Self::Open),
            _ => None,
        }
    }
}

/// The most destinations an allowlist holds.
pub const MAX_ALLOWLIST: usize = 256;

/// The shipped `network_allowlist` (DESIGN.md §10): download hosts
/// alone, none that also takes uploads with a token.
pub const DEFAULT_ALLOWLIST: &[&str] = &[
    "static.crates.io",
    "index.crates.io",
    "static.rust-lang.org",
    "pypi.org",
    "files.pythonhosted.org",
    "codeload.github.com",
    "raw.githubusercontent.com",
    "objects.githubusercontent.com",
    "release-assets.githubusercontent.com",
    "proxy.golang.org",
    "sum.golang.org",
];

/// `network_allowlist`'s list, each a destination, at most
/// `MAX_ALLOWLIST`, each once.
fn allowlist(items: Option<&[String]>) -> Result<Vec<Destination>, String> {
    let wrong = format!(
        "`network_allowlist` is a list of at most {MAX_ALLOWLIST} hosts, each with an optional port"
    );
    let items = items.ok_or(wrong.as_str())?;
    if items.len() > MAX_ALLOWLIST {
        return Err(wrong);
    }
    let mut found: Vec<Destination> = Vec::new();
    for item in items {
        let destination =
            Destination::parse(item).map_err(|e| format!("`network_allowlist`: {e}"))?;
        if !found.contains(&destination) {
            found.push(destination);
        }
    }
    Ok(found)
}

/// The shipped allowlist.
pub fn default_allowlist() -> Vec<Destination> {
    DEFAULT_ALLOWLIST
        .iter()
        .map(|host| Destination {
            host: (*host).to_string(),
            port: 443,
        })
        .collect()
}

impl Default for Client {
    fn default() -> Self {
        Self {
            base_url: DEFAULT_BASE_URL.into(),
            model: DEFAULT_MODEL.into(),
            title_model: DEFAULT_TITLE_MODEL.into(),
            reasoning_effort: DEFAULT_EFFORT.into(),
            routing: DEFAULT_ROUTING.into(),
            allow_data_collection: false,
            classifier_fast_model: DEFAULT_JEV_MODEL.into(),
            classifier_model: DEFAULT_CLASSIFIER_MODEL.into(),
            jev_threshold: JEV_THRESHOLD_SHIPPED,
            jev_required: true,
            limits: Limits::default(),
            shared: Vec::new(),
            template_shared: Vec::new(),
            max_background: DEFAULT_MAX_BACKGROUND,
            host_commands: false,
            auto_compact: true,
            compact_at: DEFAULT_COMPACT_AT,
            compact_keep_tokens: DEFAULT_COMPACT_KEEP_TOKENS,
            compact_model: Some(DEFAULT_COMPACT_MODEL.into()),
            explore_model: None,
            explore_routing: None,
            review_model: None,
            review_max_cost: DEFAULT_REVIEW_MAX_COST,
            cache_ttl: DEFAULT_CACHE_TTL,
            cold_resume_tokens: Some(DEFAULT_COLD_RESUME_TOKENS),
            background_output_bytes: DEFAULT_BACKGROUND_OUTPUT_BYTES,
            network: Network::default(),
            network_allowlist: default_allowlist(),
            protected_branches: crate::git::PROTECTED
                .iter()
                .map(|branch| (*branch).to_string())
                .collect(),
        }
    }
}

/// The most protected branches configured.
const MAX_PROTECTED: usize = 64;

/// `protected_branches`' list, each a branch a push could name, at most
/// `MAX_PROTECTED`.
fn protected_branches(items: Option<&[String]>) -> Result<Vec<String>, String> {
    let wrong = format!("`protected_branches` is a list of at most {MAX_PROTECTED} branch names");
    let items = items.ok_or(wrong.as_str())?;
    if items.len() > MAX_PROTECTED {
        return Err(wrong);
    }
    let mut branches: Vec<String> = Vec::new();
    for item in items {
        crate::git::push_branch(item).map_err(|e| format!("`protected_branches`: {e}"))?;
        if !branches.contains(item) {
            branches.push(item.clone());
        }
    }
    Ok(branches)
}

/// Shared directories as `to_json` writes them.
fn shared_json(shared: &[Shared]) -> Json {
    Json::Arr(
        shared
            .iter()
            .map(|shared| {
                Json::Obj(vec![
                    ("path".into(), Json::Str(shared.path.display().to_string())),
                    ("write".into(), Json::Bool(shared.write)),
                ])
            })
            .collect(),
    )
}

/// `shared_json`'s value back.
fn shared_from_json(value: &Json) -> Result<Vec<Shared>, String> {
    let Json::Arr(items) = value else {
        return Err("shared is not a list".into());
    };
    items
        .iter()
        .map(|item| {
            let path = item
                .get("path")
                .and_then(Json::as_str)
                .map(PathBuf::from)
                .filter(|path| path.is_absolute())
                .ok_or("a shared directory with no absolute path")?;
            let write = item
                .get("write")
                .and_then(Json::as_bool)
                .ok_or("a shared directory with no write flag")?;
            Ok(Shared { path, write })
        })
        .collect()
}

impl Client {
    /// The models this configuration names, each looked for beyond the
    /// models list when it leaves one out (`models::fetch`).
    pub fn wanted(&self) -> Vec<String> {
        let mut wanted: Vec<String> = Vec::new();
        for id in [
            &self.model,
            &self.title_model,
            &self.classifier_model,
            &self.classifier_fast_model,
        ]
        .into_iter()
        .chain(&self.compact_model)
        .chain(&self.explore_model)
        {
            if !wanted.contains(id) {
                wanted.push(id.clone());
            }
        }
        wanted
    }

    /// What a workspace binds: a template's own shared directories when
    /// it was made from one that names them, `shared` when it names none,
    /// and none when its template is no longer configured, so removing or
    /// renaming one never widens what its conversations reach.
    pub fn shared_for(&self, workspace: &Workspace) -> &[Shared] {
        if self.sandbox_for(workspace).is_some() {
            return &[];
        }
        let template = match workspace {
            Workspace::Template(name) => Some(name),
            Workspace::Repositories(repositories) => Some(&repositories.template),
            Workspace::Scratch | Workspace::Directory(_) => None,
        };
        match template {
            Some(name) => match self.template_shared.iter().find(|t| &t.name == name) {
                Some(TemplateShared {
                    shared: Some(own), ..
                }) => own,
                Some(TemplateShared { shared: None, .. }) => &self.shared,
                None => &[],
            },
            None => &self.shared,
        }
    }

    /// Whether a workspace's conversation has the system view: only one
    /// made from a template that turns it on and is still configured.
    pub fn system_for(&self, workspace: &Workspace) -> bool {
        let template = match workspace {
            Workspace::Template(name) => name,
            Workspace::Repositories(repositories) => &repositories.template,
            Workspace::Scratch | Workspace::Directory(_) => return false,
        };
        self.template_shared
            .iter()
            .any(|t| &t.name == template && t.system)
    }

    /// The Flathub runtime a workspace's instances bind (DESIGN.md §8,
    /// Runtime): its template's, as the settings give it now; none for a
    /// workspace with no template, the only kind that may be unconfined,
    /// or whose template is no longer configured.
    pub fn sandbox_for(&self, workspace: &Workspace) -> Option<&str> {
        let name = match workspace {
            Workspace::Template(name) => name,
            Workspace::Repositories(repos) => &repos.template,
            _ => return None,
        };
        self.template_shared
            .iter()
            .find(|t| &t.name == name)
            .and_then(|t| t.sandbox.as_deref())
    }

    pub fn runtime_for(&self, workspace: &Workspace) -> Option<&str> {
        let template = match workspace {
            Workspace::Template(name) => name,
            Workspace::Repositories(repositories) => &repositories.template,
            Workspace::Scratch | Workspace::Directory(_) => return None,
        };
        self.template_shared
            .iter()
            .find(|t| &t.name == template)
            .and_then(|t| t.runtime.as_deref())
    }

    /// A workspace's MCP servers: its template's, none when it has no
    /// template or its template is no longer configured.
    pub fn mcp_for(&self, workspace: &Workspace) -> &[McpServer] {
        let template = match workspace {
            Workspace::Template(name) => name,
            Workspace::Repositories(repositories) => &repositories.template,
            Workspace::Scratch | Workspace::Directory(_) => return &[],
        };
        self.template_shared
            .iter()
            .find(|t| &t.name == template)
            .map_or(&[], |t| t.mcp.as_slice())
    }

    /// A workspace's network policy: its template's own when it names
    /// one, `network` when it names none or the workspace has no
    /// template, and `off` when its template is no longer configured, so
    /// removing or renaming one never widens what its conversations
    /// reach.
    pub fn network_for(&self, workspace: &Workspace) -> Network {
        let template = match workspace {
            Workspace::Template(name) => Some(name),
            Workspace::Repositories(repositories) => Some(&repositories.template),
            Workspace::Scratch | Workspace::Directory(_) => None,
        };
        match template {
            Some(name) => match self.template_shared.iter().find(|t| &t.name == name) {
                Some(TemplateShared {
                    network: Some(own), ..
                }) => *own,
                Some(TemplateShared { network: None, .. }) => self.network,
                None => Network::Off,
            },
            None => self.network,
        }
    }

    /// The settings as the socketpair carries them.
    pub fn to_json(&self) -> Json {
        let limit = |l: Option<u64>| l.map_or(Json::Null, Json::from);
        Json::Obj(vec![
            ("base_url".into(), Json::Str(self.base_url.clone())),
            ("model".into(), Json::Str(self.model.clone())),
            ("title_model".into(), Json::Str(self.title_model.clone())),
            (
                "reasoning_effort".into(),
                Json::Str(self.reasoning_effort.clone()),
            ),
            ("routing".into(), Json::Str(self.routing.clone())),
            (
                "data_collection".into(),
                Json::Str(
                    if self.allow_data_collection {
                        "allow"
                    } else {
                        "deny"
                    }
                    .into(),
                ),
            ),
            (
                "classifier_fast_model".into(),
                Json::Str(self.classifier_fast_model.clone()),
            ),
            (
                "classifier_model".into(),
                Json::Str(self.classifier_model.clone()),
            ),
            (
                "jev_threshold".into(),
                Json::from(u64::from(self.jev_threshold)),
            ),
            ("jev_required".into(), Json::Bool(self.jev_required)),
            ("max_cost_per_turn".into(), limit(self.limits.turn)),
            (
                "max_cost_per_conversation".into(),
                limit(self.limits.conversation),
            ),
            ("max_cost_per_day".into(), limit(self.limits.day)),
            (
                "max_background".into(),
                Json::from(u64::from(self.max_background)),
            ),
            ("host_commands".into(), Json::Bool(self.host_commands)),
            ("auto_compact".into(), Json::Bool(self.auto_compact)),
            ("compact_at".into(), Json::from(u64::from(self.compact_at))),
            (
                "compact_keep_tokens".into(),
                Json::from(self.compact_keep_tokens),
            ),
            (
                "compact_model".into(),
                self.compact_model.clone().map_or(Json::Null, Json::Str),
            ),
            (
                "explore_model".into(),
                self.explore_model.clone().map_or(Json::Null, Json::Str),
            ),
            (
                "explore_routing".into(),
                self.explore_routing.clone().map_or(Json::Null, Json::Str),
            ),
            (
                "review_model".into(),
                self.review_model.clone().map_or(Json::Null, Json::Str),
            ),
            ("review_max_cost".into(), Json::from(self.review_max_cost)),
            ("cache_ttl".into(), Json::from(self.cache_ttl)),
            (
                "cold_resume_tokens".into(),
                self.cold_resume_tokens
                    .map_or(Json::Str("none".into()), Json::from),
            ),
            (
                "background_output_bytes".into(),
                Json::from(self.background_output_bytes),
            ),
            ("shared".into(), shared_json(&self.shared)),
            (
                "protected_branches".into(),
                Json::Arr(
                    self.protected_branches
                        .iter()
                        .map(|branch| Json::Str(branch.clone()))
                        .collect(),
                ),
            ),
            ("network".into(), Json::Str(self.network.name().into())),
            (
                "network_allowlist".into(),
                Json::Arr(
                    self.network_allowlist
                        .iter()
                        .map(|destination| Json::Str(destination.text()))
                        .collect(),
                ),
            ),
            (
                "template_shared".into(),
                Json::Arr(
                    self.template_shared
                        .iter()
                        .map(|template| {
                            Json::Obj(vec![
                                ("name".into(), Json::Str(template.name.clone())),
                                (
                                    "shared".into(),
                                    template.shared.as_deref().map_or(Json::Null, shared_json),
                                ),
                                (
                                    "network".into(),
                                    template
                                        .network
                                        .map_or(Json::Null, |n| Json::Str(n.name().into())),
                                ),
                                ("system".into(), Json::Bool(template.system)),
                                (
                                    "sandbox".into(),
                                    template.sandbox.clone().map_or(Json::Null, Json::Str),
                                ),
                                (
                                    "runtime".into(),
                                    template.runtime.clone().map_or(Json::Null, Json::Str),
                                ),
                                (
                                    "mcp".into(),
                                    Json::Arr(
                                        template.mcp.iter().map(McpServer::to_json).collect(),
                                    ),
                                ),
                            ])
                        })
                        .collect(),
                ),
            ),
        ])
    }

    /// `to_json`'s value back, each field checked as the file's is.
    pub fn from_json(value: &Json) -> Result<Self, String> {
        let admission = td_alloc::Alloc::UNLIMITED;
        let text = |name: &str| {
            value
                .get(name)
                .and_then(Json::as_str)
                .ok_or_else(|| format!("no {name}"))
        };
        let limit = |name: &str| match value.get(name) {
            Some(Json::Null) => Ok(None),
            Some(v) => v.as_u64().map(Some).ok_or_else(|| format!("no {name}")),
            None => Err(format!("no {name}")),
        };
        let client = Self {
            base_url: base_url(text("base_url")?)?,
            model: model_id("model", text("model")?)?,
            title_model: model_id("title_model", text("title_model")?)?,
            reasoning_effort: effort(text("reasoning_effort")?)?,
            routing: routing(text("routing")?)?,
            allow_data_collection: data_collection(text("data_collection")?)?,
            classifier_fast_model: model_id(
                "classifier_fast_model",
                text("classifier_fast_model")?,
            )?,
            classifier_model: model_id("classifier_model", text("classifier_model")?)?,
            jev_threshold: match value.get("jev_threshold").map(Json::as_u64) {
                None => return Err("no jev_threshold".into()),
                Some(None) => return Err("jev_threshold is not a whole number".into()),
                Some(Some(t)) => u16::try_from(t)
                    .ok()
                    .filter(|t| JEV_THRESHOLD.contains(t))
                    .ok_or("jev_threshold is out of range")?,
            },
            jev_required: value
                .get("jev_required")
                .and_then(Json::as_bool)
                .ok_or("no jev_required")?,
            limits: Limits {
                turn: limit("max_cost_per_turn")?,
                conversation: limit("max_cost_per_conversation")?,
                day: limit("max_cost_per_day")?,
            },
            auto_compact: match value.get("auto_compact") {
                None => true,
                Some(on) => on.as_bool().ok_or("auto_compact is not true or false")?,
            },
            compact_at: match value.get("compact_at") {
                None => DEFAULT_COMPACT_AT,
                Some(n) => n
                    .as_u64()
                    .and_then(|n| u8::try_from(n).ok())
                    .filter(|n| COMPACT_AT.contains(n))
                    .ok_or("compact_at is out of range")?,
            },
            compact_keep_tokens: match value.get("compact_keep_tokens") {
                None => DEFAULT_COMPACT_KEEP_TOKENS,
                Some(n) => n
                    .as_u64()
                    .filter(|n| COMPACT_KEEP_TOKENS.contains(n))
                    .ok_or("compact_keep_tokens is out of range")?,
            },
            compact_model: match value.get("compact_model") {
                None | Some(Json::Null) => None,
                Some(id) => Some(model_id(
                    "compact_model",
                    id.as_str().ok_or("compact_model is not text")?,
                )?),
            },
            explore_model: match value.get("explore_model") {
                None | Some(Json::Null) => None,
                Some(id) => Some(model_id(
                    "explore_model",
                    id.as_str().ok_or("explore_model is not text")?,
                )?),
            },
            explore_routing: match value.get("explore_routing") {
                None | Some(Json::Null) => None,
                Some(word) => Some(
                    routing(word.as_str().ok_or("explore_routing is not text")?)
                        .map_err(|why| why.replacen("`routing`", "`explore_routing`", 1))?,
                ),
            },
            review_model: match value.get("review_model") {
                None | Some(Json::Null) => None,
                Some(id) => Some(model_id(
                    "review_model",
                    id.as_str().ok_or("review_model is not text")?,
                )?),
            },
            review_max_cost: match value.get("review_max_cost") {
                None => DEFAULT_REVIEW_MAX_COST,
                Some(n) => n
                    .as_u64()
                    .filter(|n| *n > 0)
                    .ok_or("review_max_cost is out of range")?,
            },
            cache_ttl: match value.get("cache_ttl") {
                None => DEFAULT_CACHE_TTL,
                Some(n) => n
                    .as_u64()
                    .filter(|n| CACHE_TTL.contains(n))
                    .ok_or("cache_ttl is out of range")?,
            },
            cold_resume_tokens: match value.get("cold_resume_tokens") {
                None => Some(DEFAULT_COLD_RESUME_TOKENS),
                Some(Json::Str(none)) if none == "none" => None,
                Some(n) => Some(
                    n.as_u64()
                        .filter(|n| COLD_RESUME_TOKENS.contains(n))
                        .ok_or("cold_resume_tokens is out of range")?,
                ),
            },
            host_commands: match value.get("host_commands") {
                None => false,
                Some(value) => value.as_bool().ok_or("host_commands is not a boolean")?,
            },
            max_background: match value.get("max_background") {
                None => DEFAULT_MAX_BACKGROUND,
                Some(n) => n
                    .as_u64()
                    .and_then(|n| u32::try_from(n).ok())
                    .filter(|n| MAX_BACKGROUND.contains(n))
                    .ok_or("max_background is out of range")?,
            },
            background_output_bytes: match value.get("background_output_bytes") {
                None => DEFAULT_BACKGROUND_OUTPUT_BYTES,
                Some(n) => n
                    .as_u64()
                    .filter(|n| BACKGROUND_OUTPUT_BYTES.contains(n))
                    .ok_or("background_output_bytes is out of range")?,
            },
            shared: match value.get("shared") {
                None => Vec::new(),
                Some(shared) => shared_from_json(shared)?,
            },
            // A setup from a window before it: the defaults.
            protected_branches: match value.get("protected_branches") {
                None => Self::default().protected_branches,
                Some(list) => {
                    let items: Option<Vec<String>> = list.as_arr().and_then(|items| {
                        items
                            .iter()
                            .map(|item| item.as_str().map(str::to_string))
                            .collect()
                    });
                    protected_branches(items.as_deref())?
                }
            },
            // As in the file: `open` is a template's alone.
            network: match value.get("network") {
                None => Network::default(),
                Some(network) => network
                    .as_str()
                    .and_then(Network::parse)
                    .filter(|network| *network != Network::Open)
                    .ok_or("`network` is off or allowlist")?,
            },
            network_allowlist: match value.get("network_allowlist") {
                None => default_allowlist(),
                Some(list) => {
                    let items: Option<Vec<String>> = list.as_arr().and_then(|items| {
                        items
                            .iter()
                            .map(|item| item.as_str().map(str::to_string))
                            .collect()
                    });
                    allowlist(items.as_deref())?
                }
            },
            template_shared: match value.get("template_shared") {
                None => Vec::new(),
                Some(Json::Arr(items)) => items
                    .iter()
                    .map(|item| {
                        let name = item
                            .get("name")
                            .and_then(Json::as_str)
                            .ok_or("a template's shared directories with no name")?;
                        let shared = match item.get("shared") {
                            Some(Json::Null) => None,
                            Some(shared) => Some(
                                shared_from_json(shared)
                                    .map_err(|e| format!("template {name:?}: {e}"))?,
                            ),
                            None => return Err(format!("template {name:?} with no shared")),
                        };
                        let network = match item.get("network") {
                            None | Some(Json::Null) => None,
                            Some(network) => Some(
                                network.as_str().and_then(Network::parse).ok_or_else(|| {
                                    format!(
                                        "template {name:?}: `network` is off, allowlist or open"
                                    )
                                })?,
                            ),
                        };
                        let system = match item.get("system") {
                            None => false,
                            Some(system) => system.as_bool().ok_or_else(|| {
                                format!("template {name:?}: `system` is true or false")
                            })?,
                        };
                        // A setup from a window before servers: none.
                        let mcp = match item.get("mcp") {
                            None => Vec::new(),
                            Some(servers) => mcp_from_json(servers)
                                .map_err(|e| format!("template {name:?}: {e}"))?,
                        };
                        // A setup from a window before runtimes: none.
                        let runtime = match item.get("runtime") {
                            None | Some(Json::Null) => None,
                            Some(runtime) => Some(
                                runtime
                                    .as_str()
                                    .ok_or_else(|| {
                                        format!("template {name:?}: `runtime` is a name")
                                    })
                                    .and_then(|text| runtime_name(name, text))?,
                            ),
                        };
                        let sandbox = match item.get("sandbox") {
                            None | Some(Json::Null) => None,
                            Some(value) => Some(sandbox_name(
                                &admission,
                                value.as_str().ok_or_else(|| {
                                    crate::workspace_slot::error_in(&admission, "sandbox is a name")
                                })?,
                            )?),
                        };
                        Ok(TemplateShared {
                            system,
                            name: template_name(name)?,
                            shared,
                            network,
                            mcp,
                            runtime,
                            sandbox,
                        })
                    })
                    .collect::<Result<_, String>>()?,
                Some(_) => return Err("template_shared is not a list".into()),
            },
        };
        Ok(client)
    }
}

/// `base_url`: an `https` URL, so the key never crosses in the clear, with
/// no query, fragment, space or control byte; a trailing slash is dropped.
fn base_url(text: &str) -> Result<String, String> {
    let url = text.trim_end_matches('/');
    let rest = url.strip_prefix("https://").ok_or_else(|| {
        format!("`base_url` must be an https:// URL, so the key is never sent in the clear; not {text:?}")
    })?;
    if rest.is_empty()
        || url.len() > MAX_NAME
        || url.contains(['?', '#'])
        || !url.bytes().all(|b| b.is_ascii_graphic())
    {
        return Err(format!(
            "`base_url` must be a plain https:// URL with a host and no query, fragment or space; not {text:?}"
        ));
    }
    Ok(url.to_string())
}

/// A model id: visible ASCII, as the provider's ids are.
pub(crate) fn model_id(key: &str, text: &str) -> Result<String, String> {
    if text.is_empty() || text.len() > MAX_NAME || !text.bytes().all(|b| b.is_ascii_graphic()) {
        return Err(format!(
            "`{key}` must be a model id such as {DEFAULT_MODEL:?}; not {text:?}"
        ));
    }
    Ok(text.to_string())
}

/// A routing mode, one of `ROUTINGS`.
pub fn routing(text: &str) -> Result<String, String> {
    if ROUTINGS.contains(&text) {
        Ok(text.to_string())
    } else {
        Err(format!(
            "`routing` is one of {}; not {text:?}",
            ROUTINGS.join(", ")
        ))
    }
}

pub(crate) fn effort(text: &str) -> Result<String, String> {
    if EFFORTS.contains(&text) {
        Ok(text.to_string())
    } else {
        Err(format!(
            "`reasoning_effort` is one of {}; not {text:?}",
            EFFORTS.join(", ")
        ))
    }
}

/// `jev_threshold`'s default, in thousandths: a threshold at which no
/// case of `calibration/crossings.json` that should be asked about was
/// allowed by both stages in either of two live runs, 0.055 above the
/// nearest such case Jev answered `matches` to (DESIGN.md §11; the
/// commit that set it records the counts).
const JEV_THRESHOLD_SHIPPED: u16 = 775;
/// `compact_keep_tokens`'s default, and what it may be.
const DEFAULT_COMPACT_KEEP_TOKENS: u64 = 20_000;
const COMPACT_KEEP_TOKENS: std::ops::RangeInclusive<u64> = 1_000..=1_000_000;
/// `review_max_cost`'s default: one credit, the cap the person chose.
const DEFAULT_REVIEW_MAX_COST: u64 = cost::ONE;
/// `cache_ttl`'s default, Anthropic's ephemeral cache's lifetime, and
/// what it may be: 0 takes every resumption as cold.
const DEFAULT_CACHE_TTL: u64 = 300;
const CACHE_TTL: std::ops::RangeInclusive<u64> = 0..=86_400;
/// `cold_resume_tokens`'s default, and what it may be.
const DEFAULT_COLD_RESUME_TOKENS: u64 = 32_000;
const COLD_RESUME_TOKENS: std::ops::RangeInclusive<u64> = 1_000..=10_000_000;
/// `compact_at`'s default, in percent.
const DEFAULT_COMPACT_AT: u8 = 80;
/// What `compact_at` may be, in percent.
const COMPACT_AT: std::ops::RangeInclusive<u8> = 10..=100;

/// `compact_at`: a share of the context from 0.1 to 1 in at most two
/// decimal places, in percent.
fn compact_at(value: &Toml) -> Result<u8, String> {
    let wrong = || {
        format!("`compact_at` is a share of the context from 0.1 to 1 in at most two decimal places, not {value:?}")
    };
    let p = match value {
        Toml::Float(p) => *p,
        Toml::Int(1) => 1.0,
        _ => return Err(wrong()),
    };
    let percent = (p * 100.0).round();
    if !p.is_finite() || (p * 100.0 - percent).abs() > 1e-6 {
        return Err(wrong());
    }
    #[allow(clippy::cast_possible_truncation, clippy::cast_sign_loss)]
    let percent = percent as i64;
    u8::try_from(percent)
        .ok()
        .filter(|p| COMPACT_AT.contains(p))
        .ok_or_else(wrong)
}

/// The thresholds `jev_threshold` may be, in thousandths.
const JEV_THRESHOLD: std::ops::RangeInclusive<u16> = 500..=1000;

/// `jev_threshold`: a probability from 0.5 to 1 in at most three
/// decimal places, in thousandths.
fn jev_threshold(value: &Toml) -> Result<u16, String> {
    let wrong = || {
        format!("`jev_threshold` is a probability from 0.5 to 1 in at most three decimal places, not {value:?}")
    };
    let p = match value {
        Toml::Float(p) => *p,
        Toml::Int(1) => 1.0,
        _ => return Err(wrong()),
    };
    let thousandths = (p * 1000.0).round();
    if !p.is_finite() || (p * 1000.0 - thousandths).abs() > 1e-6 {
        return Err(wrong());
    }
    #[allow(clippy::cast_possible_truncation, clippy::cast_sign_loss)]
    let thousandths = thousandths as i64;
    u16::try_from(thousandths)
        .ok()
        .filter(|t| JEV_THRESHOLD.contains(t))
        .ok_or_else(wrong)
}

fn data_collection(text: &str) -> Result<bool, String> {
    match text {
        "deny" => Ok(false),
        "allow" => Ok(true),
        other => Err(format!(
            "`data_collection` is `deny` or `allow`, not {other:?}"
        )),
    }
}

/// Why a `cold_resume_tokens` value is refused.
fn cold_resume_refused(value: &Toml) -> String {
    format!(
        "`cold_resume_tokens` is a whole number from {} to {}, or \"none\"; not {value:?}",
        COLD_RESUME_TOKENS.start(),
        COLD_RESUME_TOKENS.end()
    )
}

/// A cost limit: credits, a whole or decimal number of at least zero, or
/// `"none"` for no limit.
fn limit(key: &str, value: &Toml) -> Result<Option<u64>, String> {
    let refused =
        || format!("`{key}` is a number of credits of at least zero, or \"none\"; not {value:?}");
    match value {
        Toml::Str(text) if text == "none" => Ok(None),
        Toml::Int(whole) => u64::try_from(*whole)
            .ok()
            .and_then(|whole| whole.checked_mul(cost::ONE))
            .map(Some)
            .ok_or_else(refused),
        Toml::Float(number) if number.is_finite() && *number >= 0.0 => {
            cost::parse(&number.to_string(), false)
                .map(Some)
                .ok_or_else(refused)
        }
        _ => Err(refused()),
    }
}

/// The longest configuration file read.
const MAX_BYTES: u64 = 1024 * 1024;

/// The mode a workspace starts in (DESIGN.md §11).
#[derive(Clone, Copy, Debug, Default, Eq, PartialEq)]
pub enum Mode {
    #[default]
    Auto,
    Ask,
}

impl Mode {
    pub fn word(self) -> &'static str {
        match self {
            Self::Auto => "auto",
            Self::Ask => "ask",
        }
    }

    pub(crate) fn parse(word: &str) -> Option<Self> {
        match word {
            "auto" => Some(Self::Auto),
            "ask" => Some(Self::Ask),
            _ => None,
        }
    }
}

/// What td-agent does with a key.
#[derive(Clone, Copy, Debug, Eq, PartialEq)]
enum Use {
    /// Parsed and checked.
    Read,
    /// Accepted by name, and said not to be read yet.
    Later,
}

/// Every key DESIGN.md §15 lists, in its order.
const KEYS: &[(&str, Use)] = &[
    ("base_url", Use::Read),
    ("model", Use::Read),
    ("title_model", Use::Read),
    ("classifier_fast_model", Use::Read),
    ("classifier_model", Use::Read),
    ("jev_threshold", Use::Read),
    ("jev_required", Use::Read),
    ("reasoning_effort", Use::Read),
    ("routing", Use::Read),
    ("mode", Use::Read),
    ("data_collection", Use::Read),
    ("max_cost_per_turn", Use::Read),
    ("max_cost_per_conversation", Use::Read),
    ("max_cost_per_day", Use::Read),
    ("workspace_root", Use::Read),
    ("shared", Use::Read),
    ("template", Use::Read),
    ("remotes", Use::Read),
    ("network", Use::Read),
    ("network_allowlist", Use::Read),
    ("protected_branches", Use::Read),
    ("fetch_interval", Use::Read),
    ("desktop_rounds", Use::Read),
    ("realtime_base_url", Use::Read),
    ("realtime_key_file", Use::Read),
    ("realtime_transcription_model", Use::Read),
    ("speech_base_url", Use::Read),
    ("speech_key_file", Use::Read),
    ("speech_transcription_model", Use::Read),
    ("speech_output_model", Use::Read),
    ("speech_voice", Use::Read),
    ("speech_request_cost", Use::Read),
    ("desktop_timeout", Use::Read),
    ("fetch_concurrency", Use::Later),
    ("max_background", Use::Read),
    ("host_commands", Use::Read),
    ("unconfined_without_jail", Use::Read),
    ("background_output_bytes", Use::Read),
    ("auto_compact", Use::Read),
    ("compact_at", Use::Read),
    ("compact_keep_tokens", Use::Read),
    ("compact_model", Use::Read),
    ("explore_model", Use::Read),
    ("explore_routing", Use::Read),
    ("review_model", Use::Read),
    ("review_max_cost", Use::Read),
    ("cache_ttl", Use::Read),
    ("cold_resume_tokens", Use::Read),
];

/// Keys no longer read, accepted with a note of why, so a file written
/// for an earlier td-agent still loads (DESIGN.md §15).
const RETIRED: &[(&str, &str)] = &[(
    "orchestrator_model",
    "there is no orchestrator: every conversation uses `model`, or the model chosen for it",
)];

/// Keys refused with a reason of their own rather than as unknown.
const REFUSED: &[(&str, &str)] = &[(
    "limits",
    "there is no `limits` key until resource limits land (DESIGN.md §8, §15)",
)];

#[derive(Clone, Copy, Debug, Eq, PartialEq)]
pub struct DesktopLimits {
    pub rounds: u8,
    pub seconds: u16,
}

impl Default for DesktopLimits {
    fn default() -> Self {
        Self {
            rounds: 48,
            seconds: 1200,
        }
    }
}

#[derive(Clone, Debug, Default, Eq, PartialEq)]
pub struct Speech {
    pub realtime: Option<String>,
    pub realtime_base: Option<String>,
    pub realtime_key: Option<String>,
    pub charge: Option<u64>,
    pub base: Option<String>,
    pub key_file: Option<String>,
    pub transcription: Option<String>,
    pub output: Option<String>,
    pub voice: Option<String>,
}

impl Speech {
    pub fn copy_in(&self, admission: &td_alloc::Alloc) -> Option<Self> {
        let copy = |s: &Option<String>| {
            s.as_deref()
                .map(|v| td_alloc::string_in(admission, v))
                .transpose()
                .ok()
        };
        Some(Self {
            realtime: copy(&self.realtime)?,
            realtime_base: copy(&self.realtime_base)?,
            realtime_key: copy(&self.realtime_key)?,
            charge: self.charge,
            base: copy(&self.base)?,
            key_file: copy(&self.key_file)?,
            transcription: copy(&self.transcription)?,
            output: copy(&self.output)?,
            voice: copy(&self.voice)?,
        })
    }
}

/// The configuration td-agent uses.
#[derive(Clone, Debug, Default, Eq, PartialEq)]
pub struct Config {
    pub desktop_limits: DesktopLimits,
    pub speech: Speech,
    pub mode: Mode,
    pub client: Client,
    /// The `model` key as the file gives it, none when it is left out:
    /// what a default chosen in the window is set over (DESIGN.md §4).
    pub model_key: Option<String>,
    /// One line per key present that is not read, and per template whose
    /// runtime this system does not declare, so a setting that does
    /// nothing is said, never silently ignored.
    pub notes: Vec<String>,
    /// `workspace_root` as the file gives it, `~` unexpanded; none is
    /// `DEFAULT_WORKSPACE_ROOT`.
    pub workspace_root: Option<PathBuf>,
    /// `[[shared]]` as the file gives them, `~` unexpanded; empty by
    /// default, so no shared directory is bound unless it is named here
    /// or in its template.
    pub shared: Vec<Shared>,
    /// `[[template]]` in the order written (DESIGN.md §7).
    pub templates: Vec<Template>,
    /// `remotes`: the git remotes the human admitted, each a remote or a
    /// host with a path prefix (DESIGN.md §7, Admitted remotes).
    pub remotes: Vec<crate::git::Admission>,
    /// `fetch_interval` in seconds as the file gives it; none is
    /// `DEFAULT_FETCH_INTERVAL`.
    pub fetch_interval: Option<u64>,
    /// `unconfined_without_jail`: when td-jail cannot run, Empty and
    /// Directory… workspaces are made unconfined rather than none at all
    /// (DESIGN.md §8, Unconfined workspaces); false by default.
    pub unconfined_without_jail: bool,
}

/// The most background processes a conversation runs at once
/// (DESIGN.md §12, §15), by default and as a file may set it.
pub const DEFAULT_MAX_BACKGROUND: u32 = 4;
const MAX_BACKGROUND: std::ops::RangeInclusive<u32> = 1..=16;
/// The bytes of a background process's output kept, the latest
/// (DESIGN.md §12, §15), by default and as a file may set it.
pub const DEFAULT_BACKGROUND_OUTPUT_BYTES: u64 = 16 << 20;
const BACKGROUND_OUTPUT_BYTES: std::ops::RangeInclusive<u64> = (64 << 10)..=(1 << 30);

/// How often, in seconds, the stores are fetched in the background
/// (DESIGN.md §7, Keeping current), and the bounds a file may set.
pub const DEFAULT_FETCH_INTERVAL: u64 = 600;
const FETCH_INTERVAL: std::ops::RangeInclusive<u64> = 60..=86_400;

impl Config {
    /// How often the stores are fetched in the background.
    pub fn fetch_interval(&self) -> std::time::Duration {
        std::time::Duration::from_secs(self.fetch_interval.unwrap_or(DEFAULT_FETCH_INTERVAL))
    }
}

/// A workspace template (DESIGN.md §7, §15).
#[derive(Clone, Debug, Eq, PartialEq)]
pub struct Template {
    pub name: String,
    /// The repositories to check out (DESIGN.md §7).
    pub repos: Vec<Repo>,
    /// Its own `[[shared]]`, `~` unexpanded, in place of the top-level
    /// list; none is the top-level list.
    pub shared: Option<Vec<Shared>>,
    /// Its own network policy, in place of the top-level `network`.
    pub network: Option<Network>,
    /// Its conversations have the system view (DESIGN.md §8, System
    /// view): `system_status`, which reads the whole machine's processes
    /// outside the jail.
    pub system: bool,
    /// Its MCP servers (DESIGN.md §12, MCP servers), only ever the
    /// configuration file's: a template made in the window names none.
    pub mcp: Vec<McpServer>,
    /// The Flathub runtime its workspaces' instances bind at `/usr`, by
    /// td name (DESIGN.md §8, Runtime), only ever the configuration
    /// file's. Kept to the name's syntax alone: one this system does not
    /// declare is a note, and td-jail refuses its instances.
    pub runtime: Option<String>,
    /// An existing td-sandbox profile, replacing the agent workspace.
    pub sandbox: Option<String>,
}

/// One of a template's MCP servers (DESIGN.md §12, MCP servers; §15).
#[derive(Clone, Debug, Eq, PartialEq)]
pub struct McpServer {
    pub name: String,
    /// The program and its arguments, as `serve` runs them.
    pub command: Vec<String>,
    /// The only tools of it to offer; none offers every tool.
    pub tools: Option<Vec<String>>,
    /// A call's timeout, in whole seconds.
    pub timeout: u64,
}

/// The most MCP servers a template names.
pub const MAX_MCP_SERVERS: usize = 4;
/// The longest MCP server name: `mcp__`, it, `__` and the longest tool
/// name make a tool name's 64 bytes (`mcp::MAX_TOOL_NAME`).
pub const MAX_MCP_NAME: usize = 16;
/// The most strings an MCP server's command holds (§15), the program
/// and its arguments, within what a `serve` call takes.
pub const MAX_MCP_COMMAND: usize = 64;
const _: () = assert!(MAX_MCP_COMMAND <= 1 + crate::host::MAX_SERVE_ARGS);
/// The most bytes of command and tool names a template's servers hold
/// together, so that its servers alone cannot fill a setup frame (§7).
pub const MAX_MCP_BYTES: usize = 16 * 1024;
/// An MCP call's timeout in seconds: its default and its range.
pub const DEFAULT_MCP_TIMEOUT: u64 = 120;
pub const MCP_TIMEOUT: std::ops::RangeInclusive<u64> = 1..=600;

/// Whether `name` can name an MCP server: 1 to `MAX_MCP_NAME` lowercase
/// ASCII letters, digits and `-`, starting with a letter, so no `_` can
/// make `mcp__SERVER__TOOL` ambiguous.
pub fn mcp_server_name(name: &str) -> bool {
    name.len() <= MAX_MCP_NAME
        && name.bytes().next().is_some_and(|b| b.is_ascii_lowercase())
        && name
            .bytes()
            .all(|b| b.is_ascii_lowercase() || b.is_ascii_digit() || b == b'-')
}

/// One of a template's MCP servers, checked whole, as the configuration
/// file gives it and as a conversation's setup carries it (§15): its
/// name; its command, the program an absolute path or a bare name the
/// jail's `PATH` finds, every string within a `serve` call's bounds with
/// no control character; its tools, when named, each a tool name the
/// prefix could carry and named once; and its timeout.
pub fn mcp_server(
    name: &str,
    command: Vec<String>,
    tools: Option<Vec<String>>,
    timeout: Option<u64>,
) -> Result<McpServer, String> {
    if !mcp_server_name(name) {
        return Err(format!(
            "an MCP server's `name` is 1 to {MAX_MCP_NAME} lowercase ASCII letters, digits and `-`, starting with a letter, not {name:?}"
        ));
    }
    let what = |e: &str| format!("MCP server {name}: {e}");
    if command.is_empty() || command.len() > MAX_MCP_COMMAND {
        return Err(what(&format!(
            "`command` is the program and its arguments, 1 to {MAX_MCP_COMMAND} strings"
        )));
    }
    if command
        .iter()
        .any(|word| word.len() > crate::host::MAX_SERVE_WORD || word.contains(char::is_control))
    {
        return Err(what(&format!(
            "each of `command`'s strings is at most {} bytes with no control character",
            crate::host::MAX_SERVE_WORD
        )));
    }
    let program = command.first().map(String::as_str).unwrap_or_default();
    let relative = program.contains('/') && !program.starts_with('/');
    if program.is_empty() || relative || program == "." || program == ".." {
        return Err(what(
            "`command`'s program is an absolute path or a name the jail's `PATH` finds",
        ));
    }
    if let Some(tools) = &tools {
        if tools.is_empty() || tools.len() > crate::mcp::MAX_TOOLS {
            return Err(what(&format!(
                "`tools` names 1 to {} tools; leave it out to offer every tool",
                crate::mcp::MAX_TOOLS
            )));
        }
        for (at, tool) in tools.iter().enumerate() {
            if !crate::mcp::tool_name_fits(tool) {
                return Err(what(&format!(
                    "a tool's name is 1 to {} bytes of ASCII letters, digits, `_` and `-`, not {tool:?}",
                    crate::mcp::MAX_TOOL_NAME
                )));
            }
            if tools.get(..at).unwrap_or_default().contains(tool) {
                return Err(what(&format!("`tools` names {tool} twice")));
            }
        }
    }
    let timeout = timeout.unwrap_or(DEFAULT_MCP_TIMEOUT);
    if !MCP_TIMEOUT.contains(&timeout) {
        return Err(what(&format!(
            "`timeout` is a whole number of seconds from {} to {}",
            MCP_TIMEOUT.start(),
            MCP_TIMEOUT.end()
        )));
    }
    Ok(McpServer {
        name: name.to_string(),
        command,
        tools,
        timeout,
    })
}

/// A template's servers, at most `MAX_MCP_SERVERS`, each named once,
/// within `MAX_MCP_BYTES` together.
fn mcp_servers(servers: Vec<McpServer>) -> Result<Vec<McpServer>, String> {
    if servers.len() > MAX_MCP_SERVERS {
        return Err(format!("at most {MAX_MCP_SERVERS} MCP servers"));
    }
    let bytes: usize = servers
        .iter()
        .flat_map(|server| server.command.iter().chain(server.tools.iter().flatten()))
        .map(String::len)
        .sum();
    if bytes > MAX_MCP_BYTES {
        return Err(format!(
            "the MCP servers' commands and tools are past {MAX_MCP_BYTES} bytes together"
        ));
    }
    for (at, server) in servers.iter().enumerate() {
        let before = servers.get(..at).unwrap_or_default();
        if before.iter().any(|other| other.name == server.name) {
            return Err(format!("two MCP servers are named {}", server.name));
        }
    }
    Ok(servers)
}

impl McpServer {
    /// As a conversation's setup carries it.
    pub(crate) fn to_json(&self) -> Json {
        let strings = |list: &[String]| Json::Arr(list.iter().cloned().map(Json::Str).collect());
        Json::Obj(vec![
            ("name".into(), Json::Str(self.name.clone())),
            ("command".into(), strings(&self.command)),
            (
                "tools".into(),
                self.tools.as_deref().map_or(Json::Null, strings),
            ),
            ("timeout".into(), Json::from(self.timeout)),
        ])
    }
}

/// `McpServer::to_json`'s list back, each checked as the file's is.
pub(crate) fn mcp_from_json(value: &Json) -> Result<Vec<McpServer>, String> {
    let wrong = "MCP servers are a list, each a name, a command, its tools or null, and a timeout";
    let strings = |value: Option<&Json>| -> Option<Vec<String>> {
        value?
            .as_arr()?
            .iter()
            .map(|word| word.as_str().map(str::to_string))
            .collect()
    };
    let servers = value
        .as_arr()
        .ok_or(wrong)?
        .iter()
        .map(|server| {
            let name = server.get("name").and_then(Json::as_str).ok_or(wrong)?;
            let command = strings(server.get("command")).ok_or(wrong)?;
            let tools = match server.get("tools") {
                None | Some(Json::Null) => None,
                tools => Some(strings(tools).ok_or(wrong)?),
            };
            let timeout = server.get("timeout").and_then(Json::as_u64).ok_or(wrong)?;
            mcp_server(name, command, tools, Some(timeout))
        })
        .collect::<Result<Vec<_>, String>>()?;
    mcp_servers(servers)
}

/// `template.mcp`, as the configuration file gives it.
fn mcp_toml(value: &Toml) -> Result<Vec<McpServer>, String> {
    let wrong = "`template.mcp` is a list of `[[template.mcp]]` tables";
    let strings = |value: &Toml, key: &str| -> Result<Vec<String>, String> {
        value
            .as_arr()
            .and_then(|words| {
                words
                    .iter()
                    .map(|word| word.as_str().map(str::to_string))
                    .collect()
            })
            .ok_or_else(|| format!("`template.mcp.{key}` is a list of strings"))
    };
    let mut servers = Vec::new();
    for server in value.as_arr().ok_or(wrong)? {
        if !server.is_table() {
            return Err(wrong.into());
        }
        server
            .check_known_keys(&["name", "command", "tools", "timeout"])
            .map_err(|e| format!("`template.mcp`: {e}"))?;
        let name = server
            .optional_str("name")
            .map_err(|e| format!("`template.mcp`: {e}"))?
            .ok_or("a `[[template.mcp]]` table has no `name`")?;
        let command = match server.get("command") {
            None => return Err(format!("MCP server {name:?} has no `command`")),
            Some(command) => strings(command, "command")?,
        };
        let tools = match server.get("tools") {
            None => None,
            Some(tools) => Some(strings(tools, "tools")?),
        };
        let timeout = match server.get("timeout") {
            None => None,
            // Below 1, refused with the range.
            Some(Toml::Int(seconds)) => Some(u64::try_from(*seconds).unwrap_or(0)),
            Some(_) => {
                return Err(format!(
                    "MCP server {name:?}: `timeout` is a whole number of seconds"
                ))
            }
        };
        servers.push(mcp_server(name, command, tools, timeout)?);
    }
    mcp_servers(servers)
}

/// One of a template's repositories.
#[derive(Clone, Debug, Eq, PartialEq)]
pub struct Repo {
    pub remote: String,
    pub base: String,
    pub branch: String,
    /// The cone-mode paths to check out; none is the whole tree.
    pub sparse: Option<Vec<String>>,
}

/// The longest template name.
pub const MAX_TEMPLATE_NAME: usize = 64;
/// The most templates a configuration lists.
pub const MAX_TEMPLATES: usize = 64;
/// The chooser's built-ins and its row that makes a template, which no
/// template may be named.
pub const EMPTY: &str = "Empty";
pub const DIRECTORY: &str = "Directory\u{2026}";
pub const NEW_TEMPLATE: &str = "New template\u{2026}";
/// The chooser's unconfined built-ins (DESIGN.md §8).
pub const DIAGNOSE: &str = "Diagnose, unconfined";
pub const DIRECTORY_UNCONFINED: &str = "Directory\u{2026}, unconfined";

/// A template's name: visible, at most `MAX_TEMPLATE_NAME` bytes, and
/// neither built-in's, ASCII case aside.
pub fn template_name(name: &str) -> Result<String, String> {
    // As a card would show it: nothing invisible, no bidirectional
    // control, so no name can look like another's.
    let visible = crate::tools::visible(name) == name;
    if name.is_empty() || name.len() > MAX_TEMPLATE_NAME || name.trim() != name || !visible {
        return Err(format!(
            "a template's `name` is visible text of at most {MAX_TEMPLATE_NAME} bytes with no space at either end, not {name:?}"
        ));
    }
    let lower = name.to_ascii_lowercase();
    const RESERVED: &[&str] = &[
        "empty",
        "directory\u{2026}",
        "directory...",
        "new template\u{2026}",
        "new template...",
        "diagnose",
        "diagnose, unconfined",
        // Keep the former built-in name reserved.
        "empty, unconfined",
        "directory\u{2026}, unconfined",
        "directory..., unconfined",
    ];
    if RESERVED.contains(&lower.as_str()) {
        return Err(format!(
            "no template may be named {name:?}: the chooser lists {EMPTY}, {DIRECTORY}, {DIAGNOSE}, {DIRECTORY_UNCONFINED} and {NEW_TEMPLATE} itself"
        ));
    }
    Ok(name.to_string())
}

/// A `[[shared]]` list under `key`.
fn shared_list(key: &str, value: &Toml) -> Result<Vec<Shared>, String> {
    let wrong = || format!("`{key}` is a list of `[[{key}]]` tables");
    let items = value.as_arr().ok_or_else(wrong)?;
    let mut shared = Vec::new();
    for item in items {
        if !item.is_table() {
            return Err(wrong());
        }
        item.check_known_keys(&["path", "write"])
            .map_err(|e| format!("`{key}`: {e}"))?;
        let path = item
            .optional_str("path")
            .map_err(|e| format!("`{key}`: {e}"))?
            .ok_or_else(|| format!("a `[[{key}]]` table has no `path`"))?;
        let write = match item.get("write") {
            None => false,
            Some(write) => write
                .as_bool()
                .ok_or_else(|| format!("`{key}`'s `write` is true or false"))?,
        };
        shared.push(Shared {
            path: configured_path(key, path)?,
            write,
        });
    }
    Ok(shared)
}

/// A repository field: visible text of at most `MAX_NAME` bytes.
fn repo_text<'a>(item: &'a Toml, key: &str) -> Result<&'a str, String> {
    let text = item
        .optional_str(key)
        .map_err(|e| format!("`template.repos`: {e}"))?
        .ok_or_else(|| format!("a `[[template.repos]]` table has no `{key}`"))?;
    if text.is_empty() || text.len() > MAX_NAME || text.chars().any(char::is_control) {
        return Err(format!(
            "`template.repos`'s `{key}` is text of at most {MAX_NAME} bytes, not {text:?}"
        ));
    }
    Ok(text)
}

const SPARSE: &str =
    "`template.repos`'s `sparse` is a list of relative paths with no `..` or control character";

/// A sparse path as given: relative, inside the tree, at most `MAX_NAME`
/// bytes, nothing that would break git's line-based sparse file.
fn sparse_path(path: &str) -> Option<String> {
    let inside = !path.starts_with('/') && !path.split('/').any(|part| part == "..");
    (!path.is_empty() && path.len() <= MAX_NAME && inside && !path.contains(char::is_control))
        .then(|| path.to_string())
}

/// `[[template]]`.
fn templates(admission: &td_alloc::Alloc, value: &Toml) -> Result<Vec<Template>, String> {
    let wrong = "`template` is a list of `[[template]]` tables";
    let items = value.as_arr().ok_or(wrong)?;
    if items.len() > MAX_TEMPLATES {
        return Err(format!("at most {MAX_TEMPLATES} templates are listed"));
    }
    let mut templates: Vec<Template> = Vec::new();
    for item in items {
        if !item.is_table() {
            return Err(wrong.into());
        }
        item.check_known_keys(&[
            "name", "repos", "shared", "network", "system", "mcp", "runtime", "sandbox",
        ])
        .map_err(|e| format!("`template`: {e}"))?;
        let name = item
            .optional_str("name")
            .map_err(|e| format!("`template`: {e}"))?
            .ok_or("a `[[template]]` table has no `name`")?;
        let name = template_name(name)?;
        if templates.iter().any(|t| t.name.eq_ignore_ascii_case(&name)) {
            return Err(format!("two templates are named {name:?}"));
        }
        let network = match item.optional_str("network") {
            Ok(None) => None,
            Ok(Some(text)) => Some(Network::parse(text).ok_or_else(|| {
                format!("template {name:?}: `network` is off, allowlist or open, not {text:?}")
            })?),
            Err(e) => return Err(format!("template {name:?}: {e}")),
        };
        let mut repos = Vec::new();
        if let Some(value) = item.get("repos") {
            let wrong = "`template.repos` is a list of `[[template.repos]]` tables";
            for repo in value.as_arr().ok_or(wrong)? {
                if !repo.is_table() {
                    return Err(wrong.into());
                }
                repo.check_known_keys(&["remote", "base", "branch", "sparse"])
                    .map_err(|e| format!("`template.repos`: {e}"))?;
                let sparse = match repo.get("sparse") {
                    None => None,
                    Some(paths) => Some(
                        paths
                            .as_arr()
                            .ok_or(SPARSE)?
                            .iter()
                            .map(|path| path.as_str().and_then(sparse_path).ok_or(SPARSE))
                            .collect::<Result<Vec<_>, _>>()?,
                    ),
                };
                repos.push(Repo {
                    remote: repo_text(repo, "remote")?.into(),
                    base: repo_text(repo, "base")?.into(),
                    branch: repo_text(repo, "branch")?.into(),
                    sparse,
                });
            }
        }
        let shared = match item.get("shared") {
            None => None,
            Some(value) => Some(shared_list("template.shared", value)?),
        };
        let system = match item.get("system") {
            None => false,
            Some(value) => value
                .as_bool()
                .ok_or_else(|| format!("template {name:?}: `system` is true or false"))?,
        };
        let mcp = match item.get("mcp") {
            None => Vec::new(),
            Some(value) => mcp_toml(value).map_err(|e| format!("template {name:?}: {e}"))?,
        };
        let runtime = match item.optional_str("runtime") {
            Ok(None) => None,
            Ok(Some(text)) => Some(runtime_name(&name, text)?),
            Err(e) => return Err(format!("template {name:?}: {e}")),
        };
        let sandbox = item
            .optional_str("sandbox")
            .map_err(|e| crate::workspace_slot::error_in(admission, e))?
            .map(|name| sandbox_name(admission, name))
            .transpose()?;
        let template = Template {
            system,
            name,
            repos,
            shared,
            network,
            mcp,
            runtime,
            sandbox,
        };
        template
            .check_sandbox()
            .map_err(|why| crate::workspace_slot::error_in(admission, why))?;
        templates.push(template);
    }
    Ok(templates)
}

/// A template's `runtime`: a td name as a runtime declaration's is
/// written, whether or not this system declares it (DESIGN.md §15), so a
/// runtime a later system retires leaves the file readable.
fn runtime_name(template: &str, text: &str) -> Result<String, String> {
    if !crate::flathub_app::valid_name(text) {
        return Err(format!(
            "template {template:?}: `runtime` is a runtime's td name, 1 to 64 lowercase ASCII \
             letters, digits and `-`, not {text:?}"
        ));
    }
    Ok(text.to_string())
}

/// A note for each template whose runtime this system does not declare,
/// whose workspaces' tools td-jail refuses.
fn undeclared_runtimes(templates: &[Template]) -> Vec<String> {
    templates
        .iter()
        .filter_map(|template| {
            let runtime = template.runtime.as_deref()?;
            crate::flathub_app::flathub_runtime(runtime)
                .is_none()
                .then(|| {
                    format!(
                        "template {:?}: `runtime` {runtime:?} is no runtime this system \
                         declares, so its workspaces' tools are refused",
                        template.name
                    )
                })
        })
        .collect()
}

/// A repository of a template made in the window (DESIGN.md §7,
/// Templates made in the window), checked whole as preparing it would
/// check it: its remote as td-agent records it, its base a git branch
/// name, its branch one a push could name, and its sparse paths, none
/// being the whole tree.
pub fn checked_repo(
    remote: &str,
    base: &str,
    branch: &str,
    sparse: Option<Vec<String>>,
) -> Result<Repo, String> {
    let remote = crate::git::Remote::parse(remote)?.url();
    crate::git::branch_name(base).map_err(|e| format!("the base: {e}"))?;
    if base.len() > MAX_NAME {
        return Err(format!("the base is past {MAX_NAME} bytes"));
    }
    // The branch is the one its pushes name.
    crate::git::push_branch(branch).map_err(|e| format!("the branch: {e}"))?;
    let sparse = match sparse {
        None => None,
        Some(paths) if paths.len() > MAX_SPARSE => {
            return Err(format!("at most {MAX_SPARSE} sparse paths"))
        }
        Some(paths) => Some(
            paths
                .iter()
                .map(|path| sparse_path(path).ok_or(SPARSE))
                .collect::<Result<Vec<_>, _>>()?,
        ),
    };
    // As the checkout takes them: no `.`, empty segment or pattern.
    crate::repo::cone(sparse.as_deref())?;
    Ok(Repo {
        remote,
        base: base.to_string(),
        branch: branch.to_string(),
        sparse,
    })
}

/// The most sparse paths a template made in the window names.
pub const MAX_SPARSE: usize = 64;
/// The most shared directories a template made in the window names.
pub const MAX_TEMPLATE_SHARED: usize = 16;

/// A template's shared directories as the dialog's field gives them:
/// paths parted by spaces, each absolute or under `~`, read-only unless
/// it ends `:rw`, with no control character, which the field cannot
/// show; none when the field is empty, so its workspaces bind the
/// top-level list.
pub fn shared_field(text: &str) -> Result<Option<Vec<Shared>>, String> {
    if text.contains(char::is_control) {
        return Err("a shared folder's path holds a control character".into());
    }
    let mut shared: Vec<Shared> = Vec::new();
    for word in text.split_whitespace() {
        if shared.len() == MAX_TEMPLATE_SHARED {
            return Err(format!("at most {MAX_TEMPLATE_SHARED} shared folders"));
        }
        let (path, write) = match word.strip_suffix(":rw") {
            Some(path) => (path, true),
            None => (word, false),
        };
        let path = configured_path("shared", path).map_err(|_| {
            format!("a shared folder is an absolute path or one under `~`, ending `:rw` to let it be written, not {word:?}")
        })?;
        if shared.iter().any(|s| s.path == path) {
            return Err(format!("{} is named twice", path.display()));
        }
        shared.push(Shared { path, write });
    }
    Ok((!shared.is_empty()).then_some(shared))
}

/// `shared_field`'s text for `shared`, back.
pub fn shared_text(shared: Option<&[Shared]>) -> String {
    shared
        .unwrap_or_default()
        .iter()
        .map(|shared| {
            let path = shared.path.display();
            if shared.write {
                format!("{path}:rw")
            } else {
                path.to_string()
            }
        })
        .collect::<Vec<_>>()
        .join(" ")
}

/// Templates made in the window as their file holds them: a name, its
/// network policy and shared directories when it names its own, and its
/// repositories, none for a scratch workspace's.
pub fn templates_json(templates: &[Template]) -> Json {
    Json::Arr(templates.iter().map(template_json).collect())
}

/// One template of `templates_json`.
pub(crate) fn template_json(template: &Template) -> Json {
    let mut fields = vec![("name".into(), Json::Str(template.name.clone()))];
    if let Some(sandbox) = &template.sandbox {
        fields.push(("sandbox".into(), Json::Str(sandbox.clone())));
    }
    // Only a template given one names a network policy.
    if let Some(network) = template.network {
        fields.push(("network".into(), Json::Str(network.name().into())));
    }
    // Only a template that turns it on names the system view.
    if template.system {
        fields.push(("system".into(), Json::Bool(true)));
    }
    if let Some(shared) = &template.shared {
        fields.push((
            "shared".into(),
            Json::Arr(
                shared
                    .iter()
                    .map(|shared| {
                        Json::Obj(vec![
                            ("path".into(), Json::Str(shared.path.display().to_string())),
                            ("write".into(), Json::Bool(shared.write)),
                        ])
                    })
                    .collect(),
            ),
        ));
    }
    fields.push((
        "repos".into(),
        Json::Arr(
            template
                .repos
                .iter()
                .map(|repo| {
                    Json::Obj(vec![
                        ("remote".into(), Json::Str(repo.remote.clone())),
                        ("base".into(), Json::Str(repo.base.clone())),
                        ("branch".into(), Json::Str(repo.branch.clone())),
                        (
                            "sparse".into(),
                            repo.sparse.as_ref().map_or(Json::Null, |paths| {
                                Json::Arr(paths.iter().cloned().map(Json::Str).collect())
                            }),
                        ),
                    ])
                })
                .collect(),
        ),
    ));
    Json::Obj(fields)
}

/// Whether `value` is an object whose keys are all among `keys`.
fn only_keys(value: &Json, keys: &[&str]) -> bool {
    match value {
        Json::Obj(fields) => fields.iter().all(|(key, _)| keys.contains(&key.as_str())),
        _ => false,
    }
}

/// Where a template's workspace is planned when it is only checked: paths
/// longer than a typical state directory's; the window plans it again
/// where it would be made before saving it.
const CHECK_PATH: usize = 256;

/// `templates_json`'s value back, each template checked as one made in
/// the window is: at most `MAX_TEMPLATES`, each named once, ASCII case
/// aside, its keys only those td-agent writes, its shared directories
/// as `shared_field` takes them, and one naming repositories planned as
/// a workspace would be (`workspace::plan`), shared directories aside.
pub fn templates_from_json(value: &Json) -> Result<Vec<Template>, String> {
    let admission = td_alloc::Alloc::UNLIMITED;
    let items = value.as_arr().ok_or(NOT_TEMPLATES)?;
    if items.len() > MAX_TEMPLATES {
        return Err(format!("more than {MAX_TEMPLATES} templates"));
    }
    let mut templates: Vec<Template> = Vec::new();
    let id = crate::store::Id::parse(&"0".repeat(32)).ok_or("no placeholder id")?;
    let place = std::path::PathBuf::from(format!("/{}", "x".repeat(CHECK_PATH)));
    for item in items {
        let template = template_from_json_in(&admission, item)?;
        let name = &template.name;
        if templates.iter().any(|t| t.name.eq_ignore_ascii_case(name)) {
            return Err(format!("two templates are named {name:?}"));
        }
        if template.repos.len() > crate::workspace::MAX_ENTRIES {
            return Err(format!(
                "template {name:?} has more than {} repositories",
                crate::workspace::MAX_ENTRIES
            ));
        }
        if !template.repos.is_empty() {
            crate::workspace::plan(&template, &id, &place, &place, 0)?;
        }
        templates.push(template);
    }
    Ok(templates)
}

const NOT_TEMPLATES: &str = "not a list of templates, each a name and its repositories";

/// `template_json`'s value back, its fields checked: what a whole file
/// asks of it beside the others, and of its plan, is `templates_from_json`'s,
/// so that the session can say what is wrong with one the dialog made.
pub(crate) fn template_from_json(item: &Json) -> Result<Template, String> {
    let admission = td_alloc::Alloc::UNLIMITED;
    template_from_json_in(&admission, item)
}

fn template_from_json_in(admission: &td_alloc::Alloc, item: &Json) -> Result<Template, String> {
    let wrong = NOT_TEMPLATES;
    let wrong_shared =
        "a template's shared directories are a list, each a path and whether it may be written";
    if !only_keys(
        item,
        &["name", "network", "system", "shared", "repos", "sandbox"],
    ) {
        return Err(wrong.into());
    }
    let network = match item.get("network") {
        None => None,
        Some(named) => Some(
            named
                .as_str()
                .and_then(Network::parse)
                .ok_or("a template's network is off, allowlist or open")?,
        ),
    };
    // Written only as true, so it reads back as written.
    let system = match item.get("system") {
        None => false,
        Some(Json::Bool(true)) => true,
        Some(_) => return Err("a template's system view is written only as true".into()),
    };
    let name = template_name(item.get("name").and_then(Json::as_str).ok_or(wrong)?)?;
    let shared = match item.get("shared") {
        None => None,
        Some(list) => {
            let list = list.as_arr().ok_or(wrong_shared)?;
            if list.len() > MAX_TEMPLATE_SHARED {
                return Err(format!(
                    "template {name:?} shares more than {MAX_TEMPLATE_SHARED} directories"
                ));
            }
            let shared = list
                .iter()
                .map(|entry| {
                    if !only_keys(entry, &["path", "write"]) {
                        return Err(wrong_shared.to_string());
                    }
                    let path = entry
                        .get("path")
                        .and_then(Json::as_str)
                        .ok_or(wrong_shared)?;
                    let write = entry
                        .get("write")
                        .and_then(Json::as_bool)
                        .ok_or(wrong_shared)?;
                    Ok(Shared {
                        path: configured_path("shared", path)?,
                        write,
                    })
                })
                .collect::<Result<Vec<_>, String>>()
                .map_err(|e| format!("template {name:?}: {e}"))?;
            // As the dialog would take them, so the file reads back
            // as written.
            let text = shared_text(Some(&shared));
            if shared_field(&text).ok().flatten().as_ref() != Some(&shared) {
                return Err(format!(
                    "template {name:?}: shared directories the dialog would not take"
                ));
            }
            Some(shared)
        }
    };
    let repos = item
        .get("repos")
        .and_then(Json::as_arr)
        .ok_or(wrong)?
        .iter()
        .map(|repo| {
            if !only_keys(repo, &["remote", "base", "branch", "sparse"]) {
                return Err(wrong.into());
            }
            let text = |key: &str| repo.get(key).and_then(Json::as_str).ok_or(wrong);
            let sparse = match repo.get("sparse") {
                None | Some(Json::Null) => None,
                Some(paths) => Some(
                    paths
                        .as_arr()
                        .ok_or(wrong)?
                        .iter()
                        .map(|path| path.as_str().map(str::to_string).ok_or(wrong))
                        .collect::<Result<Vec<_>, _>>()?,
                ),
            };
            let checked = checked_repo(text("remote")?, text("base")?, text("branch")?, sparse)?;
            // As td-agent records it, so the file reads back as written.
            if Some(checked.remote.as_str()) != repo.get("remote").and_then(Json::as_str) {
                return Err(format!(
                    "{:?} is not a remote as td-agent records one",
                    checked.remote
                ));
            }
            Ok(checked)
        })
        .collect::<Result<Vec<_>, String>>()
        .map_err(|e| format!("template {name:?}: {e}"))?;
    let sandbox = item
        .get("sandbox")
        .map(|value| {
            sandbox_name(
                admission,
                value.as_str().ok_or_else(|| {
                    crate::workspace_slot::error_in(admission, "sandbox is a name")
                })?,
            )
        })
        .transpose()?;
    // A template made in the window names no MCP server and no runtime;
    // its file's keys leave no room for either.
    let template = Template {
        system,
        network,
        name,
        repos,
        shared,
        mcp: Vec::new(),
        runtime: None,
        sandbox,
    };
    template
        .check_sandbox()
        .map_err(|why| crate::workspace_slot::error_in(admission, why))?;
    Ok(template)
}

fn valid_sandbox(name: &str) -> Result<(), &'static str> {
    td_sandbox::client::valid_name(name)
        .then_some(())
        .ok_or("sandbox must be an existing td-sandbox profile name")
}

fn sandbox_name(admission: &td_alloc::Alloc, name: &str) -> Result<String, String> {
    valid_sandbox(name).map_err(|why| crate::workspace_slot::error_in(admission, why))?;
    td_alloc::string_in(admission, name).map_err(|_| String::new())
}

impl Template {
    pub fn check_sandbox(&self) -> Result<(), &'static str> {
        if let Some(name) = &self.sandbox {
            valid_sandbox(name)?;
            if !self.repos.is_empty() || self.shared.is_some() || self.runtime.is_some() {
                return Err("a sandbox template uses its sandbox’s home, shared folders and runtime; clear Remote, Shared folders and runtime overrides");
            }
        }
        Ok(())
    }
    /// Its shared directories as configured, `~` expanded against `home`;
    /// none when it names none of its own.
    pub fn shared(&self, home: &Path) -> Option<Vec<Shared>> {
        self.shared
            .as_ref()
            .map(|shared| expand_shared(shared, home))
    }
}

/// `shared` with `~` expanded against `home`.
fn expand_shared(shared: &[Shared], home: &Path) -> Vec<Shared> {
    shared
        .iter()
        .map(|shared| Shared {
            path: expand(&shared.path, home),
            write: shared.write,
        })
        .collect()
}

/// Where repository workspaces live (DESIGN.md §7).
pub const DEFAULT_WORKSPACE_ROOT: &str = "~/td-agent";

impl Config {
    /// `workspace_root`, `~` expanded against `home`.
    pub fn workspace_root(&self, home: &Path) -> PathBuf {
        expand(
            self.workspace_root
                .as_deref()
                .unwrap_or(Path::new(DEFAULT_WORKSPACE_ROOT)),
            home,
        )
    }

    /// The shared directories as configured, `~` expanded against `home`,
    /// not yet admitted (`workspace::admit_shared`).
    pub fn shared(&self, home: &Path) -> Vec<Shared> {
        expand_shared(&self.shared, home)
    }
}

/// `~` and `~/...` against `home`; any other path as it is.
pub fn expand(path: &Path, home: &Path) -> PathBuf {
    match path.strip_prefix("~") {
        Ok(rest) => home.join(rest),
        Err(_) => path.to_path_buf(),
    }
}

/// A configured path: absolute, or under `~`.
fn configured_path(key: &str, text: &str) -> Result<PathBuf, String> {
    let path = PathBuf::from(text);
    if text.len() > MAX_NAME || !(path.is_absolute() || path.starts_with("~")) {
        return Err(format!(
            "`{key}` is an absolute path or one under `~`, not {text:?}"
        ));
    }
    Ok(path)
}

/// `$XDG_CONFIG_HOME/td-agent/config`, else `$HOME/.config/td-agent/config`.
pub fn path(
    config_home: Option<std::ffi::OsString>,
    home: Option<std::ffi::OsString>,
) -> Option<PathBuf> {
    // A relative XDG_CONFIG_HOME is invalid and ignored, as the XDG base
    // directory rules say, rather than read relative to the directory the
    // program happens to start in.
    let base = td_ui::xdg::dir(
        td_ui::xdg::Base::Config,
        config_home.as_deref(),
        home.as_deref(),
    )?;
    Some(base.join("td-agent").join("config"))
}

/// The configuration at `path`, every default when there is no file.
pub fn load(path: Option<&Path>) -> Result<Config, String> {
    let Some(path) = path else {
        return Ok(Config::default());
    };
    let bytes = match td_fs::read_bounded(path, MAX_BYTES) {
        Ok(bytes) => bytes,
        Err(e) if e.kind() == std::io::ErrorKind::NotFound => return Ok(Config::default()),
        Err(e) => return Err(e.to_string()),
    };
    let text = String::from_utf8(bytes)
        .map_err(|_| format!("{}: stream did not contain valid UTF-8", path.display()))?;
    let mut config = parse(&text).map_err(|e| format!("{}: {e}", path.display()))?;
    let off_td = runtimes_off_td(
        &config.templates,
        Path::new(crate::flathub_app::PRODUCT_CONFIG),
    );
    config.notes.extend(off_td);
    Ok(config)
}

/// A note for each template naming a declared runtime where no product
/// configuration is installed at `td_config`, as td-jail and td-sandbox
/// tell a development host: its workspaces' tools are refused there.
fn runtimes_off_td(templates: &[Template], td_config: &Path) -> Vec<String> {
    let off_td = matches!(
        std::fs::symlink_metadata(td_config),
        Err(e) if e.kind() == std::io::ErrorKind::NotFound
    );
    templates
        .iter()
        .filter(|_| off_td)
        .filter_map(|template| {
            let runtime = template.runtime.as_deref()?;
            crate::flathub_app::flathub_runtime(runtime).map(|_| {
                format!(
                    "template {:?}: `runtime` {runtime:?} is td's alone, and this host has no td \
                     product configuration, so its workspaces' tools are refused",
                    template.name
                )
            })
        })
        .collect()
}

/// The configuration a file's text gives.
pub fn parse(text: &str) -> Result<Config, String> {
    let admission = td_alloc::Alloc::UNLIMITED;
    let table = td_toml::parse(text).map_err(|e| e.to_string())?;
    let mut config = Config::default();
    for key in table.table_keys() {
        if let Some((_, why)) = REFUSED.iter().find(|(name, _)| *name == key) {
            return Err(format!("`{key}`: {why}"));
        }
        if let Some((_, why)) = RETIRED.iter().find(|(name, _)| *name == key) {
            config
                .notes
                .push(format!("`{key}` is accepted and read no more: {why}"));
            continue;
        }
        match KEYS.iter().find(|(name, _)| *name == key) {
            None => {
                return Err(format!(
                    "unknown key `{key}`; the keys are {}",
                    KEYS.iter()
                        .map(|(name, _)| format!("`{name}`"))
                        .collect::<Vec<_>>()
                        .join(", ")
                ))
            }
            Some((_, Use::Later)) => config
                .notes
                .push(format!("`{key}` is accepted and not read yet")),
            Some((_, Use::Read)) => {}
        }
    }
    config.mode = match table.optional_str("mode").map_err(|e| e.to_string())? {
        None | Some("auto") => Mode::Auto,
        Some("ask") => Mode::Ask,
        Some(other) => return Err(format!("`mode` is `auto` or `ask`, not {other:?}")),
    };
    let text = |key: &str| table.optional_str(key).map_err(|e| e.to_string());
    let client = &mut config.client;
    let speech = &mut config.speech;
    if let Some(amount) = text("speech_request_cost")? {
        speech.charge = Some(
            crate::cost::parse(amount, true)
                .filter(|n| *n > 0)
                .ok_or("speech_request_cost needs a positive amount in credits")?,
        );
    }
    speech.base = text("speech_base_url")?
        .map(|s| base_url(s).map_err(|_| "speech_base_url must be an HTTPS API base"))
        .transpose()?;
    speech.realtime_base = text("realtime_base_url")?
        .map(|s| base_url(s).map_err(|_| "realtime_base_url must be an HTTPS API base"))
        .transpose()?;
    if let Some(path) = text("realtime_key_file")? {
        if !Path::new(path).is_absolute() {
            return Err("realtime_key_file requires an absolute path".into());
        }
        let admission = td_alloc::Alloc::UNLIMITED;
        speech.realtime_key =
            Some(td_alloc::string_in(&admission, path).map_err(|_| String::new())?);
    }
    if speech.realtime_base.is_some() != speech.realtime_key.is_some() {
        return Err("Set realtime_base_url and realtime_key_file together".into());
    }
    if let Some(path) = text("speech_key_file")? {
        if !Path::new(path).is_absolute() {
            return Err("speech_key_file requires an absolute path".into());
        }
        let admission = td_alloc::Alloc::UNLIMITED;
        speech.key_file = Some(td_alloc::string_in(&admission, path).map_err(|_| String::new())?);
    }
    if speech.base.is_some() != speech.key_file.is_some() {
        return Err("Set speech_base_url and speech_key_file together".into());
    }
    for (name, slot) in [
        ("realtime_transcription_model", &mut speech.realtime),
        ("speech_transcription_model", &mut speech.transcription),
        ("speech_output_model", &mut speech.output),
        ("speech_voice", &mut speech.voice),
    ] {
        *slot = text(name)?.map(|s| model_id(name, s)).transpose()?;
    }
    if let Some(model) = &speech.realtime {
        if speech.transcription.is_some()
            || model.len() > 128
            || !model
                .bytes()
                .all(|b| b.is_ascii_alphanumeric() || matches!(b, b'-' | b'_' | b'.' | b'/'))
        {
            return Err("Choose one valid transcription model".into());
        }
    } else if speech.realtime_base.is_some() {
        return Err("Set realtime_transcription_model with realtime_base_url".into());
    }
    if let Some(url) = text("base_url")? {
        client.base_url = base_url(url)?;
    }
    for (key, slot) in [
        ("model", &mut client.model),
        ("title_model", &mut client.title_model),
        ("classifier_fast_model", &mut client.classifier_fast_model),
        ("classifier_model", &mut client.classifier_model),
    ] {
        if let Some(id) = text(key)? {
            *slot = model_id(key, id)?;
        }
    }
    if let Some(word) = text("reasoning_effort")? {
        client.reasoning_effort = effort(word)?;
    }
    if let Some(word) = text("routing")? {
        client.routing = routing(word)?;
    }
    config.model_key = text("model")?.map(str::to_string);
    if let Some(word) = text("data_collection")? {
        client.allow_data_collection = data_collection(word)?;
    }
    if let Some(root) = text("workspace_root")? {
        config.workspace_root = Some(configured_path("workspace_root", root)?);
    }
    if let Some(value) = table.get("shared") {
        config.shared = shared_list("shared", value)?;
    }
    if let Some(value) = table.get("template") {
        config.templates = templates(&admission, value)?;
        config.notes.extend(undeclared_runtimes(&config.templates));
    }
    // `open` is the human's alone, on a card or in a template (§10):
    // never every workspace's default.
    match table.optional_str("network").map_err(|e| e.to_string())? {
        None => {}
        Some("off") => config.client.network = Network::Off,
        Some("allowlist") => config.client.network = Network::Allowlist,
        Some("open") => {
            return Err(
                "`network` is `off` or `allowlist`: `open` is set in a template or on a card"
                    .into(),
            )
        }
        Some(other) => return Err(format!("`network` is `off` or `allowlist`, not {other:?}")),
    }
    if let Some(value) = table.get("network_allowlist") {
        let items: Option<Vec<String>> = value.as_arr().and_then(|items| {
            items
                .iter()
                .map(|item| item.as_str().map(str::to_string))
                .collect()
        });
        config.client.network_allowlist = allowlist(items.as_deref())?;
    }
    if let Some(value) = table.get("protected_branches") {
        let items: Option<Vec<String>> = value.as_arr().and_then(|items| {
            items
                .iter()
                .map(|item| item.as_str().map(str::to_string))
                .collect()
        });
        config.client.protected_branches = protected_branches(items.as_deref())?;
    }
    if let Some(value) = table.get("remotes") {
        let wrong = "`remotes` is a list of remotes, each a URL or a host with a path prefix";
        config.remotes = value
            .as_arr()
            .ok_or(wrong)?
            .iter()
            .map(|item| {
                let text = item.as_str().ok_or(wrong)?;
                crate::git::Admission::parse(text).map_err(|e| format!("`remotes`: {e}"))
            })
            .collect::<Result<_, String>>()?;
    }
    if let Some(value) = table.get("desktop_rounds") {
        config.desktop_limits.rounds = match value {
            Toml::Int(n) => u8::try_from(*n).ok(),
            _ => None,
        }
        .filter(|n| (2..=96).contains(n))
        .ok_or("desktop_rounds must be an integer from 2 to 96")?;
    }
    if let Some(value) = table.get("desktop_timeout") {
        config.desktop_limits.seconds = match value {
            Toml::Int(n) => u16::try_from(*n).ok(),
            _ => None,
        }
        .filter(|n| (30..=3600).contains(n))
        .ok_or("desktop_timeout must be 30 to 3600 seconds")?;
    }
    if let Some(value) = table.get("fetch_interval") {
        config.fetch_interval = Some(
            match value {
                Toml::Int(seconds) => u64::try_from(*seconds).ok(),
                _ => None,
            }
            .filter(|seconds| FETCH_INTERVAL.contains(seconds))
            .ok_or_else(|| {
                format!(
                    "`fetch_interval` is a whole number of seconds from {} to {}, not {value:?}",
                    FETCH_INTERVAL.start(),
                    FETCH_INTERVAL.end()
                )
            })?,
        );
    }
    if let Some(value) = table.get("jev_threshold") {
        config.client.jev_threshold = jev_threshold(value)?;
    }
    if let Some(value) = table.get("jev_required") {
        config.client.jev_required = match value {
            Toml::Bool(required) => *required,
            _ => {
                return Err(format!(
                    "`jev_required` is `true` or `false`, not {value:?}"
                ))
            }
        };
    }
    if let Some(value) = table.get("auto_compact") {
        config.client.auto_compact = match value {
            Toml::Bool(on) => *on,
            _ => {
                return Err(format!(
                    "`auto_compact` is `true` or `false`, not {value:?}"
                ))
            }
        };
    }
    if let Some(value) = table.get("compact_at") {
        config.client.compact_at = compact_at(value)?;
    }
    if let Some(value) = table.get("compact_keep_tokens") {
        config.client.compact_keep_tokens = match value {
            Toml::Int(n) => u64::try_from(*n).ok(),
            _ => None,
        }
        .filter(|n| COMPACT_KEEP_TOKENS.contains(n))
        .ok_or_else(|| {
            format!(
                "`compact_keep_tokens` is a whole number from {} to {}, not {value:?}",
                COMPACT_KEEP_TOKENS.start(),
                COMPACT_KEEP_TOKENS.end()
            )
        })?;
    }
    if let Some(id) = table
        .optional_str("compact_model")
        .map_err(|e| e.to_string())?
    {
        config.client.compact_model = Some(model_id("compact_model", id)?);
    }
    if let Some(id) = table
        .optional_str("explore_model")
        .map_err(|e| e.to_string())?
    {
        config.client.explore_model = Some(model_id("explore_model", id)?);
    }
    if let Some(word) = table
        .optional_str("explore_routing")
        .map_err(|e| e.to_string())?
    {
        config.client.explore_routing =
            Some(routing(word).map_err(|why| why.replacen("`routing`", "`explore_routing`", 1))?);
    }
    if let Some(id) = table
        .optional_str("review_model")
        .map_err(|e| e.to_string())?
    {
        config.client.review_model = Some(model_id("review_model", id)?);
    }
    if let Some(value) = table.get("review_max_cost") {
        config.client.review_max_cost = limit("review_max_cost", value)?
            .filter(|n| *n > 0)
            .ok_or_else(|| {
                format!("`review_max_cost` is a number of credits above zero; not {value:?}")
            })?;
    }
    if let Some(value) = table.get("cache_ttl") {
        config.client.cache_ttl = match value {
            Toml::Int(n) => u64::try_from(*n).ok(),
            _ => None,
        }
        .filter(|n| CACHE_TTL.contains(n))
        .ok_or_else(|| {
            format!(
                "`cache_ttl` is a whole number of seconds from {} to {}, not {value:?}",
                CACHE_TTL.start(),
                CACHE_TTL.end()
            )
        })?;
    }
    if let Some(value) = table.get("cold_resume_tokens") {
        config.client.cold_resume_tokens = match value {
            Toml::Str(none) if none == "none" => None,
            Toml::Int(n) => Some(
                u64::try_from(*n)
                    .ok()
                    .filter(|n| COLD_RESUME_TOKENS.contains(n))
                    .ok_or_else(|| cold_resume_refused(value))?,
            ),
            _ => return Err(cold_resume_refused(value)),
        };
    }
    if let Some(value) = table.get("unconfined_without_jail") {
        config.unconfined_without_jail = match value {
            Toml::Bool(value) => *value,
            _ => return Err("`unconfined_without_jail` must be a boolean".into()),
        };
    }
    if let Some(value) = table.get("host_commands") {
        config.client.host_commands = match value {
            Toml::Bool(value) => *value,
            _ => return Err("`host_commands` must be a boolean".into()),
        };
    }
    if let Some(value) = table.get("max_background") {
        config.client.max_background = match value {
            Toml::Int(n) => u32::try_from(*n).ok(),
            _ => None,
        }
        .filter(|n| MAX_BACKGROUND.contains(n))
        .ok_or_else(|| {
            format!(
                "`max_background` is a whole number from {} to {}, not {value:?}",
                MAX_BACKGROUND.start(),
                MAX_BACKGROUND.end()
            )
        })?;
    }
    if let Some(value) = table.get("background_output_bytes") {
        config.client.background_output_bytes = match value {
            Toml::Int(n) => u64::try_from(*n).ok(),
            _ => None,
        }
        .filter(|n| BACKGROUND_OUTPUT_BYTES.contains(n))
        .ok_or_else(|| {
            format!(
                "`background_output_bytes` is a whole number of bytes from {} to {}, not {value:?}",
                BACKGROUND_OUTPUT_BYTES.start(),
                BACKGROUND_OUTPUT_BYTES.end()
            )
        })?;
    }
    let client = &mut config.client;
    for (key, slot) in [
        ("max_cost_per_turn", &mut client.limits.turn),
        ("max_cost_per_conversation", &mut client.limits.conversation),
        ("max_cost_per_day", &mut client.limits.day),
    ] {
        if let Some(value) = table.get(key) {
            *slot = limit(key, value)?;
        }
    }
    Ok(config)
}

#[cfg(test)]
mod tests {
    #![allow(clippy::unwrap_used)]
    use super::*;

    #[test]
    fn an_empty_or_missing_configuration_is_every_default() {
        assert_eq!(parse("").unwrap(), Config::default());
        assert_eq!(Config::default().mode, Mode::Auto);
        assert!(!Config::default().unconfined_without_jail);
        let client = Config::default().client;
        assert_eq!(client.base_url, "https://openrouter.ai/api/v1");
        assert_eq!(client.model, "~deepseek/deepseek-flash-latest");
        assert_eq!(
            client.compact_model.as_deref(),
            Some("~anthropic/claude-haiku-latest")
        );
        assert_eq!(client.reasoning_effort, "medium");
        assert_eq!(client.routing, "balanced");
        assert!(!client.allow_data_collection);
        assert_eq!(
            client.limits,
            Limits {
                turn: Some(5 * cost::ONE),
                conversation: Some(10 * cost::ONE),
                day: Some(25 * cost::ONE)
            }
        );
        assert_eq!(load(None).unwrap(), Config::default());
        assert_eq!(
            load(Some(Path::new("/nonexistent/td-agent/config"))).unwrap(),
            Config::default()
        );
    }

    #[test]
    fn the_mode_is_read_and_checked() {
        assert_eq!(parse("mode = \"ask\"").unwrap().mode, Mode::Ask);
        assert_eq!(parse("mode = \"auto\"").unwrap().mode, Mode::Auto);
        assert!(
            parse("unconfined_without_jail = true")
                .unwrap()
                .unconfined_without_jail
        );
        assert!(parse("unconfined_without_jail = \"yes\"")
            .unwrap_err()
            .contains("must be a boolean"));
        let e = parse("mode = \"yolo\"").unwrap_err();
        assert!(e.contains("`mode`"), "{e}");
        assert!(parse("mode = 1").unwrap_err().contains("mode"));
    }

    /// A retired key loads with a note, whatever its value, and sets
    /// nothing.
    #[test]
    fn a_retired_key_is_noted_and_not_read() {
        let config = parse("orchestrator_model = \"c/d\"\nmodel = \"a/b\"\n").unwrap();
        assert_eq!(config.client.model, "a/b");
        assert_eq!(config.notes.len(), 1);
        assert!(config
            .notes
            .first()
            .unwrap()
            .starts_with("`orchestrator_model` is accepted and read no more"));
        assert_eq!(parse("orchestrator_model = 1\n").unwrap().notes.len(), 1);
    }

    #[test]
    fn unknown_keys_and_limits_are_refused_by_name() {
        let e = parse("modle = \"auto\"").unwrap_err();
        assert!(e.starts_with("unknown key `modle`"), "{e}");
        let e = parse("limits = 1").unwrap_err();
        assert!(e.contains("`limits`") && e.contains("§8"), "{e}");
        let e = parse("[limits]\nmemory = 1").unwrap_err();
        assert!(e.contains("`limits`"), "{e}");
    }

    #[test]
    fn workspaces_and_shared_directories_are_configured() {
        let home = Path::new("/home/u");
        let config = parse("").unwrap();
        assert_eq!(config.workspace_root(home), Path::new("/home/u/td-agent"));
        assert!(config.shared(home).is_empty());
        let config =
            parse("workspace_root = \"/srv/ws\"\n[[shared]]\npath = \"~\"\nwrite = true\n")
                .unwrap();
        assert_eq!(config.workspace_root(home), Path::new("/srv/ws"));
        assert_eq!(
            config.shared(home),
            [Shared {
                path: "/home/u".into(),
                write: true
            }]
        );
        assert!(parse("shared = []").unwrap().shared(home).is_empty());
        for bad in [
            "workspace_root = \"rel\"",
            "workspace_root = 3",
            "shared = 3",
            "[shared]\npath = \"/a\"",
            "[[shared]]\nwrite = true",
            "[[shared]]\npath = \"rel\"",
            "[[shared]]\npath = \"/a\"\nwrite = \"yes\"",
            "[[shared]]\npath = \"/a\"\nmode = \"ro\"",
        ] {
            assert!(parse(bad).is_err(), "{bad}");
        }
        let client = Client {
            shared: vec![Shared {
                path: "/d".into(),
                write: true,
            }],
            ..Client::default()
        };
        assert_eq!(Client::from_json(&client.to_json()).unwrap(), client);
    }

    #[test]
    fn remotes_are_read_as_admissions() {
        let config = parse("remotes = [\"github.com/timmydo\", \"git@example.org:a/b\"]").unwrap();
        let remote = |text| crate::git::Remote::parse(text).unwrap();
        assert_eq!(config.remotes.len(), 2);
        assert!(config
            .remotes
            .first()
            .unwrap()
            .admits(&remote("https://github.com/timmydo/td")));
        assert!(config
            .remotes
            .get(1)
            .unwrap()
            .admits(&remote("git@example.org:a/b.git")));
        for (text, why) in [
            ("remotes = \"github.com\"", "a list"),
            ("remotes = [1]", "a list"),
            ("remotes = [\"http://github.com/a\"]", "`remotes`"),
        ] {
            let e = parse(text).unwrap_err();
            assert!(e.contains(why), "{text}: {e}");
        }
        assert!(parse("").unwrap().remotes.is_empty());
    }

    #[test]
    fn every_listed_key_is_accepted_and_the_unread_ones_said() {
        // DESIGN.md §15's example, whole.
        let example = "model = \"~deepseek/deepseek-flash-latest\"\nmode = \"auto\"\n\
                       max_cost_per_day = 25\n\n[[shared]]\npath = \"~/Downloads\"\n\n\
                       [[shared]]\npath = \"~/src/reference\"\nwrite = false\n\n\
                       [[template]]\nname = \"td\"\n\n[[template.repos]]\n\
                       remote = \"https://github.com/timmydo/td\"\nbase = \"main\"\n\
                       branch = \"agent\"\nsparse = [\"td-agent\", \"td-ui\"]\n";
        let config = parse(example).unwrap();
        assert_eq!(config.mode, Mode::Auto);
        assert!(config.notes.is_empty(), "{:?}", config.notes);
        assert_eq!(
            config.templates,
            [Template {
                mcp: Vec::new(),
                system: false,
                network: None,
                name: "td".into(),
                repos: vec![Repo {
                    remote: "https://github.com/timmydo/td".into(),
                    base: "main".into(),
                    branch: "agent".into(),
                    sparse: Some(vec!["td-agent".into(), "td-ui".into()]),
                }],
                shared: None,
                runtime: None,
                sandbox: None,
            }]
        );
        assert_eq!(
            config.shared(Path::new("/home/u")),
            [
                Shared {
                    path: "/home/u/Downloads".into(),
                    write: false
                },
                Shared {
                    path: "/home/u/src/reference".into(),
                    write: false
                }
            ]
        );
        assert_eq!(config.client.model, "~deepseek/deepseek-flash-latest");
        assert_eq!(config.client.limits.day, Some(25 * cost::ONE));
        for (key, use_) in KEYS {
            // A table is no key's value: each read key refuses it.
            let config = parse(&format!("[{key}]\nx = 1")).map(|c| c.notes);
            match use_ {
                Use::Read => assert!(config.is_err(), "{key} is checked"),
                Use::Later => assert_eq!(
                    config.unwrap(),
                    [format!("`{key}` is accepted and not read yet")]
                ),
            }
        }
    }

    /// The classifier's keys (DESIGN.md §11): two models, a threshold
    /// in thousandths from 0.5 to 1 and unset by default, and whether Jev
    /// is required, `true` by default; each crosses to a conversation.
    #[test]
    fn the_classifiers_keys_are_read_and_checked() {
        let client = Config::default().client;
        assert_eq!(client.classifier_fast_model, "typesafe/jev-1.13");
        assert_eq!(client.classifier_model, "openai/gpt-oss-safeguard-20b");
        assert_eq!(client.jev_threshold, 775);
        assert!(client.jev_required);
        let config = parse(
            "classifier_fast_model = \"~typesafe/jev-latest\"\nclassifier_model = \"m/safe\"\n\
             jev_threshold = 0.925\njev_required = false\n",
        )
        .unwrap();
        assert!(config.notes.is_empty(), "{:?}", config.notes);
        let client = config.client;
        assert_eq!(client.classifier_fast_model, "~typesafe/jev-latest");
        assert_eq!(client.classifier_model, "m/safe");
        assert_eq!(client.jev_threshold, 925);
        assert!(!client.jev_required);
        assert_eq!(Client::from_json(&client.to_json()).unwrap(), client);
        for (text, thousandths) in [("0.5", 500), ("1", 1000), ("1.0", 1000), ("0.999", 999)] {
            assert_eq!(
                parse(&format!("jev_threshold = {text}"))
                    .unwrap()
                    .client
                    .jev_threshold,
                thousandths,
                "{text}"
            );
        }
        for text in [
            "0.4999", "0.49", "1.001", "2", "0", "0.9255", "\"0.9\"", "true",
        ] {
            let refused = parse(&format!("jev_threshold = {text}")).unwrap_err();
            assert!(
                refused.contains("`jev_threshold` is a probability"),
                "{text}: {refused}"
            );
        }
        assert!(parse("jev_required = \"no\"")
            .unwrap_err()
            .contains("`jev_required` is `true` or `false`"));
        assert!(parse("classifier_model = \"\"").is_err());
        let mut value = client.to_json();
        value.insert("jev_threshold", 400u64);
        assert!(Client::from_json(&value).is_err());
        value.insert("jev_threshold", Json::Null);
        assert_eq!(
            Client::from_json(&value).unwrap_err(),
            "jev_threshold is not a whole number"
        );
    }

    #[test]
    fn an_explore_sub_agent_has_its_own_model_and_routing() {
        let default = Config::default().client;
        assert_eq!(
            (default.explore_model, default.explore_routing),
            (None, None)
        );
        let client = parse("explore_model = \"a/cheap\"\nexplore_routing = \"cheapest\"\n")
            .unwrap()
            .client;
        assert_eq!(client.explore_model.as_deref(), Some("a/cheap"));
        assert_eq!(client.explore_routing.as_deref(), Some("cheapest"));
        assert_eq!(Client::from_json(&client.to_json()).unwrap(), client);
        assert!(client.wanted().contains(&"a/cheap".to_string()));
        let refused = parse("explore_routing = \"quickest\"").unwrap_err();
        assert!(refused.contains("`explore_routing` is one of"), "{refused}");
        assert!(parse("explore_model = \"a b\"").is_err());
    }

    #[test]
    fn a_review_has_its_own_model_and_cap() {
        let default = Config::default().client;
        assert_eq!(default.review_model, None);
        assert_eq!(default.review_max_cost, cost::ONE);
        let client = parse("review_model = \"a/reviewer\"\nreview_max_cost = 0.25\n")
            .unwrap()
            .client;
        assert_eq!(client.review_model.as_deref(), Some("a/reviewer"));
        assert_eq!(client.review_max_cost, cost::ONE / 4);
        assert_eq!(Client::from_json(&client.to_json()).unwrap(), client);
        assert_eq!(
            parse("review_max_cost = 2").unwrap().client.review_max_cost,
            2 * cost::ONE
        );
        for refused in [
            "review_max_cost = 0",
            "review_max_cost = \"none\"",
            "review_max_cost = -1",
            "review_model = \"a b\"",
        ] {
            assert!(parse(refused).is_err(), "{refused}");
        }
        // An older client's, without the keys, takes the defaults.
        let mut json = default.to_json();
        if let Json::Obj(members) = &mut json {
            members.retain(|(k, _)| k != "review_model" && k != "review_max_cost");
        }
        assert_eq!(Client::from_json(&json).unwrap(), default);
    }

    #[test]
    fn compaction_is_configured_by_its_share_of_the_context() {
        let client = Config::default().client;
        assert!(client.auto_compact);
        assert_eq!(client.compact_at, 80);
        let client = parse("auto_compact = false\ncompact_at = 0.65\n")
            .unwrap()
            .client;
        assert!(!client.auto_compact);
        assert_eq!(client.compact_at, 65);
        assert_eq!(Client::from_json(&client.to_json()).unwrap(), client);
        // A setup without them, from a window before them, has the
        // defaults.
        let mut older = client.to_json();
        older.remove("auto_compact");
        older.remove("compact_at");
        let older = Client::from_json(&older).unwrap();
        assert!(older.auto_compact);
        assert_eq!(older.compact_at, 80);
        let default = Config::default().client;
        assert_eq!(
            (default.compact_keep_tokens, default.compact_model),
            (20_000, Some(DEFAULT_COMPACT_MODEL.into()))
        );
        let client = parse("compact_keep_tokens = 8000\ncompact_model = \"a/cheap\"\n")
            .unwrap()
            .client;
        assert_eq!(client.compact_keep_tokens, 8000);
        assert_eq!(client.compact_model.as_deref(), Some("a/cheap"));
        assert_eq!(Client::from_json(&client.to_json()).unwrap(), client);
        assert!(client.wanted().contains(&"a/cheap".to_string()));
        // Resuming cold: defaults, a value, `none`, carried, and an older
        // client's absent keys defaulted.
        assert_eq!(
            (default.cache_ttl, default.cold_resume_tokens),
            (300, Some(32_000))
        );
        let client = parse("cache_ttl = 0\ncold_resume_tokens = 50000\n")
            .unwrap()
            .client;
        assert_eq!(
            (client.cache_ttl, client.cold_resume_tokens),
            (0, Some(50_000))
        );
        assert_eq!(Client::from_json(&client.to_json()).unwrap(), client);
        let never = parse("cold_resume_tokens = \"none\"\n").unwrap().client;
        assert_eq!(never.cold_resume_tokens, None);
        assert_eq!(Client::from_json(&never.to_json()).unwrap(), never);
        let mut older = never.to_json();
        older.remove("cache_ttl");
        older.remove("cold_resume_tokens");
        let older = Client::from_json(&older).unwrap();
        assert_eq!(
            (older.cache_ttl, older.cold_resume_tokens),
            (300, Some(32_000))
        );
        for (text, why) in [
            (
                "compact_keep_tokens = 999",
                "`compact_keep_tokens` is a whole number",
            ),
            (
                "compact_keep_tokens = \"9\"",
                "`compact_keep_tokens` is a whole number",
            ),
            ("compact_model = \"a b\"", "`compact_model` must be"),
            (
                "cache_ttl = 86401",
                "`cache_ttl` is a whole number of seconds",
            ),
            (
                "cache_ttl = \"300\"",
                "`cache_ttl` is a whole number of seconds",
            ),
            (
                "cold_resume_tokens = 999",
                "`cold_resume_tokens` is a whole number",
            ),
            (
                "cold_resume_tokens = \"never\"",
                "`cold_resume_tokens` is a whole number",
            ),
        ] {
            let refused = parse(text).unwrap_err();
            assert!(refused.contains(why), "{text}: {refused}");
        }
        for (text, percent) in [("1", 100), ("1.0", 100), ("0.1", 10), ("0.95", 95)] {
            assert_eq!(
                parse(&format!("compact_at = {text}"))
                    .unwrap()
                    .client
                    .compact_at,
                percent,
                "{text}"
            );
        }
        for text in ["0.05", "0.805", "1.01", "80", "0", "\"0.8\"", "true"] {
            let refused = parse(&format!("compact_at = {text}")).unwrap_err();
            assert!(
                refused.contains("`compact_at` is a share of the context"),
                "{text}: {refused}"
            );
        }
        assert!(parse("auto_compact = 1")
            .unwrap_err()
            .contains("`auto_compact` is `true` or `false`"));
    }

    #[test]
    fn desktop_realtime_uses_one_transcriber_and_a_paired_override() {
        assert!(parse("realtime_transcription_model='provider/test'").is_ok());
        assert!(parse(
            "realtime_transcription_model='m'\nrealtime_base_url='https://a.example/v1'"
        )
        .is_err());
        assert!(parse("realtime_transcription_model='m'\nspeech_transcription_model='m'").is_err());
        assert!(parse("realtime_transcription_model='m'\nrealtime_key_file='/demo'\nrealtime_base_url='https://a.example/v1'").is_ok());
    }
    #[test]
    fn desktop_speech_endpoints_require_their_own_key() {
        assert!(parse("speech_request_cost='0'").is_err());
        assert_eq!(
            parse("speech_request_cost='0.03'").unwrap().speech.charge,
            Some(30_000_000_000)
        );
        assert!(parse("speech_base_url='https://voice.example/v1'").is_err());
        assert!(parse("speech_key_file='/home/test/key'").is_err());
        assert!(parse(
            "speech_base_url='http://voice.example/v1'\nspeech_key_file='/home/test/key'"
        )
        .is_err());
        let c=parse("speech_base_url='https://voice.example/v1/'\nspeech_key_file='/home/test/key'\nspeech_voice='alloy'").unwrap();
        assert_eq!(c.speech.base.as_deref(), Some("https://voice.example/v1"));
    }
    #[test]
    fn desktop_limits_are_bounded() {
        assert_eq!(
            parse("").unwrap().desktop_limits,
            DesktopLimits {
                rounds: 48,
                seconds: 1200
            }
        );
        assert_eq!(
            parse("desktop_rounds=96\ndesktop_timeout=30")
                .unwrap()
                .desktop_limits,
            DesktopLimits {
                rounds: 96,
                seconds: 30
            }
        );
        for invalid in [
            "desktop_rounds=1",
            "desktop_rounds=97",
            "desktop_timeout=29",
            "desktop_timeout=3601",
            "desktop_timeout=true",
        ] {
            assert!(parse(invalid).is_err());
        }
    }
    #[test]
    fn the_fetch_interval_is_whole_seconds_within_its_bounds() {
        assert_eq!(
            Config::default().fetch_interval(),
            std::time::Duration::from_secs(600)
        );
        for (text, seconds) in [("60", 60), ("3600", 3600), ("86400", 86_400)] {
            let config = parse(&format!("fetch_interval = {text}")).unwrap();
            assert_eq!(
                config.fetch_interval(),
                std::time::Duration::from_secs(seconds)
            );
            assert!(config.notes.is_empty(), "{:?}", config.notes);
        }
        for text in ["59", "86401", "-1", "600.5", "\"10m\""] {
            let refused = parse(&format!("fetch_interval = {text}")).unwrap_err();
            assert!(refused.contains("whole number of seconds"), "{refused}");
        }
    }

    #[test]
    fn background_output_bytes_are_bounded_and_cross_whole() {
        assert_eq!(Config::default().client.background_output_bytes, 16 << 20);
        for (text, bytes) in [("65536", 65_536), ("1073741824", 1 << 30)] {
            let config = parse(&format!("background_output_bytes = {text}")).unwrap();
            assert_eq!(config.client.background_output_bytes, bytes);
            assert!(config.notes.is_empty(), "{:?}", config.notes);
            let client = &config.client;
            assert_eq!(&Client::from_json(&client.to_json()).unwrap(), client);
        }
        for text in ["65535", "1073741825", "-1", "\"16M\""] {
            let refused = parse(&format!("background_output_bytes = {text}")).unwrap_err();
            assert!(refused.contains("`background_output_bytes`"), "{refused}");
        }
    }

    /// A template made in the window keeps the network it names, none
    /// writing no key, and a network that is none of the three is
    /// refused.
    #[test]
    fn a_template_made_in_the_window_keeps_its_network() {
        let repo = checked_repo("/srv/td", "main", "agent", None).unwrap();
        let templates: Vec<Template> = [
            None,
            Some(Network::Off),
            Some(Network::Allowlist),
            Some(Network::Open),
        ]
        .into_iter()
        .enumerate()
        .map(|(n, network)| Template {
            mcp: Vec::new(),
            system: false,
            network,
            name: format!("t{n}"),
            repos: vec![repo.clone()],
            shared: None,
            runtime: None,
            sandbox: None,
        })
        .collect();
        let written = templates_json(&templates);
        assert_eq!(templates_from_json(&written).unwrap(), templates);
        // None names no policy: the key is left out.
        assert!(
            !written.to_string().contains(r#""name":"t0","network""#),
            "{written}"
        );
        assert!(
            written.to_string().contains(r#""network":"open""#),
            "{written}"
        );
        let wrong = td_json::parse(
            &written
                .to_string()
                .replace(r#""network":"open""#, r#""network":"anywhere""#),
        )
        .unwrap();
        assert!(templates_from_json(&wrong)
            .unwrap_err()
            .contains("off, allowlist or open"));
    }

    /// A template's system view: `system = true` in the configuration,
    /// `"system": true` in the templates file, written only when on, and
    /// carried to conversations, where only a workspace made from a
    /// template still listed with it on has it.
    #[test]
    fn a_templates_system_view_is_configured_kept_and_carried() {
        let config = parse("[[template]]\nname = \"sys\"\nsystem = true\n").unwrap();
        assert!(config.templates.first().unwrap().system);
        assert!(
            !parse("[[template]]\nname = \"plain\"\n")
                .unwrap()
                .templates
                .first()
                .unwrap()
                .system
        );
        let e = parse("[[template]]\nname = \"x\"\nsystem = \"yes\"\n").unwrap_err();
        assert!(e.contains("true or false"), "{e}");
        let on = Template {
            mcp: Vec::new(),
            system: true,
            network: None,
            name: "sys".into(),
            repos: Vec::new(),
            shared: None,
            runtime: None,
            sandbox: None,
        };
        let off = Template {
            system: false,
            name: "plain".into(),
            ..on.clone()
        };
        let written = templates_json(&[on.clone(), off.clone()]);
        assert_eq!(
            templates_from_json(&written).unwrap(),
            [on.clone(), off.clone()]
        );
        assert_eq!(
            written.to_string().matches("\"system\"").count(),
            1,
            "{written}"
        );
        let wrong = td_json::parse(
            &written
                .to_string()
                .replace(r#""system":true"#, r#""system":false"#),
        )
        .unwrap();
        assert!(templates_from_json(&wrong)
            .unwrap_err()
            .contains("only as true"));
        let client = Client {
            template_shared: vec![
                TemplateShared {
                    mcp: Vec::new(),
                    name: "sys".into(),
                    shared: None,
                    network: None,
                    system: true,
                    runtime: None,
                    sandbox: None,
                },
                TemplateShared {
                    mcp: Vec::new(),
                    name: "plain".into(),
                    shared: None,
                    network: None,
                    system: false,
                    runtime: None,
                    sandbox: None,
                },
            ],
            ..Client::default()
        };
        let back = Client::from_json(&client.to_json()).unwrap();
        assert_eq!(back.template_shared, client.template_shared);
        assert!(back.system_for(&Workspace::Template("sys".into())));
        assert!(!back.system_for(&Workspace::Template("plain".into())));
        assert!(!back.system_for(&Workspace::Template("gone".into())));
        assert!(!back.system_for(&Workspace::Scratch));
    }

    /// A template's MCP servers: read from `[[template.mcp]]` with their
    /// timeout's default, each checked whole (§15) and refused with why;
    /// carried to conversations and back, a setup from before them
    /// naming none; only a workspace whose template is still listed has
    /// them; and a template made in the window can name none.
    #[test]
    fn a_templates_mcp_servers_are_checked_and_carried() {
        let config = parse(
            "[[template]]\nname = \"t\"\n[[template.mcp]]\nname = \"gh\"\ncommand = [\"/usr/bin/gh-mcp\", \"--stdio\"]\ntools = [\"list_issues\", \"get-issue\"]\n[[template.mcp]]\nname = \"files2\"\ncommand = [\"mcp-files\"]\ntimeout = 600\n",
        )
        .unwrap();
        let servers = &config.templates.first().unwrap().mcp;
        assert_eq!(
            servers,
            &[
                McpServer {
                    name: "gh".into(),
                    command: vec!["/usr/bin/gh-mcp".into(), "--stdio".into()],
                    tools: Some(vec!["list_issues".into(), "get-issue".into()]),
                    timeout: DEFAULT_MCP_TIMEOUT,
                },
                McpServer {
                    name: "files2".into(),
                    command: vec!["mcp-files".into()],
                    tools: None,
                    timeout: 600,
                },
            ]
        );
        let server = |body: &str| parse(&format!("[[template]]\nname = \"t\"\n{body}"));
        let one = |fields: &str| server(&format!("[[template.mcp]]\n{fields}\n"));
        let long_word = format!("command = [\"x\", \"{}\"]", "a".repeat(4097));
        let many_words = format!(
            "command = [{}]",
            vec!["\"x\""; MAX_MCP_COMMAND + 1].join(", ")
        );
        let many_tools = format!(
            "command = [\"x\"]\ntools = [{}]",
            (0..=crate::mcp::MAX_TOOLS)
                .map(|i| format!("\"t{i}\""))
                .collect::<Vec<_>>()
                .join(", ")
        );
        for (fields, why) in [
            ("name = \"GH\"\ncommand = [\"x\"]", "lowercase"),
            ("name = \"g_h\"\ncommand = [\"x\"]", "lowercase"),
            (
                "name = \"1gh\"\ncommand = [\"x\"]",
                "starting with a letter",
            ),
            ("name = \"abcdefghijklmnopq\"\ncommand = [\"x\"]", "1 to 16"),
            ("name = \"gh\"", "no `command`"),
            ("name = \"gh\"\ncommand = []", "1 to 64 strings"),
            ("name = \"gh\"\ncommand = [\"bin/gh\"]", "absolute path"),
            ("name = \"gh\"\ncommand = [\"\"]", "absolute path"),
            ("name = \"gh\"\ncommand = [\"x\", \"a\\u0007\"]", "control"),
            ("name = \"gh\"\ncommand = \"x\"", "list of strings"),
            (
                "name = \"gh\"\ncommand = [\"x\"]\ntools = []",
                "leave it out",
            ),
            (
                "name = \"gh\"\ncommand = [\"x\"]\ntools = [\"a.b\"]",
                "a tool's name",
            ),
            (
                "name = \"gh\"\ncommand = [\"x\"]\ntools = [\"a\", \"a\"]",
                "twice",
            ),
            (
                "name = \"gh\"\ncommand = [\"x\"]\ntimeout = 0",
                "from 1 to 600",
            ),
            (
                "name = \"gh\"\ncommand = [\"x\"]\ntimeout = 601",
                "from 1 to 600",
            ),
            (
                "name = \"gh\"\ncommand = [\"x\"]\ntimeout = \"60\"",
                "a whole number",
            ),
            (
                "name = \"gh\"\ncommand = [\"x\"]\ntimeout = -5",
                "from 1 to 600",
            ),
            ("name = \"gh\"\ncommand = [\"..\"]", "absolute path"),
            ("name = \"gh\"\ncommand = [\"x\"]\nenv = {}", "env"),
        ] {
            let e = one(fields).unwrap_err();
            assert!(e.contains(why), "{fields}: {e}");
        }
        for (fields, why) in [
            (&long_word, "at most 4096 bytes"),
            (&many_words, "1 to 64 strings"),
        ] {
            let e = one(&format!("name = \"gh\"\n{fields}")).unwrap_err();
            assert!(e.contains(why), "{e}");
        }
        // Four servers within every bound of their own, past what one
        // template may hold together.
        let heavy = (0..4)
            .map(|i| {
                format!(
                    "[[template.mcp]]\nname = \"s{i}\"\ncommand = [\"x\", \"{}\"]\n",
                    "a".repeat(MAX_MCP_BYTES / 4)
                )
            })
            .collect::<String>();
        assert!(server(&heavy).unwrap_err().contains("together"));
        let e = one(&format!("name = \"gh\"\n{many_tools}")).unwrap_err();
        assert!(e.contains("1 to 128 tools"), "{e}");
        let twice = "[[template.mcp]]\nname = \"gh\"\ncommand = [\"x\"]\n".repeat(2);
        assert!(server(&twice).unwrap_err().contains("two MCP servers"));
        let five = (0..5)
            .map(|i| format!("[[template.mcp]]\nname = \"s{i}\"\ncommand = [\"x\"]\n"))
            .collect::<String>();
        assert!(server(&five).unwrap_err().contains("at most 4"));
        // Carried to conversations, each checked again; a setup from
        // before servers names none.
        let client = Client {
            template_shared: vec![TemplateShared {
                name: "t".into(),
                shared: None,
                network: None,
                system: false,
                mcp: servers.clone(),
                runtime: None,
                sandbox: None,
            }],
            ..Client::default()
        };
        let json = client.to_json();
        let back = Client::from_json(&json).unwrap();
        assert_eq!(back.template_shared, client.template_shared);
        let at = Workspace::Template("t".into());
        assert_eq!(back.mcp_for(&at), servers.as_slice());
        assert!(back.mcp_for(&Workspace::Template("gone".into())).is_empty());
        let repositories = |template: &str| {
            Workspace::Repositories(crate::workspace::Repositories {
                template: template.into(),
                name: "w".into(),
                entries: Vec::new(),
            })
        };
        assert_eq!(back.mcp_for(&repositories("t")), servers.as_slice());
        assert!(back.mcp_for(&repositories("gone")).is_empty());
        assert!(back.mcp_for(&Workspace::Scratch).is_empty());
        let old = td_json::parse(&json.to_string().replace("\"mcp\":", "\"was\":")).unwrap();
        let old = Client::from_json(&old).unwrap();
        assert!(old.mcp_for(&at).is_empty());
        // A setup that leaves `tools` out offers every tool, as `null`.
        let bare = td_json::parse(&json.to_string().replace("\"tools\":null,", "")).unwrap();
        assert_eq!(
            Client::from_json(&bare).unwrap().template_shared,
            client.template_shared
        );
        let wrong = td_json::parse(&json.to_string().replace("\"gh\"", "\"G H\"")).unwrap();
        assert!(Client::from_json(&wrong).unwrap_err().contains("lowercase"));
        // A template made in the window names none, and its file cannot.
        let written = templates_json(&[Template {
            name: "w".into(),
            repos: Vec::new(),
            shared: None,
            network: None,
            system: false,
            mcp: Vec::new(),
            runtime: None,
            sandbox: None,
        }]);
        assert!(!written.to_string().contains("mcp"));
        let with = td_json::parse(
            &written
                .to_string()
                .replace("\"name\":\"w\"", "\"name\":\"w\",\"mcp\":[]"),
        )
        .unwrap();
        assert!(templates_from_json(&with).is_err());
    }

    /// A template's runtime (DESIGN.md §8, Runtime; §15): absent is none;
    /// a td name is kept whether or not this system declares it, one it
    /// does not declare said in a note, so a retired runtime leaves the
    /// file readable; anything else refuses the file. It is carried to
    /// conversations, a workspace without a template has none, and a
    /// template made in the window cannot name one.
    #[test]
    fn a_templates_runtime_is_a_td_name_kept_and_carried() {
        let config = parse("[[template]]\nname = \"t\"\n").unwrap();
        assert_eq!(config.templates.first().unwrap().runtime, None);
        let config =
            parse("[[template]]\nname = \"t\"\nruntime = \"freedesktop-sdk-25-08\"\n").unwrap();
        assert_eq!(
            config.templates.first().unwrap().runtime.as_deref(),
            Some("freedesktop-sdk-25-08")
        );
        assert!(config.notes.is_empty(), "{:?}", config.notes);
        let retired =
            parse("[[template]]\nname = \"t\"\nruntime = \"freedesktop-platform-24-08\"\n")
                .unwrap();
        assert_eq!(
            retired.templates.first().unwrap().runtime.as_deref(),
            Some("freedesktop-platform-24-08")
        );
        assert_eq!(retired.notes.len(), 1);
        assert!(
            retired
                .notes
                .iter()
                .all(|note| note.contains("freedesktop-platform-24-08")
                    && note.contains("no runtime this system declares")),
            "{:?}",
            retired.notes
        );
        for bad in [
            "\"org.freedesktop.Sdk\"",
            "\"Freedesktop\"",
            "\"\"",
            "\"../x\"",
            "\"a b\"",
            "true",
            &format!("\"{}\"", "a".repeat(65)),
        ] {
            let e = parse(&format!("[[template]]\nname = \"t\"\nruntime = {bad}\n")).unwrap_err();
            assert!(e.contains("template \"t\""), "{bad}: {e}");
        }
        let client = Client {
            template_shared: vec![TemplateShared {
                name: "t".into(),
                shared: None,
                network: None,
                system: false,
                mcp: Vec::new(),
                runtime: Some("freedesktop-sdk-25-08".into()),
                sandbox: None,
            }],
            ..Client::default()
        };
        let json = client.to_json();
        let back = Client::from_json(&json).unwrap();
        assert_eq!(back.template_shared, client.template_shared);
        let repositories = |template: &str| {
            Workspace::Repositories(crate::workspace::Repositories {
                template: template.into(),
                name: "w".into(),
                entries: Vec::new(),
            })
        };
        for (workspace, runtime) in [
            (
                Workspace::Template("t".into()),
                Some("freedesktop-sdk-25-08"),
            ),
            (repositories("t"), Some("freedesktop-sdk-25-08")),
            (Workspace::Template("gone".into()), None),
            (repositories("gone"), None),
            (Workspace::Scratch, None),
            (Workspace::Directory("/d".into()), None),
        ] {
            assert_eq!(back.runtime_for(&workspace), runtime, "{workspace:?}");
        }
        // A setup from before runtimes names none; one naming no td name
        // is refused.
        let old = td_json::parse(&json.to_string().replace("\"runtime\":", "\"was\":")).unwrap();
        let old = Client::from_json(&old).unwrap();
        assert_eq!(old.runtime_for(&Workspace::Template("t".into())), None);
        let wrong =
            td_json::parse(&json.to_string().replace("freedesktop-sdk-25-08", "A\\nB")).unwrap();
        assert!(Client::from_json(&wrong).is_err());
        // On a development host, with no product configuration, a
        // declared runtime is said too; an undeclared one was already.
        let host = td_fs::TempDir::new("td-agent-runtime-host").unwrap();
        let td_config = host.path().join("td-app.conf");
        let declared = parse("[[template]]\nname = \"t\"\nruntime = \"freedesktop-sdk-25-08\"\n")
            .unwrap()
            .templates;
        let both = [declared.as_slice(), &retired.templates].concat();
        let notes = runtimes_off_td(&both, &td_config);
        assert_eq!(notes.len(), 1, "{notes:?}");
        assert!(notes
            .iter()
            .all(|note| note.contains("freedesktop-sdk-25-08")
                && note.contains("no td product configuration")));
        std::fs::write(&td_config, "format=1\n").unwrap();
        assert!(runtimes_off_td(&both, &td_config).is_empty());
        // A template made in the window cannot name one.
        let written = templates_json(&[Template {
            name: "w".into(),
            repos: Vec::new(),
            shared: None,
            network: None,
            system: false,
            mcp: Vec::new(),
            runtime: None,
            sandbox: None,
        }]);
        let with = td_json::parse(&written.to_string().replace(
            "\"name\":\"w\"",
            "\"name\":\"w\",\"runtime\":\"freedesktop-sdk-25-08\"",
        ))
        .unwrap();
        assert!(templates_from_json(&with).is_err());
    }

    #[test]
    fn sandbox_templates_persist_and_do_not_inherit_agent_grants() {
        let configured = parse("[[template]]\nname = \"tools\"\nsandbox = \"default\"\n").unwrap();
        let template = configured.templates.first().unwrap();
        assert_eq!(template.sandbox.as_deref(), Some("default"));
        let stored = templates_json(std::slice::from_ref(template));
        assert_eq!(
            templates_from_json(&stored).unwrap(),
            std::slice::from_ref(template)
        );
        for limit in 0..=1 {
            let item = stored.as_arr().unwrap().first().unwrap();
            let selected = template_from_json_in(&td_alloc::Alloc::new(limit), item);
            if limit == 0 {
                assert_eq!(selected.unwrap_err(), "");
            } else {
                assert_eq!(selected.unwrap(), *template);
            }
            assert!(template.check_sandbox().is_ok());
            let mut invalid = item.clone();
            invalid.insert("sandbox", true);
            let bad = template_from_json_in(&td_alloc::Alloc::new(limit), &invalid).unwrap_err();
            assert_eq!(bad, if limit == 0 { "" } else { "sandbox is a name" });
        }
        let mut client = Client::default();
        client.shared.push(Shared {
            path: "/human/extra".into(),
            write: true,
        });
        client.template_shared.push(TemplateShared {
            name: "tools".into(),
            shared: None,
            network: None,
            system: false,
            mcp: Vec::new(),
            runtime: None,
            sandbox: Some("default".into()),
        });
        let client = Client::from_json(&client.to_json()).unwrap();
        let workspace = Workspace::Template("tools".into());
        assert_eq!(client.sandbox_for(&workspace), Some("default"));
        assert!(client.shared_for(&workspace).is_empty());
        for extra in [
            "sandbox = \"../default\"",
            "sandbox = \"default\"\nshared = []",
            "sandbox = \"default\"\nruntime = \"freedesktop-platform-25-08\"",
            "sandbox = \"default\"\nrepos = [{remote = \"https://example.org/repo\", base = \"main\", branch = \"work\"}]",
        ] {
            assert!(parse(&format!("[[template]]\nname = \"tools\"\n{extra}\n")).is_err(), "{extra}");
        }
    }

    /// The dialog's shared folders: paths parted by spaces, read-only
    /// unless one ends `:rw`, each absolute or under `~`, none named twice
    /// and at most `MAX_TEMPLATE_SHARED`; an empty field is none, so the
    /// top-level list; and the text reads back as it was given.
    #[test]
    fn a_templates_shared_folders_are_parsed_from_the_dialog() {
        assert_eq!(shared_field("  ").unwrap(), None);
        let shared = shared_field("~/notes  /srv/out:rw").unwrap().unwrap();
        assert_eq!(
            shared,
            [
                Shared {
                    path: "~/notes".into(),
                    write: false
                },
                Shared {
                    path: "/srv/out".into(),
                    write: true
                }
            ]
        );
        assert_eq!(shared_text(Some(&shared)), "~/notes /srv/out:rw");
        assert_eq!(shared_text(None), "");
        for (text, why) in [
            ("notes", "absolute path"),
            ("~/a ~/a:rw", "named twice"),
            ("~/a\u{1b}b", "control character"),
            (":rw", "absolute path"),
        ] {
            let e = shared_field(text).unwrap_err();
            assert!(e.contains(why), "{text}: {e}");
        }
        let many = vec!["/x"; MAX_TEMPLATE_SHARED + 1]
            .iter()
            .enumerate()
            .map(|(n, p)| format!("{p}{n}"))
            .collect::<Vec<_>>()
            .join(" ");
        assert!(shared_field(&many).unwrap_err().contains("at most"));
    }

    /// A template made in the window may name no repository, making a
    /// scratch workspace, and may name its own shared folders, which its
    /// file keeps; folders the dialog would not take back as written are
    /// refused, as is a list past its bound.
    #[test]
    fn a_scratch_template_made_in_the_window_keeps_its_shared_folders() {
        let templates = vec![
            Template {
                mcp: Vec::new(),
                system: false,
                network: Some(Network::Off),
                name: "system".into(),
                repos: Vec::new(),
                shared: Some(vec![Shared {
                    path: "~/notes".into(),
                    write: true,
                }]),
                runtime: None,
                sandbox: None,
            },
            Template {
                mcp: Vec::new(),
                system: false,
                network: None,
                name: "plain".into(),
                repos: Vec::new(),
                shared: None,
                runtime: None,
                sandbox: None,
            },
        ];
        let written = templates_json(&templates);
        assert_eq!(templates_from_json(&written).unwrap(), templates);
        assert!(
            !written.to_string().contains(r#""name":"plain","shared""#),
            "{written}"
        );
        for (from, to, why) in [
            (r#""~/notes""#, r#""notes""#, "absolute path"),
            (r#""~/notes""#, r#""~/my notes""#, "dialog would not take"),
            (
                r#""write":true"#,
                r#""write":1"#,
                "whether it may be written",
            ),
            (
                r#""write":true"#,
                r#""write":true,"x":1"#,
                "whether it may be written",
            ),
        ] {
            let wrong = td_json::parse(&written.to_string().replacen(from, to, 1)).unwrap();
            let e = templates_from_json(&wrong).unwrap_err();
            assert!(e.contains(why), "{to}: {e}");
        }
        let many = Template {
            system: false,
            shared: Some(
                (0..=MAX_TEMPLATE_SHARED)
                    .map(|n| Shared {
                        path: format!("/x{n}").into(),
                        write: false,
                    })
                    .collect(),
            ),
            ..templates.first().unwrap().clone()
        };
        let e = templates_from_json(&templates_json(&[many])).unwrap_err();
        assert!(e.contains("more than 16"), "{e}");
    }

    /// A template made in the window is checked as preparing it would
    /// check it, its remote recorded as td-agent records one, and reads
    /// back from its file as written; a file td-agent would not have
    /// written is refused whole.
    #[test]
    fn templates_made_in_the_window_are_checked_and_read_back() {
        let repo = checked_repo("git@Example.org:/a/td.git", "main", "agent", None).unwrap();
        assert_eq!(repo.remote, "ssh://git@example.org/a/td.git");
        let local = checked_repo(
            "/srv/git/td",
            "main",
            "agent",
            Some(vec!["td-agent".into()]),
        )
        .unwrap();
        assert_eq!(local.remote, "file:///srv/git/td");
        for (remote, base, branch, sparse, why) in [
            ("http://h/a", "main", "a", None, "no other transport"),
            ("/srv/td", "-main", "a", None, "the base"),
            ("/srv/td", "main", "refs/heads/a", None, "the branch"),
            (
                "/srv/td",
                "main",
                "a",
                Some(vec!["../x".to_string()]),
                "sparse",
            ),
            (
                "/srv/td",
                "main",
                "a",
                Some(vec!["/x".to_string()]),
                "sparse",
            ),
            // What the checkout's cone refuses, which `sparse_path` takes.
            (
                "/srv/td",
                "main",
                "a",
                Some(vec!["./x".to_string()]),
                "checks out",
            ),
            (
                "/srv/td",
                "main",
                "a",
                Some(vec!["x*".to_string()]),
                "checks out",
            ),
            (
                "/srv/td",
                "main",
                "a",
                Some(vec!["a//b".to_string()]),
                "checks out",
            ),
            (
                "/srv/td",
                "main",
                "a",
                Some(vec!["x".to_string(); MAX_SPARSE + 1]),
                "sparse paths",
            ),
        ] {
            let e = checked_repo(remote, base, branch, sparse).unwrap_err();
            assert!(e.contains(why), "{remote} {base} {branch}: {e}");
        }
        let templates = vec![
            Template {
                mcp: Vec::new(),
                system: false,
                network: None,
                name: "td".into(),
                repos: vec![repo.clone(), local.clone()],
                shared: None,
                runtime: None,
                sandbox: None,
            },
            Template {
                mcp: Vec::new(),
                system: false,
                network: None,
                name: "notes".into(),
                repos: vec![local],
                shared: None,
                runtime: None,
                sandbox: None,
            },
        ];
        let value = templates_json(&templates);
        assert_eq!(templates_from_json(&value).unwrap(), templates);
        let one = |name: &str, remote: &str| {
            Json::Arr(vec![Json::Obj(vec![
                ("name".into(), Json::Str(name.into())),
                (
                    "repos".into(),
                    Json::Arr(vec![Json::Obj(vec![
                        ("remote".into(), Json::Str(remote.into())),
                        ("base".into(), Json::Str("main".into())),
                        ("branch".into(), Json::Str("a".into())),
                    ])]),
                ),
            ])])
        };
        templates_from_json(&one("td", "file:///srv/td")).unwrap();
        for (value, why) in [
            (one("td", "/srv/td"), "as td-agent records"),
            (one("Empty", "file:///srv/td"), "no template may be named"),
            (one(" td", "file:///srv/td"), "visible text"),
            (Json::Str("x".into()), "not a list"),
        ] {
            let e = templates_from_json(&value).unwrap_err();
            assert!(e.contains(why), "{why}: {e}");
        }
        let mut twice = templates_json(templates.get(..1).unwrap());
        if let (Json::Arr(items), Json::Arr(more)) = (
            &mut twice,
            templates_json(&[Template {
                system: false,
                network: None,
                name: "TD".into(),
                ..templates.get(1).unwrap().clone()
            }]),
        ) {
            items.extend(more);
        }
        assert!(templates_from_json(&twice)
            .unwrap_err()
            .contains("two templates"));
        let many = Json::Arr(
            (0..=MAX_TEMPLATES)
                .map(|n| match one(&format!("t{n}"), "file:///srv/td") {
                    Json::Arr(mut items) => items.remove(0),
                    other => other,
                })
                .collect(),
        );
        assert!(templates_from_json(&many)
            .unwrap_err()
            .contains("more than"));
        // Only the keys td-agent writes.
        let mut extra = one("td", "file:///srv/td");
        if let Json::Arr(items) = &mut extra {
            if let Some(Json::Obj(fields)) = items.first_mut() {
                fields.push(("since".into(), Json::Arr(Vec::new())));
            }
        }
        assert!(templates_from_json(&extra)
            .unwrap_err()
            .contains("not a list"));
        let mut extra = one("td", "file:///srv/td");
        if let Json::Arr(items) = &mut extra {
            if let Some(Json::Obj(fields)) = items.first_mut() {
                if let Some((_, Json::Arr(repos))) = fields.get_mut(1) {
                    if let Some(Json::Obj(repo)) = repos.first_mut() {
                        repo.push(("network".into(), Json::Null));
                    }
                }
            }
        }
        assert!(templates_from_json(&extra)
            .unwrap_err()
            .contains("not a list"));
        // Planned as a workspace: one branch of a remote named twice, and
        // a record past its bound, refused; no sparse path reads back.
        let twice = Template {
            mcp: Vec::new(),
            system: false,
            network: None,
            name: "td".into(),
            repos: vec![repo.clone(), repo.clone()],
            shared: None,
            runtime: None,
            sandbox: None,
        };
        assert!(templates_from_json(&templates_json(&[twice]))
            .unwrap_err()
            .contains("twice"));
        let long = checked_repo(
            "/srv/td",
            "main",
            "a",
            Some(
                (0..MAX_SPARSE)
                    .map(|n| format!("{n}{}", "x".repeat(300)))
                    .collect(),
            ),
        )
        .unwrap();
        let long = Template {
            mcp: Vec::new(),
            system: false,
            network: None,
            name: "td".into(),
            repos: vec![long],
            shared: None,
            runtime: None,
            sandbox: None,
        };
        assert!(templates_from_json(&templates_json(&[long]))
            .unwrap_err()
            .contains("fewer sparse paths"));
        let none = vec![Template {
            mcp: Vec::new(),
            system: false,
            network: None,
            name: "td".into(),
            repos: vec![checked_repo("/srv/td", "main", "a", Some(Vec::new())).unwrap()],
            shared: None,
            runtime: None,
            sandbox: None,
        }];
        assert_eq!(templates_from_json(&templates_json(&none)).unwrap(), none);
    }

    /// `protected_branches` names branches a push could, each once, and
    /// crosses whole; `main` and `master` when left out.
    #[test]
    fn protected_branches_are_branches_and_cross_whole() {
        assert_eq!(
            Config::default().client.protected_branches,
            ["main", "master"]
        );
        let config = parse("protected_branches = [\"release\", \"main\", \"release\"]").unwrap();
        assert_eq!(config.client.protected_branches, ["release", "main"]);
        assert!(config.notes.is_empty(), "{:?}", config.notes);
        let client = &config.client;
        assert_eq!(&Client::from_json(&client.to_json()).unwrap(), client);
        assert!(parse("protected_branches = []")
            .unwrap()
            .client
            .protected_branches
            .is_empty());
        for text in ["\"main\"", "[1]", "[\"-x\"]", "[\"refs/heads/main\"]"] {
            let refused = parse(&format!("protected_branches = {text}")).unwrap_err();
            assert!(refused.contains("`protected_branches`"), "{refused}");
        }
        let many: Vec<String> = (0..=MAX_PROTECTED).map(|n| format!("\"b{n}\"")).collect();
        assert!(parse(&format!("protected_branches = [{}]", many.join(", "))).is_err());
        let mut value = Client::default().to_json();
        if let Json::Obj(pairs) = &mut value {
            for (name, branches) in pairs.iter_mut() {
                if name == "protected_branches" {
                    *branches = Json::Arr(vec![Json::Str("-x".into())]);
                }
            }
        }
        assert!(Client::from_json(&value).is_err());
        let mut older = config.client.to_json();
        older.remove("protected_branches");
        assert_eq!(
            Client::from_json(&older).unwrap().protected_branches,
            ["main", "master"]
        );
    }

    #[test]
    fn max_background_is_a_count_within_its_bounds_and_crosses_whole() {
        assert_eq!(Config::default().client.max_background, 4);
        for (text, most) in [("1", 1), ("16", 16)] {
            let config = parse(&format!("max_background = {text}")).unwrap();
            assert_eq!(config.client.max_background, most);
            assert!(config.notes.is_empty(), "{:?}", config.notes);
            let client = &config.client;
            assert_eq!(&Client::from_json(&client.to_json()).unwrap(), client);
        }
        for text in ["0", "17", "-1", "2.5", "\"4\""] {
            let refused = parse(&format!("max_background = {text}")).unwrap_err();
            assert!(refused.contains("`max_background`"), "{refused}");
        }
        let mut value = Client::default().to_json();
        if let Json::Obj(pairs) = &mut value {
            for (name, n) in pairs.iter_mut() {
                if name == "max_background" {
                    *n = Json::from(17u64);
                }
            }
        }
        assert!(Client::from_json(&value).is_err());
    }

    #[test]
    fn the_model_clients_keys_are_read_and_checked() {
        let config = parse(
            "base_url = \"https://example.test/api/v1/\"\nmodel = \"a/b\"\n\
             title_model = \"e/f\"\n\
             reasoning_effort = \"high\"\nrouting = \"floor\"\ndata_collection = \"allow\"\n\
             max_cost_per_turn = 0.5\nmax_cost_per_conversation = \"none\"\n\
             max_cost_per_day = 0\n",
        )
        .unwrap();
        // The key as written, which a window default is set over; none
        // when left out, whatever the built-in default.
        assert_eq!(config.model_key.as_deref(), Some("a/b"));
        assert_eq!(parse("mode = \"ask\"\n").unwrap().model_key, None);
        let client = &config.client;
        assert_eq!(client.base_url, "https://example.test/api/v1");
        assert_eq!(client.model, "a/b");
        assert_eq!(client.title_model, "e/f");
        assert_eq!(client.reasoning_effort, "high");
        assert_eq!(client.routing, "floor");
        assert!(client.allow_data_collection);
        assert_eq!(
            client.limits,
            Limits {
                turn: Some(cost::ONE / 2),
                conversation: None,
                day: Some(0)
            }
        );
        // The settings cross the socketpair and come back the same.
        assert_eq!(&Client::from_json(&client.to_json()).unwrap(), client);
        for (line, said) in [
            ("base_url = \"http://openrouter.ai/api/v1\"", "https://"),
            ("base_url = \"https://\"", "https:// URL"),
            ("base_url = \"https://h h\"", "with a host"),
            ("base_url = \"https://h/x?y\"", "no query"),
            ("model = \"\"", "`model` must be a model id"),
            ("title_model = \"a b\"", "`title_model` must be"),
            ("reasoning_effort = \"max\"", "`reasoning_effort` is one of"),
            ("routing = \"floor:nitro\"", "`routing` is one of"),
            ("data_collection = \"maybe\"", "`data_collection` is"),
            ("max_cost_per_turn = -1", "`max_cost_per_turn` is a number"),
            ("max_cost_per_day = -0.5", "`max_cost_per_day` is a number"),
            (
                "max_cost_per_day = \"lots\"",
                "`max_cost_per_day` is a number",
            ),
            ("max_cost_per_day = true", "`max_cost_per_day` is a number"),
            (
                "max_cost_per_turn = 1e30",
                "`max_cost_per_turn` is a number",
            ),
        ] {
            let e = parse(line).unwrap_err();
            assert!(e.contains(said), "{line}: {e}");
        }
    }

    #[test]
    fn the_path_follows_xdg() {
        assert_eq!(
            path(Some("/c".into()), Some("/h".into())),
            Some(PathBuf::from("/c/td-agent/config"))
        );
        assert_eq!(
            path(None, Some("/h".into())),
            Some(PathBuf::from("/h/.config/td-agent/config"))
        );
        assert_eq!(path(Some("rel".into()), None), None);
        // A relative XDG_CONFIG_HOME is ignored for HOME's.
        assert_eq!(
            path(Some("rel".into()), Some("/h".into())),
            Some(PathBuf::from("/h/.config/td-agent/config"))
        );
        assert_eq!(path(None, None), None);
    }

    /// `network` is `off` or `allowlist`, `open` being a template's or
    /// a card's; `network_allowlist` is hosts with optional ports, the
    /// shipped download hosts by default; both cross to a conversation
    /// whole, a template's own policy beside them; and a workspace's
    /// policy is its template's, else the top level's, and `off` for a
    /// template no longer configured.
    #[test]
    fn the_network_policy_and_allowlist_are_read_and_cross_whole() {
        let config = Config::default();
        assert_eq!(config.client.network, Network::Allowlist);
        assert_eq!(
            config
                .client
                .network_allowlist
                .iter()
                .map(Destination::text)
                .collect::<Vec<_>>(),
            DEFAULT_ALLOWLIST
        );
        assert!(DEFAULT_ALLOWLIST.contains(&"raw.githubusercontent.com"));
        assert!(!DEFAULT_ALLOWLIST.iter().any(|host| [
            "github.com",
            "api.github.com",
            "crates.io",
            "registry.npmjs.org"
        ]
        .contains(host)));
        let config = parse(
            "network = \"off\"\nnetwork_allowlist = [\"Example.COM.\", \"example.com:443\", \
             \"git.example.org:8443\", \"192.0.2.7:80\", \"[2001:db8::1]\", \"[2001:db8::2]:22\"]\n\
             [[template]]\nname = \"open\"\nnetwork = \"open\"\n\
             [[template]]\nname = \"plain\"\n",
        )
        .unwrap();
        assert_eq!(config.client.network, Network::Off);
        assert_eq!(
            config
                .client
                .network_allowlist
                .iter()
                .map(Destination::text)
                .collect::<Vec<_>>(),
            [
                "example.com",
                "git.example.org:8443",
                "192.0.2.7:80",
                "[2001:db8::1]",
                "[2001:db8::2]:22"
            ]
        );
        assert_eq!(
            config.templates.first().unwrap().network,
            Some(Network::Open)
        );
        for (text, said) in [
            ("network = \"open\"", "set in a template or on a card"),
            ("network = \"on\"", "`off` or `allowlist`"),
            ("network_allowlist = \"a\"", "a list of at most"),
            ("network_allowlist = [\"a:0\"]", "not a host"),
            ("network_allowlist = [\"a:+1\"]", "not a host"),
            ("network_allowlist = [\"a_b\"]", "not a host"),
            ("network_allowlist = [\"[1.2.3.4]\"]", "not a host"),
            ("network_allowlist = [\"*.example.com\"]", "not a host"),
            (
                "[[template]]\nname = \"t\"\nnetwork = \"on\"",
                "off, allowlist or open",
            ),
        ] {
            let e = parse(text).unwrap_err();
            assert!(e.contains(said), "{text}: {e}");
        }
        let many = (0..=MAX_ALLOWLIST)
            .map(|n| format!("\"h{n}.example\""))
            .collect::<Vec<_>>()
            .join(", ");
        assert!(parse(&format!("network_allowlist = [{many}]")).is_err());
        let most = (0..MAX_ALLOWLIST)
            .map(|n| format!("\"h{n}.example\""))
            .collect::<Vec<_>>()
            .join(", ");
        let config_most = parse(&format!("network_allowlist = [{most}]")).unwrap();
        assert_eq!(config_most.client.network_allowlist.len(), MAX_ALLOWLIST);
        assert!(parse("[[template]]\nname = \"t\"\nnetwork = 1").is_err());
        // A destination's edges.
        let text = |given: &str| Destination::parse(given).map(|d| d.text());
        assert_eq!(text("Example.com.:8443"), Ok("example.com:8443".into()));
        assert_eq!(text("example.com:0443"), Ok("example.com".into()));
        assert_eq!(text("[::FFFF:1.2.3.4]"), Ok("[::ffff:1.2.3.4]".into()));
        assert_eq!(
            text(&format!("{}.com", "a".repeat(63))).map(|t| t.len()),
            Ok(67)
        );
        for bad in [
            format!("{}.com", "a".repeat(64)),
            format!("{}.com", "a.".repeat(125)),
            "[::1]x".into(),
            "[::1]:".into(),
            "[fe80::1%eth0]".into(),
            "::1".into(),
            "bücher.example".into(),
            "a..b".into(),
            "a.b..".into(),
            "10.1".into(),
            "2130706433".into(),
            "0x7f.1".into(),
            "a.0X7F".into(),
            "192.0.2.010".into(),
        ] {
            assert!(Destination::parse(&bad).is_err(), "{bad}");
        }
        assert_eq!(text("a.0x7g"), Ok("a.0x7g".into()));
        assert_eq!(text("1a.example"), Ok("1a.example".into()));
        // Across the setup frame, whole.
        let mut client = config.client.clone();
        client.template_shared = vec![
            TemplateShared {
                mcp: Vec::new(),
                system: false,
                name: "open".into(),
                shared: None,
                network: Some(Network::Open),
                runtime: None,
                sandbox: None,
            },
            TemplateShared {
                mcp: Vec::new(),
                system: false,
                name: "plain".into(),
                shared: None,
                network: None,
                runtime: None,
                sandbox: None,
            },
        ];
        let crossed = Client::from_json(&client.to_json()).unwrap();
        assert_eq!(crossed, client);
        // A frame refuses what the file does, and a frame without the
        // keys, from a window before them, takes the defaults.
        let with = |key: &str, value: Json| {
            let mut pairs = match client.to_json() {
                Json::Obj(pairs) => pairs,
                _ => Vec::new(),
            };
            pairs.retain(|(k, _)| k != key);
            pairs.push((key.into(), value));
            Client::from_json(&Json::Obj(pairs))
        };
        assert!(with("network", Json::Str("open".into())).is_err());
        assert!(with("network", Json::Str("on".into())).is_err());
        assert!(with(
            "network_allowlist",
            Json::Arr(vec![Json::Str("a_b".into())])
        )
        .is_err());
        let mut pairs = match client.to_json() {
            Json::Obj(pairs) => pairs,
            _ => Vec::new(),
        };
        pairs.retain(|(k, _)| k != "network" && k != "network_allowlist");
        let old = Client::from_json(&Json::Obj(pairs)).unwrap();
        assert_eq!(old.network, Network::Allowlist);
        assert_eq!(old.network_allowlist, default_allowlist());
        // Each workspace's.
        let open = Workspace::Template("open".into());
        assert_eq!(crossed.network_for(&open), Network::Open);
        assert_eq!(
            crossed.network_for(&Workspace::Template("plain".into())),
            Network::Off
        );
        assert_eq!(
            crossed.network_for(&Workspace::Template("gone".into())),
            Network::Off
        );
        let allowing = Client {
            network: Network::Allowlist,
            ..crossed.clone()
        };
        assert_eq!(
            allowing.network_for(&Workspace::Template("plain".into())),
            Network::Allowlist
        );
        assert_eq!(
            allowing.network_for(&Workspace::Scratch),
            Network::Allowlist
        );
        assert_eq!(
            allowing.network_for(&Workspace::Directory("/home/u/src".into())),
            Network::Allowlist
        );
        let repositories = |template: &str| {
            Workspace::Repositories(crate::workspace::Repositories {
                template: template.into(),
                name: "w".into(),
                entries: Vec::new(),
            })
        };
        assert_eq!(allowing.network_for(&repositories("open")), Network::Open);
        assert_eq!(allowing.network_for(&repositories("gone")), Network::Off);
        assert_eq!(allowing.network_for(&open), Network::Open);
        assert_eq!(
            allowing.network_for(&Workspace::Template("gone".into())),
            Network::Off
        );
    }

    #[test]
    fn templates_are_read_in_order_and_checked() {
        let config = parse(
            "[[template]]\nname = \"notes\"\n[[template.shared]]\npath = \"~/notes\"\n\
             write = true\n\n[[template]]\nname = \"bare\"\nshared = []\nnetwork = \"off\"\n\n\
             [[template]]\nname = \"repo\"\n[[template.repos]]\nremote = \"r\"\n\
             base = \"main\"\nbranch = \"b\"\n",
        )
        .unwrap();
        let names: Vec<&str> = config.templates.iter().map(|t| t.name.as_str()).collect();
        assert_eq!(names, ["notes", "bare", "repo"]);
        let home = Path::new("/home/u");
        let shared = |n: usize| config.templates.get(n).unwrap().shared(home);
        assert_eq!(
            shared(0),
            Some(vec![Shared {
                path: "/home/u/notes".into(),
                write: true
            }])
        );
        assert_eq!(shared(1), Some(Vec::new()));
        assert_eq!(shared(2), None);
        assert_eq!(config.templates.get(2).unwrap().repos.len(), 1);
        let repo = config.templates.get(2).unwrap().repos.first().unwrap();
        assert_eq!(repo.sparse, None);
        assert!(config.notes.is_empty(), "{:?}", config.notes);
        let network = |n: usize| config.templates.get(n).unwrap().network;
        assert_eq!(
            [network(0), network(1), network(2)],
            [None, Some(Network::Off), None]
        );
        for (text, said) in [
            ("template = 3", "a list of `[[template]]` tables"),
            ("[[template]]\nshared = []", "has no `name`"),
            ("[[template]]\nname = \"\"", "visible text"),
            ("[[template]]\nname = \" x\"", "visible text"),
            ("[[template]]\nname = \"a\\tb\"", "visible text"),
            ("[[template]]\nname = \"empty\"", "the chooser lists"),
            ("[[template]]\nname = \"a\\u202Eb\"", "visible text"),
            ("[[template]]\nname = \"a\\u200Bb\"", "visible text"),
            (
                "[[template]]\nname = \"Notes\"\n[[template]]\nname = \"notes\"",
                "two templates are named \"notes\"",
            ),
            ("[[template]]\nname = \"Directory...\"", "the chooser lists"),
            (
                "[[template]]\nname = \"a\"\n[[template]]\nname = \"a\"",
                "two templates are named \"a\"",
            ),
            (
                "[[template]]\nname = \"a\"\nmode = 1",
                "unknown field `mode`",
            ),
            (
                "[[template]]\nname = \"a\"\nrepos = 1",
                "`template.repos` is a list",
            ),
            (
                "[[template]]\nname = \"a\"\n[[template.repos]]\nremote = \"r\"\nbase = \"m\"",
                "has no `branch`",
            ),
            (
                "[[template]]\nname = \"a\"\n[[template.repos]]\nremote = \"r\"\nbase = \"m\"\n\
                 branch = \"b\"\nsparse = \"x\"",
                "`sparse` is a list of relative paths",
            ),
            (
                "[[template]]\nname = \"a\"\n[[template.repos]]\nremote = \"r\"\nbase = \"m\"\n\
                 branch = \"b\"\nsparse = [\"a/../../b\"]",
                "no `..`",
            ),
            (
                "[[template]]\nname = \"a\"\n[[template.repos]]\nremote = \"r\"\nbase = \"m\"\n\
                 branch = \"b\"\nsparse = [\"/etc\"]",
                "relative paths",
            ),
            (
                "[[template]]\nname = \"a\"\n[[template.repos]]\nremote = \"r\"\nbase = \"m\"\n\
                 branch = \"b\"\nsparse = [\"a\\nb\"]",
                "control character",
            ),
            (
                "[[template]]\nname = \"a\"\n[[template.shared]]\npath = \"rel\"",
                "`template.shared` is an absolute path",
            ),
            (
                "[[template]]\nname = \"a\"\nshared = 1",
                "`template.shared` is a list of `[[template.shared]]` tables",
            ),
        ] {
            let e = parse(text).unwrap_err();
            assert!(e.contains(said), "{text}: {e}");
        }
        let many = "[[template]]\nname = \"t\"\n".repeat(MAX_TEMPLATES + 1);
        assert!(parse(&many).unwrap_err().contains("at most"));
        assert!(template_name(&"x".repeat(MAX_TEMPLATE_NAME)).is_ok());
        assert!(template_name(&"x".repeat(MAX_TEMPLATE_NAME + 1)).is_err());
        for reserved in [
            "New template\u{2026}",
            "new template...",
            "Empty, unconfined",
            "Diagnose",
            "DIAGNOSE, UNCONFINED",
            "directory..., unconfined",
        ] {
            assert!(template_name(reserved)
                .unwrap_err()
                .contains("New template"));
        }
    }

    #[test]
    fn a_template_workspace_binds_its_own_shared_directories() {
        let own = vec![Shared {
            path: "/n".into(),
            write: true,
        }];
        let client = Client {
            shared: vec![Shared {
                path: "/d".into(),
                write: false,
            }],
            template_shared: vec![
                TemplateShared {
                    mcp: Vec::new(),
                    system: false,
                    name: "notes".into(),
                    shared: Some(own.clone()),
                    network: None,
                    runtime: None,
                    sandbox: None,
                },
                TemplateShared {
                    mcp: Vec::new(),
                    system: false,
                    name: "plain".into(),
                    shared: None,
                    network: None,
                    runtime: None,
                    sandbox: None,
                },
            ],
            ..Client::default()
        };
        assert_eq!(client.shared_for(&Workspace::Template("notes".into())), own);
        // A template that names none, and the built-ins, bind the
        // top-level list.
        for workspace in [
            Workspace::Template("plain".into()),
            Workspace::Scratch,
            Workspace::Directory("/w".into()),
        ] {
            assert_eq!(client.shared_for(&workspace), client.shared);
        }
        // One removed or renamed since binds none: never wider.
        assert!(client
            .shared_for(&Workspace::Template("gone".into()))
            .is_empty());
        assert_eq!(Client::from_json(&client.to_json()).unwrap(), client);
    }
}
