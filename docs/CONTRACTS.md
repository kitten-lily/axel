# Cross-crate API contracts (P0)

Each crate is owned by one implementer. Other crates code against the signatures
below. If you must deviate, keep the name and change the body, not the shape.
All pubkeys cross crate boundaries as **base58 strings** (32-byte Ed25519 pubkeys);
only `axel-identity`/`axel-inbox` handle raw bytes.

## axel-identity

```rust
pub struct PublicKey(pub [u8; 32]);                 // Display/FromStr = base58
pub struct Keypair { /* ed25519_dalek::SigningKey, zeroized on drop */ }
impl Keypair {
    pub fn generate() -> Keypair;                   // getrandom::fill + SigningKey::from_bytes
    pub fn from_secret_bytes(b: &[u8; 32]) -> Keypair;
    pub fn public(&self) -> PublicKey;
    pub fn sign(&self, msg: &[u8]) -> [u8; 64];
    pub fn secret_bytes(&self) -> zeroize::Zeroizing<[u8; 32]>;
}
impl PublicKey { pub fn verify(&self, msg: &[u8], sig: &[u8; 64]) -> Result<(), Error>; /* verify_strict */ }

// attestation (port of Buzz nip_oa.rs): domain "axel:agent-auth:v1:"
pub struct AuthTag { pub owner: PublicKey, pub conditions: String, pub sig: [u8; 64] }
pub fn attest(owner: &Keypair, agent: &PublicKey, conditions: &str) -> Result<AuthTag, Error>;
pub fn verify_attestation(tag: &AuthTag, agent: &PublicKey) -> Result<(), Error>;
impl AuthTag { pub fn to_tag(&self) -> Vec<String> /* ["auth", owner_b58, conditions, sig_hex] */; pub fn from_tag(&[String]) -> Result<Self, Error>; }

// keystore: keychain (service "axel", user "secrets", one JSON blob) with 0600 file fallback at ~/.axel/secrets.json
pub struct Keystore { /* backend */ }
impl Keystore {
    pub fn open() -> Result<Keystore, Error>;                       // default location
    pub fn open_at(fallback_file: std::path::PathBuf, use_keychain: bool) -> Result<Keystore, Error>;
    pub fn owner(&self) -> Result<Keypair, Error>;                  // creates on first call
    pub fn put_agent(&self, kp: &Keypair) -> Result<(), Error>;      // entry "agent:<b58>"; write then read-back verify
    pub fn agent(&self, pk: &PublicKey) -> Result<Option<Keypair>, Error>;
    pub fn remove_agent(&self, pk: &PublicKey) -> Result<(), Error>;
}
pub enum Error { ... }  // thiserror
```

## axel-inbox

```rust
pub mod kind { pub const NOTE: u32 = 1; pub const TASK: u32 = 2; pub const PERMISSION_REQUEST: u32 = 10;
  pub const PERMISSION_REPLY: u32 = 11; pub const QUESTION: u32 = 12; pub const ANSWER: u32 = 13;
  pub const STATUS: u32 = 20; pub const HANDOFF: u32 = 30; pub const SCHEDULE: u32 = 124 /* "schedule"; no t tag */;
  pub fn name(k: u32) -> &'static str; }

#[derive(Clone, Debug, Serialize, Deserialize, PartialEq, Eq)]
pub struct Envelope { pub id: String /*hex sha256*/, pub from: String /*b58*/, pub created_at: u64,
                      pub kind: u32, pub tags: Vec<Vec<String>>, pub content: String, pub sig: String /*hex*/ }
pub struct EnvelopeBuilder { .. }
impl EnvelopeBuilder {
    pub fn new(kind: u32, content: impl Into<String>) -> Self;
    pub fn created_at(self, ts: u64) -> Self;           // default: now
    pub fn mention(self, pk_b58: &str) -> Self;         // ["p", pk]
    pub fn thread(self, thread_id: &str) -> Self;       // ["t", id]
    pub fn reply_to(self, root: &str, parent: &str) -> Self; // NIP-10 style ["e",root,"","root"],["e",parent,"","reply"]
    pub fn tag(self, tag: Vec<String>) -> Self;
    pub fn sign(self, kp: &axel_identity::Keypair) -> Result<Envelope, Error>;
}
impl Envelope {
    pub fn verify(&self) -> Result<(), Error>;          // recompute id, verify_strict sig over id bytes
    pub fn mentions(&self) -> Vec<&str>;                // p tags
    pub fn thread_id(&self) -> Option<&str>;            // first t tag
    pub fn root(&self) -> Option<&str>; pub fn parent(&self) -> Option<&str>;
}
pub fn canonical_bytes(from: &str, created_at: u64, kind: u32, tags: &[Vec<String>], content: &str) -> Vec<u8>;

// mentions (port of Buzz mentions.rs): "@atlas please review" -> ["p", atlas_pk]
pub struct Profile { pub pubkey: String, pub name: String }
pub fn resolve_mentions(text: &str, profiles: &[Profile]) -> Vec<String>;  // deduped pubkeys, cap 50, skips code spans
```

## axel-config

```rust
pub struct Harness { pub kind: HarnessKind, pub command: Option<String>, pub args: Vec<String> }
pub enum HarnessKind { Claude, Codex, Opencode, Hermes, Custom }
pub struct AgentProfile { pub id: String, pub name: Option<String>, pub harness: Harness, pub model: Option<String>,
    pub skills: Vec<String>, pub prompt: Option<String>, pub allowed_tools: Vec<String>, pub disallowed_tools: Vec<String>,
    pub args: Vec<String>, pub color: Option<String>, pub pubkey: Option<String>, pub api: Option<ApiConfig> }
pub struct ApiConfig { pub protocol: Option<String>, pub provider: Option<String>, pub base_url: Option<String>, pub api_key_env: Option<String> }
pub enum SkillSource { Dir(PathBuf), GitHub(GitHubSkills) }   // skills.sh links, owner/repo/skill, github:owner/repo[@ref]
pub struct GitHubSkills { pub owner: String, pub repo: String, pub skill: Option<String>, pub git_ref: Option<String> }
pub struct WorkspaceConfig { pub workspace: Option<String>, pub skills: Vec<SkillSource>,
    pub body: String /* markdown after frontmatter */, pub path: Option<PathBuf> }   // no agents: they live in the store
impl WorkspaceConfig {
    pub fn load(dir: &Path) -> Result<Option<WorkspaceConfig>, Error>;   // reads dir/AXEL.md, None if absent
    pub fn parse(text: &str) -> Result<WorkspaceConfig, Error>;
    pub fn template(workspace_name: &str) -> String;
}
pub struct Skill { pub name: String, pub path: PathBuf, pub description: Option<String>, pub always: bool /* frontmatter `always: true` */ }
pub fn standing_skills(global: Option<&Path>) -> Result<Vec<Skill>, Error>;  // global skills with always: true, inlined in every session's system prompt
pub fn find_all_skills(sources: &[SkillSource], global: Option<&Path>) -> Result<indexmap::IndexMap<String, Skill>, Error>;  // directories only
pub fn find_skills(roots: &[remote::SkillRoot], global: Option<&Path>) -> Result<indexmap::IndexMap<String, Skill>, Error>;  // dirs, then remote, then global
pub mod remote {   // AXEL.lock pins each remote source to a commit; cache <cache>/github/<owner>/<repo>/<commit>/
    pub struct Lock { pub skills: BTreeMap<String, String> }   // GitHubSkills::key() → commit
    pub enum SkillRoot { Dir(PathBuf), Files(Vec<PathBuf>) }
    pub fn resolve(config: &WorkspaceConfig, cache: &Path) -> Resolved;   // pins new sources, never moves a pin
    pub fn check_updates(config: &WorkspaceConfig, cache: &Path) -> (Lock, Vec<Update>, Vec<String>);
}
pub fn resolve_skills(requested: &[String], all: &IndexMap<String, Skill>) -> Vec<Skill>;  // "*" = all
pub mod drivers {
    pub trait SkillDriver { fn install(&self, project: &Path, skills: &[Skill]) -> Result<(), Error>; fn cleanup(&self, project: &Path) -> Result<(), Error>; fn install_context(&self, project: &Path, axel_md: &Path) -> Result<bool, Error> /* false: the project has its own context file */; }
    pub fn for_harness(kind: HarnessKind) -> Option<Box<dyn SkillDriver>>;
    pub mod hermes {
        pub struct HermesDriver;
        pub fn project_root(dir: &Path) -> Option<PathBuf>;  // nearest .git directory or worktree file
        pub fn project_is_trusted(root: &Path, work_dir: &Path) -> bool; // read-only Hermes config lookup
    }
}
pub mod launch {
    pub struct LaunchSpec { pub program: String, pub args: Vec<String>, pub env: Vec<(String, String)> }
    pub fn build(profile: &AgentProfile, prompt: Option<&str>) -> LaunchSpec;  // claude: --model, --allowedTools...; codex: -c project_doc_fallback_filenames=...; hermes: chat --query=<prompt> for interactive panes with a first prompt; custom: command
}
pub mod git { pub fn repo_root(dir: &Path) -> Option<PathBuf>; pub fn current_branch(dir: &Path) -> Option<String>;
    pub fn ensure_worktree(repo: &Path, branch: &str, dest: &Path) -> Result<PathBuf, Error>; pub fn restore_worktree(repo: &Path, branch: &str, dest: &Path) -> Result<PathBuf, Error>;  // local branch, then cached tracking refs, then fetch
    pub fn restore_worktree_with_progress(repo: &Path, branch: &str, dest: &Path, on_fetch: impl FnMut(&str, &str)) -> Result<PathBuf, Error>;  // remote and branch before each fetch
    pub fn list_worktrees(repo: &Path) -> Result<Vec<(PathBuf, String)>, Error>; }
```

## axel-store (event log + projections; depends on axel-identity and axel-inbox)

```rust
pub struct Store { conn: rusqlite::Connection }
pub fn schema_backup_path(db: &Path, version: i64) -> PathBuf;   // <db>.v<version>.bak
pub const SCHEMA_BACKUPS_KEPT_MAX: usize;                       // 2
impl Store {
    pub fn default_path() -> PathBuf;                       // $AXEL_DB, $AXEL_HOME/axel.db, ~/.axel/axel.db
    pub fn open(path: &Path) -> Result<Store, Error>; pub fn open_default() -> Result<Store, Error>; pub fn open_memory() -> Result<Store, Error>;
    // open never loses data (ADR 0011): copies to schema_backup_path(path, v) before upgrading from v;
    // a newer database → SchemaTooNew { found, supported, backup } untouched; a migration recorded with
    // another build's fingerprint → SchemaDiverged untouched; orphaned -wal/-shm are renamed, not reused.
    pub fn schema_version(&self) -> Result<i64, Error>;     // PRAGMA user_version now (another process may have migrated since open)
    pub fn check_schema(&self) -> Result<(), Error>;        // SchemaUpgraded { found, supported } once user_version > SCHEMA_VERSION; latched:
    // from then on it fails without reading. Every store write (write_tx, append, the local-column writers) runs
    // it inside its BEGIN IMMEDIATE, under the write lock, so a migration can't commit between the check and the
    // write: a process older than the database never writes with stale SQL (issue #26). Reads are not guarded.

    // ---- the log ----
    pub fn append(&self, env: &Envelope) -> Result<Appended, Error>;   // verify sig; INSERT OR IGNORE into events; authorize; project. Idempotent.
    pub fn append_all(&self, envs: &[Envelope], keep: impl FnMut(&Envelope) -> Result<bool, Error>) -> Result<Vec<Option<Appended>>, Error>;
    // append for each, in order, in one transaction; each touched thread replayed once at the end (every thread once
    // if a link or announcement changed who may sign). keep is asked right before each is stored (None = not stored).
    // Outcomes are read after the replays. Any error stores nothing. More than 10 000 envelopes → Invalid.
    pub fn events_since(&self, cursor: i64, limit: usize) -> Result<Vec<(i64 /*seq*/, Envelope)>, Error>;   // for sync
    pub fn thread_events(&self, thread_id: &str) -> Result<Vec<Envelope>, Error>;                            // (created_at, id) order
    pub fn rebuild_projections(&self) -> Result<(), Error>;                                                   // replay the whole log

    // ---- typed writers: build + sign + append + project ----
    pub fn create_thread(&self, signer: &Keypair, title: &str, intent: &str, parent: Option<(&str, Relationship)>) -> Result<Thread, Error>;   // thread_id = envelope id; signer becomes owner participant
    pub fn update_thread(&self, signer: &Keypair, thread_id: &str, title: Option<&str>, state: Option<ThreadState>) -> Result<(), Error>;
    pub fn attach_project(&self, signer: &Keypair, thread_id: &str, repo_key: Option<&str>, path_hint: &Path, ws: &ThreadWorkspace) -> Result<(), Error>;
    pub fn detach_project(&self, signer: &Keypair, thread_id: &str, repo_key_or_path: &str) -> Result<(), Error>;
    pub fn add_participant(&self, signer: &Keypair, thread_id: &str, pubkey: &str, role: ParticipantRole) -> Result<(), Error>;
    pub fn start_session(&self, signer: &Keypair, s: &NewSession) -> Result<Session, Error>;    // session_id = new ULID; signer = the agent (or owner on its behalf)
    pub fn update_session(&self, signer: &Keypair, session_id: &str, u: &SessionUpdate) -> Result<(), Error>;
    pub fn end_session(&self, signer: &Keypair, session_id: &str, reason: Option<&str>) -> Result<(), Error>;
    pub fn record_status(&self, signer: &Keypair, session_id: &str, s: &StatusReport) -> Result<(), Error>;
    pub fn add_usage(&self, signer: &Keypair, session_id: &str, delta: &UsageDelta, transcript_offset: Option<u64>) -> Result<Usage, Error>;   // transcript_offset is LOCAL (sessions.transcript_offset), not in the envelope
    pub fn post(&self, env: &Envelope) -> Result<(), Error>;   // alias of append for notes/requests/replies built elsewhere

    // ---- projections: reads ----
    pub fn get_thread(&self, id: &str) -> Result<Option<Thread>, Error>;
    pub fn list_threads(&self, f: ThreadFilter) -> Result<Vec<Thread>, Error>;          // updated_at desc
    pub fn thread_summary(&self, id: &str) -> Result<Option<ThreadSummary>, Error>;
    pub fn thread_summaries(&self, f: ThreadFilter) -> Result<Vec<ThreadSummary>, Error>;
    pub fn thread_projects(&self, thread_id: &str) -> Result<Vec<ThreadProject>, Error>;
    pub fn participants(&self, thread_id: &str) -> Result<Vec<Participant>, Error>;
    pub fn get_session(&self, id: &str) -> Result<Option<Session>, Error>;
    pub fn list_sessions(&self, f: SessionFilter) -> Result<Vec<Session>, Error>;       // started_at desc
    pub fn latest_session_for_agent(&self, pubkey: &str) -> Result<Option<Session>, Error>;
    pub fn status(&self, session_id: &str) -> Result<Option<Status>, Error>; pub fn statuses(&self) -> Result<Vec<Status>, Error>;   // non-ended sessions only
    pub fn usage(&self, session_id: &str) -> Result<Option<Usage>, Error>; pub fn usages(&self) -> Result<Vec<Usage>, Error>;
    pub fn thread_usage(&self, thread_id: &str) -> Result<Usage, Error>;                 // sum over sessions; session_id = ""
    pub fn usage_samples(&self, session_id: Option<&str>, since: i64) -> Result<Vec<UsageSample>, Error>;
    pub fn thread_usage_samples(&self, thread_id: &str, since: i64) -> Result<Vec<UsageSample>, Error>;
    // inbox (unchanged semantics, over the events table)
    pub fn inbox(&self, pubkey: &str, limit: usize) -> Result<Vec<Envelope>, Error>;
    pub fn unread_count(&self, pubkey: &str) -> Result<u64, Error>;
    pub fn mark_read(&self, pubkey: &str, through_created_at: u64, through_id: &str) -> Result<(), Error>;
    pub fn pending_requests(&self) -> Result<Vec<Envelope>, Error>;
    pub fn replies_to(&self, id: &str) -> Result<Vec<Envelope>, Error>;
    pub fn thread_messages(&self, thread_id: &str) -> Result<Vec<Envelope>, Error>;      // kinds < 100 only

    // ---- local-only ----
    pub fn local_environment(&self) -> Result<Environment, Error>; pub fn set_environment_rex_host(&self, id: &str, host: &str) -> Result<(), Error>;
    pub fn upsert_project(&self, env_id: &str, path: &Path, repo_key: Option<&str>) -> Result<Project, Error>;
    pub fn recent_projects(&self, limit: usize) -> Result<Vec<Project>, Error>; pub fn get_project(&self, id: &str) -> Result<Option<Project>, Error>;
    pub fn project_by_repo_key(&self, env_id: &str, key: &str) -> Result<Option<Project>, Error>;
    pub fn insert_agent(&self, a: &NewAgent) -> Result<Agent, Error>; pub fn list_agents(&self) -> Result<Vec<Agent>, Error>;
    pub fn agent_by_name(&self, n: &str) -> Result<Option<Agent>, Error>; pub fn agent_by_pubkey(&self, pk: &str) -> Result<Option<Agent>, Error>;
    pub fn touch_agent(&self, pk: &str) -> Result<(), Error>; pub fn archive_agent(&self, pk: &str) -> Result<(), Error>;
    pub fn touch_agent(&self, pk: &str) -> Result<(), Error>; pub fn rename_agent(&self, pk: &str, name: &str) -> Result<(), Error>;   // key, policy, history stay; running sessions keep the old name
    pub fn touch_agent(&self, pk: &str) -> Result<(), Error>; pub fn set_agent_profile(&self, pk: &str, skills: Option<&[String]>, prompt: Option<&str>, color: Option<AgentColor>) -> Result<(), Error>;   // each Some replaces; "" clears the prompt
    pub fn set_agent_effort(&self, pk: &str, effort: Option<Effort>) -> Result<(), Error>;   // None: the harness's own default; sessions started afterwards see it
    pub fn known_identity_name(&self, pubkey: &str) -> Result<Option<String>, Error>;   // agent name, or participant display if known
    pub fn set_plan_limit(&self, harness: &Harness, account: &str, window: LimitWindow, used_pct: f64, resets_at: Option<i64>) -> Result<(), Error>;   // replaces that window's row; used_pct clamped to 0–100; account "": the harness's one account
    pub fn clear_plan_limit(&self, harness: &Harness, account: &str, window: LimitWindow) -> Result<(), Error>;   // the plan no longer has that window (Antigravity's `disabled`)
    pub fn set_plan_account(&self, harness: &Harness, agent: &str, account: &str) -> Result<(), Error>;   // the agent reports for that account now; an account left with no agent has its windows forgotten
    pub fn plan_limits(&self) -> Result<Vec<PlanLimit>, Error>;   // by harness, then account, then 5h, wk, mo
}

pub struct Appended { pub inserted: bool, pub projected: bool, pub rejected_reason: Option<String> }
#[derive(Clone, Copy, Debug, PartialEq, Eq, Serialize, Deserialize)] #[serde(rename_all="snake_case")] pub enum ThreadState { Open, Done, Archived }
#[derive(Clone, Copy, Debug, PartialEq, Eq, Serialize, Deserialize)] #[serde(rename_all="snake_case")] pub enum SessionState { Starting, Running, Blocked, Idle, Ended }
#[derive(Clone, Copy, Debug, PartialEq, Eq, Serialize, Deserialize)] #[serde(rename_all="snake_case")] pub enum WorkspaceKind { InPlace, Worktree, Scratch }
#[derive(Clone, Copy, Debug, PartialEq, Eq, Serialize, Deserialize)] #[serde(rename_all="snake_case")] pub enum ParticipantRole { Owner, Member, Agent }
// Every closed set is an enum.  All of the above and below derive Clone, Copy, Debug, PartialEq, Eq, Hash, Serialize, Deserialize
// (snake_case), and have `as_str()`, `FromStr` (Err = Error::Corrupt), `Display` (honours padding) and `const ALL`.
// DB columns stay TEXT and convert at the boundary; text a build does not know reads as the default (or None), never as an error.
#[derive(Default)] pub enum RuntimeMode { #[default] Autopilot, Edits, Supervised, Plan }
#[derive(Default)] pub enum StatusState { #[default] Idle, Working, Done, Blocked, Error }   // OSC 7501 states minus `clear`; `urgency()`: blocked > error > working > done > idle
pub enum BlockedKind { Permission, Question, Auth }
pub enum Relationship { Fork, Subagent, Delegation }
pub enum AgentColor { Purple, Yellow, Red, Green, Blue, Gray, Orange }                      // the TUI's seven agent colours, in cycle order
pub enum Effort { Low, Medium, High, Xhigh, Max }                                           // how hard an agent's model thinks; an agent without one runs at its harness's default
// Not Copy and no ALL: parsing never fails (anything that is not a builtin is Custom).  Serialised as the builtin name or the custom command.
#[derive(Clone, Debug, Default, PartialEq, Eq, Hash)] pub enum Harness { #[default] Claude, Codex, Opencode, Goose, Cursor, Pi, Omp, Devin, Grok, Kimi, Amp, Hermes, Openclaw, Antigravity, Custom(String) }
impl Harness { pub const BUILTIN: [Harness; 14]; pub fn as_str(&self) -> &str; pub fn parse(s: &str) -> Harness; pub fn is_builtin(&self) -> bool; pub fn install(&self) -> &str; pub fn login(&self) -> String /* one-line hint shown when it isn't logged in */; }   // FromStr<Err = Infallible>, Display, Serialize/Deserialize as a string
impl Harness {   // capabilities (ADR 0007)
    pub fn native_effort(&self, effort: Effort) -> Option<&'static str>;                    // the harness CLI's own word for the level: claude, pi and hermes all five; codex, grok and antigravity all but max; others None
    pub fn pane_effort_args(&self, effort: Effort) -> Option<Vec<String>>;                  // claude --effort L; codex -c model_reasoning_effort=L; pi --thinking L; grok --reasoning-effort L; hermes --reasoning L; antigravity --effort L; None = this pane cannot apply it
    pub fn has_builtin_adapter(&self) -> bool;                                              // claude and codex: their ACP adapter is inside `axel` and takes the effort in `_meta.axel.effort`
    pub fn plan_limits_command(&self) -> Option<(&'static [&'static str], &'static str)>;   // (args, plan prefix) when the harness CLI can be asked for plan limits (`agy` → `(["--print", "/usage"], "agy")`); others None
}
pub struct Thread { pub id: String, pub title: String, pub intent: String, pub state: ThreadState, pub created_by: String, pub parent_thread_id: Option<String>, pub relationship: Option<Relationship>, pub created_at: i64, pub updated_at: i64, pub done_at: Option<i64> }
pub struct ThreadWorkspace { pub kind: WorkspaceKind, pub branch: Option<String>, pub worktree_path: Option<PathBuf> }  // kind Worktree with branch Some and worktree_path None: the branch a remote job works on (`thread new --host H --worktree B`); nothing is checked out here until it syncs back
pub struct ThreadProject { pub thread_id: String, pub repo_key: Option<String>, pub path_hint: PathBuf, pub workspace: ThreadWorkspace, pub local_project_id: Option<String> /* resolved on this replica by repo_key or path */, pub added_at: i64 }
pub struct Participant { pub thread_id: String, pub pubkey: String, pub role: ParticipantRole, pub added_by: String, pub added_at: i64 }
pub struct Session { pub id: String, pub thread_id: String, pub agent_pubkey: String, pub environment_id: String, pub environment_label: String, pub project_repo_key: Option<String>, pub harness: Harness, pub runtime_mode: RuntimeMode, pub harness_session_id: Option<String>, pub transcript_path: Option<String>, pub transcript_offset: i64, pub resumed_from: Option<String>, pub rex_session_id: Option<String>, pub rex_window_id: Option<String>, pub rex_block_id: Option<String>, pub state: SessionState, pub started_at: i64, pub ended_at: Option<i64>, pub ended_reason: Option<String> }
pub struct NewSession { pub thread_id: String, pub agent_pubkey: String, pub environment_id: String, pub environment_label: String, pub project_repo_key: Option<String>, pub harness: Harness, pub runtime_mode: RuntimeMode, pub resumed_from: Option<String> }
#[derive(Default)] pub struct SessionUpdate { pub state: Option<SessionState>, pub harness_session_id: Option<String>, pub transcript_path: Option<String>, pub rex: Option<(Option<String>, Option<String>, Option<String>)> }
pub struct StatusReport { pub state: StatusState, pub kind: Option<BlockedKind>, pub title: Option<String>, pub msg: Option<String>, pub progress: Option<u8> }   // kind-20 JSON: same snake_case strings as before; unknown text reads as Idle / None
pub struct Status { pub session_id: String, pub thread_id: String, pub state: StatusState, pub kind: Option<BlockedKind>, pub title: Option<String>, pub msg: Option<String>, pub progress: Option<u8>, pub updated_at: i64 }
pub struct Usage { pub session_id: String, pub input_tokens: i64, pub output_tokens: i64, pub cache_read_tokens: i64, pub cache_write_tokens: i64, pub turns: i64, pub cost_usd_est: f64, pub updated_at: i64 }
#[derive(Default)] pub struct UsageDelta { .. as before .. }
pub struct UsageSample { pub session_id: String, pub at: i64, pub input_tokens: i64, pub output_tokens: i64 }
pub enum LimitWindow { FiveHour, Week, Month }   // "five_hour", "week", "month"; short(): 5h, wk, mo
pub struct PlanLimit { pub harness: Harness, pub account: String /* "": the one account */, pub agents: Vec<String> /* pubkeys reporting for it, sorted */, pub window: LimitWindow, pub used_pct: f64 /* 0–100 */, pub resets_at: Option<i64>, pub updated_at: i64 }   // local-only: an account signed in here
pub struct ThreadSummary { pub thread: Thread, pub projects: Vec<ThreadProject>, pub participants: Vec<Participant>, pub sessions_total: i64, pub sessions_live: Vec<Session> /* non-ended */, pub agents: Vec<String>, pub environments: Vec<String /*labels*/>, pub usage: Usage, pub live: Option<Status> /* most urgent: blocked > error > working > done > idle */ }
#[derive(Default)] pub struct ThreadFilter { pub states: Option<Vec<ThreadState>>, pub agent_pubkey: Option<String>, pub participant: Option<String>, pub repo_key: Option<String>, pub limit: Option<usize> }
#[derive(Default)] pub struct SessionFilter { pub thread_id: Option<String>, pub agent_pubkey: Option<String>, pub environment_id: Option<String>, pub states: Option<Vec<SessionState>>, pub limit: Option<usize> }
pub struct Agent { pub pubkey: String, pub name: String, pub harness: Harness, pub model: Option<String>, pub effort: Option<Effort>, pub skills: Vec<String>, pub prompt: Option<String>, pub color: Option<AgentColor>, pub runtime_mode: RuntimeMode, pub auth_tag: Option<Vec<String>>, pub created_at: i64, pub last_seen_at: Option<i64>, pub archived_at: Option<i64> }
#[derive(Default)] pub struct NewAgent { pub pubkey: String, pub name: String, pub harness: Harness, pub model: Option<String>, pub effort: Option<Effort>, pub skills: Vec<String>, pub prompt: Option<String>, pub color: Option<AgentColor>, pub runtime_mode: RuntimeMode, pub auth_tag: Option<Vec<String>> }
// Environment and Project(+repo_key) unchanged.
```

Claude Code agents can select a machine-local configuration directory with
`agent new --claude-config-dir DIR` or `agent edit --claude-config-dir DIR`.
An explicit `default` selects Claude Code's ordinary login and settings.
`agent edit --inherit-claude-config` removes the selection. Axel keys this
setting by agent public key so renames preserve it. It applies to both pane
and managed launches. Agents with an explicit selection run locally.

An agent's reasoning effort is part of its record, beside its model: the nullable `agents.effort`
column (schema v10; NULL, or text this build does not know, is the harness's default). Like the
model it is in no envelope, so it changes no signature and no merge. It reaches a remote host in
the job's agent profile (`JobAgent.effort`), and starting a job sets the agent's effort there to
what the job carries (`None` clears it), even when the host already knows the agent (a host that
predates the field ignores it, and a job without it, or with anything there that is not a level
the host knows, reads as no effort).

Plan limits (`plan_limits`, local-only, keyed `(harness, account, window)`, schema v17) hold each
plan window as a harness last reported it. Claude and Codex rows are keyed by their builtin
harness. Agents of one harness may sign in to different subscriptions, so each row also names the
account (`HostConfig::plan_account`): for Claude, `accountUuid/organizationUuid` from the
agent's Claude state file (its `--claude-config-dir`, else `~/.claude.json`), else that config
directory, else `""`; `""` for every other harness. `plan_accounts` (local-only, keyed
`(harness, agent)`) records the account each agent last reported for; an account no agent reports
for any more is forgotten. With more than one account for a harness, the dashboard names each by
its agents (`claude · adora`); with one, by the harness alone. Harnesses with
a plan-limits command (`Harness::plan_limits_command`, currently Antigravity) report independent
quota buckets, so each bucket is a plan of its own, keyed `Harness::Custom("<prefix> <bucket>")`:
`agy gemini` for "Gemini Models", `agy claude/gpt` for "Claude and GPT models" (lower case, without
"models", "and" as `/`). The key is also the label the dashboard shows; buckets use account `""`. A window
reported as `disabled` is cleared.

Authorization in `append`: kind 100 → always (signer becomes owner). Other thread kinds → signer is a participant of `t`, or an agent whose `agents.auth_tag` owner is a participant, or (kinds 20/21/110–112) signer is one of this replica's own agents. Non-thread kinds (notes etc. without `t`) → always. Rejected envelopes are kept with `rejected_reason` and re-tried by `rebuild_projections`.

## axel-store additions (profiles, instances, linked devices; RFD 0004, ADR 0012)

```rust
// kinds (axel_inbox::kind): OWNER_DEVICE = 120, AGENT_ANNOUNCE = 121, AGENT_PROFILE = 122;
// is_owner_record(k) for 120..130 (on no thread, sent to every device of the owner).
pub const PRINCIPAL_DEPTH_MAX: usize = 4;         // device → owner links authorization walks
str_enum PairingRoute { RexTailscale => "rex_tailscale", Ssh => "ssh", Wireguard => "wireguard", Confirm => "confirm" }
str_enum DeviceOp { Link => "link", Revoke => "revoke", Label => "label" }
pub struct DeviceRecord { pub op: DeviceOp, pub device: String, pub label: String, pub route: Option<PairingRoute>, pub consent: Option<String> }   // kind 120; route and the device's consent required to link
pub struct ProfileWire { pub profile_id, pub owner, pub name, pub harness, pub model, pub effort, pub skills, pub prompt, pub color, pub runtime_mode, pub archived: bool, pub merged_into: Option<String> }  // kind 122; merged_into left out when None
pub const MERGE_CHAIN_MAX: usize = 8;             // merges followed from a profile to the one that survives
impl ProfileWire { pub fn of(p: &AgentProfile, owner: &str) -> ProfileWire; }
pub struct AnnounceWire { pub instance: String, pub profile_id: String, pub auth: Vec<String> }   // kind 121, signed by the device
pub struct AgentProfile { pub profile_id, pub owner: Option<String>, pub name, pub harness, pub model, pub effort, pub skills, pub prompt, pub color, pub runtime_mode, pub created_at, pub updated_at, pub updated_id: Option<String>, pub archived_at, pub merged_into: Option<String> }
impl AgentProfile { pub fn same_definition(&self, other: &AgentProfile) -> bool; }   // harness, model, effort, skills (as a set), prompt, mode; not colour
pub struct Device { pub pubkey: String, pub owner: Option<String>, pub label: String, pub route: Option<PairingRoute>, pub linked_at: i64, pub revoked_at: Option<i64> }
// Agent gains: profile_id: String, owner: Option<String>, device: Option<String> (None = this machine).
// NewAgent gains: profile_id: Option<String> (None = a new profile from its fields), device: Option<String>.
pub enum OwnerRecords { Links, All }              // which owner records a peer gets
impl Store {
    pub fn devices(&self) -> Result<Vec<Device>, Error>; pub fn device(&self, pk: &str) -> Result<Option<Device>, Error>;
    pub fn device_by_label(&self, label: &str, owner: &str) -> Result<Option<Device>, Error>;   // a live link speaking for `owner`
    pub fn principal(&self, key: &str) -> Result<String, Error>;      // the owner `key` speaks for now
    pub fn profile(&self, id: &str) -> Result<Option<AgentProfile>, Error>; pub fn profile_by_name(&self, name: &str) -> Result<Option<AgentProfile>, Error>;
    pub fn profiles(&self) -> Result<Vec<AgentProfile>, Error>; pub fn unsigned_profiles(&self, owner: &str) -> Result<Vec<AgentProfile>, Error>;
    pub fn name_clashes(&self, owner: &str) -> Result<Vec<Vec<AgentProfile>>, Error>;   // names 2+ live profiles of `owner` share; each oldest first
    pub fn merge_profile(&self, from: &str, into: &str, owner: &str) -> Result<(), Error>;   // archive `from`, set merged_into, move its instances; unsigned
    pub fn rename_profile(&self, profile_id: &str, name: &str) -> Result<(), Error>;   // Conflict when the owner has a live profile of that name
    pub fn list_instances(&self) -> Result<Vec<Agent>, Error>; pub fn profile_instances(&self, profile_id: &str) -> Result<Vec<Agent>, Error>;
    pub fn agent_on_device(&self, name: &str, device: &str) -> Result<Option<Agent>, Error>;
    pub fn unannounced_instances(&self) -> Result<Vec<(String, String, Vec<String>)>, Error>;   // (instance, profile_id, auth tag)
    pub fn thread_events_since(&self, cursor: i64, threads: Option<&[String]>, records: OwnerRecords, limit: usize) -> Result<Vec<(i64, Envelope)>, Error>;
}
// list_agents: one row per profile (this machine's instance first). agent_by_name: this machine's
// instance, else the most recently seen. Profile setters edit the instance's profile and leave it unsigned.
// insert_agent: Conflict when a live profile of the same owner has the name, or when it would join
// a profile whose owner its attester doesn't speak for. Owners compare as principals.
// profile_by_name: Conflict when two live profiles of one owner share the name (two linked homes).
// A kind-122 merge needs its target to be another profile of the same owner that doesn't lead back;
// a target not received yet waits, as other records do. An announcement under a merged profile lands
// on the one that survives.
// inbox / unread_count: messages to any live key that resolves to the same owner.
```

Authorization resolves keys to principals before every check above: a signer, an attested owner, a
roster entry, a participant change's signer and target.

```rust
// axel-identity
pub mod pairing { pub const DOMAIN: &str = "axel:pair:v1:"; pub const CODE_DIGITS: u32 = 8;
    pub fn confirm_code(owner: &PublicKey, device: &PublicKey) -> String;   // "1234-5678"
    pub fn code_matches(expected: &str, typed: &str) -> bool;
    pub const LINK_CONSENT_DOMAIN: &str = "axel:device-link:v1:";
    pub fn consent_to_link(device: &Keypair, owner: &PublicKey) -> String;   // hex signature
    pub fn verify_link_consent(owner: &PublicKey, device: &PublicKey, consent_hex: &str) -> Result<(), Error>; }
```

## axel-store additions (scheduled work, RFD 0006)

```rust
pub const SCHEDULE_RUN_TAG: &str = "sched";      // a run's tag: ["sched", schedule_id, run_number]
pub const RUNS_MAX_DEFAULT: u32 = 1000; pub const RUNS_MAX_LIMIT: u32 = 100_000;
pub const INTERVAL_SECS_MIN: u64 = 60; pub const INTERVAL_SECS_MAX: u64 /* 366 days */;
pub const TZ_OFFSET_MINUTES_MAX: i32 = 840; pub const PROMPT_BYTES_MAX: usize = 65_536;
pub const SCHEDULE_ID_CHARS_MAX: usize = 64; pub const NEW_THREAD_PROJECTS_MAX: usize = 16;
pub const TIMESTAMP_MAX: i64 /* 9999-12-31T23:59:59Z */; pub const SCHEDULES_LIST_MAX: usize = 1000;
pub enum ScheduleAction { Add, Cancel }                       // str_enum: as_str, FromStr, Display, ALL
pub enum FinishReason { Cancelled, RunsMax, Until, Done }     // str_enum
#[serde(rename_all="snake_case")] pub enum ScheduleWhen {     // {"once":{"at":..}} {"every":{"interval_s":..}} {"daily":{"hh","mm","tz_offset_minutes"}}
    Once { at: i64 }, Every { #[serde(rename="interval_s")] interval_secs: u64 }, Daily { hh: u8, mm: u8, tz_offset_minutes: i32 } }
impl ScheduleWhen { pub fn validate(self) -> Result<(), Error>;
    pub fn occurrences_between(self, anchor: i64, after: i64, through: i64) -> u64;   // in (after, through]; every counts from anchor
    pub fn next_after(self, anchor: i64, after: i64) -> Option<i64>; }
pub struct NewThreadSpec { pub title: String, pub projects: Vec<String> }
pub enum RunThread { Existing(String), New(NewThreadSpec) }
pub struct ScheduleWire { pub schedule_id: String, pub op: ScheduleAction, pub to, thread: Option<String>, pub new_thread: Option<NewThreadSpec>,
    pub prompt: Option<String>, pub when: Option<ScheduleWhen>, pub runs_max: Option<u32>, pub until: Option<i64>, pub device: Option<String> }   // kind 124 content
impl ScheduleWire { pub fn cancel(schedule_id: &str) -> ScheduleWire; }
pub struct ScheduleSpec { pub schedule_id: String, pub to: String, pub thread: RunThread, pub prompt: String, pub when: ScheduleWhen,
    pub runs_max: u32, pub until: Option<i64>, pub device: String /* environment id */ }
impl ScheduleSpec { pub fn validate(&self) -> Result<(), Error>; pub fn to_wire(&self) -> ScheduleWire; pub fn from_wire(w: ScheduleWire) -> Result<ScheduleSpec, Error>; }
pub struct Schedule { pub spec: ScheduleSpec, pub event_id: String, pub author: String, pub created_at: i64, pub cancelled_at: Option<i64> }
pub struct ScheduleRun { pub schedule_id: String, pub run_number: u32, pub event_id: String, pub fired_at: i64 }
pub enum RunCheck { Due { run_number: u32, missed_runs: u64 }, Busy { session_id: String }, NotDue { next_at: i64 }, Finished(FinishReason) }
pub fn plan_run(s: &Schedule, last_run: Option<&ScheduleRun>, now: i64) -> RunCheck;   // pure; never Busy; nothing fires once now > until
pub fn run_text(prompt: &str, missed_runs: u64) -> String;   // the prompt, plus how many runs it stands for
pub fn run_tag(schedule_id: &str, run_number: u32) -> Vec<String>;
pub fn parse_run_tag(env: &Envelope) -> Option<(String, u32)>;   // kind 1 only
impl Store {
    pub fn add_schedule(&self, signer: &Keypair, spec: &ScheduleSpec, now: i64) -> Result<Schedule, Error>;   // envelope created_at = now
    pub fn cancel_schedule(&self, signer: &Keypair, schedule_id: &str, now: i64) -> Result<(), Error>;      // author only (Unauthorized otherwise)
    pub fn schedule(&self, id: &str) -> Result<Option<Schedule>, Error>;
    pub fn schedules(&self, limit: usize) -> Result<Vec<Schedule>, Error>;                                  // created_at asc, capped at SCHEDULES_LIST_MAX
    pub fn schedule_runs(&self, id: &str, limit: usize) -> Result<Vec<ScheduleRun>, Error>;                 // run_number desc
    pub fn last_schedule_run(&self, id: &str) -> Result<Option<ScheduleRun>, Error>;
    pub fn check_schedule(&self, s: &Schedule, now: i64) -> Result<RunCheck, Error>;   // plan_run + Busy when the last run's session is working/running
}
```

Projections `schedules(schedule_id PK, event_id, author, to_pubkey, device, created_at, cancelled_at, content)` and
`schedule_runs(schedule_id, run_number, event_id UNIQUE, fired_at, PRIMARY KEY(schedule_id, run_number))`, one migration.
`append` drops (does not store) a kind-1 note whose `["sched", id, n]` is already recorded under another event id:
`Appended { inserted: false, projected: false, rejected_reason: Some(..) }`, so `post` fails. Malformed or unfireable
kind-124 content is stored and rejected.

`axel` (bin): `cmd::inbox::send_from(ctx, &Origin { thread_id, tags, created_at }, recipients, hosts, text, kind)` is
`send_message` with an explicit thread, extra tags and timestamp; `cmd::policy::act_as_owner()` makes policy checks
treat the owner as the caller. `cmd::schedule::tick(ctx, now) -> Vec<(Schedule, Fired)>`, with
`Fired { Sent { run_number, missed_runs, report }, Busy { session_id }, Refused { error } }`.

## axel-store additions (teams, RFD 0005)

```rust
// axel-inbox kind: TEAM = 123 ("team"), an owner record (120..130) on no thread, tag ["d", team_id].
#[serde(rename_all="snake_case")] #[derive(Default)] pub enum TeamReach { #[default] None, Team, Lead }  // str_enum: "none" | "team" | "lead"
pub struct TeamMember { pub profile_id: String, #[serde(default)] pub role: String }
pub struct Team { pub team_id: String, pub owner: String, pub name: String, pub members: Vec<TeamMember>, pub skills: Vec<String>,
    pub reach: TeamReach, pub lead: Option<String> /* profile id, always a member */, pub created_at: i64, pub updated_at: i64,
    pub updated_id: Option<String> /* None until signed */, pub archived_at: Option<i64> }
impl Team { pub fn has_member(&self, profile_id: &str) -> bool; }
#[derive(Default)] pub struct NewTeam { pub owner: String /* principal */, pub name: String, pub members: Vec<TeamMember>, pub skills: Vec<String>, pub reach: TeamReach, pub lead: Option<String> }
#[derive(Default)] pub struct TeamEdit { pub add: Vec<TeamMember>, pub remove: Vec<String>, pub lead: Option<String>, pub skills: Option<Vec<String>>, pub reach: Option<TeamReach> }

// Kind-123 content. Latest (created_at, id) per team_id wins; an unknown policy.reach reads as None.
pub struct TeamWire { pub team_id: String, pub owner: String, pub name: String, pub members: Vec<TeamMember>, pub skills: Vec<String>,
    pub policy: TeamPolicyWire, pub lead: Option<String>, pub archived: bool }
pub struct TeamPolicyWire { pub reach: TeamReach }
impl TeamWire { pub fn of(team: &Team) -> TeamWire; }

pub const TEAM_MEMBERS_MAX: usize;            // 32
pub const TEAM_SKILLS_MAX: usize;             // 16 sources
pub const TEAM_NAME_BYTES_MAX: usize;         // 64; names are letters, digits, - and _
pub const TEAM_ROLE_BYTES_MAX: usize;         // 200, one line
pub const TEAM_SKILL_SOURCE_BYTES_MAX: usize; // 512
pub const TEAMS_MAX: usize;                   // 256, the most one read returns
pub fn is_valid_team_name(name: &str) -> bool;

impl Store {
    pub fn create_team(&self, new: &NewTeam) -> Result<Team, Error>;       // unsigned; Conflict on a live name of the same owner, Invalid past a limit or for a member that isn't the owner's profile
    pub fn edit_team(&self, team_id: &str, edit: &TeamEdit) -> Result<Team, Error>;  // unsigned, newer than what it changes; removing the lead needs another
    pub fn archive_team(&self, team_id: &str) -> Result<Team, Error>;      // unsigned; rule and skills stop applying
    pub fn team(&self, team_id: &str) -> Result<Option<Team>, Error>;      // archived ones too
    pub fn team_by_name(&self, name: &str) -> Result<Option<Team>, Error>; // live, oldest first
    pub fn teams(&self) -> Result<Vec<Team>, Error>;                       // live, by name
    pub fn teams_of_profile(&self, profile_id: &str) -> Result<Vec<Team>, Error>;  // live
    pub fn unsigned_teams(&self, owner: &str) -> Result<Vec<Team>, Error>; // what the next publish signs
    pub fn effective_reach(&self, pubkey: &str) -> Result<EffectiveReach, Error>;
    pub fn may_reach(&self, from: &str, to: &str) -> Result<bool, Error>;  // check_summon uses it
    // Only ancestors on the destination thread count as loops. Self-launch bypasses
    // reach on fresh or empty threads, or when the agent has a session there.
    // Parent, depth, spend and mode cap still apply.
    pub fn check_summon(&self, caller: Option<&str>, target: &str, day_start: i64, destination: SummonDestination<'_>) -> Result<SummonCheck, Error>;
    pub fn check_summon_with(&self, caller: Option<&str>, target: &str, day_start: i64, reach_granted: bool, destination: SummonDestination<'_>) -> Result<SummonCheck, Error>;
}

pub enum SummonDestination<'a> { Fresh, Existing(&'a str) }

// Reach gains two values; the list is agents allowed on top. Serialized {"kind":"team","agents":[…]}.
pub enum Reach { Nobody, Anyone, Only(Vec<String>), Team(Vec<String>), Lead(Vec<String>) }
impl Reach { pub fn listed(&self) -> &[String]; /* allows/allow/disallow as before */ }
pub struct TeamReachPart { pub team_id: String, pub team_name: String, pub reach: TeamReach, pub lead: Option<String>, pub profiles: Vec<String> }
#[derive(Default)] pub struct EffectiveReach { pub own: Reach, pub own_profiles: Vec<String>, pub teams: Vec<TeamReachPart> }
impl EffectiveReach { pub fn allows(&self, target: &str, target_profile: Option<&str>) -> bool; pub fn from_teams(&self) -> bool; }
```

Schema v14 adds `teams (team_id PK, owner, name, skills_json, reach, lead, created_at, updated_at,
updated_id, archived_at)` and `team_members (team_id, profile_id, role, position; PK (team_id,
profile_id))`. Neither is a projection table that `rebuild_projections` empties: unsigned local edits
live there, as in `agent_profiles`.

`axel` (bin): `axel team new|edit|show|ls|rm` (`cmd/team.rs`) publish a kind-123 envelope signed
with the owner key after every change. `launch::install_skills(driver, work_dir, &SkillLevels {
requested, config, global, team })` installs the agent's skills and its teams'; `launch::system_prompt(agent,
dir, roster)` takes the roster `team::roster(store, profile_id)` writes.

## axel-rex (shells out to the `rex` CLI with `--json`; no WS yet)

```rust
pub struct RexEnv { pub server: Option<String>, pub session: String, pub block: String }
pub fn detect() -> Option<RexEnv>;                      // REX_BLOCK required; session from REX_SESSION, else `rex whoami --json`
pub struct Rex { env: RexEnv }
impl Rex {
    pub fn new(env: RexEnv) -> Rex;
    pub fn api_call(&self, method: &str, args: serde_json::Value) -> Result<serde_json::Value, Error>;   // `rex api call -s SESSION METHOD JSON`
    pub fn new_floating_terminal(&self, label: &str, bounds: [f64; 4], command: &[String], cwd: Option<&Path>, env: &[(String, String)]) -> Result<Layer, Error>;  // session.new_layer, shell "none"; env passed by wrapping with `/usr/bin/env K=V ... cmd`
    pub fn close_layer(&self, layer_id: &str) -> Result<(), Error>;
    pub fn new_window(&self, label: &str, command: &[String], cwd: Option<&Path>, env: &[(String, String)], focus: bool) -> Result<Window, Error>;  // session.new_window
    pub fn set_block_label(&self, block_id: &str, label: &str) -> Result<(), Error>;
    pub fn set_window_label(&self, window_id: &str, label: &str) -> Result<(), Error>;
    pub fn focus_window(&self, window_id: &str) -> Result<(), Error>;
    pub fn view(&self) -> Result<serde_json::Value, Error>;
    pub fn program_status(&self, block_id: &str) -> Result<serde_json::Value, Error>;
    pub fn host_id(&self) -> Result<String, Error>;    // server.status
}
impl Rex {
    pub fn ask(&self, pick: &prompt::Pick, should_stop: &dyn Fn() -> bool) -> Result<prompt::Answer, Error>;  // `rex api call client.action` running axel_ask; killing it closes the prompt
}
pub mod prompt {   // questions in every connected Rex app (rex.ui, API revision 17)
    pub const ACTION: &str = "axel_ask"; pub const MODULE_FILE: &str = "axel.lua"; pub const MODULE_SOURCE: &str;
    pub const ITEMS_MAX: usize = 2_000; pub const TIMEOUT_SECONDS_MAX: u32 = 3_600; pub const TITLE_CHARS_MAX: usize = 200;
    pub struct Item { pub id: String, pub title: String, pub subtitle: Option<String> }
    pub enum Selection { Single { allow_other: bool }, Multiple }
    pub struct Pick { pub title: String, pub placeholder: Option<String>, pub items: Vec<Item>, pub selection: Selection, pub timeout_seconds: u32 }
    pub enum Answer { Ids(Vec<String>), Text(String), Unanswered(Unanswered) }
    pub enum Unanswered { Cancelled, Timeout, NoClient, Unsupported, Busy, Withdrawn, NotInstalled, Failed(String) }
    impl Unanswered { pub fn is_unreachable(&self) -> bool; }   // NoClient | Unsupported | NotInstalled | Failed
    pub fn action_args(pick: &Pick) -> serde_json::Value;       // {"action":"axel_ask","args":{...}}, absent fields left out
    pub fn parse_result(result: &serde_json::Value, pick: &Pick) -> Result<Answer, String>;   // refuses ids not offered
    pub fn config_dir() -> Option<PathBuf>;                     // dir of $REX_CONFIG, else $XDG_CONFIG_HOME/rex, else ~/.config/rex
    pub struct Installed { pub is_module_written: bool, pub is_init_changed: bool }
    pub fn install(dir: &Path) -> std::io::Result<Installed>;   // writes axel.lua, fenced require("axel") in init.lua; idempotent
    pub fn remove(dir: &Path) -> std::io::Result<bool>;
    pub fn is_installed(dir: &Path) -> bool;
    pub fn reload() -> Result<(), Error>;                       // rex config reload
}
pub struct Layer { pub layer_id: String, pub block_ids: Vec<String> }
pub struct Window { pub window_id: String, pub block_ids: Vec<String> }
pub mod osc {   // OSC 7501 program status, rev 0.4
    pub enum State { Idle, Working, Done, Blocked, Error, Clear }
    pub enum Kind { Permission, Question, Auth }
    pub struct Report<'a> { pub state: State, pub id: Option<&'a str>, pub kind: Option<Kind>, pub progress: Option<u8>, pub app: Option<&'a str>, pub title: Option<&'a str>, pub msg: Option<&'a str> }
    pub fn encode(r: &Report) -> String;   // ESC ] 7501 ; k=v:k=v ESC \ ; title/msg base64, length caps enforced
    pub fn emit_to_tty(r: &Report) -> std::io::Result<()>;   // writes to /dev/tty, ignores failure if no tty
}
```


```rust
// axel_rex::resume: OSC 7577, the Program Resume Protocol (rev 0.5)
pub const TOKEN_ENV: &str = "OSC7577_TOKEN"; pub const REPORT_BYTES_MAX: usize = 2048; pub const ARGV_ELEMENTS_MAX: usize = 64;
pub enum Action<'a> { Resume { argv: &'a [String], cwd: Option<&'a Path> }, Clear }
pub enum Unreportable { NoProgram, RelativeProgram(String), RelativeCwd(String), ControlCharacter, TooManyArguments, TooLong(usize), BadToken }
pub fn encode(pid: u32, time_secs: u64, action: Action<'_>, token: &str) -> Result<String, Unreportable>;
pub unsafe fn take_token();               // first thing in main: keep the token, remove it from the environment
pub fn token() -> Option<String>;
pub fn report(action: Action<'_>) -> std::io::Result<bool>;   // to /dev/tty; false without a token; an unreportable command sends Clear
```

## axel-tui

```rust
pub enum Screen { Dashboard, Launcher, Inbox }
pub struct LaunchRequest { pub title: String, pub projects: Vec<PathBuf> /* 0..n */, pub agent_pubkey: String, pub workspace: axel_store::WorkspaceKind, pub branch: Option<String>, pub thread_id: Option<String> /* Some = spawn onto an existing thread */ }
pub enum Outcome { Launch(LaunchRequest), FocusSession(String /*session_id*/), Quit }
pub struct Deps<'a> { pub store: &'a axel_store::Store, pub keystore: &'a axel_identity::Keystore, pub cwd: PathBuf, pub harnesses: Vec<&'static str> /* HarnessKind::BUILTIN names; the form converts the pick with axel_store::Harness::parse */ }
// model rows (AgentRow, DashAgentRow, ThreadRow, StatusRow, NewAgentSpec) carry axel_store's Harness / RuntimeMode / AgentColor / StatusState, never their strings;
// theme::agent_color(Option<AgentColor>), theme::state_color(StatusState) and model::state_glyph(StatusState) match on the enums.
pub fn run(deps: Deps, initial: Screen) -> anyhow::Result<Outcome>;   // owns the terminal (raw mode + alt screen), restores on exit/panic
/// Back is Esc after editor/modal handling. Quit is q or Ctrl+C on an empty composer.
/// ThreadClosed is a watcher exit after settle, archive or deletion.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum ComposeExit { Back, Quit, ThreadClosed }
pub fn run_compose(deps: Deps, thread_id: &str, fit: &dyn Fn(u16, u16), on_question: &dyn Fn(&str), toggle_log: &dyn Fn(&str)) -> anyhow::Result<ComposeExit>;
pub enum StreamInput { Text(String), Controls /* ^D */, Terminal /* ^T */ }
pub type AskFn<'a> = dyn Fn(&axel_rex::prompt::Pick, &dyn Fn() -> bool /* stop waiting */) -> anyhow::Result<axel_rex::prompt::Answer> + 'a;
pub enum RexQuestion { Answered, Left, Unreachable(String) }
pub fn run_rex_question(deps: &Deps, thread_id: &str, item_id: &str, ask: &AskFn) -> anyhow::Result<RexQuestion>;
pub type RedirectInputFn<'a> = dyn Fn(StreamInput) -> anyhow::Result<()> + 'a;
pub fn run_stream(store: &axel_store::Store, owner_pk: &str, thread_id: &str, redirect_input: Option<&RedirectInputFn<'_>>) -> anyhow::Result<()>;
// With redirect_input, the stream reads plain typing and bracketed paste without
// echo or an alternate screen. The callback inserts it into the matching composer
// and focuses that pane. Ctrl+D / Ctrl+T open the thread controls / a terminal,
// as in the composer (not shown in the stream). Other keys stay inert; Ctrl+C exits.
// Dashboard screen (default): bashtop-style widgets — agents table (state glyph, name, harness, project, environment, tokens, sparkline from usage_samples, last event age), environments, tokens (1h series + totals + est cost), inbox panel. Enter on an agent → Outcome::FocusThread(thread_id) for its latest running thread; n → Launcher; i → Inbox; q → Quit. Refresh every 1s.
```
The TUI creates new agents itself: `Keypair::generate()` → `keystore.put_agent` → `attest(&keystore.owner()?, &pk, "")` → `store.insert_agent`.
Inbox screen: list pending requests + recent messages for the owner and all agents; `a`/`d` on a permission request writes a PERMISSION_REPLY envelope signed by the owner (content "allow"/"deny", reply_to(request.id, request.id), thread tag) via `axel_inbox::EnvelopeBuilder` and `store.insert_message`.

## axel-acp (managed runtime: ACP client, session host, policy)

The host prefers a model selector from ACP `configOptions` and sends
`session/set_config_option`; adapters without one retain `session/set_model`.
An agent's reasoning effort (`HostConfig::effort`) is applied when the session is created or
loaded. Axel's own adapters take it in `_meta.axel.effort`: `claude-acp` starts Claude Code with
`--effort LEVEL`, `codex-acp` adds `model_reasoning_effort` to the thread's config overrides
(`thread/start` and `thread/resume`). That holds while the harness runs under that adapter
(`Harness::has_builtin_adapter` and no `AXEL_ACP_CLAUDE` / `AXEL_ACP_CODEX` override naming another
program); behind an override it is an ACP agent like any other and gets no `_meta.axel.effort`.
Every other harness is asked through ACP `configOptions`: the select option with category
`thought_level`, else one whose id or name says effort, reasoning or thinking (never one that says
summary, and one offering effort levels before one that does not), gets
`session/set_config_option`, and only with a value it advertises. When the level cannot be applied
(no such option, value not offered, the request refused, Codex and `max`) the host says so in its
log and as an item on the thread, and the session goes on. Under Axel's own adapter nothing is sent
and the session runs at the harness default. Any other harness keeps the level it has, which need
not be its default: the warning names the selector's `currentValue` ("it stays at high") when it
reports one, and otherwise says its effort is unchanged. No effort set sends nothing.
A pane gets `Harness::pane_effort_args` ahead of its other arguments; a pane that cannot take the
level warns at launch and starts unchanged. `axel agent show` says what is knowable in advance.
Standard `usage_update.used` is a context gauge, not billable token usage.
Its cumulative USD cost is recorded once, without adding it again from Axel's
usage extension or the prompt reply. Other currencies are not treated as USD.
When `Harness::plan_limits_command` returns arguments and a plan prefix (Antigravity's
`agy --print /usage`, which starts no agent turn and spends no quota), the host runs the harness's
program with those arguments when the session starts and after each turn ends, at most once every
five minutes per host process, as a task off the event loop, with a 10-second timeout, in an empty
temporary directory. It parses the output inside the crate (tab-separated: bucket, window, percent
remaining or `disabled`, reset time) and stores percent used under the capability's prefix. A
failure (no program, timeout, non-zero exit) leaves stored rows as they are and the session goes
on; a line that does not parse is skipped and the others are stored. An enabled window parses only
with a remaining share from 0 to 100% and an RFC 3339 reset time; a `disabled` one has an empty
reset. A read still in flight when the session stops is dropped, and the next such session reads at
its start.

```rust
// Adapter resolution (overridable by env AXEL_ACP_<HARNESS>=<command line>)
pub fn adapter_command(harness: &axel_store::Harness) -> Vec<String>;  // claude → [axel, "claude-acp"], codex → [axel, "codex-acp"], custom "goose" → ["goose","acp"], Custom(cmd) → split(cmd)

pub struct HostConfig { pub session_id: String, pub thread_id: String, pub agent_pubkey: String, pub cwd: PathBuf, pub harness: Harness, pub runtime_mode: RuntimeMode, pub disallowed_tools: Vec<String>, pub log_path: PathBuf, pub socket_path: PathBuf, pub env: Vec<(String,String)>, pub initial_prompt: Option<String>, pub resume_native_id: Option<String>, pub effort: Option<axel_store::Effort>, pub plan_account: String /* plan limits' account, see Plan limits */, pub on_turn: Option<TurnHook> /* told each turn number as it starts */, pub notices: Vec<String> /* Error items pushed on the thread once the host is up */, pub adapter_args: Vec<String> /* appended to the adapter command */, pub reads_plan_limits: bool /* false on a provider other than the harness's own */ }
pub struct TurnHook(pub std::sync::Arc<dyn Fn(u32) + Send + Sync>);
pub struct HostRestart { pub native_id: String, pub turn: i64, pub pending: Vec<String> }
pub enum HostOutcome { Stopped, Restart { executable: PathBuf, handoff: HostRestart } }
pub fn self_exe() -> std::io::Result<PathBuf>;   // this binary, to start again: `<path> (deleted)` after a reinstall reads as `<path>` (the new build), else `axel`; every self-launch uses it
pub async fn run_host(cfg: HostConfig, store: axel_store::Store, signer: axel_identity::Keypair, out: impl std::io::Write + Send, restart: impl AsyncFnMut(i64) -> Option<PathBuf>) -> anyhow::Result<HostOutcome>;
// HostConfig::restart: Option<HostRestart> continues the same managed session row,
// requires session/load of the specified native id, restores the pending item ids in queue order,
// and cannot be combined with a session deadline.
//   - at an idle boundary after migration, asks the caller for a compatible executable;
//     if supplied, stops the adapter and returns Restart without ending the session or cancelling its queue
//   - bounded single-turn workers and callers without a compatible executable keep the manual recovery path
//     and report the stale host once automatic restart is unavailable
//   - a failed adapter shutdown before restart or a replacement that fails to resume records an Error
//     and cancels its pending handoff items; it ends the session if it still owns the conversation
//   - spawns adapter, initialize (clientCapabilities fs read/write = true, terminal = false), session/new {cwd, mcpServers: []} (or session/load when resume_native_id and agent supports loadSession)
//   - stores native session id via store.update_session(harness_session_id)
//   - serves socket commands; `prompt` sends session/prompt and streams updates into store items; `cancel` → session/cancel
//   - on every session/update: push/update ConversationItem; on prompt completion: store.record_turn(..)
//   - streamed text (AssistantMessage/Thought): every write carries the whole text so far; closing the item writes Completed with its full text in one update (or inserts it whole if its inserts all failed), so a closed text item always holds its full text
//   - session/request_permission → policy::decide(mode, tool_call, disallowed, guard) → Allow(option)/Deny(option)/Ask → Ask = Pending Permission item; wait for socket `answer`
//   - fs/read_text_file and fs/write_text_file client methods implemented against cwd (write respects plan mode: deny)
//   - prints one coloured line per event to `out`; appends {ts, dir, frame} JSON lines to log_path
//   - exits when socket `stop`, adapter exits, or stdin closes; then store.end_session(reason)

pub mod socket {  // JSON lines over a unix socket
    pub enum Command { Prompt { text: String, attachments, steer: bool, from: Option<Sender>, skills: Vec<SkillRef> }, Note { .. }, Steer { item_id }, Dequeue { item_id }, Edit { item_id, text, skills: Vec<SkillRef> }, SetMode { mode }, Cancel, Answer { item_id: String, option_id: String }, Status, Commands, Workspace, Stop }
    pub enum Reply { Ok, Queued { item_id }, Steering { item_id }, Status { state: axel_store::SessionState, turn: i64, pending: usize, queued: usize }, Commands { commands: Vec<SlashCommand> }, Workspace { cwd: PathBuf }, Error { message: String } }
    pub struct SlashCommand { pub name: String, pub description: String, pub hint: Option<String>, pub skill_path: Option<PathBuf> }
    pub struct SkillRef { pub name: String, pub path: PathBuf }
    impl SkillRef { pub fn is_named_in(&self, text: &str) -> bool; }
    // Commands reads the command catalog advertised by this running session.
    // Workspace reads the directory the session was launched in (HostConfig::cwd); hosts
    // built before it reply Error, and the composer's file search stays off for them.
    // Codex lists enabled skills for the session cwd (skills/list), refreshing on skills/changed.
    // Codex session responses carry the initial catalog in _meta.axel.availableCommands.
    // ACP commands mark a skill with _meta.axel { kind: "skill", path }; socket entries carry skill_path.
    // Prompt/Edit selections are name/path pairs and UserMessage content persists them under skills.
    // The host resolves owner $name tokens and leading /name before catch-up. An explicit selection keeps its path on edits
    // and retries while the token remains. A disabled or missing selection goes through as text.
    // The host sends _meta.axel { ownerTextBytes, skills } to session/prompt and _axel/steer.
    // The composer and queued item model carry SkillRefs; managed summon and relaunch pass them as initial_skills.
    // Remote summon jobs carry those same identities; Codex binds them when the exact pair is available there.
    // Codex checks the exact pair, normalizes owner invocations to $name, and appends typed skill input.
    // Codex can resolve raw $mentions, so the adapter quotes only skill mentions in catch-up and relays. Built-in slash commands take priority.
    // Owner slash commands wait for their own turn.
    // Prompt mid-turn: the owner's goes into the turn (`Steering`, pending until read; see
    // DESIGN "A message sent while the agent works"), another agent's waits (`Queued`).
    // Edit / Dequeue work on either until the agent reads it; `steer: true` interrupts.
    pub fn send(socket_path: &Path, cmd: &Command) -> std::io::Result<Reply>;   // sync, for the TUI/CLI
}
pub mod policy {
    pub enum Decision { Allow, Deny { reason: String }, Ask }
    pub fn decide(mode: RuntimeMode, tool_kind: ToolKind, title: &str, raw_input: &serde_json::Value, disallowed_tools: &[String]) -> Decision;
    pub enum ToolKind { Read, Edit, Delete, Move, Search, Execute, Think, Fetch, SwitchMode, Other }  // ACP tool kinds
    pub fn shell_deny_reason(cmd: &str) -> Option<String>;   // moved here from the bin's hook guard (bin re-exports it)
}
```

```rust
pub mod checkpoint {   // turn checkpoints: hidden commits of the tree before and after a turn
    pub const REFS: &str = "refs/axel/checkpoints";   // …/<thread>/<session>/<ordinal>/{before,after}
    pub const BUDGET: Duration;   // 10 s: the most a checkpoint may hold up a turn
    pub struct Snapshot { pub commit: String, pub tree: String }
    pub enum Which { Before, After }
    pub fn ref_name(thread_id: &str, session_id: &str, ordinal: i64, which: Which) -> String;
    pub fn capture(dir: &Path, ref_name: &str, budget: Duration) -> Result<Option<Snapshot>>;   // None: not a repo / no HEAD
    pub fn snapshot_commit(dir: &Path, message: &str) -> Result<String>;   // the remote handoff's snapshot (moved here)
    pub fn changes(dir: &Path, before: &Snapshot, after: &Snapshot, authored: &[PathBuf]) -> Result<TurnChanges>;
}
// The host snapshots in start_turn (before the prompt) and end_turn (after); the TurnEnd item and the
// turn envelope carry `changes`.  The Claude pane hooks (`axel hook claude`) do the same from
// UserPromptSubmit / PostToolUse / Stop, keeping the open turn in `TurnMark`.
```

## axel-store additions (managed runtime)

```rust
#[derive(Clone, Copy, ...)] #[serde(rename_all="snake_case")] pub enum SessionRuntime { Pane, Managed }   // Session.runtime, NewSession.runtime; wire session.start gains "runtime" (lenient default Pane)
// local-only conversation items (never in the shared log)
#[derive(Clone, Copy, ...)] pub enum ItemKind { UserMessage, AssistantMessage, Thought, ToolCall, Permission, Question, Answer, Error, TurnEnd }
#[derive(Clone, Copy, ...)] pub enum ItemStatus { Pending, Running, Completed, Failed, Cancelled, Allowed, Denied, Answered }
pub struct ConversationItem { pub id: String, pub session_id: String, pub thread_id: String, pub seq: i64 /* per session */, pub turn: i64, pub at: i64 /* unix ms */, pub kind: ItemKind, pub status: Option<ItemStatus>, pub ref_id: Option<String> /* ACP toolCallId / permission id */, pub content: serde_json::Value }
pub struct NewItem { pub session_id: String, pub thread_id: String, pub turn: i64, pub kind: ItemKind, pub status: Option<ItemStatus>, pub ref_id: Option<String>, pub content: serde_json::Value }
impl Store {
    pub fn push_item(&self, item: &NewItem) -> Result<ConversationItem, Error>;
    pub fn update_item(&self, id: &str, status: Option<ItemStatus>, content_patch: Option<serde_json::Value>) -> Result<(), Error>;  // patch = shallow JSON merge; status and patch land in one statement
    pub fn replace_item(&self, old_id: &str, item: &NewItem) -> Result<ConversationItem, Error>;  // delete old_id + push_item in one transaction (a queued prompt admitted as its turn's message)
    // push_item/update_item (and every other read-then-write store method) run in IMMEDIATE transactions:
    // a deferred one fails at once with SQLITE_BUSY when another connection wrote after its read.
    pub fn item_by_ref(&self, session_id: &str, ref_id: &str) -> Result<Option<ConversationItem>, Error>;
    pub fn items(&self, session_id: &str, after_seq: i64, limit: usize) -> Result<Vec<ConversationItem>, Error>;
    pub fn thread_items(&self, thread_id: &str, limit: usize) -> Result<Vec<ConversationItem>, Error>;   // all sessions, by (at, seq), newest last
    pub fn pending_items(&self, thread_id: Option<&str>) -> Result<Vec<ConversationItem>, Error>;   // Permission|Question with Pending
    pub fn set_session_socket(&self, session_id: &str, socket_path: Option<&Path>) -> Result<(), Error>;  // local column sessions.socket_path
    // shared turn summaries: envelope kind 40 "turn", tags t + s, content JSON = TurnSummary
    pub fn record_turn(&self, signer: &Keypair, session_id: &str, t: &TurnSummary) -> Result<(), Error>;
    pub fn turns(&self, thread_id: &str) -> Result<Vec<Turn>, Error>;
}
pub struct TurnSummary { pub ordinal: i64, pub user_text: String, pub assistant_text: String /* head ≤ 2000 chars */, pub tool_calls: i64, pub files_edited: i64, pub duration_ms: i64, pub stop_reason: String, pub changes: Option<TurnChanges> /* serde default, omitted when None */ }
// turn checkpoints: the shareable part (the diff stays in the repository that ran the turn)
pub struct TurnChanges { pub before: String /* commit */, pub after: String /* == before when nothing changed */, pub files: Vec<FileChange> /* ≤ MAX_FILES = 200 */, pub truncated: bool, pub between_turns: bool }
impl TurnChanges { pub const MAX_FILES: usize; pub fn totals(&self) -> (i64 /*added*/, i64 /*removed*/); pub fn authored(&self) -> usize }
pub struct FileChange { pub path: String, pub old_path: Option<String>, pub status: ChangeStatus, pub added: Option<i64> /* None: binary */, pub removed: Option<i64>, pub authored: bool }
#[serde(rename_all="snake_case")] pub enum ChangeStatus { Added, Modified, Deleted, Renamed }   // letter() / from_letter()
// local-only: where a pane session's turn stands between hook runs (table turn_marks)
pub struct TurnMark { pub session_id: String, pub ordinal: i64, pub open: bool, pub before_commit: Option<String>, pub before_tree: Option<String>, pub last_after_tree: Option<String>, pub user_text: String, pub authored: Vec<String>, pub tool_calls: i64, pub started_at: i64 /* unix ms */ }
impl Store { pub fn turn_mark(&self, session_id: &str) -> Result<Option<TurnMark>, Error>; pub fn put_turn_mark(&self, m: &TurnMark) -> Result<(), Error>; }
pub struct Turn { pub id: String, pub thread_id: String, pub session_id: String, pub from_pubkey: String, pub created_at: u64, pub summary: TurnSummary }
// Session gains: pub runtime: SessionRuntime, pub socket_path: Option<PathBuf>, pub host_schema: Option<i64>
// set_session_socket(Some) also records this build's SCHEMA_VERSION in the local column sessions.host_schema
// (migration 19, additive); None leaves it. Both local columns survive rebuild_projections.
pub enum HostSchema { Current, Stale { host: i64, database: i64 }, Unknown }
impl Session {
    pub fn host_schema_state(&self, database: i64) -> Option<HostSchema>;
    // None: not a live managed session, or its host hasn't recorded its socket yet. Unknown: a host that
    // recorded its socket but no schema (built before version reporting). Stale: host < database.
    // host_schema is local-only: callers ask about this machine's sessions only.
}
```
`axel_inbox::kind::TURN = 40` ("turn"); `is_message(k)` stays `k < 20`.

## Web panes (RFD 0007)

```rust
// axel-tui
pub fn load_thread_data(store: &Store, owner_pk: &str, thread_id: &str) -> anyhow::Result<model::ThreadData>;  // what both views draw
pub fn load_usage_data(store: &Store, thread_id: &str) -> anyhow::Result<model::UsageData>;                     // what the tokens/activity pane draws
// axel-store
impl Store { pub fn change_marker(&self) -> Result<(i64, i64), Error>; }   // (last event seq, items revision): moves when a view might change
// axel-tui manage: ManageData.state: ThreadState; SessionRow.state: SessionStatus { Working, Idle, Blocked, Done, Error, Paused, Ended };
// SessionRow.spark: Vec<i64>, at most 60 one-minute token buckets, oldest first; web controls sessions[].spark carries the same data.
// Action::as_str, ManageView::agent_actions, confirm_question(&Outcome) are public for the web controls.
// axel (bin): `axel web pane|serve THREAD [--view messages|composer|activity|controls]`, `axel panes [terminal|web]` (default terminal; $AXEL_PANES overrides $AXEL_HOME/settings.json);
// cmd::display: enum Pane { Conversation, Composer, Activity, Controls }, enum Display { Terminal, Web },
// trait PaneDisplay { fn command(&self, thread, Pane) -> Vec<String>; fn run(&self, thread, Pane) -> Result<()>; fn composer_rows(&self) -> u16 }
// Ladybird: $AXEL_LADYBIRD, else `ladybird` on PATH, else Ladybird.app in /Applications or ~/Applications; run as `--headless=terminal --temporary-profile --device-pixel-ratio R URL`
// HTTP on 127.0.0.1: GET /?k=TOKEN (one page load, 30 s) → 303 + cookie axel_web (a second secret); GET / · /app.css · /app.js · /fonts/*.woff2 · /api/thread · /api/events (SSE: `data: VERSION`);
// Composer JSON includes version: String and update_hint: Option<String>.
// Composer JSON includes implicit_target: Option<ComposerTarget>.
pub struct ComposerTarget { pub agent: String, pub session_id: Option<String> }
impl ComposerTarget { pub fn implicit(data: &ThreadData) -> Option<Self>; }
pub fn dispatch_mention(text: &str, data: &ThreadData) -> Option<Dispatch>;
pub fn dispatch_pinned(text: &str, data: &ThreadData, pin: Option<&ComposerTarget>) -> Dispatch;
// A leading mention wins. Otherwise a pin prefers its managed session, then a
// replacement managed session of the same agent on this thread, then summons it.
// axel-tui: pub fn start_update_check() -> Receiver<Option<String>>; background cached release checks.
// POST /api/attach {paths: String} -> {attachments: [{path, name}]} resolves terminal drops;
// POST /api/attach {name: String, data: String} stores one base64 image, same response.
// POST /api/files {word: String ≤ 4 KiB, text: String, target?} (issue #47) → 200
//   {state: "ok", session_id, files: [String /* root-relative, ≤ 200, best first */], more: bool}
//   | {state: "unavailable", session_id: null, error} | {state: "needs_restart", session_id, error}.
//   The recipient is what /api/send would reach with `text` and `target`; only a live managed
//   session with no remote host is searched, in its launch directory (socket Workspace). The
//   composer backend reuses one listing for 5 s and replaces it when the recipient changes.
// POST /api/attach {file: String /* root-relative */, session_id: String /* from /api/files */, text, target?}
//   attaches a workspace pick, same response plus note?: String when it is an image over
//   MAX_INLINE_IMAGE_BYTES (sent as a link). Refused (409) when the recipient resolved again is not
//   `session_id`, or `file` is not a listed file that still resolves to a regular file under the
//   root. A body with `file` and `paths` or `data` is refused.
// Up to 8 attachments, 10 MiB each; upload body at most 14 MiB. Images: PNG, JPEG, GIF, WebP.
// Usage dashboard: `axel usage` (a floating Rex pane "usage dashboard" running `axel web usage`; again to close; outside Rex, `axel web usage --browser`).
// `axel web usage` draws it with Ladybird in this pane (else the terminal usage screen); `--browser` serves it, opens the default browser, prints the address.
// server::Site { Thread(Pane), Usage } picks the page, stylesheet, script and data route (/api/thread or /api/usage); every site also serves /axolotl.png.
// axel-store: pub struct UsageHour { hour: i64 /* Unix seconds, multiple of 3600 */, agent_pubkey, model: Option<String>, thread_id, totals: UsageTotals }
//   impl Store { pub fn usage_hours(&self, since: i64) -> Result<Vec<UsageHour>>  /* effective_usage_log grouped by hour, agent, model, thread; newest first; ≤ USAGE_HOURS_MAX = 200 000 */;
//                pub fn usage_marker(&self) -> Result<(i64, i64)> /* newest rowid of usage_log and native_usage */ }
// /api/usage: {now, first, periods: {today|week|month|all: {key, start, end, days, totals, previous|null, average {tokens, cost},
//   series {start, bucket_secs, sent[], received[]}, hours[24], week[7][24] (Monday first, local time), active_days,
//   agents|models|threads {rows[≤32] {key, name, color?, totals}, others|null {count, totals}}, top_days [{date, weekday, totals}]}}};
//   totals {tokens, input, cache_read, cache_write, output, reasoning, turns, cost}. Today: hourly, against yesterday to the same time;
//   7 days: hourly; 30 days: 4-hourly; all: daily (merged past 120 columns), at most 400 days back. Rows with no tokens and no cost aren't ranked.
// POST (JSON, Origin of this server) /api/send {text, steer, attachments?: [String], target?: {agent?: String, session_id?: String}}
//   · A leading mention takes precedence. Otherwise a target requires an agent
//     or session ID from this thread. If the session has a known agent, both
//     fields must agree. With an omitted or null target, use the latest thread data.
//   · /api/answer {session_id, item_id, option_id} · /api/cancel {session_id}
//   · /api/cycle_mode {session_id} → {mode}; thread-owned live managed sessions only, same cycle as terminal Shift+Tab
//   · /api/control {outcome, confirmed} → {confirm} | {note} | {close} · /api/open_controls {} → 200 JSON, or 409 {error}
```

## axel-tui additions (thread view)

```rust
// Deps gains: pub open_terminal: Option<&'a OpenThreadFn<'a>>;
// ThreadAction gains: OpenTerminal; Ctrl+T opens a floating shell in the thread's
// workspace. Ctrl+D returns Manage and opens the thread controls.
// manage::Action::StopAgent (`t`, "Agents") opens per-agent controls.
// manage::Outcome::StopAgent { agent: String } stops only that agent's live
// sessions on this thread. Existing Stop (`x`, "Stop all") remains thread-wide.
// Additional outcomes: PauseAgent { agent }, ResumeAgent { agent }, RemoveAgent { agent }.
// Host Request gains PauseSession { session_id: String, paused: bool }; the host
// signals the session locally and sync carries its lifecycle update.
// Step::AgentActions { agent: String, idx: usize } offers Pause/Resume, Kill,
// and Remove. Removal preserves history and registration; an explicit summon
// starts a new session and rejoins the roster.
// SessionState gains Paused ("paused"). Pause freezes a local session host and
// its descendant processes; Resume restores the previous state in place.
// Store::thread_agents(thread_id: &str) -> Result<Vec<String>, Error> derives
// the roster from session starts and applied participant add/remove events.
// Composer file search (no Deps change): the crate-private `files::FileMenu` lists the
// files of the composer recipient's launch directory (socket `Workspace`) on a worker
// thread: `git ls-files -co --exclude-standard -z`, or a capped walk outside git;
// deleted tracked paths and paths that resolve outside the root are dropped; at most
// `files::CAP` paths are read. Off for remote recipients and when no live local
// managed session receives the draft, or its host replies Error to `Workspace`. A
// recipient change drops the menu and any listing in flight. A listing that arrives
// is taken in by `ThreadView::before_draw` (called right before drawing, never before
// a key), so keys act on the rows on screen. Ctrl+G searches file names; Tab on a path-shaped word (`./`,
// `../`, `~/`, or a `/` after its first character) completes it. A pick removes the
// word and adds the canonical absolute path to `ThreadView::attachments`.
// `completion::{nav, Nav}` is the shared ↑↓/Tab/Enter/Esc handling of the slash,
// mention and file menus.
// The lister is public for the web composer (issue #47):
pub mod files {
    pub const CAP: usize = 50_000;      // paths read per listing
    pub const MAX_SHOWN: usize = 200;   // matches kept
    #[derive(Debug, Default)] pub struct Listing { /* canonical root, root-relative files */ }
    impl Listing {
        pub fn of(dir: &Path) -> Listing;                    // list dir (resolved); empty when it can't be
        pub fn root(&self) -> &Path; pub fn len(&self) -> usize; pub fn is_empty(&self) -> bool;
        pub fn matches(&self, word: &str) -> Vec<&str>;      // the Ctrl+G / Tab ranking, ≤ MAX_SHOWN
        pub fn resolve(&self, rel: &str) -> Option<PathBuf>; // a listed file, canonical, still a regular file under root
    }
    pub enum Lookup { Listed(Listing), Unsupported /* host replies Error to Workspace */, Unreachable }
    pub fn workspace_socket(store: &Store, session_id: &str) -> Option<PathBuf>;  // live, managed, unpaused session's socket
    pub fn list_workspace(socket: &Path) -> Lookup;                              // blocking: socket Workspace, then list
    pub fn path_shaped(word: &str) -> bool;
}
pub enum ItemBody { …, Changes { files: usize, authored: usize, added: i64, removed: i64, between_turns: bool } }   // a TurnEnd that changed files
pub enum Row { …, Changes(usize) }   // the change line under a turn: "↗ 3 files  +42 −7"
pub struct util::DiffLink { pub thread: String, pub session_id: String, pub turn: i64, pub rex_session: String, pub server: Option<String> }   // axel-links://diff?…
pub mod diff {   // the diff pane (pure state + a loop), run by `axel thread diff --pane`
    // `run_diff` browses on the primary screen using native terminal scrollback.
    // `r` temporarily enters line review; returning preserves the printed diff.
    // Files form one continuous stream. `file` and `cursor` address source;
    // `scroll` addresses the shared stream, including headers and notes.
    pub struct DiffData { pub agent, pub turn: i64, pub title, pub headline, pub files: Vec<FileEntry>, pub patches: Vec<FilePatch>, pub syntax: BTreeMap<String, Vec<Vec<SyntaxSpan>>> /* path → patch line → spans; optional display-only data */, pub between_turns, pub truncated, pub note: Option<String>, pub offer_restore: bool, pub can_undo: bool }
    pub struct SyntaxSpan { pub text: String, pub tone: SyntaxTone }
    pub enum SyntaxTone { Plain, Muted, Keyword, String, Number, Function, Type, Bold, Italic }
    // Syntax comes from the immutable before/after checkpoint blobs, never the
    // current working tree. Missing or oversized source falls back to plain code.
    pub struct FileEntry { pub path, pub label, pub status: char, pub added: Option<i64>, pub removed: Option<i64>, pub authored: bool }
    pub struct FilePatch { pub path, pub lines: Vec<DiffLine> }   // from parse_patch(git diff --no-color)
    pub struct DiffLine { pub kind: LineKind /* Hunk|Context|Add|Del|Meta */, pub old: Option<usize>, pub new: Option<usize>, pub text }
    pub struct Draft { pub path, pub start, pub end, pub side: Side /* old|new */, pub text, pub note }   // serde; kept by the caller
    pub enum Outcome { Close, Send(String), Undo, Restore, Turn(i64) }
    pub fn parse_patch(diff: &str) -> Vec<FilePatch>;
    pub fn review_message(turn: i64, drafts: &[Draft]) -> String;   // "Review of your turn N:" + one ```review block per note
    pub fn run_diff(data: DiffData, drafts: Vec<Draft>) -> Result<(Outcome, Vec<Draft>)>;
}
```
CLI: `axel thread diff THREAD [--session S] [--turn N] [--stat] [--pane]` (the pane flag is what a DiffLink click runs);
`axel thread undo THREAD [--session S] [--turn N] [--restore] [-y]`; `axel gc`.
`axel thread refresh THREAD` relaunches that thread's open Rex views on the
installed binary without ending or restarting any agent session.
`axel update` runs `curl -fsSL https://axel.md/install | sh`, preserving its
output and failing when either side of the pipeline fails.
The composer checks the latest published version entirely on a background
worker. It suggests `axel update` for a newer major/minor, or a patch gap >10.
Checks share a six-hour cache; network failures never interrupt composing.
ThreadView::update_hint: Option<String> is display-only background update state.
The composer reserves one extra row for it, leaving drafts and status intact.

## Declutter (RFD 0008)

```rust
// axel-store: local-only, in no envelope; schema v17 adds `thread_views (thread_id PK, declutter)`,
// `agent_declutter (agent_pubkey PK, level)` and `thread_agent_declutter (thread_id, agent_pubkey, level)`.
#[derive(Default)] pub enum Declutter { Everything, #[default] Outcomes, Replies }   // str_enum: "everything" | "outcomes" | "replies"
impl Store {
    pub fn thread_declutter(&self, thread_id: &str) -> Result<bool, Error>;              // false until switched on
    pub fn set_thread_declutter(&self, thread_id: &str, on: bool) -> Result<(), Error>;
    pub fn agent_declutter(&self, agent: &str) -> Result<Option<Declutter>, Error>;      // None: unset, or text this build doesn't know
    pub fn set_agent_declutter(&self, agent: &str, level: Option<Declutter>) -> Result<(), Error>;
    pub fn thread_agent_declutter(&self, thread_id: &str, agent: &str) -> Result<Option<Declutter>, Error>;   // this thread's, when it says
    pub fn set_thread_agent_declutter(&self, thread_id: &str, agent: &str, level: Option<Declutter>) -> Result<(), Error>;
    pub fn clear_thread_declutter(&self, thread_id: &str) -> Result<(), Error>;                              // every agent back to its own, on this thread
    pub fn effective_declutter(&self, thread_id: &str, agent: &str) -> Result<Declutter, Error>;             // the thread's, else the agent's, else the default
}

// axel-tui
// ThreadData gains: pub declutter: bool; pub declutter_levels: Vec<(String /* agent name */, Declutter)> (effective, every agent).
// ThreadAction gains: Declutter(bool) (Ctrl+O, in the composer pane and the full view).
pub enum Row { …, Quiet { after: Option<usize>, idxs: Vec<usize> } }   // a line per agent; key "quiet:<anchor>"; Space opens it in place
pub fn thread::quiet_anchor(items: &[ThreadItem], after: Option<usize>) -> &str;   // the id of the item a stretch follows, or "top"
impl ThreadView {
    pub fn hidden(&self) -> declutter::Quiet;                              // what the footer's "DCLT n hidden" counts
    pub fn activity(&self) -> Option<(String /* anchor */, declutter::Quiet)>;   // the newest held-back stretch
    pub fn held_back(data: &ThreadData, anchor: &str, agent: &str) -> Vec<ThreadItem>;   // empty once the stretch left the window
}
pub fn activity_text(data: &ThreadData, anchor: &str, agent: &str, width: usize) -> Option<String>;   // held_back, printed as the stream prints it
pub struct util::ActivityLink { pub thread: String, pub after: String, pub agent: String, pub session: String, pub server: Option<String> }   // axel-links://activity?…
pub mod declutter {   // pure: a view over ThreadData, which it never changes
    pub fn shown(data: &ThreadData) -> Vec<bool>;                       // per item; all true while data.declutter is false
    pub fn level_of(data: &ThreadData, agent: &str) -> Declutter;       // the owner's setting, else the default; names match in any case
    pub fn counts(it: &ThreadItem) -> bool;                             // a hidden item worth the quiet line: a message, a tool call, a change line
    pub enum Part { Yours, Request, Reply, Report, Update, AgentMessage, ToolCall, Thought, TurnEnd }   // what an item is; the words the UI counts in
    pub fn parts(data: &ThreadData) -> Vec<Part>;                       // per item; the same whatever the switch and the levels
    pub fn level_shows(level: Declutter, part: Part) -> bool;           // Yours/Request always; Reply always; Report at Outcomes; the rest at Everything
    pub fn is_work_of(it: &ThreadItem, agent: &str) -> bool;            // what it did or said, and what it was sent
    pub struct Hidden { pub updates: usize, pub reports: usize, pub agent_messages: usize, pub tool_calls: usize }
    impl Hidden { pub fn messages(&self) -> usize; pub fn is_empty(&self) -> bool; pub fn label(&self) -> String; }   // "3 updates · 1 report · 65 tool calls"
    pub struct QuietAgent { pub name: String, pub color: Option<AgentColor>, pub hidden: Hidden, pub last_message: Option<usize>, pub tools: Vec<usize> }
    pub struct Quiet { pub agents: Vec<QuietAgent> }                    // in order of appearance
    impl Quiet { pub fn hidden(&self) -> Hidden; }
    pub fn quiet(data: &ThreadData, idxs: &[usize]) -> Quiet;
}
```

```rust
// axel-tui::manage: the Declutter step of the thread controls (Ctrl+D, then `d`).
// ManageData gains: pub declutter: Option<DeclutterData>;   // None (the web controls): no Declutter row
pub enum LevelSource { Default, Agent, Thread }               // where the level a thread shows an agent at comes from
pub struct DeclutterRow { pub agent: String, pub color: Option<AgentColor>, pub level: Declutter, pub source: LevelSource,
    pub said: Option<String> /* its latest hidden message, in full */, pub did: Option<String> /* what its calls did, when it said nothing */, pub hidden: declutter::Hidden }
#[derive(Default)] pub struct DeclutterData { pub on: bool, pub hidden: declutter::Hidden, pub rows: Vec<DeclutterRow> }
pub fn declutter_data(thread: &ThreadData, source_of: impl Fn(&str) -> LevelSource) -> DeclutterData;
pub fn level_legend(level: Declutter) -> (String /* shows … */, String /* hides … */);
// Action gains: Declutter ('d', "declutter"). Step gains: Declutter { idx: usize }.
// Outcome gains: Declutter(bool) ('o'), Level { agent: String, level: Option<Declutter> } (Space; 'u' is None),
//   DefaultLevel { agent: String, level: Declutter } ('p'), ResetLevels ('r'); Outcome::is_declutter(). None is confirmed.
impl ManageView { pub fn apply_declutter(&mut self, fresh: Option<DeclutterData>, note: String); }
pub type DeclutterFn<'a> = dyn FnMut(&Outcome) -> (Option<DeclutterData>, String) + 'a;
pub fn run_manage_with(data: ManageData, on_declutter: &mut DeclutterFn<'_>) -> Result<Outcome>;   // declutter changes never leave the pane
```

What `shown` keeps while declutter is on: a person's messages, permissions, questions, answers and
errors, always; a message between two agents when either is at `Everything`; of an agent at `Everything`,
everything; otherwise only the last assistant message of a turn that is over (and its change line),
and at `Replies` only when a person started the turn or nothing in the window says who did. A turn
is over when its `TurnEnd` is in the window, when its session has a later turn, or when its session
is not live. A turn summary (a session with no local items) always carries a `TurnEnd` item, with
`ItemBody::Empty` when the turn changed no file.

A send or summon whose text leads with `@name` on a decluttered thread sets that thread's level for
the agent to `Everything` (`glue::expand_mentioned`); the view setting never holds the message back.

CLI: `axel agent edit NAME --declutter everything|outcomes|replies|default`; `axel agent show` prints the
level when one is set. `axel thread activity THREAD AFTER AGENT` (hidden) is the pane an activity
line opens; it is started with this process's `AXEL_DB` and `AXEL_HOME`.

## axel (bin) additions: checkpoints

Question multi-selection: `ChoiceOption::exclusive: bool` marks a decline option.
`ItemBody::Choice` gains `multiple: Option<(usize, usize)>`, its selection bounds.
`ThreadView::choice_checked` retains checked option IDs by item ID. Multi-select
questions use Space/digits to toggle, Enter to confirm, and arrows to move.
Exclusive decline choices clear other selections. Single-choice behavior and
permission grants stay unchanged; failed sends preserve checked choices.
Native adapters set `rawInput.multiSelect`, with optional `minSelections` and
`maxSelections`, defaulting to one through all offered selections.
The host persists validated bounds as `multi_select: {min,max}` on Question items.
The existing Answer command carries `answer:multi:<JSON array of option IDs>`
only for such questions. The host validates bounds, uniqueness and offered
allow-options before returning that encoded ID through ACP to Axel's adapter.
Claude `AskUserQuestion` receives selected labels joined by comma and space;
MCP array enum elicitations receive the selected original values as an array.
Decline/cancel remain distinct from accepting an allowed empty array. Ordinary
permissions never accept the composite answer encoding. Existing live hosts
require a restart to emit and accept multi-select question cards.

`theme::TerminalColors { foreground: (u8,u8,u8), background: (u8,u8,u8) }`
and `theme::terminal_colors() -> Option<TerminalColors>` expose one cached,
150ms-bounded terminal palette query. Call before crossterm starts reading input.
Unsupported terminals return `None`; native tool-detail bands then reset to the
terminal foreground/background rather than assuming a dark surface. Supported
terminals derive subtle bands and inline added/removed backgrounds from their
actual background, for both light and dark themes.

Usage reconciliation: `NativeUsage { id: String, at: i64, delta: UsageDelta }`.
`Store::replace_native_usage(session_id, &[NativeUsage])` atomically replaces a
local, rebuildable native-log cache. `effective_usage_log` substitutes its token
and cost records for that session's signed usage reports, retaining reported turn
counts. `effective_usage` groups that view by session. All usage reads and budget
checks use these views. Neither signed envelopes nor the raw projections change.
Missing native files retain the previous cache; sessions without a cache use
their reported usage. Local Claude messages are deduplicated by request/message
ID; Codex cumulative counters are differenced once. Native timestamps and model
prices determine rolling windows. A native conversation resumed into multiple
Axel sessions assigns each call to the latest session started before it.
`axel usage --refresh` reconciles native logs and prints the current per-agent
24-hour estimates. The usage pane reconciles on a background worker every 30s.
`pricing::estimate_call(model, input, output, cache_read, cache_write, cache_write_1h)`
prices one API call, including supported Codex long-context tiers and Claude's
one-hour cache writes. `estimate` remains the standard-rate aggregate fallback.
`ClaudeMeter::resumed()` seeds the first cumulative cost baseline without
charging historical spend; only calls observed in this process are estimated.

Cache reads apart (#25): every "tokens" figure Axel shows is the headline,
input + cache writes + output. Cache reads are shown beside it, dimmed, as
"cached", never added to it. Signed usage deltas, the ACP `totalTokens` wire
field and cost estimates are unchanged: cache reads are still recorded and
priced.

```rust
// axel-store
impl Usage       { pub fn tokens(&self) -> i64 /* input + cache_write + output */; pub fn cache_read(&self) -> i64; }
impl UsageTotals { pub fn tokens(&self) -> i64 /* input + cache_write + output */; pub fn cache_read(&self) -> i64; }
impl Store {
    pub fn usage_series(..) -> Result<Vec<i64>, Error>;   // buckets sum the headline, cache reads left out
    pub fn session_usage_series(&self, session_id: &str, now: i64, bucket_secs: i64, buckets: usize) -> Result<Vec<i64>, Error>;   // the same, one session
    pub const SERIES_SKEW_SECS: i64 = 60;   // both series count records up to this far past `now` in their last bucket (burst-stamped
                                            // events run ahead of the clock); anything later is left out
}
// Every token chart (usage pane, thread controls, dashboard rows and tokens panel) reads these series.
// axel-tui: ThreadRow and DashAgentRow tokens are the headline too, and gain pub cache_read: i64.
// axel-tui: ThreadData, ManageData and manage::SessionRow gain pub cache_read: i64 beside tokens (the headline).
//   Usage rows (agents, threads) are listed while tokens() + cache_read() > 0; their chart is drawn while tokens() > 0.
// web pane: thread.cache_read, usage totals {tokens, cache_read, cost_usd, turns},
//   controls cache_read and sessions[].cache_read.
```

```rust
mod undo {   // reverse a turn in the working tree; the index and HEAD are untouched
    pub fn files_of(c: &TurnChanges) -> Vec<&FileChange>;   // authored files, or all when none is marked
    pub fn blocked_reason(ctx: &Ctx, session_id: &str) -> Result<Option<String>>;   // Some while the agent is mid-turn
    pub fn undo(dir: &Path, thread_id: &str, c: &TurnChanges) -> Result<UndoResult>;   // Done(Undone { files, snapshot_ref }) | Conflicts(paths)
    pub fn restore(dir: &Path, thread_id: &str, c: &TurnChanges) -> Result<Undone>;   // files back to their `before` content
    pub fn notify(ctx, thread_id, session_id, turn, files, restored) -> Result<()>;   // an fyi note to the session's agent
}
mod gc {   // prune refs/axel/checkpoints: ARCHIVED_KEEP_SECS = 7 d, LIVE_KEEP_SECS = 30 d, KEEP_TURNS = 20
    pub fn prune(dir: &Path, now: i64, info: &dyn Fn(&str) -> ThreadInfo) -> Result<Vec<String>>;
    pub fn run(ctx: &Ctx, quiet: bool) -> Result<usize>;
}
host::fetch_checkpoints(host: &Environment, dir: &Path, thread_id: &str) -> Result<()>;   // git fetch +refs/axel/checkpoints/<thread>/* from the host's repo
```

```rust
pub enum Screen { Dashboard, Launcher, Inbox, Thread(String /*thread_id*/) }
pub enum Outcome { Launch(LaunchRequest), FocusSession(String), OpenLog(String /*session_id*/), Quit }
// Deps gains: pub send: &'a dyn Fn(&str /*session_id*/, axel_acp::socket::Command) -> anyhow::Result<axel_acp::socket::Reply>
//            pub summon: &'a dyn Fn(&str /*thread_id*/, &str /*agent name*/, &str /*text*/, &[PathBuf] /*attachments*/, Vec<SkillRef>) -> anyhow::Result<String /*session_id*/>
```
Thread view: header (title · agents with state glyphs · env · tokens · $), timeline from `thread_items` + `turns` (turns used only when a session has no local items anywhere, not merely outside the latest 500-item window), folds for consecutive ToolCall items between prose, Space/→ expands a fold, Shift-Space folds all, `l` → `Outcome::OpenLog(session_id of item under cursor or latest live)`, pending Permission/Question rendered inline with options; ↑/↓ moves, Enter on a pending item picks the highlighted option → `send(Answer)`; composer at the bottom: Enter → `send(Prompt)` to the thread's latest live managed session, or `summon()` when text starts with `@name` (or when no live session exists: summon the thread's last agent); Esc → Dashboard. Dashboard: Enter on a thread → `Screen::Thread`. Poll every 300 ms while a session is live.

Antigravity is the builtin harness `antigravity`, also parsed as `agy`.
Its CLI is `agy`, its managed command is `agy acp`, and its ACP override is
`AXEL_ACP_ANTIGRAVITY`. Model identifiers pass through unchanged, including
`antigravity/gemini-4-neon-xhigh`. Its plan-limits command remains
`agy --print /usage` with the `agy` bucket prefix. Custom absolute paths
to `agy` retain that quota behavior.

## axel (bin) additions: session hosts outside Rex

`axel thread new`, `thread spawn` and `thread resume` gain `--here`. Outside
Rex, a managed session's host runs detached unless `--here` asks for this
process to become the host (`exec_inline`, as before). In Rex, `--here` hosts
it in the calling pane (`Target::ThisPane`); without it the host goes to a
detached Rex terminal, as before. Pane runtimes and `axel session resume`
keep their foreground behaviour. `Launched` is unchanged.

`axel thread new --open` (not with `--here` or `--no-launch`) then activates
the new thread as `axel thread focus` does (`activate::run`). `axel.lua`'s
"Axel: New thread" passes it, so the thread opens like "Axel: Open a thread".

```rust
// cmd/launch.rs
/// Launch inputs a child never inherits from its caller; a spec that wants
/// one sets it again.
pub const LAUNCH_INPUTS: &[&str];  // AXEL_PROMPT, AXEL_PROMPT_FROM, AXEL_ATTACHMENTS, AXEL_CWD, AXEL_RESUME
/// Start `spec` (an `axel session host`) in its own process session (setsid),
/// stdin from /dev/null, stdout and stderr to `$AXEL_HOME/logs/SESSION.host.log`,
/// without the caller's `LAUNCH_INPUTS` or OSC 7577 token. Returns once its
/// socket accepts a connection, or with a warning once `HOST_READY_SECS_MAX`
/// passes and it still runs. A host that exits first ends the session and
/// fails with its exit status and the log's tail.
pub fn spawn_detached(ctx: &Ctx, spec: &LaunchSpec, session_id: &str) -> Result<()>;
pub fn host_log_path(session_id: &str) -> PathBuf;
```

`exec_inline` also clears `LAUNCH_INPUTS` before applying the spec, and
`axel session host` removes them from its own environment once it has read
them, so the adapter and harness never inherit them.

`reconcile::run` also checks local managed sessions in no Rex block, with or
without Rex: one whose host socket refuses connections or is gone ends (`its
host exited`). The probe (`reconcile::probe`, also what `spawn_detached` waits
on) is one nonblocking connect, so a stopped host with a full accept queue
never stalls it; a full queue (`EAGAIN` on Linux) counts as a listener. Where
a full queue is refused like a missing listener (macOS, BSDs), a refused
paused session ends only if the host identity its pause recorded (pid and
start time, `process_control::paused_host_alive`) no longer runs. The socket is per session, so unlike a pid it can't be
reused by another process. A row younger than `HOST_READY_SECS_MAX` that has
not yet recorded its socket is left alone. `axel session ls` reconciles first.

## axel (bin) additions: stale session hosts (issue #26)

A host built before the database's schema writes nothing (`Store::check_schema`, see
axel-store) and starts no turns. What it shows, and how it is restarted:

```rust
// axel-acp host: every turn is admitted before session/prompt by storing its UserMessage item (a queued
// prompt: replace_item of its pending item; any failure leaves the item and the queue entry, sends
// nothing, and is retried after the next event); that
// write (checked under the store's lock) refusing with SchemaUpgraded refuses the turn: Prompt and
// Steer reply Error { message } naming `axel session restart SESSION`, and a queued prompt stays
// queued and pending. Mid-turn, Prompt and Steer are refused the same way. If automatic restart
// is unavailable, the host prints one pane line and reports OSC 7501 `error` with that message
// until it clears the record on exit. Repeated schema write failures are not printed.
// cli: SessionCommand::Restart { session: String }   // `axel session restart SESSION` (id or unique prefix)
//   refuses an ended, pane, remote, or not-yet-started (no harness_session_id) session; lists the host's
//   process tree (host, adapter, harness: process_control::HostTree; the host is the process whose
//   arguments hold `session host SESSION`, whatever its binary is called) and refuses, starting nothing,
//   when it finds none; stops the host (host::stop_local), waits ≤ 15 s until none of that tree runs
//   and the socket refuses (a probe that can't tell doesn't count; else fails, starting nothing),
//   ends it ("restarted"), then
//   launches a managed session on the same thread and agent with resume = its harness_session_id and
//   mode_cap = its runtime_mode, hosted as `thread spawn` would (detached outside Rex). Queued prompts
//   in the old host are not carried over by the manual command.
// Automatic restart probes the installed executable with the internal `session schema-version`
// command. A compatible build receives `session host SESSION --schema-handoff JSON` after the
// adapter and its descendants exit. The handoff identifies the exact native conversation, the
// last turn ordinal and the ordered pending item ids. The replacement opens the current store
// and verifies the session still points to that native id before loading it. It keeps the same
// session id, workspace and mode. An incompatible or missing build leaves the restart hint.
// `axel session ls`: a local session's line ends with `stale host (schema H < D)` or `host schema unknown`;
//   any stale ones add a hint on stderr.
// axel-tui: LiveSession gains pub host_schema: Option<HostSchema>; manage::SessionRow gains
//   pub host_schema: Option<HostSchema> (state cell `stale`, or `STATE?` when unknown). The thread
//   view footer names a stale host's agent with `axel session restart SESSION`, else an unknown one.
// web pane: live[].host_schema and controls sessions[].host_schema =
//   null | {state: "current"} | {state: "stale", host, database} | {state: "unknown"}.
```

## axel-core

`run(config, on_update, work)` owns a headless ACP process for the lifetime
of an asynchronous callback. The callback receives a `Session`, issues
sequential `prompt` calls and can obtain a cloneable `Cancellation` handle.
Returning, dropping or timing out the enclosing future closes the process
group. No background session survives its owner.

`Config` supplies an absolute adapter executable, arguments, working
directory, an explicit environment, MCP servers and bounded timeouts.
The child inherits no environment variables. The host advertises neither
filesystem nor terminal access and cancels every permission request.
This is protocol policy, not an operating-system sandbox: callers must
isolate the adapter and constrain its MCP credentials separately.

Updates use the ACP typed schema and a synchronous callback. The callback
must be fast and nonblocking; errors terminate the connection. Applications
can `try_send` to their own bounded durable-event ingestion channel. A turn
has a fixed prompt size; the session has a shared update-count budget. Failed or interrupted
prompts invalidate the session; only a new session may resume work.

Persistence, inboxes, identities, scheduling and domain authorization belong
to the embedding application. `axel-acp` default features retain the managed
CLI host; `axel-core` selects the headless dependency without those features.
## axel-swarm: local run foundation

This crate owns a local controller journal, separate from the replicated signed
log. The library starts no processes; the CLI controller below owns managed hosts.
A trusted host is responsible for authentication, effective policy, process
identity and evidence verification. Caller-supplied time is milliseconds from a
monotonic nondecreasing wall-clock observation. Rejected requests change nothing.

`RunStore::open(path)` opens a SQLite journal.
`create(spec)` inserts a validated, unique run.
`execute(run_id, request)` takes an immediate transaction, replays the bounded
journal, checks request identity, applies the command and commits its receipt
before returning. Same ID and request returns the original receipt. Reusing an
ID with different content is refused. `state(run_id)` returns the replayed state.
A read transaction pins the run and its commands to one database snapshot.

Identifiers are scoped to a run: task and attempt IDs are nonzero u32 counters.
Run and request keys are nonempty UTF-8 strings of at most 128 bytes.
One run holds at most 128 tasks, 256 attempts and 4096 ordinary commands.
One encoded request is at most 16 KiB. These implementation ceilings keep replay
bounded for the initial small-run pilot. Caller policy may choose smaller bounds.
Exit acknowledgements and cancellation have reserved journal capacity.

`RunSpec` carries run ID, root thread, controller environment and `Limits`:
active workers, total starts, task count, depth, command count, estimated spend
in microdollars, lease duration in milliseconds and absolute deadline.
All limits are finite and positive. No run dispatches beyond its deadline.

Commands: post a task with existing dependencies; admit an attempt with a spend
reservation and optional parent; begin launch; observe a live session, an
unknown outcome or a confirmed exit with actual usage; renew a lease; set a
running parent waiting; submit evidence; accept a verified candidate; pause,
resume and cancel. Closed states and observations are Rust enums.
A receipt contains the assigned task/attempt ID or an acknowledgement.

Beginning launch is a one-time transition from reserved to launching.
The host must only spawn after that committed transition, never on an
idempotent retry receipt. Pending launching/running attempts after controller
restart require reconciliation, not automatic launch.
Observing unknown retains resources. Exit is terminal, releases reservations
and records usage exactly once. Contradictory terminal observations are refused.
Waiting parents release active capacity but retain their spend reservation;
resuming requires capacity. Unknown waiting parents conservatively regain
capacity accounting, even if that temporarily exceeds admission limits.

Tasks name the current attempt generation. Evidence submission and acceptance
require that generation and an unexpired lease. Acceptance also requires a
confirmed exit and explicit evidence. Lease expiry never releases resources.
Cancellation prevents admission, stays pending while any worker lacks a confirmed
exit and completes only after all attempts exit. Reserved, unlaunched attempts
can be cancelled without a host acknowledgement. Actual spend can exceed an
estimate; later admission accounts for it and may be refused.

Public Rust shapes live in `crates/swarm/src/types.rs`:

```rust
pub struct TaskId(pub u32);
pub struct AttemptId(pub u32);
pub struct Limits {
    pub active_max: u32, pub starts_max: u32, pub tasks_max: u32,
    pub depth_max: u32, pub commands_max: u32,
    pub spend_microusd_max: u64, pub lease_ms: u64, pub deadline_ms: u64,
}
pub struct RunSpec {
    pub run_id: String, pub root_thread: String,
    pub controller_environment: String, pub limits: Limits,
}
pub struct Request { pub request_id: String, pub at_ms: u64, pub command: Command }
pub enum Command {
    Post { brief: String, dependencies: Vec<TaskId> },
    Admit { task: TaskId, parent: Option<AttemptId>, reservation_microusd: u64 },
    BeginLaunch { attempt: AttemptId },
    Observe { attempt: AttemptId, observation: Observation },
    Renew { attempt: AttemptId },
    SetWaiting { attempt: AttemptId, waiting: bool },
    Submit { attempt: AttemptId, evidence: String },
    Accept { attempt: AttemptId },
    Pause, Resume, Cancel,
}
pub enum Observation {
    Live { session_id: String }, Unknown, Exited { usage_microusd: u64 },
}
pub enum Receipt { Task(TaskId), Attempt(AttemptId), Acknowledged }
pub struct Execution { pub receipt: Receipt, pub is_duplicate: bool }
pub enum RunPhase { Active, Paused, Cancelling, Cancelled }
pub enum AttemptPhase {
    Reserved, Launching, Running { waiting: bool }, Unknown,
    Exited { usage_microusd: u64 },
}
pub struct Task {
    pub brief: String, pub dependencies: Vec<TaskId>,
    pub current_attempt: Option<AttemptId>, pub is_accepted: bool,
}
pub struct Attempt {
    pub task: TaskId, pub parent: Option<AttemptId>, pub depth: u32,
    pub lease_until_ms: u64, pub reservation_microusd: u64,
    pub evidence: Option<String>, pub session_id: Option<String>, pub phase: AttemptPhase,
}
pub struct Run {
    pub spec: RunSpec, pub phase: RunPhase, pub at_ms: u64,
    pub tasks: std::collections::BTreeMap<TaskId, Task>,
    pub attempts: std::collections::BTreeMap<AttemptId, Attempt>,
    /* private ordinary command count */
}
impl Run {
    pub fn active(&self) -> u32;
    pub fn committed_microusd(&self) -> u64;
}
pub struct RunStore { /* SQLite connection */ }
impl RunStore {
    pub fn open(path: &std::path::Path) -> Result<Self, Error>;
    pub fn create(&mut self, spec: &RunSpec) -> Result<(), Error>;
    pub fn execute(&mut self, run_id: &str, request: &Request) -> Result<Execution, Error>;
    pub fn state(&mut self, run_id: &str) -> Result<Run, Error>;
}
pub enum Error {
    Invalid(String), Corrupt(String),
    Database(rusqlite::Error), Json(serde_json::Error),
}
```

Run specifications are stored in a versioned envelope. Unknown versions fail
closed. Session identity remains attached through uncertainty and exit.
`Pause` stops admission and launch; existing workers may still renew, wait,
submit and be accepted. A confirmed exit permits an immediate new attempt;
otherwise the current claim must expire first.

### Local research swarm controller

`axel swarm start BRIEF --agents scout,critic --budget-usd 5` creates a local
run and an ordinary thread, starts one managed ACP turn per selected agent,
then one synthesis turn using the first agent. `--workers` bounds concurrent
turns, `--minutes` bounds elapsed time. The first release accepts two through
four distinct local profiles. It narrows each session to Plan mode and gives
workers no Axel MCP server. It does not promise control of provider-native
children or an operating-system read-only sandbox.

`status RUN --json`, `watch RUN`, `cancel RUN` and `resume RUN` operate on the
local journal. Start opens a dedicated Rex terminal panel, or watches inline
outside Rex. `--no-watch` starts without opening a view. Watch displays tasks,
current sessions, outcomes and estimated budget accounting; `q` detaches and
`c` requests cancellation. Ordinary thread views retain the full transcripts.

The immutable local plan lives alongside the journal under `AXEL_HOME/swarms`.
A per-run OS file lock admits one supervisor. Each fresh launch intent commits
before session preparation and process creation. A restarted supervisor never
relaunches an ambiguous intent: it marks it unknown and preserves reservations.
Known live sessions receive stop requests on cancellation. Successful host exit
or an atomically published host completion receipt confirms adapter cleanup and
releases resources. Receipts carry the exact session identity and are published
only after cleanup. Resume can recover those results without relaunching work. Unknown outcomes remain
visible. Missing usage conservatively charges the reservation, explicitly an
estimate rather than a measured bill. Finishing a research turn accepts its
nonempty report for synthesis only, never as verified code or a proven claim.

`LaunchOptions.mode_cap` can narrow a session without editing its profile.
`HostConfig.single_turn` stops after the first turn and disables queued follow-up
work. `session host --single-turn` runs without the Axel MCP server. `HostConfig.session_timeout` supplies an independent host deadline, required and
bounded to one hour for single-turn hosts. Normal
hosts retain their existing behavior. Host success requires adapter cleanup.


Parallel managed hosts append signed events using an immediate SQLite transaction.
They acquire the writer before reading projection state, so WAL snapshot upgrades
do not discard events under contention. Existing busy timeouts bound the wait.

### Composer swarm launch

`ThreadAction::StartSwarm { command: String }` routes a leading `/swarm`
command locally before agent dispatch. `Deps::start_swarm` is an optional
`Fn(&str, &str) -> anyhow::Result<String>` callback, taking thread ID and
command and returning launch status. Errors retain the draft; success clears it.
The syntax is `/swarm agent1,agent2 $5 research brief`. Budget is explicit USD,
with an optional `$` prefix. The brief is literal text, without shell parsing.
The same CLI validation and admission apply. Launch requires Rex, uses the
thread workspace, and opens the existing live swarm panel. Attachments are
rejected. A panel-open failure after launch returns the run ID as success so
retrying the draft cannot accidentally create a duplicate run.

### Agent-requested swarm launch

A regular agent may start a research run from a plain-language owner request.
Start requires a known caller session matching its agent identity. Admission
checks the existing summon policy for every worker before creating a run.
The immutable plan records the requesting agent and session. Controllers restore
that caller on start and resume, preserving parentage, reach, depth and mode
caps. Sessions on a swarm's thread cannot start nested swarms. Cancel and resume
remain owner-only. Old plans without a caller retain owner-launched semantics.

### Codex question bridge

Codex `item/tool/requestUserInput` is translated to one ACP
`session/request_permission` per question, with `answer:` option IDs.
The host records pending question items even in Autopilot, notifies Rex,
and emits OSC 7501 `state=blocked:kind=question`. The composer opens the
existing Rex question prompt with a floating-pane fallback. Selected labels
are returned as `answers[question_id].answers`. Declining returns an empty
answer list, with chat available for free text. Requests are limited to 16
questions and 32 options per question; malformed requests get an RPC error.

### Activity details

`ThreadData::session_statuses: Vec<axel_store::Status>` carries statuses for live
sessions on the displayed thread. `stream::AgentRecord` adds `message:
Option<String>` and `progress: Option<u8>`. Records retain the agent's name as
their title. Pending question text, active tool summaries and stored status
messages supply detail. Only the selected session supplies progress and kind.
The root record uses the most urgent agent's detail, with no aggregate percent.
Swarm watch emits one root and `task/N` children, with accepted tasks divided by
total tasks as measured progress. Detaching clears the panel's records.

### Thread picker selection

`ThreadPicker.marked: BTreeSet<String>` holds at most `PICK_SELECTION_MAX` IDs,
currently 1000. Refresh removes missing IDs. Filtering preserves marked IDs.
`PickAction::ManageMany(Vec<String>, ThreadOp)` applies one operation to a
snapshot of the marked IDs. Delete confirmation stores that exact set, and any
other key cancels it. Successful actions unmark their ID; failures stay selected.

### Open thread directory

`Deps.open_directory: Option<&OpenThreadFn>` handles `ThreadAction::OpenDirectory`.
`StreamInput::Directory` carries Ctrl+P from the conversation pane. The callback
resolves the thread directory on each invocation, preferring an existing worktree
over the project directory, then falling back to the pane's working directory.
The native file manager runs on the machine hosting Axel.

### Clipboard images (issue #4)

```rust
// axel-acp attach (shared by the web pane and the terminal composer)
pub const STAGED_PREFIX: &str = "image-";
pub fn image_extension(bytes: &[u8]) -> Option<&'static str>;   // ".png" | ".jpg" | ".gif" | ".webp", by magic bytes
pub fn stage_image(bytes: &[u8], dir: &Path, limit: u64) -> anyhow::Result<PathBuf>;
//   dir/image-<random><ext>: a generated name, never one a client chose; refuses more than
//   `limit` bytes or an unknown format. The web upload passes 10 MiB; the terminal composer
//   passes MAX_INLINE_IMAGE_BYTES (5 MiB), so a pasted image is always delivered inline.
pub fn is_staged(path: &Path, dir: &Path) -> bool;   // a file stage_image made directly in dir
pub fn hold_staged(paths: &[PathBuf], dir: &Path);   // refresh the mtime of the staged ones (a draft's lease); other files untouched
// axel-store
pub struct AttachmentUse { pub path: String, pub item_status: Option<ItemStatus>, pub turn_end: Option<ItemStatus> /* None: turn not ended */, pub session_ended: bool, pub thread_state: Option<ThreadState> }
impl Store { pub fn attachment_uses(&self, needle: &str) -> Result<Vec<AttachmentUse>, Error>; }   // UserMessage items whose attachments contain `needle`
// axel (bin) gc
pub const ATTACHMENT_KEEP_SECS: i64 = 7 * 24 * 3600;
pub fn held_attachments(uses: &[AttachmentUse]) -> HashSet<PathBuf>;
pub fn prune_attachments(dir: &Path, now: i64, held: &HashSet<PathBuf>) -> Result<Vec<PathBuf>>;
// web: server::Backend gains `fn tick(&self) {}`, called every poll. POST /api/draft {} -> {generation: u64}
// at page load gives the page an ordered generation that supersedes every earlier one; then
// POST /api/draft {generation, seq: u64, attachments: [String]} -> {} reports the draft's chips after every attach
// and chip removal, unawaited. A report from a superseded or never-given generation, or with a seq not newer than
// the last taken in, is ignored. The composer's backend keeps a
// cmd::web::attachments::DraftHold: the last report, plus /api/attach replies since (up to 32, never evicting),
// less what a successful /api/send carried (a failed send keeps the lease); refreshed hourly from tick.
```
A staged image is deleted by `axel gc` only when it is older than seven days by
mtime and no reference holds it. A reference holds it on a thread that is not
archived or deleted when its UserMessage item is queued (`Pending`) or `Failed`,
or when its turn has no `TurnEnd` yet in a session that has not ended, or that
turn ended `Failed`. A thread this store does not know holds its references.
Drafts are not in the store: the terminal composer and the web composer's
server refresh the mtime of the staged images a draft holds at least hourly, so
a draft never ages out while its pane is open. The page reports its chips to
the server after every attach and removal; a lease is released only by such a
report or by a send that succeeded. Removing a chip never deletes a file. Only files named
`image-*` directly in `~/.axel/attachments` are considered; files a remote host
unpacked into its subdirectories are left alone.

`clipboard::Clipboard` (axel-tui, crate-private) reads the clipboard for Ctrl+V
in the composer: `wl-paste` on Wayland (`$WAYLAND_DISPLAY`), else `xclip` on X11
(`$DISPLAY`), with a 2-second timeout and a byte cap of the limit plus one.
macOS is not supported yet: Ctrl+V there says so. An image (PNG, JPEG, GIF or
WebP) is staged and becomes a chip; text goes through the bracketed-paste path,
so dropped file paths still become chips; no tool, an empty clipboard or an
oversized image is a status line.

### Thread activation (issue #21)

Opening a thread from Rex brings its open view to the front instead of
opening a second tab. Rex Rune's Activity reaches it through the publisher
below (Thread Activity).

```rust
// axel.lua (MODULE_VERSION 3): rex.action axel_open_thread, args { thread_id: String }?
//   With args.thread_id (as a Rex Activity entry passes it) it skips the picker; a thread_id that
//   is not a non-empty string is an error. Either way it starts `axel thread focus -- ID` detached.
// cli: ThreadCommand::Focus { thread: String }   // `axel thread focus THREAD` (id or unique prefix)
// axel (bin) activate
pub enum Activation { Focused, Opened }
pub trait Views {
    fn scope(&self) -> (String, String);                 // (REX_SERVER or "", REX_SESSION): lock and record are per scope and thread
    fn composers(&self) -> Result<Vec<String>>;          // client.list: connected clients labelled axel:<window> attached to this session
    fn describe(&self, client: &str) -> Option<Described>; // client.perform axel.describe; no answer is None
    fn focus(&self, client: &str) -> Result<()>;         // client.perform axel.focus
    fn open(&self, thread_id: &str) -> Result<String>;   // what `axel thread split` does; the new tab's window id
    fn focus_window(&self, window_id: &str) -> Result<bool>; // window forward, its `compose` block focused; false when not in this session
    fn has_window(&self, window_id: &str) -> Result<bool>;   // the window is open in this session (nothing is focused)
}
pub struct Described { pub thread_id: String, pub window_id: Option<String>, pub block_id: Option<String> /* the composer's */ }
pub enum Located { View { client: String, described: Described }, Pending { window_id: String }, Opened { window_id: String } }
pub fn locate(views: &dyn Views, lock_dir: &Path, thread_id: &str, wait: Duration) -> Result<Located>;
//   focus_or_open without the focusing: the same lock, record and wait. The publisher passes
//   wait = 0 and answers with the window at once; the <key>.window record keeps later clicks and a
//   concurrent `axel thread focus` on that one tab while its composer registers.
pub fn lock_dir() -> PathBuf;                            // `activate/` beside the database
pub fn focus_or_open(views: &dyn Views, lock_dir: &Path, thread_id: &str, wait: Duration) -> Result<Activation>;
//   Holds an exclusive lock on lock_dir/<key>.lock, key = FNV-1a 64 hex of (server, session, thread) (File::lock; a crash lets go). Focuses the first
//   composer naming the thread (and removes lock_dir/<key>.window). Else, when <key>.window
//   names a window still open in this session, focuses that window: a tab whose composer hasn't
//   answered yet. Else opens a tab, writes its window id to <key>.window, and keeps the lock until
//   a composer names the thread or `wait` (10 s from the CLI) passes. So concurrent activations open
//   one tab however slow the composer is. Outside Rex the CLI opens the thread as `split` does there.
// composer actions (rex_link): axel.describe -> { thread_id, title, block_id, window_id?, stream_block_id? }
//   (block_id: the composer's own block; window_id: its tab now; stream_block_id: the conversation
//   pane that writes the thread's OSC 7501 records, only while it is open in the composer's tab); axel.focus focuses the composer's window, then its block. Terminal and
//   web composers (`axel web pane THREAD --view composer`) both register; one client per process.
// axel (bin) activate, for the publisher
pub fn composer_clients(listed: &Value, session: Option<&str>) -> Vec<String>;   // connected composers; None: every session
pub fn is_composer_label(label: &str) -> bool;   // "axel:" prefix, not LABEL
pub fn described(reply: &Value) -> Option<Described>;
// axel (bin) ui
pub fn open_split_window_in(rex: &Rex, thread_id: &str) -> Result<String>;   // `split` in rex's session (replaces open_split_window)
pub fn has_window(rex: &Rex, window_id: &str) -> Result<bool>;
// axel-tui exports: AgentRecord, agent_records, ThreadActivity, thread_activity
// axel-rex control: with no server address, macOS uses ~/Library/Application Support/rex/server.sock;
//   elsewhere $XDG_RUNTIME_DIR/rex/server.sock, or /run/user/<uid>/rex/server.sock without it (as `rex` does).
```

### Thread Activity (issue #21)

Threads whose agents work, wait or failed, and threads that finished in the
last ten minutes, show in Rex Rune's Activity list even with no tab open.
Clicking one brings the thread's tab forward or opens one. It follows Rex
Rune's provider contract (kitten-lily/rex-rune df2e419e,
`docs/activity-providers.md`); there is no public feed of Axel's own.

```rust
// axel-tui stream: one record builder for the pane and the publisher
pub struct ThreadActivity { pub state: osc::State, pub kind: Option<osc::Kind>, pub detail: Option<String> }
pub fn thread_activity(agents: &[AgentRecord]) -> ThreadActivity;   // most urgent agent (blocked, error, working,
//   done, idle); detail "<agent>: <message>", else each agent's state; root_report encodes this
// axel-store
pub fn thread_done_at(&self, thread_id: &str) -> Result<Option<i64>, Error>;
//   updated_at (seconds) of the thread's newest `done` status over every session, ended ones
//   included; None without one, or when a working, blocked or error status is newer. Ending a
//   session doesn't touch it, and renewing or restarting the publisher can't move it.
pub fn activity_candidates(&self, done_since: i64) -> Result<Vec<String>, Error>;
//   Open or done threads (not archived or deleted) with a session that isn't ended, or with a status
//   updated at or after done_since: the threads worth building a record for.
// axel (bin) rex_activity
pub const LABEL: &str = "axel:activity";  PROVIDER: &str = "axel";
pub const DONE_FOR: i64 = 600 /* s */;  ENTRIES_MAX: usize = 64;  TTL_S: u64 = 180;
pub struct Entry { pub id /* thread id */, pub title, pub state: osc::State, pub detail: Option<String>, pub block_id: Option<String> }
pub fn qualify(activity: &ThreadActivity, has_live_sessions: bool, done_at: Option<i64>, now: i64) -> Option<osc::State>;
//   working, blocked, error: shown; done (now, or every session ended): shown while now - done_at
//   < DONE_FOR; idle, expired done, archived or deleted: not shown (withdrawn). An empty title is
//   sent as the id's first characters (Rex Rune requires one); title ≤ 80 and detail ≤ 200 chars.
pub fn select(entries: Vec<Entry>) -> Vec<Entry>;  // blocked, error, working, done, then thread id; the first 64
pub trait Transport {                               // the publisher's own rex.control.v1 client
    fn client_id(&self) -> Option<String>;
    fn runes(&mut self) -> Result<Vec<String>>;     // client.list + client.inspect offering client.activity.put
    fn perform(&mut self, rune: &str, action: &str, args: Value) -> Result<(), PerformError>;   // client.perform, timeout_ms 2000
}
pub enum PerformError { NotFound, Refused, Other(String) }   // by Rex error code: not_found, refused, anything else
//   Each Rex Rune stops at its first failure in a tick, so a slow one costs one timeout per tick.
pub struct Publisher { .. }   // what each Rex Rune holds, as acknowledged puts only
impl Publisher {
    pub fn tick(&mut self, t: &mut dyn Transport, wanted: &[Entry], refresh: bool);
    //   Withdraws first (displaced or gone), then puts what changed. A put that failed, was refused or
    //   timed out isn't recorded, so the next tick tries it again. On refresh (every 60 s, and the first
    //   tick) it finds Rex Runes again and marks every entry due for renewal on each (ttl_s 180); an
    //   entry stays due until that Rex Rune acknowledges it, so a renewal cut short by a failure carries
    //   on at the next tick, not the next refresh. NotFound drops
    //   a Rex Rune; Refused (Activity from programs is off) waits for the next refresh. A changed
    //   client_id (a reconnect without the retained identity) forgets everything and puts it all again;
    //   the old identity's entries stay until their lease ends.
    pub fn withdraw_all(&mut self, t: &mut dyn Transport);   // {provider: "axel"} to each, on a clean exit
}
// cli (hidden): `axel rex activity --server unix://…`
//   One per (Axel database, local Rex socket): an flock on $AXEL_HOME/rex-activity/<key>.lock,
//   key = FNV-1a 64 hex of (Store::default_path(), socket path). A second instance exits at once.
//   Started detached and best effort (errors ignored) by `axel session host` before harness_env strips
//   REX_*, and by the dashboard, with the server they run under: `ensure_running(server)` touches
//   <key>.wanted, then spawns. After 5 minutes with nothing to publish it withdraws, lets go of the
//   lock, and runs on if <key>.wanted changed meanwhile and it gets the lock back; so a host starting
//   while it exits is never left without a publisher. Only unix:// servers (this machine).
//   Client label `axel:activity` (composer lookups skip it); session.attach_all and its reconnect
//   token, so a drop resumes the same client ID; declares client.activity.activate with args
//   {provider, id} (strict schema). Every 2 s it reads the store and puts what changed; every 60 s it
//   renews everything. Entries: provider "axel", id = thread id, title, state, detail, activatable,
//   ttl_s 180, block_id = stream_block_id of the first composer of the thread by (window_id,
//   client_id) that names one, looked up every 5 s on a second connection.
//   enum Pane { Stream(block_id), Legacy }: a composer whose describe has no stream_block_id key
//   (an older Axel) is a Legacy view. With only Legacy views open (no known pane), the thread's entry
//   is withdrawn, since that view may list its own row, and put again once they close. A current
//   composer with stream_block_id null (no pane in its tab, or a web pane) hides nothing. One block per entry is all the contract
//   takes: other open views of the thread still list their own pane rows beside the entry's
//   suppressing view. A web conversation pane writes no OSC 7501, so there the entry stays listed.
//   Clicks: a provider other than "axel" or a thread not in the current set answers null (and
//   withdraws that id). Otherwise a worker thread runs activate::locate in the clicked session_id
//   (wait 0) and answers {"target": {session_id, window_id, block_id?}}: an open composer's window and
//   block, a pending tab's window, or the new tab's window. Publication sends its requests without
//   blocking the connection: while one waits (up to 5 s) for its answer, clicks that arrive start
//   their worker at once and ready answers go out (client.reply, abandoned at once: not waited on). So neither a slow
//   Rex Rune nor a slow click holds the other up.
pub trait Wire { fn client_id(&self) -> Option<String>; fn send_request(..) -> Result<String, Error>; fn next_message(&mut self, wait: Duration) -> Result<Option<Incoming>, Error>; fn abandon(&mut self, id: &str); }   // impl for Control
// axel-rex control
pub struct ActionSpec { pub name: &'static str, pub title: String, pub description: String, pub args: Option<Value> }   // args: a JSON schema Rex checks before the request arrives
impl Control {
    pub fn client_id(&self) -> Option<&str>;        // welcome.client.client_id
    pub fn send_request(&mut self, method: &str, payload: Value) -> Result<String, Error>;   // the request id; no wait
    pub fn next_message(&mut self, wait: Duration) -> Result<Option<Incoming>, Error>;   // queued events first
    pub fn abandon(&mut self, id: &str);   // stop awaiting a sent request; its late answer is dropped
}
pub enum Incoming { Event(Event), Response { id: String, outcome: Result<Value, Error> } }
//   Only awaited requests are kept, so abandoned ones pile nothing up. An answer nobody awaits (abandoned,
//   or one arriving during call()) is dropped. WireTransport abandons every request that timed out or failed.
pub fn socket_path(server: Option<&str>) -> Result<PathBuf, Error>;   // now public: the lock key's endpoint
```

Turn on **Settings → Remote Hosts → Activity from programs** for this
machine in Rex Rune; `axel rex setup` says so. Until then Rex Rune refuses
the puts, and the publisher tries again each minute.

## Token inspector (ADR 0017)

### axel-store additions (local-only table `model_requests`, migration v11)

```rust
pub enum ModelProvider { Anthropic, OpenAi, ChatGpt, Nous }           // as_str/parse: "anthropic" | "openai" | "chatgpt" | "nous"
pub enum RequestOutcome { InFlight, Completed, HttpError, Failed, Cancelled }
pub enum ContextKind { System, ToolDefinition, UserText, AssistantText, ToolCall, ToolResult, Image, Reasoning, Other }
pub struct ContextPart { pub kind: ContextKind, pub label: String /* tool name for tool parts */, pub bytes: u64, pub count: u32 }
pub struct ContextBreakdown { pub parts: Vec<ContextPart> /* largest first, ≤ CONTEXT_PARTS_MAX = 64 */, pub messages: u32, pub tools: u32 }
pub struct ModelRequest {
    pub id: String, pub session_id: String, pub thread_id: String, pub agent_pubkey: String, pub turn: Option<u32>,
    pub provider: ModelProvider, pub endpoint: String /* path, no secret prefix, no query */, pub model: Option<String>,
    pub started_at_ms: i64, pub first_byte_ms: Option<u32>, pub duration_ms: Option<u32>, pub http_status: Option<u16>,
    pub streamed: bool, pub outcome: RequestOutcome,
    pub input_tokens: Option<u64> /* uncached */, pub output_tokens: Option<u64>, pub cache_read_tokens: Option<u64>,
    pub cache_write_tokens: Option<u64>, pub reasoning_tokens: Option<u64>,
    pub request_bytes: u64, pub response_bytes: u64, pub stop_reason: Option<String>, pub error: Option<String> /* ≤ 500 bytes, never a body or header */,
    pub breakdown: Option<ContextBreakdown>,
}
impl ModelRequest { pub fn context_tokens(&self) -> u64; pub fn cost_usd_est(&self) -> f64; }
pub struct ModelRequestFilter { pub thread_id: Option<String>, pub session_id: Option<String>, pub agent_pubkey: Option<String>, pub since_ms: i64, pub limit: usize /* ≤ MODEL_REQUESTS_LIMIT_MAX = 5000 */ }
impl Store {
    pub fn record_model_request(&self, r: &ModelRequest) -> Result<(), Error>;   // upsert by id: at start (InFlight), again at the end
    pub fn model_request(&self, id: &str) -> Result<Option<ModelRequest>, Error>;
    pub fn model_requests(&self, f: &ModelRequestFilter) -> Result<Vec<ModelRequest>, Error>;   // newest first
    pub fn prune_model_requests(&self, before_ms: i64) -> Result<usize, Error>;
}
```

### axel-proxy (new crate; the per-session proxy)

```rust
pub enum OpenAiUpstream { ApiKey /* https://api.openai.com/v1 */, ChatGpt /* https://chatgpt.com/backend-api/codex */ }
pub struct NousKey;   // NousKey::new(&str) -> anyhow::Result<NousKey>: printable ASCII, ≤ 256 bytes; Debug prints <redacted>; the header value is marked sensitive
pub enum Provider {   // ADR 0018
    Native { anthropic_upstream: Option<String> /* None: https://api.anthropic.com; Some: the user's own ANTHROPIC_BASE_URL, https only */, openai_upstream: OpenAiUpstream },
    Nous { key: NousKey, gemini_fallback_model: Option<String> /* one retry when Nous refuses a Gemini model by policy */ },
}
pub struct ProxyConfig { pub session_id: String, pub thread_id: String, pub agent_pubkey: String, pub provider: Provider }
pub trait RequestSink: Send + Sync + 'static { fn record(&self, request: &axel_store::ModelRequest); }   // called at start and at end of each request; must not block for long
pub struct Proxy;   // dropping it (or shutdown) stops the listener
impl Proxy {
    pub async fn start(config: ProxyConfig, sink: std::sync::Arc<dyn RequestSink>) -> anyhow::Result<Proxy>;
    pub fn anthropic_base_url(&self) -> String;   // http://127.0.0.1:<port>/<secret>/anthropic   → ANTHROPIC_BASE_URL
    pub fn openai_base_url(&self) -> String;      // http://127.0.0.1:<port>/<secret>/openai      → Codex custom provider base_url
    pub fn gemini_base_url(&self) -> Option<String>;   // http://127.0.0.1:<port>/<secret>/gemini → GOOGLE_GEMINI_BASE_URL; Some only on Nous
    pub fn set_turn(&self, turn: Option<u32>);
    pub async fn shutdown(self);
}
```
`Store::thread_inspected(thread_id) -> Result<bool>`, `Store::set_thread_inspected(thread_id, on: bool)`, `Store::inspected_threads() -> Result<Vec<String>>` (≤ `INSPECTED_THREADS_MAX` = 1000; local-only table `inspected_threads`; a thread never turned on is off). `axel inspect on|off|status [--thread]` sets and reads it; `r` in the pane toggles the scoped thread.
Session host: on the harness's own provider, proxy only when the session's thread is inspected (or `AXEL_INSPECT=1`; `AXEL_INSPECT=0` forces it off); Claude gets `ANTHROPIC_BASE_URL`; the Codex adapter gets `AXEL_CODEX_BASE_URL` and adds `-c model_provider=axel -c model_providers.axel.{name,base_url,wire_api="responses",requires_openai_auth=true}` to `codex app-server`. A proxy that can't start leaves the session direct, with a notice on the thread.
The host runs the proxy on its own two-thread runtime and feeds `set_turn` through `HostConfig::on_turn`; rows go to the store through a dedicated writer thread (its own connection) behind a bounded channel that drops rows when full. A user's own `ANTHROPIC_BASE_URL` becomes the Anthropic upstream (https only); an inherited proxy URL from a parent session is dropped. Allowlist: `/v1/messages`, `/v1/messages/count_tokens`, `/v1/models` (Anthropic), `/responses`, `/responses/compact`, `/models` (OpenAI). `axel gc` prunes rows older than 30 days.

### Providers (ADR 0018)

```rust
// axel-store (local-only table `harness_providers`, migration v20 in this fork; upstream's v18)
pub enum Provider { Native /* default */, Nous }   // as_str/parse: "native" | "nous"; fn serves(self, &Harness) -> bool: Nous serves Claude, Codex, Antigravity
impl Store {
    pub fn harness_provider(&self, h: &Harness) -> Result<Provider, Error>;               // no row: Native; an unknown stored value is an error, never Native
    pub fn set_harness_provider(&self, h: &Harness, p: Provider) -> Result<(), Error>;    // Native deletes the row; a provider that doesn't serve h is refused
}
// axel-acp HostConfig additions
pub adapter_args: Vec<String>,     // appended to the adapter's command line (Antigravity on Nous: --gemini-dir ~/.axel/antigravity)
pub reads_plan_limits: bool,       // false on a provider other than the harness's own: its quota isn't theirs
```
`axel provider [status]` lists each harness's provider and whether the Nous key is set; `axel provider use <harness> native|nous`; `axel provider key nous [--remove]` stores the key in the keychain (`axel`/`nous`; typed without echo, or one line of stdin, ≤ 1 KiB). `AXEL_NOUS_API_KEY` is read where there is no keychain item, then removed from the host's environment before the adapter starts.
On Nous the host always runs the proxy (rows only if the thread is inspected) and fails the session if there is no key or the proxy can't start. Forwarded requests carry only `content-type`, `accept`, `anthropic-version`, `anthropic-beta`, the owner's `Authorization` and `User-Agent: axel/<version>`; the body's `model` becomes Nous's slug (`anthropic/claude-opus-5.5`, `openai/gpt-5.5`, `google/<gemini>`), and a body without one is refused (400) before it reaches Nous. Responses requests: `namespace` tools (in `tools` and in `input` items' `tools`) become `function` tools named `<namespace>__<name>` (else ≤ 64 bytes with a 16-hex FNV-1a suffix; ≤ 4096 per request), namespaced `function_call` history items likewise; the answer's `function_call` items (any depth ≤ 16, SSE `data:` lines as they complete, ≤ 8 MiB held, or a whole JSON answer) get `namespace` and the bare `name` back. Gemini side (Nous only): `POST /<secret>/gemini/v1beta/models/<model>:generateContent|streamGenerateContent`, model `[A-Za-z0-9][A-Za-z0-9._-]{0,63}` without `..`; translated to `POST /v1/chat/completions` (≤ 600 s in all); `streamGenerateContent` asks for a stream (`stream_options.include_usage`) and sends a Gemini chunk per text or reasoning delta, then one last chunk with the tool calls (≤ 128, ≤ 32 MiB held), `thoughtSignature`, `finishReason` and `usageMetadata` (event lines ≤ 4 MiB; a fault or a provider error mid-stream ends it with a Gemini error event); `generateContent` is answered whole (≤ 32 MiB); errors as Gemini error bodies; rows record endpoint `/v1beta/models:(stream)generateContent`. Antigravity on Nous: `GOOGLE_GEMINI_BASE_URL`, `GEMINI_API_KEY=axel-session-proxy` (a placeholder), `agy acp --gemini-dir ~/.axel/antigravity` with `{"modelProvider":"gemini"}` merged into its `antigravity-cli/settings.json`.

### axel (bin) and axel-tui additions

`axel inspect` toggles a large floating Rex pane (`axel ui --screen inspect`; outside Rex, inline). `Screen::Inspect` reads `model_requests`.
