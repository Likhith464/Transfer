//! Pure, UI-agnostic media classification, metadata extraction, BLAKE3 hashing,
//! Windows-safe naming, and dry-run planning for the USB sync engine.

pub mod classifier;
pub mod error;
pub mod filename;
pub mod hasher;
pub mod metadata;
pub mod naming;
pub mod planner;
pub mod types;

pub use classifier::{classify_entry, is_excluded_path, should_prune_dir};
pub use error::SortError;
pub use filename::extract_date_from_filename;
pub use hasher::{hash_file_blake3, hash_file_blake3_rayon, hash_reader_blake3};
pub use metadata::{MetadataExtractor, extract_embedded_date, resolve_best_date};
pub use naming::{build_output_rel_path, resolve_collision_path, sanitize_windows_component};
pub use planner::{
    PlannerConfig, build_dry_run_plan, build_dry_run_plan_from_local_dir,
    build_dry_run_plan_with_hashes, build_source_identity, plan_entry_preview,
    resolve_final_destination,
};
pub use types::{
    Blake3Digest, Classification, DateSource, DedupeLookup, MediaCategory, PlanSummary,
    PlannedAction, PlannedItem, RemoteEntry, ResolvedDate, SortPlan, UsbMode,
};
