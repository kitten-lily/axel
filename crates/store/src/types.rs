//! Row and value types shared across crate boundaries (see docs/CONTRACTS.md).
//!
//! Pubkeys are base58 strings; timestamps are Unix seconds.

use std::path::{Path, PathBuf};
use std::str::FromStr;

use serde::{Deserialize, Serialize};

use crate::Error;

macro_rules! str_enum {
    ($(#[$meta:meta])* $name:ident { $($(#[$vmeta:meta])* $variant:ident => $s:literal),+ $(,)? }) => {
        $(#[$meta])*
        #[derive(Clone, Copy, Debug, PartialEq, Eq, Hash, Serialize, Deserialize)]
        #[serde(rename_all = "snake_case")]
        pub enum $name { $($(#[$vmeta])* $variant),+ }

        impl $name {
            /// Every variant, in declaration order.
            pub const ALL: &'static [$name] = &[$($name::$variant),+];

            /// The snake_case name stored in the database and in envelopes.
            pub fn as_str(self) -> &'static str {
                match self { $($name::$variant => $s),+ }
            }
        }

        impl std::str::FromStr for $name {
            type Err = Error;
            fn from_str(s: &str) -> Result<Self, Error> {
                match s {
                    $($s => Ok($name::$variant),)+
                    other => Err(Error::Corrupt(format!(concat!("unknown ", stringify!($name), " {:?}"), other))),
                }
            }
        }

        impl std::fmt::Display for $name {
            fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
                f.pad(self.as_str())
            }
        }
    };
}
pub(crate) use str_enum;

/// Lenient serde helpers for enum fields read back from the log: text this
/// build does not know maps to the enum's default (or `None`) instead of
/// rejecting the whole envelope.
pub(crate) mod lenient {
    use std::str::FromStr;

    use serde::{Deserialize, Deserializer};

    pub fn or_default<'de, D, T>(d: D) -> Result<T, D::Error>
    where
        D: Deserializer<'de>,
        T: FromStr + Default,
    {
        let s = String::deserialize(d)?;
        Ok(s.parse().unwrap_or_default())
    }

    pub fn or_none<'de, D, T>(d: D) -> Result<Option<T>, D::Error>
    where
        D: Deserializer<'de>,
        T: FromStr,
    {
        let s = Option::<String>::deserialize(d)?;
        Ok(s.and_then(|s| s.parse().ok()))
    }
}

str_enum! {
    /// Coarse thread state, set by a human or by policy.  Live state is derived
    /// from the thread's sessions instead.  `Done` is "settled": finished but
    /// still listed.  `Deleted` is a tombstone: the log is append-only, so a
    /// deleted thread stays in it but is hidden everywhere.
    ThreadState { Open => "open", Done => "done", Archived => "archived", Deleted => "deleted" }
}

str_enum! {
    /// Lifecycle of one agent instance on a thread.
    SessionState { Starting => "starting", Running => "running", Blocked => "blocked", Idle => "idle", Paused => "paused", Ended => "ended" }
}

str_enum! {
    /// How a thread works on a project: in its directory, in a dedicated
    /// worktree, or in a scratch directory with no project at all.
    WorkspaceKind { InPlace => "in_place", Worktree => "worktree", Scratch => "scratch" }
}

str_enum! {
    /// What a participant may do on a thread.  Owners add participants.
    ParticipantRole { Owner => "owner", Member => "member", Agent => "agent" }
}

str_enum! {
    /// How a session is run: the native CLI in a Rex pane, or driven by Axel
    /// over ACP with the conversation owned by Axel.
    #[derive(Default)]
    SessionRuntime { #[default] Pane => "pane", Managed => "managed" }
}

str_enum! {
    /// What a conversation item is.
    ItemKind {
        UserMessage => "user_message",
        AssistantMessage => "assistant_message",
        Thought => "thought",
        ToolCall => "tool_call",
        Permission => "permission",
        Question => "question",
        Answer => "answer",
        Error => "error",
        TurnEnd => "turn_end",
    }
}

str_enum! {
    /// Where a conversation item stands.
    ItemStatus {
        Pending => "pending",
        Running => "running",
        Completed => "completed",
        Failed => "failed",
        Cancelled => "cancelled",
        Allowed => "allowed",
        Denied => "denied",
        Answered => "answered",
    }
}

str_enum! {
    /// How much an agent may do unattended.  `autopilot` (the default) never
    /// asks; `edits` auto-accepts file edits; `supervised` asks for everything;
    /// `plan` is read-only.
    #[derive(Default)]
    RuntimeMode { #[default] Autopilot => "autopilot", Edits => "edits", Supervised => "supervised", Plan => "plan" }
}

str_enum! {
    /// What a session says it is doing (the OSC 7501 states minus `clear`).
    #[derive(Default)]
    StatusState { #[default] Idle => "idle", Working => "working", Done => "done", Blocked => "blocked", Error => "error" }
}

impl StatusState {
    /// Rank for "most urgent": blocked > error > working > done > idle.
    pub fn urgency(self) -> u8 {
        match self {
            StatusState::Blocked => 5,
            StatusState::Error => 4,
            StatusState::Working => 3,
            StatusState::Done => 2,
            StatusState::Idle => 1,
        }
    }
}

str_enum! {
    /// What a `blocked` session is waiting for.
    BlockedKind { Permission => "permission", Question => "question", Auth => "auth" }
}

str_enum! {
    /// How a child thread relates to its parent.
    Relationship { Fork => "fork", Subagent => "subagent", Delegation => "delegation" }
}

str_enum! {
    /// The agent colours the UI knows how to draw, in the new-agent form's cycle order.
    AgentColor { Purple => "purple", Yellow => "yellow", Red => "red", Green => "green", Blue => "blue", Gray => "gray", Orange => "orange" }
}

str_enum! {
    /// How hard an agent's model should think, as the owner sets it per agent.
    /// An agent without one runs at its harness's own default.
    Effort { Low => "low", Medium => "medium", High => "high", Xhigh => "xhigh", Max => "max" }
}

str_enum! {
    /// What a decluttered thread still shows of one agent (RFD 0008).  The
    /// owner's own messages, pending and answered requests and errors show
    /// at every level.
    #[derive(Default)]
    Declutter {
        /// Everything, as with declutter off.
        Everything => "everything",
        /// What each finished turn came to: its last assistant message,
        /// whether a reply to the owner or a report to another agent.
        #[default]
        Outcomes => "outcomes",
        /// Replies to the owner only: the last assistant message of
        /// finished turns the owner started.
        Replies => "replies",
    }
}

/// The CLI an agent runs in: one Axel knows how to drive, or any other command.
///
/// Stored and serialised as plain text: the builtin name, or the custom
/// command itself.  Parsing never fails, so there is no `ALL`; see
/// [`Harness::BUILTIN`].
#[derive(Clone, Debug, Default, PartialEq, Eq, Hash)]
pub enum Harness {
    #[default]
    Claude,
    Codex,
    Opencode,
    Goose,
    Cursor,
    Pi,
    /// Oh My Pi.
    Omp,
    Devin,
    Grok,
    Kimi,
    Amp,
    Hermes,
    Openclaw,
    Antigravity,
    /// Any other program, by command.
    Custom(String),
}

impl Harness {
    /// The harnesses Axel knows how to drive, in display order.
    pub const BUILTIN: [Harness; 14] = [
        Harness::Claude,
        Harness::Codex,
        Harness::Opencode,
        Harness::Goose,
        Harness::Cursor,
        Harness::Pi,
        Harness::Omp,
        Harness::Devin,
        Harness::Grok,
        Harness::Kimi,
        Harness::Amp,
        Harness::Hermes,
        Harness::Openclaw,
        Harness::Antigravity,
    ];

    /// The builtin name, or the custom command.
    pub fn as_str(&self) -> &str {
        match self {
            Harness::Claude => "claude",
            Harness::Codex => "codex",
            Harness::Opencode => "opencode",
            Harness::Goose => "goose",
            Harness::Cursor => "cursor",
            Harness::Pi => "pi",
            Harness::Omp => "omp",
            Harness::Devin => "devin",
            Harness::Grok => "grok",
            Harness::Kimi => "kimi",
            Harness::Amp => "amp",
            Harness::Hermes => "hermes",
            Harness::Openclaw => "openclaw",
            Harness::Antigravity => "antigravity",
            Harness::Custom(cmd) => cmd,
        }
    }

    /// A builtin by name (case-insensitive), anything else as [`Harness::Custom`].
    /// A builtin's own CLI name works too (`cursor-agent` is [`Harness::Cursor`]).
    pub fn parse(s: &str) -> Harness {
        let t = s.trim();
        let lower = t.to_ascii_lowercase();
        Harness::BUILTIN
            .into_iter()
            .find(|h| h.as_str() == lower || h.program() == lower)
            .unwrap_or_else(|| Harness::Custom(t.to_string()))
    }

    pub fn is_builtin(&self) -> bool {
        !matches!(self, Harness::Custom(_))
    }

    /// The name people know it by.
    pub fn label(&self) -> &str {
        match self {
            Harness::Claude => "Claude Code",
            Harness::Codex => "Codex",
            Harness::Opencode => "OpenCode",
            Harness::Goose => "Goose",
            Harness::Cursor => "Cursor",
            Harness::Pi => "Pi",
            Harness::Omp => "Oh My Pi",
            Harness::Devin => "Devin",
            Harness::Grok => "Grok Build",
            Harness::Kimi => "Kimi Code",
            Harness::Amp => "Amp",
            Harness::Hermes => "Hermes Agent",
            Harness::Openclaw => "OpenClaw",
            Harness::Antigravity => "Antigravity",
            Harness::Custom(cmd) => cmd,
        }
    }

    /// The harness's own CLI: what you install, and what runs in a pane.
    /// A custom harness's first word.
    pub fn program(&self) -> &str {
        match self {
            Harness::Cursor => "cursor-agent",
            Harness::Antigravity => "agy",
            Harness::Custom(cmd) => cmd.split_whitespace().next().unwrap_or(""),
            other => other.as_str(),
        }
    }

    /// The command line of the ACP adapter that lets Axel drive it, for the
    /// builtins that don't have one inside `axel` (Claude's and Codex's do):
    /// most CLIs speak ACP themselves behind a subcommand; Pi and Amp need a
    /// separate adapter.
    pub fn acp_command(&self) -> Option<&'static [&'static str]> {
        Some(match self {
            Harness::Claude | Harness::Codex | Harness::Custom(_) => return None,
            Harness::Opencode => &["opencode", "acp"],
            Harness::Goose => &["goose", "acp"],
            Harness::Cursor => &["cursor-agent", "acp"],
            Harness::Pi => &["pi-acp"],
            Harness::Omp => &["omp", "acp"],
            Harness::Devin => &["devin", "acp"],
            Harness::Grok => &["grok", "agent", "stdio"],
            Harness::Kimi => &["kimi", "acp"],
            Harness::Amp => &["amp-acp"],
            Harness::Hermes => &["hermes-acp"],
            Harness::Openclaw => &["openclaw", "acp"],
            Harness::Antigravity => &["agy", "acp"],
        })
    }

    /// Whether the harness's ACP adapter is inside `axel` (`axel claude-acp`,
    /// `axel codex-acp`) rather than a command of its own.  Those adapters
    /// start the harness themselves, so they take the agent's effort when
    /// the session is created instead of as an ACP config option.
    pub fn has_builtin_adapter(&self) -> bool {
        matches!(self, Harness::Claude | Harness::Codex)
    }

    /// The harness CLI's own word for `effort`, when it documents that level:
    /// Claude Code (`--effort`), Pi (`--thinking`), and Hermes (`--reasoning`)
    /// take all five; Codex (`model_reasoning_effort`), Grok (`--reasoning-effort`) and
    /// Antigravity (`--effort`) stop at xhigh.
    pub fn native_effort(&self, effort: Effort) -> Option<&'static str> {
        match (self, effort) {
            (Harness::Claude | Harness::Pi | Harness::Hermes, e) => Some(e.as_str()),
            (Harness::Codex | Harness::Grok | Harness::Antigravity, Effort::Max) => None,
            (Harness::Codex | Harness::Grok | Harness::Antigravity, e) => Some(e.as_str()),
            _ => None,
        }
    }

    /// Arguments that make the harness's CLI run at `effort` in a pane.
    /// `None`: this pane has no documented way to take that level.
    pub fn pane_effort_args(&self, effort: Effort) -> Option<Vec<String>> {
        let level = self.native_effort(effort)?;
        Some(match self {
            Harness::Claude | Harness::Antigravity => vec!["--effort".into(), level.into()],
            Harness::Codex => vec!["-c".into(), format!("model_reasoning_effort={level}")],
            Harness::Pi => vec!["--thinking".into(), level.into()],
            Harness::Hermes => vec!["--reasoning".into(), level.into()],
            Harness::Grok => vec!["--reasoning-effort".into(), level.into()],
            _ => return None,
        })
    }

    /// Arguments to pass to [`Self::program`] to read this harness's plan
    /// limits, and the prefix its plans are named with: Antigravity answers
    /// `agy --print /usage`, and its
    /// buckets are kept as `agy <bucket>`. `None` for harnesses without a
    /// plan-limits command of their own.
    pub fn plan_limits_command(&self) -> Option<(&'static [&'static str], &'static str)> {
        if matches!(self, Harness::Antigravity)
            || (!self.is_builtin() && Path::new(self.program()).file_name().is_some_and(|n| n == "agy"))
        {
            Some((&["--print", "/usage"], "agy"))
        } else {
            None
        }
    }

    /// How to install it, in one line.
    pub fn install(&self) -> &str {
        match self {
            Harness::Claude => "curl -fsSL https://claude.ai/install.sh | bash",
            Harness::Codex => "npm i -g @openai/codex",
            Harness::Opencode => "npm i -g opencode-ai",
            Harness::Goose => "curl -fsSL https://github.com/aaif-goose/goose/releases/download/stable/download_cli.sh | CONFIGURE=false bash",
            Harness::Cursor => "curl https://cursor.com/install -fsS | bash",
            Harness::Pi => "npm i -g @earendil-works/pi-coding-agent pi-acp",
            Harness::Omp => "see https://omp.sh",
            Harness::Devin => "see https://docs.devin.ai/cli",
            Harness::Grok => "see https://docs.x.ai/build/overview",
            Harness::Kimi => "see https://kimi.ai/download",
            Harness::Amp => "npm i -g @sourcegraph/amp amp-acp",
            Harness::Hermes => "curl -fsSL https://hermes-agent.nousresearch.com/install.sh | bash",
            Harness::Openclaw => "see https://docs.openclaw.ai/start/getting-started",
            Harness::Antigravity => "see https://antigravity.google/docs/install?tab=cli",
            Harness::Custom(_) => "",
        }
    }

    /// How to log it in once, in one line: an agent can't start until it is.
    pub fn login(&self) -> String {
        match self {
            Harness::Claude => "run `claude`, then `/login`".into(),
            Harness::Codex => "run `codex login`".into(),
            Harness::Antigravity => "run `agy acp --login`".into(),
            Harness::Opencode => "run `opencode auth login`".into(),
            Harness::Goose => "run `goose configure`".into(),
            Harness::Cursor => "run `cursor-agent login`".into(),
            Harness::Pi => "run `pi auth login <provider>` (anthropic, openai, …), or set an API key such as ANTHROPIC_API_KEY".into(),
            Harness::Hermes => "run `hermes setup` (or `hermes model`), then check ACP with `hermes acp --check`".into(),
            other => format!("run `{}` once and log in", other.program()),
        }
    }
}

/// An agent's harness and, optionally, its model: `claude`, `claude/opus`,
/// `codex/gpt-5.5`.  The model is everything after the first `/`, so model
/// ids with slashes of their own (`opencode/anthropic/claude-opus`) keep them.
/// A custom command never splits (`/usr/local/bin/agent` is a command).
pub fn parse_harness_model(spec: &str) -> (Harness, Option<String>) {
    let spec = spec.trim();
    if let Some((h, model)) = spec.split_once('/')
        && !h.is_empty()
    {
        let harness = Harness::parse(h);
        if harness.is_builtin() {
            let model = model.trim();
            return (harness, (!model.is_empty()).then(|| model.to_string()));
        }
    }
    (Harness::parse(spec), None)
}

impl FromStr for Harness {
    type Err = std::convert::Infallible;
    fn from_str(s: &str) -> Result<Self, Self::Err> {
        Ok(Harness::parse(s))
    }
}

impl std::fmt::Display for Harness {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        f.pad(self.as_str())
    }
}

impl Serialize for Harness {
    fn serialize<S: serde::Serializer>(&self, s: S) -> Result<S::Ok, S::Error> {
        s.serialize_str(self.as_str())
    }
}

impl<'de> Deserialize<'de> for Harness {
    fn deserialize<D: serde::Deserializer<'de>>(d: D) -> Result<Self, D::Error> {
        Ok(Harness::parse(&String::deserialize(d)?))
    }
}

/// Outcome of [`crate::Store::append`].
#[derive(Clone, Debug, PartialEq, Eq, Serialize, Deserialize)]
pub struct Appended {
    /// False when the envelope was already in the log.
    pub inserted: bool,
    /// True when the envelope is reflected in the projections.
    pub projected: bool,
    /// Why it is not projected, when it is not.
    pub rejected_reason: Option<String>,
}

/// A machine running Axel.  Exactly one row per database is flagged local.
#[derive(Clone, Debug, Serialize, Deserialize, PartialEq, Eq)]
pub struct Environment {
    pub id: String,
    pub label: String,
    pub rex_host_id: Option<String>,
    pub is_local: bool,
    pub created_at: i64,
    /// For a remote host: how to reach it (`ssh` destination, e.g. `mini`).
    #[serde(default)]
    pub ssh_target: Option<String>,
    /// For a remote host: its Axel owner key, which agents delegate to.
    #[serde(default)]
    pub host_pubkey: Option<String>,
}

/// A directory on an environment, usually a git root.  Local-only.
#[derive(Clone, Debug, Serialize, Deserialize, PartialEq, Eq)]
pub struct Project {
    pub id: String,
    pub environment_id: String,
    pub path: PathBuf,
    pub name: String,
    /// Identifies the repository across environments (e.g. a normalised remote URL).
    pub repo_key: Option<String>,
    pub has_axel_md: bool,
    pub last_opened_at: i64,
}

/// A named identity plus its harness profile.  Local-only.
#[derive(Clone, Debug, Serialize, Deserialize, PartialEq, Eq)]
pub struct Agent {
    pub pubkey: String,
    pub name: String,
    pub harness: Harness,
    pub model: Option<String>,
    /// How hard its model thinks; `None` is the harness's default.
    pub effort: Option<Effort>,
    pub skills: Vec<String>,
    pub prompt: Option<String>,
    pub color: Option<AgentColor>,
    pub runtime_mode: RuntimeMode,
    pub auth_tag: Option<Vec<String>>,
    pub created_at: i64,
    pub last_seen_at: Option<i64>,
    pub archived_at: Option<i64>,
    /// The profile this agent is an instance of (RFD 0004).  Name, harness,
    /// model, effort, skills, prompt, colour and mode above are the profile's.
    #[serde(default)]
    pub profile_id: String,
    /// The owner the profile belongs to, when known (base58).
    #[serde(default)]
    pub owner: Option<String>,
    /// The device that runs this instance, when it is another machine;
    /// `None` is this machine.
    #[serde(default)]
    pub device: Option<String>,
}

/// What an agent is, the same on every device of its owner (RFD 0004).
/// It has no key; its instances do.
#[derive(Clone, Debug, PartialEq, Eq, Serialize, Deserialize)]
pub struct AgentProfile {
    pub profile_id: String,
    pub owner: Option<String>,
    pub name: String,
    pub harness: Harness,
    pub model: Option<String>,
    pub effort: Option<Effort>,
    pub skills: Vec<String>,
    pub prompt: Option<String>,
    pub color: Option<AgentColor>,
    pub runtime_mode: RuntimeMode,
    pub created_at: i64,
    /// `created_at` of the kind-122 envelope that set it, or of the last
    /// local edit not yet signed.
    pub updated_at: i64,
    /// The kind-122 envelope that set it; `None` while a local edit waits to
    /// be signed and published.
    pub updated_id: Option<String>,
    pub archived_at: Option<i64>,
    /// The profile this one was merged into (RFD 0004 phase 7).  A merged
    /// profile is archived, and its instances are the other one's.
    pub merged_into: Option<String>,
}

impl AgentProfile {
    /// Whether `self` and `other` define the same agent: what it runs and
    /// how it behaves.  Colour is left out: it is picked at random when a
    /// profile is made, so two homes' `reviewer`s rarely share one.
    pub fn same_definition(&self, other: &AgentProfile) -> bool {
        let sorted = |skills: &[String]| {
            let mut skills = skills.to_vec();
            skills.sort();
            skills
        };
        self.harness == other.harness
            && self.model == other.model
            && self.effort == other.effort
            && sorted(&self.skills) == sorted(&other.skills)
            && self.prompt == other.prompt
            && self.runtime_mode == other.runtime_mode
    }
}

str_enum! {
    /// The reach rule a team sets for its members (RFD 0005, "Policy
    /// template").  `none` sets no rule: each member's own policy alone applies.
    #[derive(Default)]
    TeamReach {
        #[default]
        None => "none",
        /// A member may reach the other members of the team.
        Team => "team",
        /// The lead may reach every member; a member may reach the lead alone.
        Lead => "lead",
    }
}

/// One member of a team: a profile, not an instance, so a team doesn't care
/// which machine a member runs on.  The role is free text Axel shows and
/// writes into the roster; it never acts on it.
#[derive(Clone, Debug, PartialEq, Eq, Serialize, Deserialize)]
pub struct TeamMember {
    pub profile_id: String,
    #[serde(default)]
    pub role: String,
}

/// A named set of the owner's agent profiles, with skills and a reach rule
/// they share (RFD 0005).  The same on every device of its owner.
#[derive(Clone, Debug, PartialEq, Eq, Serialize, Deserialize)]
pub struct Team {
    pub team_id: String,
    pub owner: String,
    pub name: String,
    /// In the order they were added.
    pub members: Vec<TeamMember>,
    /// Skill sources in the `skills:` syntax of `AXEL.md`, installed for
    /// every member when it runs.
    pub skills: Vec<String>,
    pub reach: TeamReach,
    /// The lead's profile id; always one of `members`.
    pub lead: Option<String>,
    pub created_at: i64,
    /// `created_at` of the kind-123 envelope that set it, or of the last
    /// local edit not yet signed.
    pub updated_at: i64,
    /// The kind-123 envelope that set it; `None` while a local edit waits to
    /// be signed and published.
    pub updated_id: Option<String>,
    pub archived_at: Option<i64>,
}

impl Team {
    /// Whether `profile_id` is one of the members.
    pub fn has_member(&self, profile_id: &str) -> bool {
        self.members.iter().any(|m| m.profile_id == profile_id)
    }
}

/// A team to create, for [`crate::Store::create_team`].
#[derive(Clone, Debug, Default, PartialEq, Eq)]
pub struct NewTeam {
    /// The principal that owns it (the owner key, not a device).
    pub owner: String,
    pub name: String,
    pub members: Vec<TeamMember>,
    pub skills: Vec<String>,
    pub reach: TeamReach,
    /// Added as a member when it isn't one.
    pub lead: Option<String>,
}

/// A change to a team, for [`crate::Store::edit_team`].  Removals apply
/// before additions; adding a member already there changes its role.
#[derive(Clone, Debug, Default, PartialEq, Eq)]
pub struct TeamEdit {
    pub add: Vec<TeamMember>,
    /// Profile ids.
    pub remove: Vec<String>,
    /// A new lead, added as a member when it isn't one.
    pub lead: Option<String>,
    /// Replaces the skill sources.
    pub skills: Option<Vec<String>>,
    pub reach: Option<TeamReach>,
}

str_enum! {
    /// How a device link proved that the far end is the machine we meant
    /// (RFD 0004, "Pairing over a trusted route").
    PairingRoute {
        /// Rex's built-in Tailscale: the node key, and `server.whoami`.
        RexTailscale => "rex_tailscale",
        /// The SSH host key, checked against `known_hosts` (`BatchMode=yes`).
        Ssh => "ssh",
        /// NetBird or plain WireGuard plus a confirmed code.
        Wireguard => "wireguard",
        /// A code derived from both keys, compared by the owner on both machines.
        Confirm => "confirm",
    }
}

str_enum! {
    /// What a kind-120 envelope does.
    DeviceOp {
        /// The signer adopts `device` as one of its machines.
        Link => "link",
        /// The signer withdraws `device`: it authorizes nothing signed after this.
        Revoke => "revoke",
        /// The signer names its own machine (`device` is the signer).
        Label => "label",
    }
}

/// A machine known to this replica: linked to an owner, or an owner's own
/// machine label (`owner: None`).
#[derive(Clone, Debug, PartialEq, Eq, Serialize, Deserialize)]
pub struct Device {
    pub pubkey: String,
    pub owner: Option<String>,
    pub label: String,
    /// How the link was proved; `None` for an owner's own label.
    pub route: Option<PairingRoute>,
    pub linked_at: i64,
    pub revoked_at: Option<i64>,
}

/// Input for [`crate::Store::insert_agent`].
#[derive(Clone, Debug, Default, PartialEq, Eq)]
pub struct NewAgent {
    pub pubkey: String,
    pub name: String,
    pub harness: Harness,
    pub model: Option<String>,
    /// How hard its model thinks; `None` is the harness's default.
    pub effort: Option<Effort>,
    pub skills: Vec<String>,
    pub prompt: Option<String>,
    pub color: Option<AgentColor>,
    pub runtime_mode: RuntimeMode,
    pub auth_tag: Option<Vec<String>>,
    /// The profile to instantiate; `None` makes a new profile from the
    /// fields above.  An existing profile keeps its own fields.
    pub profile_id: Option<String>,
    /// The machine that runs it, when not this one.
    pub device: Option<String>,
}

/// A thread: an intent with a title, projected from its event log.
#[derive(Clone, Debug, Serialize, Deserialize, PartialEq, Eq)]
pub struct Thread {
    /// The id of the `thread.create` envelope.
    pub id: String,
    pub title: String,
    pub intent: String,
    pub state: ThreadState,
    /// Signer of the root envelope; the first owner.
    pub created_by: String,
    pub parent_thread_id: Option<String>,
    /// Set when `parent_thread_id` is (and its text is a relationship this build knows).
    pub relationship: Option<Relationship>,
    pub created_at: i64,
    pub updated_at: i64,
    pub done_at: Option<i64>,
}

/// How a thread works on one project.
#[derive(Clone, Debug, Serialize, Deserialize, PartialEq, Eq)]
pub struct ThreadWorkspace {
    pub kind: WorkspaceKind,
    pub branch: Option<String>,
    pub worktree_path: Option<PathBuf>,
}

/// A project attached to a thread, as other replicas see it.
#[derive(Clone, Debug, Serialize, Deserialize, PartialEq, Eq)]
pub struct ThreadProject {
    pub thread_id: String,
    pub repo_key: Option<String>,
    pub path_hint: PathBuf,
    pub workspace: ThreadWorkspace,
    /// The matching `projects.id` on this replica (by `repo_key`, else by path), if any.
    pub local_project_id: Option<String>,
    pub added_at: i64,
}

/// Someone allowed to act on a thread.
#[derive(Clone, Debug, Serialize, Deserialize, PartialEq, Eq)]
pub struct Participant {
    pub thread_id: String,
    pub pubkey: String,
    pub role: ParticipantRole,
    pub added_by: String,
    pub added_at: i64,
}

/// One agent instance on a thread: agent × environment × harness process.
#[derive(Clone, Debug, Serialize, Deserialize, PartialEq, Eq)]
pub struct Session {
    /// ULID minted by the replica that started it.
    pub id: String,
    pub thread_id: String,
    pub agent_pubkey: String,
    pub environment_id: String,
    pub environment_label: String,
    pub project_repo_key: Option<String>,
    pub harness: Harness,
    pub runtime_mode: RuntimeMode,
    /// Claude `session_id` / Codex thread id, for `--resume`.
    pub harness_session_id: Option<String>,
    pub transcript_path: Option<String>,
    /// Local-only: how far into the transcript the usage reader has consumed.
    pub transcript_offset: i64,
    pub resumed_from: Option<String>,
    pub runtime: SessionRuntime,
    /// Local-only: the `axel session host` control socket, while it runs.
    pub socket_path: Option<PathBuf>,
    pub rex_session_id: Option<String>,
    pub rex_window_id: Option<String>,
    pub rex_block_id: Option<String>,
    pub state: SessionState,
    pub started_at: i64,
    pub ended_at: Option<i64>,
    pub ended_reason: Option<String>,
    /// Local-only: the [`crate::SCHEMA_VERSION`] its managed host was built
    /// with, recorded with its socket.  `None` before that, or for a host
    /// built before hosts reported it.
    #[serde(default)]
    pub host_schema: Option<i64>,
}

/// How a live managed session's host compares with the database it writes
/// to.  Read from what the host recorded when it started, so it is known
/// even when a stale host can no longer write.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub enum HostSchema {
    /// Built for this schema.
    Current,
    /// Built for an older schema: a newer axel migrated the database since,
    /// and the host no longer writes.  Restart it (`axel session restart`).
    Stale { host: i64, database: i64 },
    /// Its host recorded a socket but no schema: built before hosts reported it.
    Unknown,
}

impl Session {
    /// How this session's host compares with a database at schema
    /// `database`.  `None` when it is no live managed session, or its host
    /// hasn't recorded its socket yet.  `host_schema` is local-only: ask
    /// about this machine's sessions.
    pub fn host_schema_state(&self, database: i64) -> Option<HostSchema> {
        if self.runtime != SessionRuntime::Managed || self.ended_at.is_some() || self.state == SessionState::Ended {
            return None;
        }
        match self.host_schema {
            Some(host) if host < database => Some(HostSchema::Stale { host, database }),
            Some(_) => Some(HostSchema::Current),
            None if self.socket_path.is_some() => Some(HostSchema::Unknown),
            None => None,
        }
    }
}

/// Input for [`crate::Store::start_session`].
#[derive(Clone, Debug, Default, PartialEq, Eq)]
pub struct NewSession {
    pub thread_id: String,
    pub agent_pubkey: String,
    pub environment_id: String,
    pub environment_label: String,
    pub project_repo_key: Option<String>,
    pub harness: Harness,
    pub runtime_mode: RuntimeMode,
    pub resumed_from: Option<String>,
    pub runtime: SessionRuntime,
}

/// One entry of a managed session's conversation.  Local-only: never an envelope.
#[derive(Clone, Debug, Serialize, Deserialize, PartialEq, Eq)]
pub struct ConversationItem {
    pub id: String,
    pub session_id: String,
    pub thread_id: String,
    /// Position within the session, from 1.
    pub seq: i64,
    pub turn: i64,
    /// Unix milliseconds.
    pub at: i64,
    pub kind: ItemKind,
    pub status: Option<ItemStatus>,
    /// ACP `toolCallId` / permission request id, for later updates.
    pub ref_id: Option<String>,
    pub content: serde_json::Value,
}

/// A UserMessage item's reference to an attached file, with what `axel gc`
/// needs to tell whether the file may still be needed.
#[derive(Clone, Debug, PartialEq, Eq)]
pub struct AttachmentUse {
    /// The path as the item stores it.
    pub path: String,
    pub item_status: Option<ItemStatus>,
    /// The status of its turn's `TurnEnd` item; `None` while the turn has not ended.
    pub turn_end: Option<ItemStatus>,
    pub session_ended: bool,
    /// `None`: a thread this store doesn't know.
    pub thread_state: Option<ThreadState>,
}

/// Input for [`crate::Store::push_item`].
#[derive(Clone, Debug, Serialize, Deserialize, PartialEq, Eq)]
pub struct NewItem {
    pub session_id: String,
    pub thread_id: String,
    pub turn: i64,
    pub kind: ItemKind,
    pub status: Option<ItemStatus>,
    pub ref_id: Option<String>,
    pub content: serde_json::Value,
}

/// What a completed turn looks like to other participants; the JSON content
/// of a kind-40 `turn` envelope.
#[derive(Clone, Debug, Default, Serialize, Deserialize, PartialEq, Eq)]
pub struct TurnSummary {
    pub ordinal: i64,
    #[serde(default)]
    pub user_text: String,
    /// Head of the assistant's prose, at most 2000 characters.
    #[serde(default)]
    pub assistant_text: String,
    #[serde(default)]
    pub tool_calls: i64,
    #[serde(default)]
    pub files_edited: i64,
    #[serde(default)]
    pub duration_ms: i64,
    #[serde(default)]
    pub stop_reason: String,
    /// What the turn changed in the workspace, from its checkpoints (`None`
    /// when the workspace isn't a git repository, or the build predates them).
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub changes: Option<TurnChanges>,
}

/// The tree before and after one turn, and what differs: the shareable part
/// of a turn's checkpoints.  The diff itself stays in the repository that ran
/// the turn (`refs/axel/checkpoints/<thread>/<session>/<ordinal>/{before,after}`).
#[derive(Clone, Debug, Default, Serialize, Deserialize, PartialEq, Eq)]
pub struct TurnChanges {
    /// Commit of the tree when the turn started.
    pub before: String,
    /// Commit of the tree when it ended; equal to `before` when nothing changed.
    pub after: String,
    /// Changed files, at most [`TurnChanges::MAX_FILES`].
    #[serde(default)]
    pub files: Vec<FileChange>,
    /// More files changed than `files` lists.
    #[serde(default)]
    pub truncated: bool,
    /// The tree at the start didn't match the end of the session's previous
    /// turn: `files` includes edits made between the two.
    #[serde(default)]
    pub between_turns: bool,
}

impl TurnChanges {
    pub const MAX_FILES: usize = 200;

    /// Lines added and removed over every listed file (binary files count for none).
    pub fn totals(&self) -> (i64, i64) {
        self.files.iter().fold((0, 0), |(a, r), f| (a + f.added.unwrap_or(0), r + f.removed.unwrap_or(0)))
    }

    /// Files this session's own edit tools touched.
    pub fn authored(&self) -> usize {
        self.files.iter().filter(|f| f.authored).count()
    }
}

/// One file a turn changed.
#[derive(Clone, Debug, Default, Serialize, Deserialize, PartialEq, Eq)]
pub struct FileChange {
    /// Relative to the workspace root.
    pub path: String,
    /// Where it was, for a rename.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub old_path: Option<String>,
    pub status: ChangeStatus,
    /// Lines added; `None` for a binary file.
    pub added: Option<i64>,
    pub removed: Option<i64>,
    /// One of this session's edit tools touched it during the turn (a file
    /// a shell command changed, or another agent did, is not authored).
    #[serde(default)]
    pub authored: bool,
}

#[derive(Clone, Copy, Debug, Default, Serialize, Deserialize, PartialEq, Eq, Hash)]
#[serde(rename_all = "snake_case")]
pub enum ChangeStatus {
    Added,
    #[default]
    Modified,
    Deleted,
    Renamed,
}

impl ChangeStatus {
    /// git's one-letter status.
    pub fn letter(self) -> char {
        match self {
            ChangeStatus::Added => 'A',
            ChangeStatus::Modified => 'M',
            ChangeStatus::Deleted => 'D',
            ChangeStatus::Renamed => 'R',
        }
    }

    /// From git's `--name-status` letter (`R100` → `Renamed`); anything else
    /// (copies, type changes) reads as modified.
    pub fn from_letter(s: &str) -> ChangeStatus {
        match s.chars().next() {
            Some('A') => ChangeStatus::Added,
            Some('D') => ChangeStatus::Deleted,
            Some('R') => ChangeStatus::Renamed,
            _ => ChangeStatus::Modified,
        }
    }
}

/// Where a pane session's turn stands, for hooks that run once per event
/// (local-only).  `open` while a turn runs: `before_*` is its checkpoint.
#[derive(Clone, Debug, Default, PartialEq, Eq)]
pub struct TurnMark {
    pub session_id: String,
    /// The current (open) or last turn.
    pub ordinal: i64,
    pub open: bool,
    pub before_commit: Option<String>,
    pub before_tree: Option<String>,
    /// The tree the previous turn ended with.
    pub last_after_tree: Option<String>,
    pub user_text: String,
    /// Files this turn's edit tools named (absolute paths).
    pub authored: Vec<String>,
    pub tool_calls: i64,
    /// Unix milliseconds.
    pub started_at: i64,
}

/// A projected `turn` envelope.
#[derive(Clone, Debug, Serialize, Deserialize, PartialEq, Eq)]
pub struct Turn {
    /// The envelope id.
    pub id: String,
    pub thread_id: String,
    pub session_id: String,
    pub from_pubkey: String,
    pub created_at: u64,
    pub summary: TurnSummary,
}

/// Input for [`crate::Store::update_session`].  Every `None` leaves the field alone.
#[derive(Clone, Debug, Default, PartialEq, Eq)]
pub struct SessionUpdate {
    pub state: Option<SessionState>,
    pub harness_session_id: Option<String>,
    pub transcript_path: Option<String>,
    /// `(rex_session_id, rex_window_id, rex_block_id)`; sets all three.
    pub rex: Option<(Option<String>, Option<String>, Option<String>)>,
    /// The mode was switched mid-session (Shift+Tab in the thread view).
    pub runtime_mode: Option<RuntimeMode>,
}

/// Input for [`crate::Store::record_status`]; also the JSON content of a kind-20 envelope.
#[derive(Clone, Debug, Default, Serialize, Deserialize, PartialEq, Eq)]
pub struct StatusReport {
    /// Unknown text in an old envelope reads as [`StatusState::Idle`].
    #[serde(default, deserialize_with = "lenient::or_default")]
    pub state: StatusState,
    /// Unknown text in an old envelope reads as `None`.
    #[serde(
        default,
        deserialize_with = "lenient::or_none",
        skip_serializing_if = "Option::is_none"
    )]
    pub kind: Option<BlockedKind>,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub title: Option<String>,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub msg: Option<String>,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub progress: Option<u8>,
}

/// Live status of a session.
#[derive(Clone, Debug, Serialize, Deserialize, PartialEq, Eq)]
pub struct Status {
    pub session_id: String,
    pub thread_id: String,
    pub state: StatusState,
    pub kind: Option<BlockedKind>,
    pub title: Option<String>,
    pub msg: Option<String>,
    pub progress: Option<u8>,
    pub updated_at: i64,
}

impl Status {
    /// Rank for "most urgent": blocked > error > working > done > idle.
    pub fn urgency(&self) -> u8 {
        self.state.urgency()
    }
}

/// Accumulated token usage of one session (or, from
/// [`crate::Store::thread_usage`], of a whole thread with `session_id = ""`).
#[derive(Clone, Debug, Default, Serialize, Deserialize, PartialEq)]
pub struct Usage {
    pub session_id: String,
    pub input_tokens: i64,
    pub output_tokens: i64,
    pub cache_read_tokens: i64,
    pub cache_write_tokens: i64,
    pub turns: i64,
    pub cost_usd_est: f64,
    pub updated_at: i64,
}

impl Usage {
    /// The headline: input, cache writes and output. Cache reads, which
    /// re-read the whole conversation on every call, are [`Usage::cache_read`].
    pub fn tokens(&self) -> i64 {
        self.input_tokens + self.cache_write_tokens + self.output_tokens
    }

    /// Tokens read back from the prompt cache, shown beside the headline.
    pub fn cache_read(&self) -> i64 {
        self.cache_read_tokens
    }
}

/// What one [`crate::Store::add_usage`] call adds.
#[derive(Clone, Debug, Default, PartialEq)]
pub struct UsageDelta {
    /// Input not read from the prompt cache (cache reads and writes are
    /// their own counts, never included here).
    pub input_tokens: i64,
    /// Output, reasoning included.
    pub output_tokens: i64,
    pub cache_read_tokens: i64,
    pub cache_write_tokens: i64,
    /// The part of `output_tokens` spent reasoning.
    pub reasoning_tokens: i64,
    pub turns: i64,
    /// The harness's own figure when it reports one, else an estimate.
    pub cost_usd_est: f64,
    /// The model that did most of the work.
    pub model: Option<String>,
}

/// One deduplicated API call from a verified local harness log.
#[derive(Clone, Debug, PartialEq)]
pub struct NativeUsage {
    pub id: String,
    pub at: i64,
    pub delta: UsageDelta,
}

/// Token counts and cost summed over some window.
#[derive(Clone, Debug, Default, Serialize, Deserialize, PartialEq)]
pub struct UsageTotals {
    pub input_tokens: i64,
    pub output_tokens: i64,
    pub cache_read_tokens: i64,
    pub cache_write_tokens: i64,
    pub reasoning_tokens: i64,
    pub turns: i64,
    pub cost_usd: f64,
}

impl UsageTotals {
    /// The headline: input, cache writes and output. Cache reads, which
    /// re-read the whole conversation on every call, are
    /// [`UsageTotals::cache_read`].
    pub fn tokens(&self) -> i64 {
        self.input_tokens + self.cache_write_tokens + self.output_tokens
    }

    /// Tokens read back from the prompt cache, shown beside the headline.
    pub fn cache_read(&self) -> i64 {
        self.cache_read_tokens
    }
}

/// What one agent (or one thread) spent: in the last hour, the last 24
/// hours, and ever.
#[derive(Clone, Debug, Default, Serialize, Deserialize, PartialEq)]
pub struct UsageWindows {
    /// The agent's public key, or the thread id.
    pub key: String,
    pub last_hour: UsageTotals,
    pub last_day: UsageTotals,
    pub total: UsageTotals,
    /// When it last spent anything (Unix seconds).
    pub last_at: i64,
}

str_enum! {
    /// One of a plan's usage windows, as harnesses report them.
    LimitWindow {
        /// The rolling five hours (Claude's and Codex's session limit).
        FiveHour => "five_hour",
        Week => "week",
        /// Free and lower plans' monthly allowance.
        Month => "month",
    }
}

impl LimitWindow {
    /// The window lasting `mins` minutes.
    pub fn from_minutes(mins: u64) -> LimitWindow {
        if mins >= 28 * 24 * 60 {
            LimitWindow::Month
        } else if mins >= 7 * 24 * 60 {
            LimitWindow::Week
        } else {
            LimitWindow::FiveHour
        }
    }

    /// As few characters as say it: `5h`, `wk`, `mo`.
    pub fn short(self) -> &'static str {
        match self {
            LimitWindow::FiveHour => "5h",
            LimitWindow::Week => "wk",
            LimitWindow::Month => "mo",
        }
    }
}

/// How much of a plan window a harness's account has used, as it last said.
/// Local-only: it describes an account signed in on this machine.
#[derive(Clone, Debug, Serialize, Deserialize, PartialEq)]
pub struct PlanLimit {
    pub harness: Harness,
    /// Which of the harness's accounts: `""` when there is just the one.
    pub account: String,
    /// The agents that last reported for this account (public keys, sorted).
    pub agents: Vec<String>,
    pub window: LimitWindow,
    /// 0–100.
    pub used_pct: f64,
    /// When the window starts over (Unix seconds).
    pub resets_at: Option<i64>,
    pub updated_at: i64,
}

/// How full a session's context window is, as its harness last said.
#[derive(Clone, Debug, Serialize, Deserialize, PartialEq, Eq)]
pub struct SessionContext {
    pub session_id: String,
    pub used: i64,
    pub size: i64,
    pub updated_at: i64,
}

/// One usage envelope, kept for 24 hours.
#[derive(Clone, Debug, Serialize, Deserialize, PartialEq, Eq)]
pub struct UsageSample {
    pub session_id: String,
    pub at: i64,
    pub input_tokens: i64,
    pub output_tokens: i64,
}

/// Everything the dashboard shows about one thread.
#[derive(Clone, Debug, Serialize, Deserialize, PartialEq)]
pub struct ThreadSummary {
    pub thread: Thread,
    pub projects: Vec<ThreadProject>,
    pub participants: Vec<Participant>,
    pub sessions_total: i64,
    /// Sessions not yet ended, newest first.
    pub sessions_live: Vec<Session>,
    /// Distinct agent pubkeys across all sessions, sorted.
    pub agents: Vec<String>,
    /// Distinct environment labels across all sessions, sorted.
    pub environments: Vec<String>,
    /// Sum over all sessions (`session_id = ""`).
    pub usage: Usage,
    /// Most urgent status among live sessions: blocked > error > working > done > idle.
    pub live: Option<Status>,
}

/// Filter for [`crate::Store::list_threads`].  Every `None` means "any".
#[derive(Clone, Debug, Default, PartialEq, Eq)]
pub struct ThreadFilter {
    pub states: Option<Vec<ThreadState>>,
    /// Threads with at least one session by this agent.
    pub agent_pubkey: Option<String>,
    /// Threads this pubkey participates in.
    pub participant: Option<String>,
    /// Threads with this repository attached.
    pub repo_key: Option<String>,
    pub limit: Option<usize>,
}

/// Filter for [`crate::Store::list_sessions`].  Every `None` means "any".
#[derive(Clone, Debug, Default, PartialEq, Eq)]
pub struct SessionFilter {
    pub thread_id: Option<String>,
    pub agent_pubkey: Option<String>,
    pub environment_id: Option<String>,
    pub states: Option<Vec<SessionState>>,
    pub limit: Option<usize>,
}
