//! Experimental game support contract (§26 of MASTER_SPEC.md).
//!
//! Data and object-safe interfaces only. Core owns policy, paths, processes,
//! transactions and algorithms. A compiled package and a script bridge use the
//! same host operations. There is deliberately no dependency on core or a runtime.
//! Layer descriptions express ownership, not a choice of VFS implementation;
//! write isolation and tracer packages must validate this API before it is fixed.

pub mod archive;
pub mod condition;
pub mod content_source;
pub mod crash;
pub mod game;
pub mod host;
pub mod id;
pub mod layer;
pub mod package;
pub mod path;
pub mod probe;
pub mod scope;

pub use archive::*;
pub use condition::*;
pub use content_source::*;
pub use game::*;
pub use host::*;
mod network;
pub use id::*;
pub use layer::*;
pub use network::*;
pub use package::*;
pub use path::*;
pub use probe::*;
pub use scope::*;

pub const GAME_API_VERSION: semver::Version = semver::Version::new(0, 1, 0);
