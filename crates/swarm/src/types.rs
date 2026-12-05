use std::collections::BTreeMap;

use serde::{Deserialize, Serialize};

use crate::{Error, engine::key, require};

/// Pilot ceilings bound full journal replay without requiring compaction.
pub const TASKS_MAX: u32 = 128;
pub const STARTS_MAX: u32 = 256;
pub const COMMANDS_MAX: u32 = 4096;
/// A request holds a small task brief or evidence pointer, not a transcript.
pub const REQUEST_BYTES_MAX: usize = 16 * 1024;
/// Keys identify existing Axel objects or caller-generated idempotency requests.
pub const KEY_BYTES_MAX: usize = 128;
/// Briefs and evidence stay small enough to fit in one bounded request.
pub const TEXT_BYTES_MAX: usize = 4096;

#[derive(Clone, Copy, Debug, PartialEq, Eq, PartialOrd, Ord, Serialize, Deserialize)]
pub struct TaskId(pub u32);

#[derive(Clone, Copy, Debug, PartialEq, Eq, PartialOrd, Ord, Serialize, Deserialize)]
pub struct AttemptId(pub u32);

#[derive(Clone, Debug, PartialEq, Eq, Serialize, Deserialize)]
pub struct Limits {
    pub active_max: u32,
    pub starts_max: u32,
    pub tasks_max: u32,
    pub depth_max: u32,
    pub commands_max: u32,
    pub spend_microusd_max: u64,
    pub lease_ms: u64,
    pub deadline_ms: u64,
}

#[derive(Clone, Debug, PartialEq, Eq, Serialize, Deserialize)]
pub struct RunSpec {
    pub run_id: String,
    pub root_thread: String,
    pub controller_environment: String,
    pub limits: Limits,
}

#[derive(Clone, Debug, PartialEq, Eq, Serialize, Deserialize)]
pub struct Request {
    pub request_id: String,
    pub at_ms: u64,
    pub command: Command,
}

#[derive(Clone, Debug, PartialEq, Eq, Serialize, Deserialize)]
pub enum Command {
    Post {
        brief: String,
        dependencies: Vec<TaskId>,
    },
    Admit {
        task: TaskId,
        parent: Option<AttemptId>,
        reservation_microusd: u64,
    },
    BeginLaunch {
        attempt: AttemptId,
    },
    Observe {
        attempt: AttemptId,
        observation: Observation,
    },
    Renew {
        attempt: AttemptId,
    },
    SetWaiting {
        attempt: AttemptId,
        waiting: bool,
    },
    Submit {
        attempt: AttemptId,
        evidence: String,
    },
    Accept {
        attempt: AttemptId,
    },
    Pause,
    Resume,
    Cancel,
}

#[derive(Clone, Debug, PartialEq, Eq, Serialize, Deserialize)]
pub enum Observation {
    Live { session_id: String },
    Unknown,
    Exited { usage_microusd: u64 },
}

#[derive(Clone, Debug, PartialEq, Eq, Serialize, Deserialize)]
pub enum Receipt {
    Task(TaskId),
    Attempt(AttemptId),
    Acknowledged,
}

/// Duplicate receipts describe the original command; they never authorize effects.
#[derive(Clone, Debug, PartialEq, Eq)]
pub struct Execution {
    pub receipt: Receipt,
    pub is_duplicate: bool,
}

#[derive(Clone, Copy, Debug, PartialEq, Eq, Serialize, Deserialize)]
pub enum RunPhase {
    Active,
    Paused,
    Cancelling,
    Cancelled,
}

#[derive(Clone, Debug, PartialEq, Eq, Serialize, Deserialize)]
pub struct Task {
    pub brief: String,
    pub dependencies: Vec<TaskId>,
    pub current_attempt: Option<AttemptId>,
    pub is_accepted: bool,
}

#[derive(Clone, Debug, PartialEq, Eq, Serialize, Deserialize)]
pub enum AttemptPhase {
    Reserved,
    Launching,
    Running { waiting: bool },
    Unknown,
    Exited { usage_microusd: u64 },
}

#[derive(Clone, Debug, PartialEq, Eq, Serialize, Deserialize)]
pub struct Attempt {
    pub task: TaskId,
    pub parent: Option<AttemptId>,
    pub depth: u32,
    pub lease_until_ms: u64,
    pub reservation_microusd: u64,
    pub evidence: Option<String>,
    pub session_id: Option<String>,
    pub phase: AttemptPhase,
}

#[derive(Clone, Debug, PartialEq, Eq, Serialize)]
pub struct Run {
    pub spec: RunSpec,
    pub phase: RunPhase,
    pub at_ms: u64,
    pub tasks: BTreeMap<TaskId, Task>,
    pub attempts: BTreeMap<AttemptId, Attempt>,
    pub(crate) ordinary_commands: u32,
}

impl Request {
    pub(crate) fn validate(&self) -> Result<(), Error> {
        key(&self.request_id)?;
        match &self.command {
            Command::Post {
                brief,
                dependencies,
            } => {
                require(brief.len() <= TEXT_BYTES_MAX, "brief too long")?;
                require(
                    dependencies.len() <= TASKS_MAX as usize,
                    "too many dependencies",
                )
            }
            Command::Submit { evidence, .. } => {
                require(evidence.len() <= TEXT_BYTES_MAX, "evidence too long")
            }
            Command::Observe {
                observation: Observation::Live { session_id },
                ..
            } => key(session_id),
            // All remaining variants contain only sized integers, booleans and enums.
            _ => Ok(()),
        }
    }
}
