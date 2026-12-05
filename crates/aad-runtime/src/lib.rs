//! Workflow execution engine for ai-auto-desktop.
//!
//! The engine takes a compiled [`aad_core::WorkflowDescriptor`] and executes it
//! against a set of providers, producing a journal of everything that happened
//! and a [`RunResult`] describing how the run ended.

pub mod artifacts;
pub mod assemble;
pub mod cancellation;
pub mod durable;
pub mod durable_exec;
pub mod engine;
pub mod inputs;
pub mod journal;
pub mod provider;
pub mod recordings;
pub mod recovery;
pub mod script;
pub mod template;
pub mod version;

pub use artifacts::{ArtifactRef, ArtifactStore};
pub use cancellation::CancellationToken;
pub use engine::{plan_digest, run, RunOptions, RUNTIME_VERSION};
pub use journal::{EventSink, Journal, NdjsonSink, NullSink, RunEvent, RunResult, RunStatus};
pub use provider::{register_process_plugin, PluginProvider, Provider, ProviderRegistry};
