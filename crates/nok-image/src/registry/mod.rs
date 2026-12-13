//! Registry client (WBS 2.5, #69): the OCI distribution protocol over HTTPS,
//! with tokens, basic authentication, mirrors and retries. What it fetches
//! goes into the [`crate::store`], checked against its digest.

pub mod auth;
pub mod client;
pub mod config;
pub mod http;
pub mod pull;
