//! Machine configuration (docs/plan.md §5.9): schema, checks and loading from a
//! configuration drive.

pub mod cluster;
pub mod drive;
pub mod nri;
pub mod pki;
pub mod registries;
pub mod schema;
pub mod secret;

pub use cluster::Cluster;
pub use registries::{Login, Registries};
pub use schema::{ConfigError, Hostname, MachineConfig, parse};
pub use secret::Secret;
