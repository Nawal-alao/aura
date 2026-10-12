//! Aura daemon: the single owner of the Matrix session.
//!
//! This exists as a library, not just a binary, so `aura login` and `aura doctor`
//! can reuse the session, login and status code without the TUI having to depend
//! on `matrix-sdk`. Keeping the SDK out of the TUI is not an optimisation: the
//! TUI must be able to run when the daemon already owns the session, and two
//! processes opening the same sqlite store is exactly what `matrix-sdk` cannot
//! tolerate.

// The per-command async handlers nest several SDK futures (send, edit, reply,
// backfill) inside one per-connection future, and rustc's layout query overflows
// the default depth limit on that stack.
#![recursion_limit = "256"]

pub mod instance;
pub mod messages;
pub mod notify;
pub mod rooms;
pub mod server;
pub mod session;
pub mod sync;
pub mod verification;

pub use session::{Options, StatePaths};
