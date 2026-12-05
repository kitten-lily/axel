//! Local research runs. The journal owns admission; managed hosts own ACP.
mod controller;
mod view;

use super::Ctx;
use anyhow::{Context, Result, ensure};
use axel_swarm::{Command, Limits, Request, RunSpec, RunStore};
use clap::Subcommand;
use serde::{Deserialize, Serialize};
use std::{
    fs::{self, File},
    io::Read,
    path::PathBuf,
};

/// A small pilot bounds transcript fan-in and the number of paid starts.
const AGENTS_MAX: usize = 4;
/// Plan metadata contains names and briefs, never provider credentials.
const PLAN_BYTES_MAX: u64 = 32 * 1024;
/// Finite interactive runs, matching the scoped core session ceiling.
const MINUTES_MAX: u32 = 60;
/// Leave about 1 KiB of the journal brief limit for worker instructions.
const BRIEF_BYTES_MAX: usize = 3000;
/// Keep this experimental mode's explicit allowance within a small-run envelope.
const BUDGET_USD_MAX: f64 = 1000.0;
/// Five attempts need fewer than forty lifecycle commands; reserve room for recovery.
const RUN_COMMANDS_MAX: u32 = 128;

#[derive(Debug, Subcommand)]
pub enum SwarmCommand {
    /// Fan out research, then synthesize the reports with the first agent.
    Start {
        brief: String,
        #[arg(long, value_delimiter = ',', num_args = 1)]
        agents: Vec<String>,
        /// Estimated USD allowance, not a provider billing ceiling.
        #[arg(long)]
        budget_usd: f64,
        #[arg(long, default_value_t = 2)]
        workers: u32,
        #[arg(long, default_value_t = 30)]
        minutes: u32,
        #[arg(long)]
        no_watch: bool,
    },
    Status {
        run: String,
        #[arg(long)]
        json: bool,
    },
    Watch {
        run: String,
    },
    Cancel {
        run: String,
    },
    /// Reconcile after interruption; unknown launches are never retried.
    Resume {
        run: String,
    },
    #[command(hide = true)]
    Supervise {
        run: String,
    },
}

#[derive(Clone, Serialize, Deserialize)]
struct Worker {
    name: String,
    pubkey: String,
}

#[derive(Clone, Serialize, Deserialize)]
struct Caller {
    agent: String,
    session: String,
}

#[derive(Serialize, Deserialize)]
struct Plan {
    version: u32,
    run_id: String,
    cwd: PathBuf,
    agents: Vec<Worker>,
    reservation_microusd: u64,
    #[serde(default)]
    caller: Option<Caller>,
}

pub fn run(command: SwarmCommand) -> Result<()> {
    match command {
        SwarmCommand::Start {
            brief,
            agents,
            budget_usd,
            workers,
            minutes,
            no_watch,
        } => start(brief, agents, budget_usd, workers, minutes, no_watch),
        SwarmCommand::Status { run, json } => {
            let mut store = journal()?;
            let state = store.state(&run)?;
            if json {
                println!("{}", serde_json::to_string_pretty(&state)?);
            } else {
                println!("{}", view::summary(&state, &load_plan(&run)?));
            }
            Ok(())
        }
        SwarmCommand::Watch { run } => view::watch(&run),
        SwarmCommand::Cancel { run } => {
            owner_only()?;
            cancel(&run)
        }
        SwarmCommand::Resume { run } => {
            owner_only()?;
            controller::spawn(&run)
        }
        SwarmCommand::Supervise { run } => {
            owner_only()?;
            controller::drive(&run)
        }
    }
}

fn owner_only() -> Result<()> {
    ensure!(
        super::policy::caller_agent().is_none(),
        "swarm control is owner-only; ask the owner to launch the run"
    );
    Ok(())
}

fn start_caller(ctx: &Ctx) -> Result<Option<Caller>> {
    let Some(agent) = super::policy::caller_agent() else {
        ensure!(
            super::policy::caller_session().is_none(),
            "swarm caller session has no agent identity"
        );
        return Ok(None);
    };
    let session =
        super::policy::caller_session().context("agent swarm launch requires an Axel session")?;
    let stored = ctx
        .store
        .get_session(&session)?
        .context("swarm caller session is unknown")?;
    ensure!(
        stored.agent_pubkey == agent,
        "swarm caller identity does not match its session"
    );
    ensure!(
        !directory(&stored.thread_id)?
            .join("plan.json")
            .try_exists()?,
        "swarm workers cannot launch nested swarms"
    );
    Ok(Some(Caller { agent, session }))
}

fn start(
    brief: String,
    names: Vec<String>,
    budget: f64,
    workers: u32,
    minutes: u32,
    no_watch: bool,
) -> Result<()> {
    let run = create_run(
        brief,
        names,
        budget,
        workers,
        minutes,
        std::env::current_dir()?,
    )?;
    println!(
        "Swarm {run}\nBudget: ${budget:.2} estimated; native child work is not accounted separately."
    );
    if !no_watch {
        view::open(&run, Ctx::open()?.rex.as_ref())?;
    }
    Ok(())
}

fn create_run(
    brief: String,
    names: Vec<String>,
    budget: f64,
    workers: u32,
    minutes: u32,
    cwd: PathBuf,
) -> Result<String> {
    validate_start(&brief, &names, budget, workers, minutes)?;
    let ctx = Ctx::open()?;
    let caller = start_caller(&ctx)?;
    let agents = resolve_agents(&ctx, &names)?;
    let cwd = cwd.canonicalize()?;
    let budget_microusd = (budget * 1_000_000.0).floor() as u64;
    let starts = u32::try_from(agents.len() + 1).expect("bounded agents");
    ensure!(
        budget_microusd >= u64::from(starts),
        "budget too small for reservations"
    );
    let thread = ctx.store.create_thread(
        &ctx.owner()?,
        &format!("Swarm: {}", axel_tui::util::title_line(&brief)),
        &brief,
        None,
    )?;
    let now = now_ms()?;
    let duration_ms = u64::from(minutes) * 60_000;
    let spec = RunSpec {
        run_id: thread.id.clone(),
        root_thread: thread.id.clone(),
        controller_environment: ctx.store.local_environment()?.id,
        limits: Limits {
            active_max: workers,
            starts_max: starts,
            tasks_max: starts,
            depth_max: 1,
            commands_max: RUN_COMMANDS_MAX,
            spend_microusd_max: budget_microusd,
            lease_ms: duration_ms,
            deadline_ms: now.checked_add(duration_ms).context("deadline overflow")?,
        },
    };
    let plan = Plan {
        version: 1,
        run_id: thread.id.clone(),
        cwd,
        agents,
        reservation_microusd: budget_microusd / u64::from(starts),
        caller,
    };
    attach_workspace(&ctx, &plan, &spec.controller_environment)?;
    let mut store = journal()?;
    store.create(&spec)?;
    save_plan(&plan)?;
    initialize_tasks(&mut store, &plan, &brief)?;
    controller::spawn(&thread.id)?;
    Ok(thread.id)
}

/// Composer requests are local owner actions, not messages to an agent.
pub(super) fn from_composer(ctx: &Ctx, thread: &str, command: &str) -> Result<String> {
    owner_only()?;
    let (names, budget, brief) = parse_composer(command)?;
    let rex = ctx
        .rex
        .as_ref()
        .context("launch a swarm from the composer inside Rex")?;
    let cwd = composer_workspace(ctx, thread)?;
    let run = create_run(brief, names, budget, 2, 30, cwd)?;
    // Admission has succeeded. A display failure must not invite a second paid run.
    match view::open(&run, Some(rex)) {
        Ok(()) => Ok(format!("swarm launched · {run}")),
        Err(error) => Ok(format!(
            "swarm {run} launched; panel failed: {error}. Open with axel swarm watch {run}"
        )),
    }
}

fn composer_workspace(ctx: &Ctx, thread: &str) -> Result<PathBuf> {
    let projects = ctx.store.thread_projects(thread)?;
    let Some(project) = projects.first() else {
        return Ok(std::env::current_dir()?);
    };
    let path = if let Some(worktree) = &project.workspace.worktree_path {
        worktree.clone()
    } else if let Some(id) = &project.local_project_id {
        ctx.store
            .get_project(id)?
            .context("thread project is unavailable")?
            .path
    } else {
        project.path_hint.clone()
    };
    ensure!(
        path.is_dir(),
        "thread workspace is unavailable: {}",
        path.display()
    );
    Ok(path)
}

fn parse_composer(command: &str) -> Result<(Vec<String>, f64, String)> {
    // Four names plus a brief fit comfortably within the plan metadata budget.
    const COMMAND_BYTES_MAX: usize = 4096;
    const USAGE: &str = "use /swarm astra,sol $5 your research brief";
    ensure!(
        command.len() <= COMMAND_BYTES_MAX,
        "swarm command is too long"
    );
    let mut rest = command.trim();
    let mut token = || {
        let end = rest.find(char::is_whitespace).unwrap_or(rest.len());
        let value = &rest[..end];
        rest = rest[end..].trim_start();
        value
    };
    ensure!(token() == "/swarm", "{USAGE}");
    let names: Vec<String> = token().split(',').map(str::to_string).collect();
    let allowance = token();
    let budget = allowance
        .strip_prefix('$')
        .unwrap_or(allowance)
        .parse::<f64>()
        .context(USAGE)?;
    let brief = rest.to_string();
    validate_start(&brief, &names, budget, 2, 30)?;
    Ok((names, budget, brief))
}

fn attach_workspace(ctx: &Ctx, plan: &Plan, environment: &str) -> Result<()> {
    let repo = super::launch::repo_key(&plan.cwd);
    ctx.store
        .upsert_project(environment, &plan.cwd, repo.as_deref())?;
    let workspace = axel_store::ThreadWorkspace {
        kind: axel_store::WorkspaceKind::InPlace,
        branch: None,
        worktree_path: None,
    };
    ctx.store.attach_project(
        &ctx.owner()?,
        &plan.run_id,
        repo.as_deref(),
        &plan.cwd,
        &workspace,
    )?;
    Ok(())
}

fn validate_start(
    brief: &str,
    names: &[String],
    budget: f64,
    workers: u32,
    minutes: u32,
) -> Result<()> {
    ensure!(
        !brief.trim().is_empty() && brief.len() <= BRIEF_BYTES_MAX,
        "brief must contain 1..3000 bytes, leaving room for the worker instructions"
    );
    ensure!(
        (2..=AGENTS_MAX).contains(&names.len()),
        "select two through four agents"
    );
    ensure!(
        (1..=names.len() as u32).contains(&workers),
        "workers must be between one and the agent count"
    );
    ensure!(
        (1..=MINUTES_MAX).contains(&minutes),
        "duration must be 1..60 minutes"
    );
    ensure!(
        budget.is_finite() && budget > 0.0 && budget <= BUDGET_USD_MAX,
        "pilot budget must be positive and at most $1000"
    );
    ensure!(
        names
            .iter()
            .all(|name| !name.trim().is_empty() && name.len() <= axel_swarm::KEY_BYTES_MAX),
        "agent names must contain 1..128 bytes"
    );
    let unique: std::collections::BTreeSet<_> = names.iter().collect();
    ensure!(unique.len() == names.len(), "agents must be distinct");
    Ok(())
}

fn resolve_agents(ctx: &Ctx, names: &[String]) -> Result<Vec<Worker>> {
    names
        .iter()
        .map(|name| {
            let agent = ctx
                .store
                .agent_by_name(name)?
                .with_context(|| format!("no agent named {name}"))?;
            ensure!(
                agent.device.is_none(),
                "{name} is remote; this pilot needs local agents"
            );
            // Each run creates a fresh thread for its workers.
            super::policy::check_summon(ctx, &agent.pubkey, axel_store::SummonDestination::Fresh)?;
            ctx.agent_signer(&agent.pubkey, None)?;
            let adapter = axel_acp::adapter_command(&agent.harness);
            ensure!(
                adapter
                    .first()
                    .is_some_and(|program| super::launch::which(program).is_some()),
                "ACP adapter missing for {name}"
            );
            Ok(Worker {
                name: name.clone(),
                pubkey: agent.pubkey,
            })
        })
        .collect()
}

fn initialize_tasks(store: &mut RunStore, plan: &Plan, brief: &str) -> Result<()> {
    let mut dependencies = Vec::new();
    for (index, worker) in plan.agents.iter().enumerate() {
        let request = Command::Post {
            brief: format!(
                "Research assignment {}/{} for {}. Investigate independently, cite concrete evidence and uncertainties. Do not edit files, start other agents or delegate. Return a concise report.\n\n{}",
                index + 1,
                plan.agents.len(),
                worker.name,
                brief
            ),
            dependencies: vec![],
        };
        let axel_swarm::Receipt::Task(task) = execute(store, &plan.run_id, request)? else {
            unreachable!("post returns task")
        };
        dependencies.push(task);
    }
    execute(
        store,
        &plan.run_id,
        Command::Post {
            brief: format!(
                "Synthesize the research reports for this brief. Distinguish evidence from speculation, identify disagreements and give one useful final answer. Do not edit files or delegate.\n\n{brief}"
            ),
            dependencies,
        },
    )?;
    Ok(())
}

fn directory(run: &str) -> Result<PathBuf> {
    ensure!(
        !run.is_empty()
            && run.len() <= axel_swarm::KEY_BYTES_MAX
            && run
                .bytes()
                .all(|b| b.is_ascii_alphanumeric() || b == b'_' || b == b'-'),
        "invalid run id"
    );
    Ok(crate::paths::home().join("swarms").join(run))
}

fn journal() -> Result<RunStore> {
    let root = crate::paths::home().join("swarms");
    fs::create_dir_all(&root)?;
    Ok(RunStore::open(&root.join("runs.db"))?)
}

fn save_plan(plan: &Plan) -> Result<()> {
    let dir = directory(&plan.run_id)?;
    fs::create_dir(&dir)?;
    let mut file = File::create_new(dir.join("plan.json"))?;
    serde_json::to_writer(&mut file, plan)?;
    file.sync_all()?;
    Ok(())
}

fn load_plan(run: &str) -> Result<Plan> {
    let file = File::open(directory(run)?.join("plan.json"))?;
    let mut bytes = Vec::new();
    file.take(PLAN_BYTES_MAX + 1).read_to_end(&mut bytes)?;
    ensure!(bytes.len() as u64 <= PLAN_BYTES_MAX, "plan too large");
    let plan: Plan = serde_json::from_slice(&bytes)?;
    ensure!(
        plan.version == 1 && plan.run_id == run,
        "plan identity/version mismatch"
    );
    ensure!(
        (2..=AGENTS_MAX).contains(&plan.agents.len()),
        "invalid agent count"
    );
    ensure!(
        plan.cwd.is_absolute() && plan.reservation_microusd > 0,
        "invalid plan"
    );
    Ok(plan)
}

fn now_ms() -> Result<u64> {
    Ok(u64::try_from(
        std::time::SystemTime::now()
            .duration_since(std::time::UNIX_EPOCH)?
            .as_millis(),
    )?)
}

fn execute(store: &mut RunStore, run: &str, command: Command) -> Result<axel_swarm::Receipt> {
    let state = store.state(run)?;
    let request_id = ulid::Ulid::new().to_string();
    let result = store.execute(
        run,
        &Request {
            request_id,
            at_ms: now_ms()?.max(state.at_ms),
            command,
        },
    )?;
    ensure!(
        !result.is_duplicate,
        "unexpected duplicate controller command"
    );
    Ok(result.receipt)
}

fn cancel(run: &str) -> Result<()> {
    let mut store = journal()?;
    let state = store.state(run)?;
    if matches!(
        state.phase,
        axel_swarm::RunPhase::Active | axel_swarm::RunPhase::Paused
    ) {
        execute(&mut store, run, Command::Cancel)?;
    }
    for attempt in state.attempts.values() {
        if !matches!(attempt.phase, axel_swarm::AttemptPhase::Exited { .. })
            && let Some(session) = &attempt.session_id
            && super::session::socket_path(session).exists()
            && let Err(error) = controller::stop(session)
        {
            eprintln!("stop pending for {session}: {error:#}");
        }
    }
    Ok(())
}

#[cfg(test)]
mod composer_tests {
    use super::*;

    #[test]
    fn composer_brief_is_literal_and_budget_is_explicit() {
        let (agents, budget, brief) = parse_composer(
            "/swarm astra,sol $5 Compare \"Rust\" and Go; $(touch nope)\nKeep citations.",
        )
        .unwrap();
        assert_eq!(agents, ["astra", "sol"]);
        assert_eq!(budget, 5.0);
        assert_eq!(
            brief,
            "Compare \"Rust\" and Go; $(touch nope)\nKeep citations."
        );
        assert!(parse_composer("/swarm astra,sol 5 Compare databases").is_ok());
    }

    #[test]
    fn composer_rejects_missing_or_invalid_allowances_and_agents() {
        for input in [
            "/swarm",
            "/swarm astra,sol research",
            "/swarm astra,sol $5",
            "/swarm astra $5 research",
            "/swarm astra,astra $5 research",
            "/swarm astra,sol $NaN research",
            "/swarm astra,sol $0 research",
            "/swarm astra,sol $1001 research",
            "/swarming astra,sol $5 research",
        ] {
            assert!(parse_composer(input).is_err(), "{input}");
        }
        assert!(parse_composer(&format!("/swarm astra,sol $5 {}", "x".repeat(4096))).is_err());
    }
}
