//! Minimal personal-assistant reference implementations for loom-harness.
//!
//! The crate wires the core contracts (`Workspace`, `MemoryBackend`,
//! `Scheduler`, `Middleware`, `Agent`) into a small offline-friendly
//! assistant: a local directory workspace, a JSONL file memory backend, an
//! in-process tokio scheduler, a recall-injecting middleware, and a
//! `PersonalAssistant` facade that ties them together.

pub mod assistant;
pub mod memory;
pub mod middleware;
pub mod scheduler;
pub mod workspace;

pub use assistant::PersonalAssistant;
pub use memory::FileMemoryBackend;
pub use middleware::MemoryMiddleware;
pub use scheduler::InProcessScheduler;
pub use workspace::LocalWorkspace;
