#![cfg_attr(not(test), deny(clippy::unwrap_used))]
//! kiln-core: model registry, GGUF metadata, serving profiles, prefix slot caching and the llama-server supervisor.
//! Embeddable without the HTTP layer.

pub mod agents;
pub mod config;
pub mod gguf;
pub mod prefetch;
pub mod profile;
pub mod rag;
pub mod registry;
pub mod slot_cache;
pub mod supervisor;
pub mod tools;

pub use agents::{Agent, AgentStore, KnowledgeDoc};
pub use config::Config;
pub use rag::{KbCollection, KbDocument, KbHit, KbStore, KbSummary};
pub use registry::{Model, Registry, Roots};
pub use slot_cache::{
    DiskPrefixFile, PrefixPlan, SlotGuard, SlotInfo, SlotRouter, TelemetrySnapshot,
};
pub use supervisor::{Lease, LlamaServer, Supervisor};
