use clap::{Parser, Subcommand, ValueEnum};
use std::path::PathBuf;

#[derive(Debug, Parser)]
#[command(
    name = "usb-sync",
    version,
    about = "Fast, offline-first USB media & file sync engine (Windows + Android)"
)]
pub struct Cli {
    /// Override path to SQLite state DB (defaults to %LOCALAPPDATA%\usb-sync\state.db)
    #[arg(long, global = true, env = "USB_SYNC_STATE_DB")]
    pub state_db: Option<PathBuf>,

    /// Explicit path to adb.exe (otherwise checks USB_SYNC_ADB_PATH, PATH, Android SDK)
    #[arg(long, global = true, env = "USB_SYNC_ADB_PATH")]
    pub adb_path: Option<PathBuf>,

    /// Emit machine-readable JSON output
    #[arg(long, global = true)]
    pub json: bool,

    /// Increase log verbosity (-v = debug, -vv = trace)
    #[arg(short, long, action = clap::ArgAction::Count, global = true)]
    pub verbose: u8,

    #[command(subcommand)]
    pub command: Commands,
}

#[derive(Debug, Clone, Copy, PartialEq, Eq, ValueEnum)]
pub enum TransportChoice {
    Auto,
    Adb,
    Wpd,
}

#[derive(Debug, Clone, Copy, PartialEq, Eq, ValueEnum)]
pub enum ModeArg {
    Copy,
    Cut,
}

#[derive(Debug, Subcommand)]
pub enum Commands {
    /// List connected Android devices, active USB mode, and authorization state
    Devices {
        #[arg(long, value_enum, default_value_t = TransportChoice::Auto)]
        transport: TransportChoice,
    },

    /// Scan, sort, deduplicate, and transfer files from a connected Android device
    Sync {
        /// Destination root folder on PC (defaults to %USERPROFILE%\Pictures\PhoneSync)
        #[arg(long)]
        dest: Option<PathBuf>,

        /// Target specific device ID or serial (auto-selects when one device is ready)
        #[arg(long)]
        device: Option<String>,

        #[arg(long, value_enum, default_value_t = TransportChoice::Auto)]
        transport: TransportChoice,

        /// Copy (read-only on phone) or Cut (verify BLAKE3 match, commit SQLite, then delete)
        #[arg(long, value_enum, default_value_t = ModeArg::Copy)]
        mode: ModeArg,

        /// Plan and preview actions without writing files or deleting anything on the phone
        #[arg(long)]
        dry_run: bool,

        /// Skip interactive y/N confirmation prompt for `--mode cut`
        #[arg(short = 'y', long)]
        yes: bool,

        /// Ignore prior incomplete .part files and start fresh for pending items
        #[arg(long)]
        no_resume: bool,

        /// Place screen recordings under Media/YYYY/MM - Month/Screen Recordings/ instead of Videos/
        #[arg(long)]
        separate_screen_recordings: bool,

        /// Exclude WhatsApp Sent/ subfolders
        #[arg(long)]
        exclude_whatsapp_sent: bool,

        /// Stop cleanly after transferring at most N new files (useful for testing on low-storage PCs)
        #[arg(long)]
        limit: Option<usize>,

        /// Skip files strictly larger than the given size in decimal MB (1 MB = 1,000,000 bytes)
        #[arg(long, value_name = "MB")]
        max_size: Option<u64>,
    },

    /// Run background daemon watching USB authorization events and firing Windows Toast popups
    Watch {
        /// Default destination folder passed to toast action buttons
        #[arg(long)]
        dest: Option<PathBuf>,

        /// Spawn silently in the background on Windows (no console window) and return immediately
        #[arg(long)]
        background: bool,

        /// Write watcher logs to a file (defaults to %LOCALAPPDATA%\usb-sync\watcher.log with --background)
        #[arg(long)]
        log_file: Option<PathBuf>,

        /// Register HKCU AppUserModelID for native Windows Toast action buttons and exit
        #[arg(long)]
        register_toast: bool,

        /// Minimum seconds between duplicate popups for the same device/mode
        #[arg(long, default_value_t = 30)]
        cooldown_secs: i64,

        /// Maximum seconds spent counting new items before showing the toast
        #[arg(long, default_value_t = 10)]
        preview_timeout_secs: u64,

        /// Exclude WhatsApp Sent/ subfolders when counting new items
        #[arg(long)]
        exclude_whatsapp_sent: bool,
    },

    /// Show recent sync sessions, resumable incomplete transfers, and Cut audit warnings
    Status {
        #[arg(long)]
        device: Option<String>,

        #[arg(long, default_value_t = 15)]
        limit: usize,
    },

    /// Verify local destination files against recorded BLAKE3 hashes in SQLite
    Verify {
        #[arg(long)]
        dest: Option<PathBuf>,

        /// Re-compute full BLAKE3 hashes on disk (multi-threaded via rayon)
        #[arg(long)]
        rehash: bool,
    },
}
