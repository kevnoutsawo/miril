//! CLI subcommands for the `miril` binary.
//!
//! - `miril` (no args) — launch the GUI
//! - `miril setup` — interactive first-run wizard
//! - `miril models list|install|remove|status` — model management

pub mod bench;
pub mod display;
pub mod doctor;
pub mod first_run;
pub mod linux_perms;
pub mod models;
pub mod setup;

use clap::{Parser, Subcommand};

/// Miril — offline AI voice dictation
#[derive(Parser)]
#[command(
    name = "miril",
    version,
    about = "Cross-platform, model-agnostic, offline-first AI voice dictation"
)]
pub struct Cli {
    #[command(subcommand)]
    pub command: Option<Commands>,
}

#[derive(Subcommand)]
pub enum Commands {
    /// Interactive first-run setup wizard
    Setup {
        /// Skip interactive prompts and use best defaults for your hardware
        #[arg(long)]
        defaults: bool,
    },
    /// Manage AI models (list, install, remove, status)
    Models {
        #[command(subcommand)]
        action: ModelsAction,
    },
    /// Diagnose the environment (permissions, models, backends)
    Doctor,
    /// Open the settings window
    Settings,
    /// Time ASR + polish N times on a WAV and report p50/p95 vs the perf budget
    Bench {
        /// Speech WAV to transcribe (default: synthesize one with espeak-ng)
        #[arg(long)]
        wav: Option<std::path::PathBuf>,
        /// Number of timed runs (after one untimed warm-up)
        #[arg(short = 'n', long, default_value_t = 10)]
        runs: usize,
    },
}

#[derive(Subcommand)]
pub enum ModelsAction {
    /// List available models with hardware compatibility
    List,
    /// Download and install a model
    Install {
        /// Model ID (e.g., "whisper-small", "phi-3-mini-q4")
        model_id: String,
    },
    /// Remove a downloaded model
    Remove {
        /// Model ID to remove
        model_id: String,
    },
    /// Show installed models and their status
    Status,
}
