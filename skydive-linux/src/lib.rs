//! Skydive for Linux: the helper behind `codex-skydive-linux`.
//!
//! Four owners, and channels between them:
//!
//! - the **surfaces** (`ui`, the main thread, GPUI) draw the snapshots the
//!   core publishes and send back what the user did;
//! - the **core** (`core`, one thread, a single-threaded runtime) owns the
//!   state, the settings, the session, the bus connection and both sockets;
//! - the **hands** (`hands`, one thread per session) own the input devices,
//!   the pointer's place and the judgement of whose input was seen;
//! - GStreamer's threads carry the media and post what happens to the core.
//!
//! Nothing is shared between them but what goes through those channels.

pub mod abs_capture_time;
pub mod auth;
pub mod clock;
pub mod config;
pub mod control;
pub mod core;
pub mod desktop;
pub mod hands;
pub mod ink;
pub mod input;
pub mod issue;
pub mod memory;
pub mod picture;
pub mod session;
pub mod state;
pub mod ui;
pub mod x11;
