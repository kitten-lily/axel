use axel_store::{AgentColor, Declutter, Effort, RuntimeMode};
use clap::{Parser, Subcommand, ValueEnum};

/// Axel: agent orchestration, designed for Rex.
///
/// With no subcommand, `axel` opens the launcher. Inside Rex it opens as a
/// floating centered pane; elsewhere it runs inline.
#[derive(Parser, Debug)]
#[command(name = "axel", version, about, long_about = None)]
pub struct Cli {
    #[command(subcommand)]
    pub command: Option<Command>,
}

#[derive(Subcommand, Debug)]
pub enum Command {
    /// Install the latest release using https://axel.md/install.
    Update,
    /// Run and observe a bounded research swarm.
    Swarm {
        #[command(subcommand)]
        command: crate::cmd::swarm::SwarmCommand,
    },
    /// Run the TUI in the current terminal (what the floating pane runs).
    Ui {
        /// Screen to open on. Defaults to inbox when something needs you, else launcher.
        #[arg(long, value_enum)]
        screen: Option<ScreenArg>,
        /// Thread to open (with --screen thread), or whose spend to show (with --screen usage).
        #[arg(long)]
        thread: Option<String>,
    },
    /// Sessions: one agent instance on a thread.
    #[command(visible_alias = "sessions")]
    Session {
        #[command(subcommand)]
        command: SessionCommand,
    },
    /// Tail a managed session's raw harness log.
    #[command(visible_alias = "logs")]
    Log {
        session: String,
        #[arg(long, short)]
        follow: bool,
    },
    /// Agents: named Ed25519 identities with a harness profile and an inbox.
    #[command(visible_alias = "agents")]
    Agent {
        #[command(subcommand)]
        command: AgentCommand,
    },
    /// Teams: named sets of agents with skills and a reach rule they share.
    #[command(visible_alias = "teams")]
    Team {
        #[command(subcommand)]
        command: TeamCommand,
    },
    /// Skills this project can use: directories, and remote skills pinned in AXEL.lock.
    #[command(visible_alias = "skill")]
    Skills {
        #[command(subcommand)]
        command: SkillsCommand,
    },
    /// Threads: units of work (project + agent + workspace + intent).
    #[command(visible_alias = "threads")]
    Thread {
        #[command(subcommand)]
        command: ThreadCommand,
    },
    /// Ingest a harness hook event from stdin (used by generated hook configs).
    Hook {
        /// Harness that produced the event.
        #[arg(value_enum)]
        harness: HarnessArg,
        /// Only run the PreToolUse guard (managed sessions: the host owns status).
        #[arg(long)]
        guard_only: bool,
    },
    /// Report a status for the current thread (reads $AXEL_THREAD).
    Status {
        /// idle | working | done | blocked | error | clear
        state: String,
        /// One-line message.
        msg: Option<String>,
        /// For blocked: permission | question | auth
        #[arg(long)]
        kind: Option<String>,
    },
    /// Send a signed message to agents by `@name` (as the owner, or as $AXEL_AGENT).
    #[command(alias = "msg")]
    Send {
        /// Message text; `@name` mentions are resolved to recipients.
        text: Vec<String>,
        /// News that needs no reply: read with the recipient's next turn,
        /// never starting one or summoning anyone.
        #[arg(long, conflicts_with = "reply")]
        fyi: bool,
        /// Recipients by name, instead of the `@name`s in the text (repeatable).
        #[arg(long = "to", value_name = "NAME")]
        to: Vec<String>,
        /// An answer to the recipient's message (what a session returns when
        /// its turn ends); never summons.
        #[arg(long, hide = true)]
        reply: bool,
    },
    /// Print an inbox.
    Inbox {
        /// Agent name; defaults to the owner's inbox.
        #[arg(long)]
        agent: Option<String>,
        #[arg(long)]
        json: bool,
    },
    /// Get this machine ready and create an agent (runs by itself the first time).
    Setup {
        /// Choose everything: harness, skills, colour, mode, and more agents.
        #[arg(long)]
        custom: bool,
        /// Ask nothing: the defaults and the first free name (for scripts).
        #[arg(long, conflicts_with = "custom")]
        yes: bool,
    },
    /// The built-in Claude Code ACP agent (what managed Claude sessions run).
    #[command(name = "claude-acp", hide = true)]
    ClaudeAcp,
    /// The built-in Codex ACP agent (what managed Codex sessions run).
    #[command(name = "codex-acp", hide = true)]
    CodexAcp,
    /// Inspect each request agents send to their model, in a large Rex
    /// pane (again to hide it); outside Rex, right here.
    Inspect {
        /// `on` or `off` records a thread's new managed sessions or stops
        /// (off until you turn it on); `status` says which.
        #[command(subcommand)]
        switch: Option<InspectSwitch>,
        /// The thread (default: $AXEL_THREAD; the pane: else every thread).
        #[arg(long, global = true)]
        thread: Option<String>,
    },
    /// Who serves each harness's model calls on this machine: its own
    /// provider, or Nous Portal on your Nous key.
    Provider {
        #[command(subcommand)]
        command: Option<ProviderCommand>,
    },
    /// Your usage dashboard: rankings of agents, models, threads and days,
    /// peak hours and what drives the spend, in a large Rex pane (again to
    /// hide it); outside Rex, in your browser.
    Usage {
        /// Reconcile native logs and print 24-hour estimates instead of opening the dashboard.
        #[arg(long, conflicts_with = "pane")]
        refresh: bool,
        /// The small tokens pane in the top-right corner instead: each agent's
        /// spend, context fill and plan limits (again to hide it).
        #[arg(long)]
        pane: bool,
        /// What `axel usage` does now; kept so older scripts still work.
        #[arg(long, hide = true, conflicts_with_all = ["refresh", "pane"])]
        web: bool,
    },
    /// Check Rex, keystore and database health.
    Doctor,
    /// Prune old turn checkpoints (archived threads after a week; a month for
    /// live ones, keeping each session's latest turns).
    Gc,
    /// Axel's part of Rex: the `axel.lua` module that lets agents' questions
    /// reach you in every Rex app, Mac and iPhone.
    Rex {
        #[command(subcommand)]
        command: RexCommand,
    },
    /// `axel-links://` links (a click on a run of tool calls opens its details).
    Links {
        #[command(subcommand)]
        command: LinksCommand,
    },
    /// Open an `axel-links://` link (what the links handler app runs).
    #[command(hide = true)]
    OpenUrl { url: String },
    /// Start the MCP server on stdio (for MCP client integration).
    Mcp,
    /// Remote machines that run agents for this one.
    #[command(visible_alias = "hosts")]
    Host {
        #[command(subcommand)]
        command: HostCommand,
    },
    /// Your other machines: link one so it acts for you, list, revoke.
    #[command(visible_alias = "devices")]
    Device {
        #[command(subcommand)]
        command: DeviceCommand,
    },
    /// How thread views are drawn: `terminal` (text, the default) or `web`
    /// (experimental: a web page drawn by Ladybird, where it is installed).
    Panes {
        #[arg(value_name = "terminal|web", value_parser = crate::cmd::display::parse_display)]
        choice: Option<crate::cmd::display::Display>,
    },
    /// A thread's view as a web page (RFD 0007).
    #[command(hide = true)]
    Web {
        #[command(subcommand)]
        command: WebCommand,
    },
    /// Exchange threads, transcripts and job branches with remote hosts.
    Sync {
        /// Host label; all hosts when omitted.
        host: Option<String>,
        /// Keep syncing while the host runs sessions for us.
        #[arg(long)]
        follow: bool,
    },
    /// Scheduled work: messages that arrive in an agent's inbox at a set time.
    #[command(visible_alias = "schedules")]
    Schedule {
        #[command(subcommand)]
        command: ScheduleCommand,
    },
}

#[derive(Subcommand, Debug)]
pub enum ScheduleCommand {
    /// Arm a schedule: AGENT gets PROMPT on a thread at a set time.
    Add(Box<ScheduleAdd>),
    /// List schedules, with their next run.
    #[command(visible_alias = "list")]
    Ls {
        /// Cancelled and finished ones too.
        #[arg(long)]
        all: bool,
    },
    /// Cancel a schedule (id or unique prefix).
    #[command(visible_alias = "cancel")]
    Rm { schedule: String },
    /// Send every run that is due (run it from cron every minute; running it twice sends nothing new).
    Tick,
}

/// `axel schedule add`'s arguments: one place (`--thread` or `--new`) and one
/// time (`--at`, `--every` or `--daily`).
#[derive(clap::Args, Debug)]
#[command(group = clap::ArgGroup::new("place").required(true).args(["thread", "new"]))]
#[command(group = clap::ArgGroup::new("when").required(true).args(["at", "every", "daily"]))]
pub struct ScheduleAdd {
    /// The recipient, `@name` or `name`.
    pub agent: String,
    /// Every run on this thread (id or unique prefix).
    #[arg(long)]
    pub thread: Option<String>,
    /// A new thread with this title for every run.
    #[arg(long = "new", value_name = "TITLE")]
    pub new: Option<String>,
    /// A project for the new thread (repeatable); the current directory when none.
    #[arg(long = "project", value_name = "DIR", requires = "new")]
    pub projects: Vec<std::path::PathBuf>,
    /// One run at this RFC 3339 time (`2026-11-26T09:00:00+01:00`).
    #[arg(long, value_name = "RFC3339")]
    pub at: Option<String>,
    /// A run every DURATION (`90s`, `15m`, `2h`, `7d`; at least a minute).
    #[arg(long, value_name = "DURATION")]
    pub every: Option<String>,
    /// A run every day at HH:MM.
    #[arg(long, value_name = "HH:MM")]
    pub daily: Option<String>,
    /// The UTC offset of --daily (`+01:00`); this machine's current offset when omitted.
    #[arg(long, value_name = "OFFSET", requires = "daily", allow_hyphen_values = true)]
    pub tz: Option<String>,
    /// Most runs it sends (default 1000).
    #[arg(long, value_name = "N")]
    pub runs_max: Option<u32>,
    /// No run after this RFC 3339 time.
    #[arg(long, value_name = "RFC3339")]
    pub until: Option<String>,
    /// What the agent is asked, every run.
    #[arg(required = true)]
    pub prompt: Vec<String>,
}

#[derive(Subcommand, Debug)]
pub enum DeviceCommand {
    /// Make another machine one of yours: install Axel there over SSH, check
    /// it is the machine you meant, sign the link, and sync everything.
    Link {
        /// Name for the machine (also its host label).
        label: String,
        /// SSH destination; defaults to the label.
        #[arg(long)]
        ssh: Option<String>,
        /// How to prove the far end is that machine: `ssh` (its host key in
        /// known_hosts), `confirm` or `wireguard` (compare a code).
        #[arg(long, default_value = "ssh", value_parser = parse_route)]
        route: axel_store::PairingRoute,
        /// The code `axel device code` printed on the other machine.
        #[arg(long)]
        code: Option<String>,
        /// Install what's missing there (Node, Claude Code) with Homebrew and npm.
        #[arg(long)]
        install: bool,
    },
    /// List the machines this one knows.
    #[command(alias = "list")]
    Ls,
    /// Withdraw a machine: nothing it signs from now on speaks for you.
    Revoke { label: String },
    /// Print the code to compare when OWNER links this machine.
    Code { owner: String },
    /// Settle names two linked machines both gave an agent: identical agents
    /// merge into one; for the others, keep one or rename one.
    Merge {
        /// The name to settle; every shared name when omitted.
        name: Option<String>,
        /// Keep this agent profile (id or unique prefix) and merge the others
        /// named NAME into it: their instances become its instances.
        #[arg(long, value_name = "PROFILE", requires = "name", conflicts_with = "rename")]
        keep: Option<String>,
        /// Give this agent profile (id or unique prefix) another name.
        #[arg(long, num_args = 2, value_names = ["PROFILE", "NEW_NAME"], requires = "name")]
        rename: Option<Vec<String>>,
    },
}

fn parse_route(text: &str) -> Result<axel_store::PairingRoute, String> {
    text.replace('-', "_").parse().map_err(|_| {
        let names: Vec<&str> = axel_store::PairingRoute::ALL.iter().map(|r| r.as_str()).collect();
        format!("one of {}", names.join(", "))
    })
}

#[derive(Subcommand, Debug)]
pub enum WebCommand {
    /// This pane shows one of a thread view's panes as a web page (what a web pane runs).
    Pane {
        thread: String,
        #[arg(long, default_value = "messages", value_name = "messages|composer|activity|controls", value_parser = crate::cmd::display::parse_pane)]
        view: crate::cmd::display::Pane,
    },
    /// Serve a thread view's page and print its address, for a desktop browser.
    Serve {
        thread: String,
        #[arg(long, default_value = "messages", value_name = "messages|composer|activity|controls", value_parser = crate::cmd::display::parse_pane)]
        view: crate::cmd::display::Pane,
    },
    /// This pane shows the launcher's header: the axolotl and "Why not today?".
    #[command(hide = true)]
    Header,
    /// This pane shows the usage dashboard (what `axel usage` opens in Rex).
    Usage {
        /// Serve it and open it in your browser instead, until interrupted.
        #[arg(long)]
        browser: bool,
    },
}

#[derive(Subcommand, Debug)]
pub enum HostCommand {
    /// Install Axel on a machine reachable over SSH and register it.
    Add {
        /// Name for the host (also its Rex host label, if Rex knows one).
        label: String,
        /// SSH destination; defaults to the label.
        #[arg(long)]
        ssh: Option<String>,
        /// Install what's missing there (Node, Claude Code, the ACP adapter) with Homebrew and npm.
        #[arg(long)]
        install: bool,
    },
    /// List hosts.
    #[command(alias = "list")]
    Ls,
    /// Forget a host.
    #[command(alias = "remove")]
    Rm { label: String },
    /// Serve one request from another machine (run over SSH).
    #[command(hide = true)]
    Rpc,
}

#[derive(Subcommand, Debug)]
pub enum AgentCommand {
    /// Create an agent: generates a key, stores it, attests it, records it.
    #[command(aliases = ["create", "add"])]
    New {
        name: String,
        /// The harness, and optionally its model: `claude`, `claude/opus`,
        /// `codex/gpt-5.5`, `goose`, `cursor`… (default: claude, its default model).
        #[arg(value_name = "HARNESS[/MODEL]")]
        runs: Option<String>,
        /// The harness alone, as a flag (same as the argument without a model).
        #[arg(long, conflicts_with = "runs")]
        harness: Option<String>,
        #[arg(long)]
        model: Option<String>,
        /// Claude Code config directory, or `default` for its standard login. Local only.
        #[arg(long, value_name = "DIR|default")]
        claude_config_dir: Option<String>,
        /// How hard its model thinks, where the harness has such a setting
        /// (default: the harness's own).
        #[arg(long, value_enum, value_name = "LEVEL")]
        effort: Option<EffortArg>,
        /// Comma-separated skill names, or `*`.
        #[arg(long, default_value = "*")]
        skills: String,
        #[arg(long)]
        prompt: Option<String>,
        #[arg(long, value_enum)]
        color: Option<AgentColorArg>,
        /// autopilot never asks; edits auto-accepts file edits; supervised asks; plan is read-only.
        #[arg(long, value_enum, default_value_t = RuntimeModeArg::Autopilot)]
        runtime_mode: RuntimeModeArg,
        /// Run it on this host (see `axel host`) unless told otherwise.
        #[arg(long, value_name = "HOST")]
        host: Option<String>,
        #[command(flatten)]
        policy: PolicyArgs,
    },
    /// Change anything about an agent: its name, harness, model, reasoning
    /// effort, skills, prompt, colour, permissions, budget, runtime mode or
    /// default host.
    Edit {
        name: String,
        /// Switch it to this harness, and optionally model: `codex`, `claude/fable`.
        #[arg(value_name = "HARNESS[/MODEL]")]
        runs: Option<String>,
        /// Switch its model only (`default` for the harness's own).
        #[arg(long)]
        model: Option<String>,
        /// Claude Code config directory, or `default` for its standard login. Local only.
        #[arg(long, value_name = "DIR|default")]
        claude_config_dir: Option<String>,
        /// Remove the agent's explicit Claude Code config directory selection.
        #[arg(long, conflicts_with = "claude_config_dir")]
        inherit_claude_config: bool,
        /// Change how hard its model thinks (`default` for the harness's own).
        #[arg(long, value_enum, value_name = "LEVEL")]
        effort: Option<EffortArg>,
        /// What a decluttered thread (Ctrl+O in the composer) still shows of
        /// this agent: `everything`, `outcomes` (what each turn came to: its
        /// replies to you and reports to other agents, the default) or
        /// `replies` (its replies to you only).
        #[arg(long, value_enum)]
        declutter: Option<DeclutterArg>,
        /// Rename it. Its key, policy and history stay; sessions already
        /// running keep the old name until they restart.
        #[arg(long = "name", value_name = "NEW_NAME")]
        name_to: Option<String>,
        /// Replace its skills: comma-separated names, or `*`.
        #[arg(long)]
        skills: Option<String>,
        /// Replace its standing prompt (`""` clears it).
        #[arg(long)]
        prompt: Option<String>,
        #[arg(long, value_enum)]
        color: Option<AgentColorArg>,
        #[arg(long, value_enum)]
        runtime_mode: Option<RuntimeModeArg>,
        /// Run it on this host unless told otherwise; `local` runs it here again.
        #[arg(long, value_name = "HOST|local")]
        host: Option<String>,
        #[command(flatten)]
        policy: PolicyArgs,
    },
    /// List agents.
    #[command(alias = "list")]
    Ls {
        #[arg(long)]
        json: bool,
    },
    /// Show one agent, including its attestation.
    #[command(alias = "info")]
    Show { name: String },
    /// Archive an agent (keeps its key and history).
    Archive { name: String },
}

/// Who an agent may reach and what it may spend (`agent new` / `agent edit`).
///
/// Agents reach nobody by default: an agent can message or summon another
/// only when allowed.  Loops (summoning an agent already in the chain) are
/// always refused, and chains stop at `--max-depth`.
#[derive(clap::Args, Debug, Default, Clone)]
pub struct PolicyArgs {
    /// Let this agent message and summon these agents (names, comma-separated, repeatable).
    #[arg(long, value_delimiter = ',', value_name = "AGENT")]
    pub allow: Vec<String>,
    /// Take these agents off the list.
    #[arg(long, value_delimiter = ',', value_name = "AGENT")]
    pub disallow: Vec<String>,
    /// Replace the list: nobody, any agent, the other members of its teams,
    /// or as its teams' leads allow (`--allow` names still come on top).
    #[arg(long, value_enum)]
    pub reach: Option<ReachArg>,
    /// Daily spend cap in estimated USD, or `unlimited` (the default).
    #[arg(long, value_name = "USD|unlimited")]
    pub daily_usd: Option<String>,
    /// How deep a summon chain this agent may extend (default 3).
    #[arg(long, value_name = "N")]
    pub max_depth: Option<u32>,
}

#[derive(Copy, Clone, Debug, ValueEnum, PartialEq, Eq)]
pub enum ReachArg {
    Nobody,
    Anyone,
    /// The other members of its teams.
    Team,
    /// Its teams' leads if it is a member; every member of a team it leads.
    Lead,
}

#[derive(Subcommand, Debug)]
pub enum TeamCommand {
    /// Create a team of agents.
    #[command(aliases = ["create", "add"])]
    New {
        name: String,
        /// The agent that leads it (joins as a member).
        #[arg(long, value_name = "AGENT")]
        lead: Option<String>,
        /// A member, with an optional role shown in the roster (repeatable).
        #[arg(long = "member", value_name = "AGENT[:ROLE]")]
        members: Vec<String>,
        /// A skill source in AXEL.md's `skills:` syntax, installed for every member (repeatable).
        #[arg(long = "skills", value_name = "SOURCE")]
        skills: Vec<String>,
        /// Who members may reach: each other, through the lead, or no team rule.
        #[arg(long, value_enum, default_value_t = TeamReachArg::None)]
        reach: TeamReachArg,
    },
    /// Change a team's members, lead, skills or reach.
    Edit {
        name: String,
        /// Add a member, or change its role (repeatable).
        #[arg(long = "add", value_name = "AGENT[:ROLE]")]
        add: Vec<String>,
        /// Take a member out (repeatable).
        #[arg(long = "remove", value_name = "AGENT")]
        remove: Vec<String>,
        /// Make this agent the lead (joins as a member).
        #[arg(long, value_name = "AGENT")]
        lead: Option<String>,
        /// Replace the skill sources (repeatable).
        #[arg(long = "skills", value_name = "SOURCE")]
        skills: Vec<String>,
        #[arg(long, value_enum)]
        reach: Option<TeamReachArg>,
    },
    /// Show one team: members, roles, lead, skills and reach.
    #[command(alias = "info")]
    Show { name: String },
    /// List teams.
    #[command(alias = "list")]
    Ls,
    /// Archive a team: its reach rule and skills stop applying.
    #[command(aliases = ["archive", "delete"])]
    Rm { name: String },
}

#[derive(Copy, Clone, Debug, ValueEnum, PartialEq, Eq)]
pub enum TeamReachArg {
    /// Members may reach each other.
    Team,
    /// The lead may reach every member; members may reach the lead alone.
    Lead,
    /// No team rule: each member's own reach applies.
    None,
}

impl From<TeamReachArg> for axel_store::TeamReach {
    fn from(r: TeamReachArg) -> Self {
        match r {
            TeamReachArg::Team => axel_store::TeamReach::Team,
            TeamReachArg::Lead => axel_store::TeamReach::Lead,
            TeamReachArg::None => axel_store::TeamReach::None,
        }
    }
}

#[derive(Subcommand, Debug)]
pub enum ThreadCommand {
    /// Create a thread and spin up its first agent session.
    #[command(aliases = ["create", "start"])]
    New {
        /// What we're building (the intent; also the first prompt).
        title: Vec<String>,
        /// Agent to start. Ignored with --no-launch.
        #[arg(long, required_unless_present = "no_launch")]
        agent: Option<String>,
        /// Project directories (repeatable). None = scratch thread. Default: current directory.
        #[arg(long = "project", value_name = "DIR")]
        projects: Vec<std::path::PathBuf>,
        /// Start with no project at all (scratch).
        #[arg(long)]
        scratch: bool,
        /// Work in a new git worktree on this branch (default: axel/<slug>).
        /// With a host, BRANCH is the remote job's branch there.
        #[arg(long, value_name = "BRANCH", num_args = 0..=1, default_missing_value = "")]
        worktree: Option<String>,
        /// Prepare and record the workspace without starting a session.
        #[arg(long)]
        no_launch: bool,
        /// managed (default when the ACP adapter is installed) or pane.
        #[arg(long, value_enum)]
        runtime: Option<RuntimeArg>,
        /// Run the agent on this host (default: the agent's own; `local` for here).
        /// Remote agents always work on their own branch.
        #[arg(long, value_name = "HOST|local")]
        host: Option<String>,
        /// Host a managed session in this process instead of detached (in
        /// Rex: in this pane instead of a detached one).
        #[arg(long)]
        here: bool,
        /// Then bring the thread's view to the front, as `axel thread focus`
        /// does (in Rex).
        #[arg(long, conflicts_with_all = ["here", "no_launch"])]
        open: bool,
    },
    /// Spin up another agent onto an existing thread.
    Spawn {
        thread: String,
        #[arg(long)]
        agent: String,
        /// First message for the new agent (defaults to the thread intent).
        #[arg(long)]
        prompt: Option<String>,
        #[arg(long, value_enum)]
        runtime: Option<RuntimeArg>,
        /// Run the agent on this host (default: the agent's own; `local` for here).
        #[arg(long, value_name = "HOST|local")]
        host: Option<String>,
        /// Host a managed session in this process instead of detached (in
        /// Rex: in this pane instead of a detached one).
        #[arg(long)]
        here: bool,
    },
    /// Open a thread's view in this terminal.
    Open { thread: String },
    /// Reload the thread's open Rex views on the installed binary; agents keep running.
    Refresh { thread: String },
    /// Open a thread as a Rex window of two panes: the conversation streaming
    /// as plain terminal output (native scrollback) above, the composer below.
    Split { thread: String },
    /// Bring the thread's open Rex view in this session to the front, or open
    /// one as `split` does when there is none; never a second tab.
    Focus { thread: String },
    /// The conversation as plain terminal output, following new items (the top pane of `split`).
    Stream { thread: String },
    /// Only the composer: prompt, queue, approvals, mode (the bottom pane of `split`).
    Compose { thread: String, #[arg(long, hide = true)] return_dashboard: Option<String> },
    /// One question an agent asked, to answer (the floating pane the composer opens).
    #[command(hide = true)]
    Answer { thread: String, item: String },
    /// One question an agent asked, put to you by every connected Rex app;
    /// the answer pane opens instead when Rex can't reach anyone.
    #[command(hide = true)]
    Ask { thread: String, item: String },
    /// A run of tool calls in full (the floating pane a click on one opens).
    #[command(hide = true)]
    Tools { thread: String, fold: String },
    /// What declutter holds back of an agent in one stretch of a thread (the
    /// floating pane its activity line opens). AFTER is the id of the item
    /// the stretch follows, or `top`.
    #[command(hide = true)]
    Activity { thread: String, after: String, agent: String },
    /// What a turn changed, from its checkpoints: the files, then the patch.
    /// Without --turn, the latest turn that changed a file.
    Diff {
        thread: String,
        /// The session (id or prefix) whose turn to show.
        #[arg(long)]
        session: Option<String>,
        /// The turn's ordinal within its session.
        #[arg(long)]
        turn: Option<i64>,
        /// Only the file list.
        #[arg(long)]
        stat: bool,
        /// As the floating pane a click on a change line opens.
        #[arg(long, hide = true)]
        pane: bool,
    },
    /// The thread controls: its sessions and spend, and reset, move, settle,
    /// archive, stop, rename (Ctrl+D in the composer opens the same).
    #[command(alias = "controls")]
    Manage { thread: String },
    /// Take a turn's change back out of the working tree, keeping work done
    /// since (a snapshot is kept first). Without --turn, the latest turn that
    /// changed a file.
    Undo {
        thread: String,
        /// The session (id or prefix) whose turn to undo.
        #[arg(long)]
        session: Option<String>,
        /// The turn's ordinal within its session.
        #[arg(long)]
        turn: Option<i64>,
        /// Rewrite the turn's files to how they were before it, even over later work.
        #[arg(long)]
        restore: bool,
        /// Don't ask.
        #[arg(long, short = 'y')]
        yes: bool,
    },
    /// Continue a thread: a new session resuming its last harness conversation.
    Resume {
        thread: String,
        /// Agent to resume as; defaults to the agent of the last session.
        #[arg(long)]
        agent: Option<String>,
        /// Host a managed session in this process instead of detached (in
        /// Rex: in this pane instead of a detached one).
        #[arg(long)]
        here: bool,
    },
    /// Attach a project to a thread.
    Attach {
        thread: String,
        #[arg(long)]
        project: std::path::PathBuf,
        #[arg(long, value_name = "BRANCH", num_args = 0..=1, default_missing_value = "")]
        worktree: Option<String>,
    },
    /// Questions agents are waiting for you to answer, oldest first.
    Questions {
        #[arg(long)]
        json: bool,
    },
    /// List threads.
    #[command(alias = "list")]
    Ls {
        #[arg(long)]
        json: bool,
        #[arg(long)]
        all: bool,
    },
    /// Show a thread: projects, participants, sessions, usage, messages.
    #[command(alias = "info")]
    Show { thread: String },
    /// End every live session on a thread (closes their panes).
    Stop { thread: String },
    /// Settle a thread: finished, still listed (under "settled").
    #[command(alias = "settle")]
    Done { thread: String },
    /// Reopen a settled or archived thread.
    Reopen { thread: String },
    /// Archive a thread: stops its sessions and hides it.
    Archive { thread: String },
    /// Delete a thread: stops its sessions and hides it everywhere for good.
    #[command(alias = "rm")]
    Delete { thread: String },
}

#[derive(Subcommand, Debug)]
pub enum SessionCommand {
    /// Host a managed (ACP) session: runs in its own pane and prints the raw log.
    Host {
        session: String,
        #[arg(long, requires = "timeout_seconds")]
        single_turn: bool,
        #[arg(long, requires = "single_turn", value_parser = clap::value_parser!(u64).range(1..=3600))]
        timeout_seconds: Option<u64>,
        #[arg(long, requires = "single_turn", hide = true)]
        completion_file: Option<std::path::PathBuf>,
        #[arg(long, hide = true, conflicts_with = "single_turn")]
        schema_handoff: Option<String>,
    },
    #[command(hide = true)]
    SchemaVersion,
    /// Bring an agent's session back in this pane, continuing its
    /// conversation (what Rex runs after it restarts).
    Resume { session: String },
    /// End a session (and close its pane).
    Stop { session: String },
    /// Stop a managed session's host and start one on this axel that
    /// continues the same conversation: for a host older than the database
    /// (`axel session ls` flags it).
    Restart { session: String },
    /// Move a running Claude session to a host, or back (`--to local`): it
    /// stops, and a new session on the same thread resumes its conversation
    /// there, with its code (uncommitted changes too).
    Move {
        session: String,
        #[arg(long, value_name = "HOST|local")]
        to: String,
    },
    /// List sessions.
    #[command(alias = "list")]
    Ls {
        #[arg(long)]
        all: bool,
    },
}

#[derive(Copy, Clone, Debug, ValueEnum)]
pub enum ScreenArg {
    Dashboard,
    Launch,
    Inbox,
    Thread,
    /// Recent threads (the pane under the prompt).
    Threads,
    /// Tokens spent per agent (the corner pane).
    Usage,
    /// Each model request and what filled its context (the token inspector).
    Inspect,
}

/// `axel provider`'s commands.
#[derive(Clone, Debug, Subcommand, PartialEq, Eq)]
pub enum ProviderCommand {
    /// Each harness's provider, and whether the Nous key is set.
    Status,
    /// Run a harness on a provider from its next session: `native` (its own) or `nous`.
    Use {
        /// claude, codex or antigravity.
        harness: String,
        /// native or nous.
        provider: String,
    },
    /// Store a provider's key in the keychain (typed without echo, or one line of stdin).
    Key {
        /// nous.
        provider: String,
        /// Remove the stored key instead.
        #[arg(long)]
        remove: bool,
    },
}

/// The token inspector's switch.
#[derive(Copy, Clone, Debug, Subcommand, PartialEq, Eq)]
pub enum InspectSwitch {
    /// Route the thread's new managed sessions through the local proxy and record their requests.
    On,
    /// Let the thread's new managed sessions talk to their provider directly again.
    Off,
    /// Say whether the thread is inspected (with no thread: which threads are).
    Status,
}

#[derive(Copy, Clone, Debug, ValueEnum, PartialEq, Eq)]
pub enum RuntimeArg {
    /// Axel drives the harness over ACP; you work in the thread view.
    Managed,
    /// The harness's own CLI runs in a Rex pane.
    Pane,
}

#[derive(Copy, Clone, Debug, ValueEnum, PartialEq, Eq)]
pub enum HarnessArg {
    Claude,
    Codex,
}

/// `--runtime-mode`; mirrors [`RuntimeMode`] so clap can list and validate it.
#[derive(Copy, Clone, Debug, ValueEnum, PartialEq, Eq)]
pub enum RuntimeModeArg {
    Autopilot,
    Edits,
    Supervised,
    Plan,
}

impl From<RuntimeModeArg> for RuntimeMode {
    fn from(m: RuntimeModeArg) -> Self {
        match m {
            RuntimeModeArg::Autopilot => RuntimeMode::Autopilot,
            RuntimeModeArg::Edits => RuntimeMode::Edits,
            RuntimeModeArg::Supervised => RuntimeMode::Supervised,
            RuntimeModeArg::Plan => RuntimeMode::Plan,
        }
    }
}

/// `--effort`: an [`Effort`] level, or `default` for none (the harness's own).
#[derive(Copy, Clone, Debug, ValueEnum, PartialEq, Eq)]
pub enum EffortArg {
    Low,
    Medium,
    High,
    Xhigh,
    Max,
    Default,
}

impl From<EffortArg> for Option<Effort> {
    fn from(e: EffortArg) -> Self {
        match e {
            EffortArg::Low => Some(Effort::Low),
            EffortArg::Medium => Some(Effort::Medium),
            EffortArg::High => Some(Effort::High),
            EffortArg::Xhigh => Some(Effort::Xhigh),
            EffortArg::Max => Some(Effort::Max),
            EffortArg::Default => None,
        }
    }
}

/// `--declutter`: a [`Declutter`] level, or `default` to unset it.
#[derive(Copy, Clone, Debug, ValueEnum, PartialEq, Eq)]
pub enum DeclutterArg {
    Everything,
    Outcomes,
    Replies,
    Default,
}

impl From<DeclutterArg> for Option<Declutter> {
    fn from(d: DeclutterArg) -> Self {
        match d {
            DeclutterArg::Everything => Some(Declutter::Everything),
            DeclutterArg::Outcomes => Some(Declutter::Outcomes),
            DeclutterArg::Replies => Some(Declutter::Replies),
            DeclutterArg::Default => None,
        }
    }
}

/// `--color`; mirrors [`AgentColor`].
#[derive(Copy, Clone, Debug, ValueEnum, PartialEq, Eq)]
pub enum AgentColorArg {
    Purple,
    Yellow,
    Red,
    Green,
    Blue,
    Gray,
    Orange,
}

impl From<AgentColorArg> for AgentColor {
    fn from(c: AgentColorArg) -> Self {
        match c {
            AgentColorArg::Purple => AgentColor::Purple,
            AgentColorArg::Yellow => AgentColor::Yellow,
            AgentColorArg::Red => AgentColor::Red,
            AgentColorArg::Green => AgentColor::Green,
            AgentColorArg::Blue => AgentColor::Blue,
            AgentColorArg::Gray => AgentColor::Gray,
            AgentColorArg::Orange => AgentColor::Orange,
        }
    }
}

#[derive(Subcommand, Debug)]
pub enum RexCommand {
    /// Install or update `axel.lua` in Rex's configuration and reload it.
    Setup {
        /// Take it out again, with the line it added to `init.lua`.
        #[arg(long)]
        remove: bool,
    },
    /// Publish threads to Rex Rune's Activity list (issue #21); session
    /// hosts and the dashboard start it.
    #[command(hide = true)]
    Activity {
        /// The Rex server (`unix://…`); without it, this account's own.
        #[arg(long)]
        server: Option<String>,
    },
}

#[derive(Subcommand, Debug)]
pub enum LinksCommand {
    /// Build and register the app that opens `axel-links://` links.
    Install,
}

#[derive(Subcommand, Debug)]
pub enum SkillsCommand {
    /// List the skills available here and where each comes from.
    #[command(alias = "list")]
    Ls,
    /// Fetch remote skills' latest commits, show what changed, and move the pins.
    Update {
        /// Only this source (as written in AXEL.md, or its `owner/repo[/skill]` key).
        source: Option<String>,
        /// Apply without asking.
        #[arg(long, short)]
        yes: bool,
    },
}

#[cfg(test)]
mod alias_tests {
    use super::*;
    use clap::{CommandFactory, Parser};

    fn parses(args: &[&str]) -> Command {
        let mut argv = vec!["axel"];
        argv.extend_from_slice(args);
        Cli::try_parse_from(argv).unwrap_or_else(|e| panic!("{args:?}: {e}")).command.expect("a command")
    }

    #[test]
    fn a_schedule_names_one_place_and_one_time() {
        let Command::Schedule { command: ScheduleCommand::Add(add) } =
            parses(&["schedule", "add", "@reviewer", "--thread", "01JD", "--daily", "09:00", "--tz", "-05:00", "review", "merges"])
        else {
            panic!()
        };
        assert_eq!((add.agent.as_str(), add.thread.as_deref(), add.daily.as_deref(), add.tz.as_deref()), ("@reviewer", Some("01JD"), Some("09:00"), Some("-05:00")));
        assert_eq!(add.prompt, ["review", "merges"]);
        let Command::Schedule { command: ScheduleCommand::Add(add) } =
            parses(&["schedule", "add", "@scout", "--new", "Audit", "--project", "/src/a", "--project", "/src/b", "--every", "7d", "go"])
        else {
            panic!()
        };
        assert_eq!((add.new.as_deref(), add.projects.len(), add.every.as_deref()), (Some("Audit"), 2, Some("7d")));
        let fails = |args: &[&str]| Cli::try_parse_from([&["axel", "schedule", "add", "@a"], args].concat()).is_err();
        assert!(fails(&["--every", "1h", "go"]), "no place");
        assert!(fails(&["--thread", "t", "go"]), "no time");
        assert!(fails(&["--thread", "t", "--new", "x", "--every", "1h", "go"]), "two places");
        assert!(fails(&["--thread", "t", "--every", "1h", "--daily", "09:00", "go"]), "two times");
        assert!(fails(&["--thread", "t", "--every", "1h"]), "no prompt");
        assert!(matches!(parses(&["schedules", "list"]), Command::Schedule { command: ScheduleCommand::Ls { all: false } }));
        assert!(matches!(parses(&["schedule", "tick"]), Command::Schedule { command: ScheduleCommand::Tick }));
    }

    #[test]
    fn plurals_and_verb_synonyms_reach_the_same_commands() {
        assert!(matches!(parses(&["sessions", "ls"]), Command::Session { command: SessionCommand::Ls { .. } }));
        assert!(matches!(parses(&["session", "list"]), Command::Session { command: SessionCommand::Ls { .. } }));
        assert!(matches!(parses(&["threads", "list"]), Command::Thread { command: ThreadCommand::Ls { .. } }));
        assert!(matches!(parses(&["thread", "rm", "x"]), Command::Thread { command: ThreadCommand::Delete { .. } }));
        assert!(matches!(parses(&["thread", "settle", "x"]), Command::Thread { command: ThreadCommand::Done { .. } }));
        assert!(matches!(parses(&["thread", "info", "x"]), Command::Thread { command: ThreadCommand::Show { .. } }));
        assert!(matches!(parses(&["agents", "list"]), Command::Agent { command: AgentCommand::Ls { .. } }));
        assert!(matches!(parses(&["agent", "create", "nova"]), Command::Agent { command: AgentCommand::New { .. } }));
        assert!(matches!(parses(&["agent", "add", "nova"]), Command::Agent { command: AgentCommand::New { .. } }));
        assert!(matches!(parses(&["hosts", "list"]), Command::Host { command: HostCommand::Ls }));
        assert!(matches!(parses(&["skill", "list"]), Command::Skills { command: SkillsCommand::Ls }));
        assert!(matches!(parses(&["logs", "s1"]), Command::Log { .. }));
        assert!(matches!(parses(&["msg", "@nova", "hi"]), Command::Send { .. }));
    }

    #[test]
    fn an_agent_is_named_then_given_what_it_runs() {
        let Command::Agent { command: AgentCommand::New { name, runs, harness, model, .. } } = parses(&["agent", "new", "opus", "claude/opus"]) else { panic!() };
        assert_eq!((name.as_str(), runs.as_deref(), harness, model), ("opus", Some("claude/opus"), None, None));
        let Command::Agent { command: AgentCommand::New { runs, .. } } = parses(&["agent", "new", "opus"]) else { panic!() };
        assert_eq!(runs, None, "the harness is optional");
        let Command::Agent { command: AgentCommand::New { runs, harness, model, .. } } = parses(&["agent", "new", "astra", "--harness", "codex", "--model", "gpt-5.5"]) else { panic!() };
        assert_eq!((runs, harness.as_deref(), model.as_deref()), (None, Some("codex"), Some("gpt-5.5")), "the flags still work");
        assert!(Cli::try_parse_from(["axel", "agent", "new", "astra", "codex", "--harness", "claude"]).is_err(), "a harness given twice");
        let Command::Agent { command: AgentCommand::Edit { runs, model, .. } } = parses(&["agent", "edit", "astra", "goose/gpt-5.5"]) else { panic!() };
        assert_eq!((runs.as_deref(), model), (Some("goose/gpt-5.5"), None));
        let Command::Agent { command: AgentCommand::Edit { runs, model, .. } } = parses(&["agent", "edit", "opus", "--model", "fable"]) else { panic!() };
        assert_eq!((runs, model.as_deref()), (None, Some("fable")));
    }

    #[test]
    fn a_team_takes_members_with_roles_and_repeats_its_flags() {
        let Command::Team { command: TeamCommand::New { name, lead, members, skills, reach } } =
            parses(&["team", "new", "core", "--lead", "coordinator", "--member", "scout:code reconnaissance", "--member", "reviewer", "--skills", "./skills/core", "--reach", "lead"])
        else {
            panic!()
        };
        assert_eq!((name.as_str(), lead.as_deref(), reach), ("core", Some("coordinator"), TeamReachArg::Lead));
        assert_eq!(members, ["scout:code reconnaissance", "reviewer"]);
        assert_eq!(skills, ["./skills/core"]);
        let Command::Team { command: TeamCommand::New { reach, .. } } = parses(&["team", "new", "solo"]) else { panic!() };
        assert_eq!(reach, TeamReachArg::None, "no team rule unless asked");
        assert!(matches!(parses(&["teams", "list"]), Command::Team { command: TeamCommand::Ls }));
        assert!(matches!(parses(&["team", "edit", "core", "--add", "a:b", "--remove", "c"]), Command::Team { command: TeamCommand::Edit { .. } }));
        assert!(matches!(parses(&["team", "rm", "core"]), Command::Team { command: TeamCommand::Rm { .. } }));
        let Command::Agent { command: AgentCommand::Edit { policy, .. } } = parses(&["agent", "edit", "scout", "--reach", "team"]) else { panic!() };
        assert_eq!(policy.reach, Some(ReachArg::Team));
    }

    #[test]
    fn the_plurals_show_in_help_and_the_synonyms_dont() {
        let help = Cli::command().render_help().to_string();
        assert!(help.contains("[aliases: sessions]") || help.contains("sessions"), "{help}");
        assert!(!help.contains("msg"), "hidden synonyms stay out of the overview: {help}");
    }
}
