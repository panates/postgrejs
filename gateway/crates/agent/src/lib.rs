//! `postgrejs-agent`: runs next to PostgreSQL, keeps a tunnel open to a `postgrejs-gateway`, and
//! relays to the local server the sessions the proxy sends through it, so that the database needs
//! no port open to the proxy. Design: docs/decisions/gateway-phase4.md.
//!
//! The binary is `src/main.rs`; this library is what it runs, kept apart so the tests can run an
//! agent in the same process as a proxy.

pub mod config;
pub mod dial;
pub mod discover;
pub mod metrics;
pub mod run;
pub mod slots;
pub mod token;
