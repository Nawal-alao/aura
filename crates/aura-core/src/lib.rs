//! Shared types for Aura.
//!
//! The daemon owns the Matrix session; the TUI and the Omarchy bar widget are
//! clients. Everything they agree on lives here, kept free of both `matrix-sdk`
//! and `ratatui` so that adding either never forces a rebuild of this crate.

pub mod banner;
pub mod config;
pub mod i18n;
pub mod ipc;
pub mod state;

pub use banner::WORDMARK;
pub use config::{
    Config, ConfigError, config_path, ensure_private_dir, ensure_state_dir, keymap_path,
    session_path, socket_path, state_dir, status_path, store_path,
};
pub use state::{
    Command, CountsByRoom, CreateRoom, Event, FocusUpdate, Phase, ReplyQuote, RoomCounts, RoomKind,
    RoomSummary, RoomVisibility, Snapshot, Status, SyncStep, TimelineMessage,
};
