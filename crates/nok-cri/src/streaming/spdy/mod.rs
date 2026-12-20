//! SPDY/3.1, the part kubelet's streaming proxy speaks to a runtime
//! (ADR-018): frames and header blocks ([`frame`]).

pub mod frame;

pub use frame::{Headers, header};
