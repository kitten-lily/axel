//! ACP transport and optional managed Axel host.
//! Disable default features to embed the headless transport without the store or Rex.

pub mod headless;
mod exe;
pub use exe::self_exe;
pub use agent_client_protocol as protocol;

#[cfg(feature = "managed")]
mod adapter;
#[cfg(feature = "managed")]
mod agent_rpc;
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
#[cfg(feature = "managed")]
pub use host::{HostConfig, McpStdio, TurnHook, resolve_model, run_host};
