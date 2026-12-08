//! ACP transport and optional managed Axel host.
//! Disable default features to embed the headless transport without the store or Rex.

pub mod headless;
pub use agent_client_protocol as protocol;

#[cfg(feature = "managed")]
mod adapter;
#[cfg(feature = "managed")]
mod agent_rpc;
mod exe;
#[cfg(feature = "managed")]
pub mod claude;
#[cfg(feature = "managed")]
pub mod codex;
#[cfg(feature = "managed")]
pub mod attach;
#[cfg(feature = "managed")]
pub mod catchup;
#[cfg(feature = "managed")]
pub mod checkpoint;
#[cfg(feature = "managed")]
mod host;
#[cfg(feature = "managed")]
pub mod log;
#[cfg(feature = "managed")]
pub mod policy;
#[cfg(feature = "managed")]
pub mod socket;
#[cfg(feature = "managed")]
pub mod usage;
#[cfg(feature = "managed")]
mod transport;

#[cfg(feature = "managed")]
pub use adapter::{adapter_command, env_var_name, shell_split};
pub use exe::self_exe;
#[cfg(feature = "managed")]
pub use host::{HostConfig, HostOutcome, HostRestart, McpStdio, TurnHook, resolve_model, run_host};
