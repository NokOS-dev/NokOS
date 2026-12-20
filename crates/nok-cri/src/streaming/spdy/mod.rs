//! SPDY/3.1, the part kubelet's streaming proxy speaks to a runtime
//! (ADR-018): frames and header blocks ([`frame`]), their compression
//! ([`zlib`]) and the server side of a session ([`session`]).

pub mod frame;
pub mod session;
#[cfg(test)]
pub(crate) mod test_client;
pub mod zlib;

pub use frame::{Headers, header};
pub use session::{Incoming, Sender, start};
