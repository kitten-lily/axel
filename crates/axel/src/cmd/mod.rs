//! Command dispatch and shared context.

pub(crate) mod swarm;
mod activate;
mod agent;
mod claude_profile;
mod convert;
mod device;
mod diff;
pub(crate) mod display;
mod effort;
mod gc;
mod doctor;
mod hook;
mod inspector;
mod host;
mod inbox;
mod launch;
mod log;
mod manage;
mod policy;
mod provider;
mod process_control;
mod reconcile;
mod resume;
mod rex_activity;
mod rex_link;
mod schedule;
mod session;
mod setup;
mod skills;
mod links;
mod status;
mod team;
mod text;
mod thread;
mod ui;
mod directory;
mod undo;
mod usage;
mod web;
mod window_owner;
mod update;
mod mcp;

use anyhow::{Context, Result};
use axel_i18n::t;
use axel_identity::Keystore;
use axel_store::Store;

use crate::cli::{Cli, Command};

/// Everything a command needs: the store, the keystore, and Rex if present.
pub struct Ctx {
    pub store: Store,
    pub keystore: Keystore,
    pub rex: Option<axel_rex::Rex>,
}

impl Ctx {
    pub fn open() -> Result<Ctx> {
        let store = Store::open_default().context(t!("opening ~/.axel/axel.db"))?;
        let keystore = Keystore::open().context(t!("opening the keystore"))?;
        let rex = axel_rex::detect().map(axel_rex::Rex::new);
        Ok(Ctx { store, keystore, rex })
    }

    /// Owner keypair, created on first use.  On a remote host this is also
    /// the host key that agents delegate to.
    pub fn owner(&self) -> Result<axel_identity::Keypair> {
        self.keystore.owner().context(t!("loading the owner key"))
    }

    /// The key that signs for `agent` on `thread`: the agent's own key when
    /// it lives here, else this host's key when it holds the agent's grant
    /// for that thread (the agent works here remotely; the store attaches
    /// the grant when signing).
    pub fn agent_signer(&self, agent: &str, thread: Option<&str>) -> Result<axel_identity::Keypair> {
        if let Some(kp) = self.keystore.agent(&agent.parse()?)? {
            return Ok(kp);
        }
        // A job run here for another machine: its own key, delegated by the agent.
        if let Some(t) = thread
            && let Some(pk) = self.store.delegate_signer(agent, t)?
            && let Some(kp) = self.keystore.agent(&pk.parse()?)?
        {
            return Ok(kp);
        }
        anyhow::bail!("{}", t!("no key for agent {agent} here, and no delegation from it for this thread", agent = agent))
    }
}

pub fn dispatch(cli: Cli) -> Result<()> {
    match cli.command {
        Some(Command::Update) => update::run(),
        Some(Command::Swarm { command }) => swarm::run(command),
        None => {
            // The first time, with no agent yet: walk through setup, then open.
            if setup::interactive() && Ctx::open().map(|c| setup::needed(&c)).unwrap_or(false) {
                return match setup::run(setup::SetupMode::Quick)? {
                    setup::Next::Open => ui::open_launcher(),
                    setup::Next::Quit => Ok(()),
                };
            }
            ui::open_launcher()
        }
        Some(Command::ClaudeAcp) => axel_acp::claude::serve_stdio(),
        Some(Command::CodexAcp) => axel_acp::codex::serve_stdio(),
        Some(Command::Setup { custom, yes }) => match setup::run(match (custom, yes) {
            (true, _) => setup::SetupMode::Custom,
            (_, true) => setup::SetupMode::Unattended,
            _ => setup::SetupMode::Quick,
        })? {
            setup::Next::Open => ui::open_launcher(),
            setup::Next::Quit => Ok(()),
        },
        Some(Command::Ui { screen, thread }) => ui::run_inline(screen, thread),
        Some(Command::Session { command }) => session::run(command),
        Some(Command::Log { session, follow }) => log::run(&session, follow),
        Some(Command::Agent { command }) => agent::run(command),
        Some(Command::Team { command }) => team::run(command),
        Some(Command::Skills { command }) => skills::run(command),
        Some(Command::Thread { command }) => thread::run(command),
        Some(Command::Hook { harness, guard_only }) => hook::run(harness, guard_only),
        Some(Command::Status { state, msg, kind }) => status::run(&state, msg.as_deref(), kind.as_deref()),
        Some(Command::Send { text, fyi, to, reply }) => {
            let kind = match (fyi, reply) {
                (true, _) => axel_mcp::MessageKind::Fyi,
                (_, true) => axel_mcp::MessageKind::Reply,
                _ => axel_mcp::MessageKind::Request,
            };
            inbox::send(&text.join(" "), &to, kind)
        }
        Some(Command::Inbox { agent, json }) => inbox::show(agent.as_deref(), json),
        Some(Command::Inspect { switch: Some(switch), thread }) => inspector::switch(&Ctx::open()?, switch, thread.as_deref()),
        Some(Command::Inspect { switch: None, thread }) => ui::toggle_inspect(thread),
        Some(Command::Provider { command }) => provider::run(&Ctx::open()?, command),
        Some(Command::Usage { refresh: true, .. }) => usage::refresh(),
        Some(Command::Usage { pane: true, .. }) => ui::toggle_usage(),
        Some(Command::Usage { .. }) => ui::toggle_usage_web(),
        Some(Command::Doctor) => doctor::run(),
        Some(Command::Gc) => gc::run(&Ctx::open()?, false).map(|_| ()),
        Some(Command::Mcp) => mcp::run(),
        Some(Command::Links { command: crate::cli::LinksCommand::Install }) => {
            let app = links::install()?;
            println!("{}", t!("axel-links:// links open through {app}", app = app.display()));
            Ok(())
        }
        Some(Command::OpenUrl { url }) => links::open_url(&url),
        Some(Command::Rex { command: crate::cli::RexCommand::Setup { remove } }) => ui::rex_setup(remove),
        Some(Command::Rex { command: crate::cli::RexCommand::Activity { server } }) => rex_activity::run(server),
        Some(Command::Host { command }) => match command {
            crate::cli::HostCommand::Add { label, ssh, install } => host::add(&label, ssh.as_deref(), install),
            crate::cli::HostCommand::Ls => host::list(),
            crate::cli::HostCommand::Rm { label } => host::remove(&label),
            crate::cli::HostCommand::Rpc => host::rpc_serve(),
        },
        Some(Command::Device { command }) => match command {
            crate::cli::DeviceCommand::Link { label, ssh, route, code, install } => {
                device::link(&label, ssh.as_deref(), route, code.as_deref(), install)
            }
            crate::cli::DeviceCommand::Ls => device::list(),
            crate::cli::DeviceCommand::Revoke { label } => device::revoke(&label),
            crate::cli::DeviceCommand::Code { owner } => device::code(&owner),
            crate::cli::DeviceCommand::Merge { name, keep, rename } => {
                device::merge(name.as_deref(), keep.as_deref(), rename.as_deref())
            }
        },
        Some(Command::Panes { choice }) => display::panes_cmd(choice),
        Some(Command::Web { command }) => match command {
            crate::cli::WebCommand::Pane { thread, view } => web::pane(&thread, view),
            crate::cli::WebCommand::Serve { thread, view } => web::serve(&thread, view),
            crate::cli::WebCommand::Header => web::header_pane(),
            crate::cli::WebCommand::Usage { browser: false } => web::usage_pane(),
            crate::cli::WebCommand::Usage { browser: true } => web::usage_browser(),
        },
        Some(Command::Sync { host, follow }) => host::sync_cmd(host.as_deref(), follow),
        Some(Command::Schedule { command }) => schedule::run(command),
    }
}
