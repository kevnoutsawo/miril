//! # miril-ui
//!
//! Slint GUI shell for Miril.
//!
//! Provides the floating overlay window, system tray icon,
//! settings panel, and wires up the full dictation pipeline.

pub mod backends;
pub mod cli;
pub mod overlay;
pub mod pipeline;
pub mod tray;

pub use backends::{build_asr_backend, build_polish_backend};
