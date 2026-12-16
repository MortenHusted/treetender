//! Shared lifecycle policy for human and noninteractive callers.
//! External adapters and tasks execute trusted code with the caller's privileges.
pub mod adapter;
pub mod build;
mod directory;
pub mod engine;
pub mod git;
pub mod manifest;
pub mod model;
mod portman;
mod postgres;
mod processes;
mod registry;
pub mod shim;
pub mod stale;

pub use engine::Engine;
pub use manifest::{
    Adapter, FileMode, Manifest, PortRange, Resource, Scope, SourceRoot, Task, TaskKind,
};
pub use model::*;
pub use registry::default_state_dir;
