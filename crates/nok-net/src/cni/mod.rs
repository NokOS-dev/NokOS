//! The CNI executor (spec 1.1, ADR-008, #94 decision 4).
//!
//! Pod networks are made by CNI plugins: programs that read a configuration on
//! stdin and print a result. Parsing is pure and works on any platform; running
//! the plugins is Linux only.

pub mod cache;
pub mod config;
#[cfg(target_os = "linux")]
pub mod exec;
pub mod invoke;
pub mod result;

#[cfg(test)]
mod config_tests;
#[cfg(test)]
mod result_tests;
