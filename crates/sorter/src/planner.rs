use crate::classifier::{classify_entry, is_excluded_path};
use crate::error::SortError;
use crate::hasher::hash_file_blake3;
use crate::metadata::{MetadataExtractor, resolve_best_date};
use crate::naming::{build_output_rel_path, resolve_collision_path};
use crate::types::{
    Blake3Digest, DedupeLookup, MediaCategory, PlanSummary, PlannedAction, PlannedItem,
    RemoteEntry, ResolvedDate, SortPlan, UsbMode,
};
use jiff::Zoned;
use std::collections::{BTreeMap, HashMap, HashSet};
use std::path::Path;

#[derive(Debug, Clone)]
pub struct PlannerConfig {
    pub include_whatsapp_sent: bool,
    pub separate_screen_recordings: bool,
    /// Upper bound for plausible capture years (`current_year + 1`).
    pub max_year: i16,
    /// Optional cap in bytes (`--max-size <MB>`); files strictly larger than this are skipped.
    pub max_file_size_bytes: Option<u64>,
}

impl Default for PlannerConfig {
    fn default() -> Self {
        let now_year = Zoned::now().year();
        Self {
            include_whatsapp_sent: true,
            separate_screen_recordings: false,
            max_year: now_year.saturating_add(1),
            max_file_size_bytes: None,
        }
    }
}

fn max_size_skip_reason(size_bytes: u64, cfg: &PlannerConfig) -> Option<String> {
    let limit = cfg.max_file_size_bytes?;
    if size_bytes > limit {
        Some(format!(
            "exceeds --max-size ({:.2} MB > {:.2} MB)",
            size_bytes as f64 / 1_000_000.0,
            limit as f64 / 1_000_000.0
        ))
    } else {
        None
    }
}

/// Builds a reconnect-stable source identity independent of ephemeral WPD object IDs.
pub fn build_source_identity(entry: &RemoteEntry) -> String {
    let mtime = entry.modified_at_epoch.unwrap_or(0);
    format!(
        "{}|{}|{}|{}",
        entry.storage_id,
        entry.logical_rel_path.replace('\\', "/"),
        entry.size_bytes,
        mtime
    )
}

/// Creates a non-destructive preview plan for a single entry (used by `--dry-run` before transfer).
pub fn plan_entry_preview<L: DedupeLookup + ?Sized>(
    entry: &RemoteEntry,
    mode: UsbMode,
    cfg: &PlannerConfig,
    lookup: &L,
    reserved_paths: &mut HashSet<String>,
) -> Result<PlannedItem, SortError> {
    let source_identity = build_source_identity(entry);

    if is_excluded_path(&entry.logical_rel_path, cfg.include_whatsapp_sent) {
        return Ok(PlannedItem {
            entry: entry.clone(),
            source_identity,
            action: PlannedAction::SkipExcluded,
            category: None,
            app_name: None,
            date: None,
            planned_rel_path: None,
            collision_renamed: false,
            existing_canonical_path: None,
            reason: Some("excluded path/pattern".to_string()),
        });
    }

    if let Some(reason) = max_size_skip_reason(entry.size_bytes, cfg) {
        return Ok(PlannedItem {
            entry: entry.clone(),
            source_identity,
            action: PlannedAction::SkipExcluded,
            category: None,
            app_name: None,
            date: None,
            planned_rel_path: None,
            collision_renamed: false,
            existing_canonical_path: None,
            reason: Some(reason),
        });
    }

    let classification = classify_entry(entry, mode);
    if !classification.include_in_mode {
        return Ok(PlannedItem {
            entry: entry.clone(),
            source_identity,
            action: PlannedAction::SkipOutOfScope,
            category: Some(classification.category),
            app_name: classification.app_name,
            date: None,
            planned_rel_path: None,
            collision_renamed: false,
            existing_canonical_path: None,
            reason: Some(format!("outside scope for {}", mode.display_label())),
        });
    }

    if lookup.is_source_synced(&source_identity)? {
        return Ok(PlannedItem {
            entry: entry.clone(),
            source_identity,
            action: PlannedAction::SkipAlreadySynced,
            category: Some(classification.category),
            app_name: classification.app_name,
            date: None,
            planned_rel_path: None,
            collision_renamed: false,
            existing_canonical_path: None,
            reason: Some("already synced in state DB".to_string()),
        });
    }

    let date = resolve_best_date(
        None,
        &entry.file_name,
        entry.modified_at_epoch,
        cfg.max_year,
        true,
    );
    let desired_rel = build_output_rel_path(
        &classification,
        date.as_ref(),
        &entry.file_name,
        cfg.separate_screen_recordings,
    );

    let combined = CombinedLookup {
        inner: lookup,
        reserved: reserved_paths,
    };
    let (final_rel, collision_renamed) = resolve_collision_path(&desired_rel, None, &combined)?;
    reserved_paths.insert(final_rel.clone());

    Ok(PlannedItem {
        entry: entry.clone(),
        source_identity,
        action: PlannedAction::Copy,
        category: Some(classification.category),
        app_name: classification.app_name,
        date,
        planned_rel_path: Some(final_rel),
        collision_renamed,
        existing_canonical_path: None,
        reason: None,
    })
}

/// Builds a complete dry-run plan for a batch of discovered entries (preview-only dates).
pub fn build_dry_run_plan<L: DedupeLookup + ?Sized>(
    entries: &[RemoteEntry],
    mode: UsbMode,
    cfg: &PlannerConfig,
    lookup: &L,
) -> Result<SortPlan, SortError> {
    build_dry_run_plan_with_hashes(entries, None, mode, cfg, lookup)
}

/// Builds a dry-run plan with optional precomputed local BLAKE3 digests so both
/// index-backed AND intra-batch duplicates are surfaced as `PlannedAction::Deduplicate`.
pub fn build_dry_run_plan_with_hashes<L: DedupeLookup + ?Sized>(
    entries: &[RemoteEntry],
    entry_hashes: Option<&HashMap<String, Blake3Digest>>,
    mode: UsbMode,
    cfg: &PlannerConfig,
    lookup: &L,
) -> Result<SortPlan, SortError> {
    let mut reserved_paths = HashSet::new();
    let mut seen_hashes: HashMap<Blake3Digest, String> = HashMap::new();
    let mut path_hashes: HashMap<String, Blake3Digest> = HashMap::new();
    let mut items = Vec::with_capacity(entries.len());
    let mut summary = PlanSummary {
        total_discovered: entries.len() as u64,
        ..PlanSummary::default()
    };

    for entry in entries {
        let source_identity = build_source_identity(entry);
        let digest_opt = entry_hashes.and_then(|m| m.get(&entry.logical_rel_path).copied());

        if let Some(digest) = digest_opt {
            if is_excluded_path(&entry.logical_rel_path, cfg.include_whatsapp_sent) {
                summary.skipped_excluded += 1;
                items.push(PlannedItem {
                    entry: entry.clone(),
                    source_identity,
                    action: PlannedAction::SkipExcluded,
                    category: None,
                    app_name: None,
                    date: None,
                    planned_rel_path: None,
                    collision_renamed: false,
                    existing_canonical_path: None,
                    reason: Some("excluded path/pattern".to_string()),
                });
                continue;
            }
            if let Some(reason) = max_size_skip_reason(entry.size_bytes, cfg) {
                summary.skipped_excluded += 1;
                items.push(PlannedItem {
                    entry: entry.clone(),
                    source_identity,
                    action: PlannedAction::SkipExcluded,
                    category: None,
                    app_name: None,
                    date: None,
                    planned_rel_path: None,
                    collision_renamed: false,
                    existing_canonical_path: None,
                    reason: Some(reason),
                });
                continue;
            }
            let classification = classify_entry(entry, mode);
            if !classification.include_in_mode {
                summary.skipped_out_of_scope += 1;
                items.push(PlannedItem {
                    entry: entry.clone(),
                    source_identity,
                    action: PlannedAction::SkipOutOfScope,
                    category: Some(classification.category),
                    app_name: classification.app_name,
                    date: None,
                    planned_rel_path: None,
                    collision_renamed: false,
                    existing_canonical_path: None,
                    reason: Some(format!("outside scope for {}", mode.display_label())),
                });
                continue;
            }
            if lookup.is_source_synced(&source_identity)? {
                summary.skipped_already_synced += 1;
                items.push(PlannedItem {
                    entry: entry.clone(),
                    source_identity,
                    action: PlannedAction::SkipAlreadySynced,
                    category: Some(classification.category),
                    app_name: classification.app_name,
                    date: None,
                    planned_rel_path: None,
                    collision_renamed: false,
                    existing_canonical_path: None,
                    reason: Some("already synced in state DB".to_string()),
                });
                continue;
            }
            if let Some(existing) = lookup
                .find_by_hash(&digest)?
                .or_else(|| seen_hashes.get(&digest).cloned())
            {
                summary.to_deduplicate += 1;
                items.push(PlannedItem {
                    entry: entry.clone(),
                    source_identity,
                    action: PlannedAction::Deduplicate,
                    category: Some(classification.category),
                    app_name: classification.app_name,
                    date: None,
                    planned_rel_path: None,
                    collision_renamed: false,
                    existing_canonical_path: Some(existing),
                    reason: Some(format!("duplicate BLAKE3 {}", &digest.to_hex()[..12])),
                });
                continue;
            }

            let date = resolve_best_date(
                None,
                &entry.file_name,
                entry.modified_at_epoch,
                cfg.max_year,
                true,
            );
            let desired_rel = build_output_rel_path(
                &classification,
                date.as_ref(),
                &entry.file_name,
                cfg.separate_screen_recordings,
            );
            let combined = BatchLookup {
                inner: lookup,
                reserved: &reserved_paths,
                path_hashes: &path_hashes,
            };
            let (final_rel, collision_renamed) =
                resolve_collision_path(&desired_rel, Some(&digest), &combined)?;
            reserved_paths.insert(final_rel.clone());
            path_hashes.insert(final_rel.clone(), digest);
            seen_hashes.insert(digest, final_rel.clone());

            summary.to_copy += 1;
            summary.to_copy_bytes += entry.size_bytes;
            if date.is_none()
                && !matches!(
                    classification.category,
                    MediaCategory::Document | MediaCategory::Audio
                )
            {
                summary.unsorted_count += 1;
            }
            if collision_renamed {
                summary.collision_count += 1;
            }
            items.push(PlannedItem {
                entry: entry.clone(),
                source_identity,
                action: PlannedAction::Copy,
                category: Some(classification.category),
                app_name: classification.app_name,
                date,
                planned_rel_path: Some(final_rel),
                collision_renamed,
                existing_canonical_path: None,
                reason: None,
            });
            continue;
        }

        let item = plan_entry_preview(entry, mode, cfg, lookup, &mut reserved_paths)?;
        match item.action {
            PlannedAction::Copy => {
                summary.to_copy += 1;
                summary.to_copy_bytes += item.entry.size_bytes;
                if item.date.is_none()
                    && !matches!(
                        item.category,
                        Some(MediaCategory::Document | MediaCategory::Audio)
                    )
                {
                    summary.unsorted_count += 1;
                }
                if item.collision_renamed {
                    summary.collision_count += 1;
                }
            }
            PlannedAction::Deduplicate => summary.to_deduplicate += 1,
            PlannedAction::SkipAlreadySynced => summary.skipped_already_synced += 1,
            PlannedAction::SkipOutOfScope => summary.skipped_out_of_scope += 1,
            PlannedAction::SkipExcluded => summary.skipped_excluded += 1,
        }
        items.push(item);
    }

    Ok(SortPlan {
        mode,
        items,
        summary,
    })
}

/// Builds a full-fidelity dry-run plan directly from local files (using reusable `nom-exif`
/// parsing + real `blake3` deduplication + collision renaming), never modifying disk.
pub fn build_dry_run_plan_from_local_dir<L: DedupeLookup + ?Sized>(
    root_dir: &Path,
    rel_paths: &[(String, Option<i64>)],
    mode: UsbMode,
    cfg: &PlannerConfig,
    lookup: &L,
) -> Result<SortPlan, SortError> {
    let mut extractor = MetadataExtractor::new();
    let mut reserved_paths = HashSet::new();
    let mut seen_hashes: HashMap<Blake3Digest, String> = HashMap::new();
    let mut path_hashes: HashMap<String, Blake3Digest> = HashMap::new();
    let mut items = Vec::with_capacity(rel_paths.len());
    let mut summary = PlanSummary {
        total_discovered: rel_paths.len() as u64,
        ..PlanSummary::default()
    };

    for (rel_path, mtime_override) in rel_paths {
        let abs = root_dir.join(rel_path.replace('/', std::path::MAIN_SEPARATOR_STR));
        let meta = std::fs::metadata(&abs).map_err(|source| SortError::Io {
            path: abs.display().to_string(),
            source,
        })?;
        let file_name = Path::new(rel_path)
            .file_name()
            .map(|n| n.to_string_lossy().to_string())
            .unwrap_or_else(|| rel_path.clone());
        let entry = RemoteEntry {
            storage_id: "local".to_string(),
            logical_rel_path: rel_path.clone(),
            backend_handle: abs.display().to_string(),
            file_name,
            size_bytes: meta.len(),
            modified_at_epoch: *mtime_override,
            mime_hint: None,
        };
        let source_identity = build_source_identity(&entry);

        if is_excluded_path(&entry.logical_rel_path, cfg.include_whatsapp_sent) {
            summary.skipped_excluded += 1;
            items.push(PlannedItem {
                entry,
                source_identity,
                action: PlannedAction::SkipExcluded,
                category: None,
                app_name: None,
                date: None,
                planned_rel_path: None,
                collision_renamed: false,
                existing_canonical_path: None,
                reason: Some("excluded path/pattern".to_string()),
            });
            continue;
        }
        if let Some(reason) = max_size_skip_reason(entry.size_bytes, cfg) {
            summary.skipped_excluded += 1;
            items.push(PlannedItem {
                entry,
                source_identity,
                action: PlannedAction::SkipExcluded,
                category: None,
                app_name: None,
                date: None,
                planned_rel_path: None,
                collision_renamed: false,
                existing_canonical_path: None,
                reason: Some(reason),
            });
            continue;
        }

        let classification = classify_entry(&entry, mode);
        if !classification.include_in_mode {
            summary.skipped_out_of_scope += 1;
            items.push(PlannedItem {
                entry,
                source_identity,
                action: PlannedAction::SkipOutOfScope,
                category: Some(classification.category),
                app_name: classification.app_name,
                date: None,
                planned_rel_path: None,
                collision_renamed: false,
                existing_canonical_path: None,
                reason: Some(format!("outside scope for {}", mode.display_label())),
            });
            continue;
        }

        if lookup.is_source_synced(&source_identity)? {
            summary.skipped_already_synced += 1;
            items.push(PlannedItem {
                entry,
                source_identity,
                action: PlannedAction::SkipAlreadySynced,
                category: Some(classification.category),
                app_name: classification.app_name,
                date: None,
                planned_rel_path: None,
                collision_renamed: false,
                existing_canonical_path: None,
                reason: Some("already synced in state DB".to_string()),
            });
            continue;
        }

        let (digest, _) = hash_file_blake3(&abs)?;
        if let Some(existing) = lookup
            .find_by_hash(&digest)?
            .or_else(|| seen_hashes.get(&digest).cloned())
        {
            summary.to_deduplicate += 1;
            items.push(PlannedItem {
                entry,
                source_identity,
                action: PlannedAction::Deduplicate,
                category: Some(classification.category),
                app_name: classification.app_name,
                date: None,
                planned_rel_path: None,
                collision_renamed: false,
                existing_canonical_path: Some(existing),
                reason: Some(format!("duplicate BLAKE3 {}", &digest.to_hex()[..12])),
            });
            continue;
        }

        let date = extractor.resolve_best_date(
            Some(&abs),
            &entry.file_name,
            entry.modified_at_epoch,
            cfg.max_year,
            false,
        );
        let desired_rel = build_output_rel_path(
            &classification,
            date.as_ref(),
            &entry.file_name,
            cfg.separate_screen_recordings,
        );
        let combined = BatchLookup {
            inner: lookup,
            reserved: &reserved_paths,
            path_hashes: &path_hashes,
        };
        let (final_rel, collision_renamed) =
            resolve_collision_path(&desired_rel, Some(&digest), &combined)?;
        reserved_paths.insert(final_rel.clone());
        path_hashes.insert(final_rel.clone(), digest);
        seen_hashes.insert(digest, final_rel.clone());

        summary.to_copy += 1;
        summary.to_copy_bytes += entry.size_bytes;
        if date.is_none()
            && !matches!(
                classification.category,
                MediaCategory::Document | MediaCategory::Audio
            )
        {
            summary.unsorted_count += 1;
        }
        if collision_renamed {
            summary.collision_count += 1;
        }
        items.push(PlannedItem {
            entry,
            source_identity,
            action: PlannedAction::Copy,
            category: Some(classification.category),
            app_name: classification.app_name,
            date,
            planned_rel_path: Some(final_rel),
            collision_renamed,
            existing_canonical_path: None,
            reason: None,
        });
    }

    Ok(SortPlan {
        mode,
        items,
        summary,
    })
}

/// Renders a clean, human-readable BEFORE (source) and AFTER (sorted destination) tree.
impl SortPlan {
    pub fn render_before_after_tree(&self) -> String {
        let mut before = TreeNode::default();
        let mut after = TreeNode::default();

        for item in &self.items {
            let src_label = match item.action {
                PlannedAction::Copy => {
                    if item.collision_renamed {
                        "COPY (collision -> renamed)".to_string()
                    } else {
                        "COPY".to_string()
                    }
                }
                PlannedAction::Deduplicate => format!(
                    "DEDUP -> {}",
                    item.existing_canonical_path
                        .as_deref()
                        .unwrap_or("existing")
                ),
                PlannedAction::SkipAlreadySynced => "SKIP: already synced".to_string(),
                PlannedAction::SkipOutOfScope => {
                    format!("SKIP: out of scope ({})", self.mode.display_label())
                }
                PlannedAction::SkipExcluded => match item.reason.as_deref() {
                    Some(r) if r.starts_with("exceeds --max-size") => format!("SKIP: {r}"),
                    _ => "SKIP: excluded".to_string(),
                },
            };
            before.insert(&item.entry.logical_rel_path, Some(src_label));

            if item.action == PlannedAction::Copy {
                if let Some(ref dst) = item.planned_rel_path {
                    let mut tags = Vec::new();
                    if let Some(ref dt) = item.date {
                        tags.push(dt.source.as_db_str().to_string());
                    } else if !matches!(
                        item.category,
                        Some(MediaCategory::Document | MediaCategory::Audio)
                    ) {
                        tags.push("unsorted".to_string());
                    }
                    if item.collision_renamed {
                        tags.push("renamed".to_string());
                    }
                    let note = if tags.is_empty() {
                        None
                    } else {
                        Some(tags.join(", "))
                    };
                    after.insert(dst, note);
                }
            }
        }

        let mut out = String::new();
        out.push_str(&format!("DRY-RUN PLAN ({})\n", self.mode.display_label()));
        out.push_str("\nBEFORE (Source):\n");
        if self.items.is_empty() {
            out.push_str("  (empty)\n");
        } else {
            before.render(&mut out, "  ");
        }

        out.push_str("\nAFTER (Sorted Output):\n");
        if after.is_empty() {
            out.push_str("  (no files to write)\n");
        } else {
            after.render(&mut out, "  ");
        }

        let s = &self.summary;
        out.push_str(&format!(
            "\nSummary: {} discovered | {} copy | {} dedup | {} synced | {} out-of-scope | {} excluded | {} unsorted | {} renamed\n",
            s.total_discovered,
            s.to_copy,
            s.to_deduplicate,
            s.skipped_already_synced,
            s.skipped_out_of_scope,
            s.skipped_excluded,
            s.unsorted_count,
            s.collision_count
        ));
        out
    }
}

#[derive(Default)]
struct TreeNode {
    children: BTreeMap<String, TreeNode>,
    leaf_note: Option<Option<String>>,
}

impl TreeNode {
    fn is_empty(&self) -> bool {
        self.children.is_empty() && self.leaf_note.is_none()
    }

    fn insert(&mut self, slash_path: &str, note: Option<String>) {
        let mut node = self;
        let norm = slash_path.replace('\\', "/");
        let parts: Vec<&str> = norm.split('/').filter(|s| !s.is_empty()).collect();
        for (i, part) in parts.iter().enumerate() {
            let entry = node.children.entry((*part).to_string()).or_default();
            if i + 1 == parts.len() {
                entry.leaf_note = Some(note);
                return;
            }
            node = entry;
        }
    }

    fn render(&self, out: &mut String, prefix: &str) {
        let len = self.children.len();
        for (idx, (name, child)) in self.children.iter().enumerate() {
            let is_last = idx + 1 == len;
            let branch = if is_last { "└── " } else { "├── " };
            let next_prefix = if is_last {
                format!("{prefix}    ")
            } else {
                format!("{prefix}│   ")
            };
            if child.children.is_empty() {
                if let Some(Some(ref note)) = child.leaf_note {
                    out.push_str(&format!("{prefix}{branch}{name}  [{note}]\n"));
                } else {
                    out.push_str(&format!("{prefix}{branch}{name}\n"));
                }
            } else {
                out.push_str(&format!("{prefix}{branch}{name}/\n"));
                child.render(out, &next_prefix);
            }
        }
    }
}

/// Final resolved placement once the file is pulled to a local `.part` staging path
/// and hashed with BLAKE3.
#[derive(Debug, Clone)]
pub struct FinalResolution {
    pub category: crate::types::MediaCategory,
    pub app_name: Option<String>,
    pub date: Option<ResolvedDate>,
    pub dest_rel_path: String,
    pub collision_renamed: bool,
    pub duplicate_of: Option<String>,
}

/// Resolves exact EXIF/QuickTime date, BLAKE3 deduplication, and collision-safe target path
/// for a completed local staging file.
pub fn resolve_final_destination<L: DedupeLookup + ?Sized>(
    entry: &RemoteEntry,
    local_staged_path: &Path,
    digest: &Blake3Digest,
    mode: UsbMode,
    cfg: &PlannerConfig,
    lookup: &L,
) -> Result<FinalResolution, SortError> {
    let classification = classify_entry(entry, mode);
    let date = resolve_best_date(
        Some(local_staged_path),
        &entry.file_name,
        entry.modified_at_epoch,
        cfg.max_year,
        false,
    );

    if let Some(existing_path) = lookup.find_by_hash(digest)? {
        return Ok(FinalResolution {
            category: classification.category,
            app_name: classification.app_name,
            date,
            dest_rel_path: existing_path.clone(),
            collision_renamed: false,
            duplicate_of: Some(existing_path),
        });
    }

    let desired_rel = build_output_rel_path(
        &classification,
        date.as_ref(),
        &entry.file_name,
        cfg.separate_screen_recordings,
    );
    let (dest_rel_path, collision_renamed) =
        resolve_collision_path(&desired_rel, Some(digest), lookup)?;

    Ok(FinalResolution {
        category: classification.category,
        app_name: classification.app_name,
        date,
        dest_rel_path,
        collision_renamed,
        duplicate_of: None,
    })
}

struct BatchLookup<'a, L: DedupeLookup + ?Sized> {
    inner: &'a L,
    reserved: &'a HashSet<String>,
    path_hashes: &'a HashMap<String, Blake3Digest>,
}

impl<L: DedupeLookup + ?Sized> DedupeLookup for BatchLookup<'_, L> {
    fn is_source_synced(&self, source_identity: &str) -> Result<bool, SortError> {
        self.inner.is_source_synced(source_identity)
    }

    fn find_by_hash(&self, digest: &Blake3Digest) -> Result<Option<String>, SortError> {
        self.inner.find_by_hash(digest)
    }

    fn path_occupied_by_other(
        &self,
        rel_path: &str,
        candidate_hash: Option<&Blake3Digest>,
    ) -> Result<bool, SortError> {
        if let Some(existing) = self.path_hashes.get(rel_path) {
            return Ok(match candidate_hash {
                Some(cand) => existing != cand,
                None => true,
            });
        }
        if self.reserved.contains(rel_path) {
            return Ok(true);
        }
        self.inner.path_occupied_by_other(rel_path, candidate_hash)
    }
}

struct CombinedLookup<'a, L: DedupeLookup + ?Sized> {
    inner: &'a L,
    reserved: &'a HashSet<String>,
}

impl<L: DedupeLookup + ?Sized> DedupeLookup for CombinedLookup<'_, L> {
    fn is_source_synced(&self, source_identity: &str) -> Result<bool, SortError> {
        self.inner.is_source_synced(source_identity)
    }

    fn find_by_hash(&self, digest: &Blake3Digest) -> Result<Option<String>, SortError> {
        self.inner.find_by_hash(digest)
    }

    fn path_occupied_by_other(
        &self,
        rel_path: &str,
        candidate_hash: Option<&Blake3Digest>,
    ) -> Result<bool, SortError> {
        if self.reserved.contains(rel_path) {
            return Ok(true);
        }
        self.inner.path_occupied_by_other(rel_path, candidate_hash)
    }
}
