use std::collections::{HashMap, HashSet};
use std::path::{Path, PathBuf};
use usb_sync_sorter::{
    Blake3Digest, DateSource, DedupeLookup, MediaCategory, MetadataExtractor, PlannedAction,
    PlannerConfig, RemoteEntry, SortError, UsbMode, build_dry_run_plan,
    build_dry_run_plan_from_local_dir, build_dry_run_plan_with_hashes, hash_file_blake3,
    resolve_final_destination,
};

#[derive(Default)]
struct InMemoryIndex {
    synced_sources: HashSet<String>,
    hash_to_path: HashMap<Blake3Digest, String>,
    path_to_hash: HashMap<String, Blake3Digest>,
}

impl InMemoryIndex {
    fn record(&mut self, digest: Blake3Digest, rel_path: String) {
        self.hash_to_path
            .entry(digest)
            .or_insert_with(|| rel_path.clone());
        self.path_to_hash.insert(rel_path, digest);
    }
}

impl DedupeLookup for InMemoryIndex {
    fn is_source_synced(&self, source_identity: &str) -> Result<bool, SortError> {
        Ok(self.synced_sources.contains(source_identity))
    }

    fn find_by_hash(&self, digest: &Blake3Digest) -> Result<Option<String>, SortError> {
        Ok(self.hash_to_path.get(digest).cloned())
    }

    fn path_occupied_by_other(
        &self,
        rel_path: &str,
        candidate_hash: Option<&Blake3Digest>,
    ) -> Result<bool, SortError> {
        match self.path_to_hash.get(rel_path) {
            None => Ok(false),
            Some(existing) => match candidate_hash {
                Some(cand) => Ok(existing != cand),
                None => Ok(true),
            },
        }
    }
}

fn fixtures_root() -> PathBuf {
    PathBuf::from(env!("CARGO_MANIFEST_DIR"))
        .join("..")
        .join("..")
        .join("test_fixtures")
}

fn entry_for(rel: &str, mtime: Option<i64>) -> (RemoteEntry, PathBuf) {
    let abs = fixtures_root().join(rel.replace('/', std::path::MAIN_SEPARATOR_STR));
    let meta = std::fs::metadata(&abs).unwrap_or_else(|e| panic!("missing fixture {abs:?}: {e}"));
    let file_name = Path::new(rel)
        .file_name()
        .unwrap()
        .to_string_lossy()
        .to_string();
    let entry = RemoteEntry {
        storage_id: "primary".to_string(),
        logical_rel_path: rel.to_string(),
        backend_handle: abs.display().to_string(),
        file_name,
        size_bytes: meta.len(),
        modified_at_epoch: mtime,
        mime_hint: None,
    };
    (entry, abs)
}

fn cfg() -> PlannerConfig {
    PlannerConfig {
        include_whatsapp_sent: true,
        separate_screen_recordings: false,
        max_year: 2028,
        max_file_size_bytes: None,
    }
}

#[test]
fn jpg_heic_mp4_mov_embedded_metadata_extraction() {
    let idx = InMemoryIndex::default();
    let mut extractor = MetadataExtractor::new();

    let jpg_path = fixtures_root().join("camera/exif_photo.jpg");
    let jpg_dt = extractor.extract_embedded_date(&jpg_path, 2028).unwrap();
    assert_eq!(jpg_dt.source, DateSource::ExifOriginal);
    assert_eq!((jpg_dt.year, jpg_dt.month, jpg_dt.day), (2026, 7, 14));

    let heic_path = fixtures_root().join("camera/exif_photo.heic");
    let heic_dt = extractor.extract_embedded_date(&heic_path, 2028).unwrap();
    assert_eq!(heic_dt.source, DateSource::ExifOriginal);
    assert_eq!((heic_dt.year, heic_dt.month, heic_dt.day), (2026, 9, 5));

    let mp4_path = fixtures_root().join("camera/quicktime_video.mp4");
    let mp4_dt = extractor.extract_embedded_date(&mp4_path, 2028).unwrap();
    assert_eq!(mp4_dt.source, DateSource::VideoCreation);
    assert_eq!((mp4_dt.year, mp4_dt.month, mp4_dt.day), (2026, 8, 20));

    let mov_path = fixtures_root().join("camera/quicktime_clip.mov");
    let mov_dt = extractor.extract_embedded_date(&mov_path, 2028).unwrap();
    assert_eq!(mov_dt.source, DateSource::VideoCreation);
    assert_eq!((mov_dt.year, mov_dt.month, mov_dt.day), (2026, 10, 12));

    let (heic_entry, _) = entry_for("camera/exif_photo.heic", None);
    let (heic_hash, _) = hash_file_blake3(&heic_path).unwrap();
    let heic_res = resolve_final_destination(
        &heic_entry,
        &heic_path,
        &heic_hash,
        UsbMode::Adb,
        &cfg(),
        &idx,
    )
    .unwrap();
    assert_eq!(
        heic_res.dest_rel_path,
        "Media/2026/09 - September/Photos/exif_photo.heic"
    );

    let (mov_entry, _) = entry_for("camera/quicktime_clip.mov", None);
    let (mov_hash, _) = hash_file_blake3(&mov_path).unwrap();
    let mov_res =
        resolve_final_destination(&mov_entry, &mov_path, &mov_hash, UsbMode::Adb, &cfg(), &idx)
            .unwrap();
    assert_eq!(
        mov_res.dest_rel_path,
        "Media/2026/10 - October/Videos/quicktime_clip.mov"
    );
}

#[test]
fn categorizes_apps_screenshots_screen_recordings_and_documents() {
    let idx = InMemoryIndex::default();

    for (rel, expected_cat, expected_app, expected_path) in [
        (
            "whatsapp/IMG-20261227-WA0001.jpg",
            MediaCategory::App,
            Some("WhatsApp"),
            "Apps/WhatsApp/2026/12 - December/IMG-20261227-WA0001.jpg",
        ),
        (
            "whatsapp/VID-20261227-WA0002.mp4",
            MediaCategory::App,
            Some("WhatsApp"),
            "Apps/WhatsApp/2026/12 - December/VID-20261227-WA0002.mp4",
        ),
        (
            "telegram/Telegram Images/IMG_20261103_091500.jpg",
            MediaCategory::App,
            Some("Telegram"),
            "Apps/Telegram/2026/11 - November/IMG_20261103_091500.jpg",
        ),
        (
            "instagram/Instagram/2026-06-15_20-10-00.jpg",
            MediaCategory::App,
            Some("Instagram"),
            "Apps/Instagram/2026/06 - June/2026-06-15_20-10-00.jpg",
        ),
        (
            "screenshots/Screenshot_20261227-111500.png",
            MediaCategory::Screenshot,
            None,
            "Media/2026/12 - December/Screenshots/Screenshot_20261227-111500.png",
        ),
        (
            "screen_recordings/Screen_Recording_20261227_140000.mp4",
            MediaCategory::ScreenRecording,
            None,
            "Media/2026/12 - December/Videos/Screen_Recording_20261227_140000.mp4",
        ),
        (
            "documents/invoice.pdf",
            MediaCategory::Document,
            None,
            "Documents/invoice.pdf",
        ),
        (
            "documents/budget.xlsx",
            MediaCategory::Document,
            None,
            "Documents/budget.xlsx",
        ),
        (
            "documents/voice_note.m4a",
            MediaCategory::Audio,
            None,
            "Documents/voice_note.m4a",
        ),
    ] {
        let (entry, path) = entry_for(rel, None);
        let (digest, _) = hash_file_blake3(&path).unwrap();
        let res = resolve_final_destination(
            &entry,
            &path,
            &digest,
            UsbMode::FileTransferMtp,
            &cfg(),
            &idx,
        )
        .unwrap();
        assert_eq!(res.category, expected_cat, "cat mismatch for {rel}");
        assert_eq!(
            res.app_name.as_deref(),
            expected_app,
            "app mismatch for {rel}"
        );
        assert_eq!(res.dest_rel_path, expected_path, "path mismatch for {rel}");
    }

    // Also verify optional separate Screen Recordings bucket.
    let mut sep_cfg = cfg();
    sep_cfg.separate_screen_recordings = true;
    let (sr_entry, sr_path) = entry_for(
        "screen_recordings/Screen_Recording_20261227_140000.mp4",
        None,
    );
    let (sr_hash, _) = hash_file_blake3(&sr_path).unwrap();
    let sr_res =
        resolve_final_destination(&sr_entry, &sr_path, &sr_hash, UsbMode::Adb, &sep_cfg, &idx)
            .unwrap();
    assert_eq!(
        sr_res.dest_rel_path,
        "Media/2026/12 - December/Screen Recordings/Screen_Recording_20261227_140000.mp4"
    );
}

#[test]
fn deduplicates_identical_blake3_and_renames_same_name_collision() {
    let mut idx = InMemoryIndex::default();
    let (orig_entry, orig_path) = entry_for("camera/exif_photo.jpg", None);
    let (orig_hash, _) = hash_file_blake3(&orig_path).unwrap();
    let orig_res = resolve_final_destination(
        &orig_entry,
        &orig_path,
        &orig_hash,
        UsbMode::Adb,
        &cfg(),
        &idx,
    )
    .unwrap();
    idx.record(orig_hash, orig_res.dest_rel_path.clone());

    let (dup_entry, dup_path) = entry_for("duplicates/exif_photo_copy.jpg", None);
    let (dup_hash, _) = hash_file_blake3(&dup_path).unwrap();
    assert_eq!(orig_hash, dup_hash);
    let dup_res =
        resolve_final_destination(&dup_entry, &dup_path, &dup_hash, UsbMode::Adb, &cfg(), &idx)
            .unwrap();
    assert_eq!(
        dup_res.duplicate_of.as_deref(),
        Some(orig_res.dest_rel_path.as_str())
    );

    let (col_entry, col_path) = entry_for("collisions/exif_photo.jpg", None);
    let (col_hash, _) = hash_file_blake3(&col_path).unwrap();
    assert_ne!(orig_hash, col_hash);
    let col_res =
        resolve_final_destination(&col_entry, &col_path, &col_hash, UsbMode::Adb, &cfg(), &idx)
            .unwrap();
    assert!(col_res.collision_renamed);
    assert_eq!(
        col_res.dest_rel_path,
        "Media/2026/07 - July/Photos/exif_photo_1.jpg"
    );
}

#[test]
fn ptp_mode_skips_documents_and_apps_non_media() {
    let idx = InMemoryIndex::default();
    let (pdf, _) = entry_for("documents/invoice.pdf", None);
    let (audio, _) = entry_for("documents/voice_note.m4a", None);
    let (photo, _) = entry_for("camera/exif_photo.jpg", None);
    let (db, _) = entry_for(
        "whatsapp/Android/media/com.whatsapp/WhatsApp/Databases/msgstore.db",
        None,
    );

    let ptp_plan = build_dry_run_plan(
        &[pdf.clone(), audio.clone(), photo.clone(), db.clone()],
        UsbMode::PhotoTransferPtp,
        &cfg(),
        &idx,
    )
    .unwrap();
    assert_eq!(ptp_plan.summary.to_copy, 1);
    assert_eq!(ptp_plan.summary.skipped_out_of_scope, 2);
    assert_eq!(ptp_plan.summary.skipped_excluded, 1);

    let mtp_plan = build_dry_run_plan(
        &[pdf, audio, photo, db],
        UsbMode::FileTransferMtp,
        &cfg(),
        &idx,
    )
    .unwrap();
    assert_eq!(mtp_plan.summary.to_copy, 3);
    assert_eq!(mtp_plan.summary.skipped_out_of_scope, 0);
    assert_eq!(mtp_plan.summary.skipped_excluded, 1);
}

#[test]
fn full_corpus_dry_run_dedups_and_renders_before_after_tree() {
    let idx = InMemoryIndex::default();
    let mtime_fallback_ts = 1_772_323_200i64; // 2026-03-01T00:00:00Z
    let inputs = vec![
        ("camera/exif_photo.jpg".to_string(), None),
        ("camera/exif_photo.heic".to_string(), None),
        ("camera/quicktime_video.mp4".to_string(), None),
        ("camera/quicktime_clip.mov".to_string(), None),
        ("duplicates/exif_photo_copy.jpg".to_string(), None),
        ("collisions/exif_photo.jpg".to_string(), None),
        ("whatsapp/IMG-20261227-WA0001.jpg".to_string(), None),
        (
            "telegram/Telegram Images/IMG_20261103_091500.jpg".to_string(),
            None,
        ),
        (
            "instagram/Instagram/2026-06-15_20-10-00.jpg".to_string(),
            None,
        ),
        (
            "screenshots/Screenshot_20261227-111500.png".to_string(),
            None,
        ),
        (
            "screen_recordings/Screen_Recording_20261227_140000.mp4".to_string(),
            None,
        ),
        ("documents/invoice.pdf".to_string(), None),
        ("unsorted/random_blob.jpg".to_string(), Some(0)),
        ("corrupt/truncated.jpg".to_string(), Some(mtime_fallback_ts)),
        ("noise/.thumbnails/thumb.jpg".to_string(), None),
        ("noise/.nomedia".to_string(), None),
        (
            "whatsapp/Android/media/com.whatsapp/WhatsApp/Databases/msgstore.db".to_string(),
            None,
        ),
    ];

    let plan =
        build_dry_run_plan_from_local_dir(&fixtures_root(), &inputs, UsbMode::Adb, &cfg(), &idx)
            .unwrap();

    assert_eq!(plan.summary.total_discovered, 17);
    assert_eq!(plan.summary.to_deduplicate, 1);
    assert_eq!(plan.summary.skipped_excluded, 3);
    assert_eq!(plan.summary.collision_count, 1);
    assert_eq!(plan.summary.unsorted_count, 1);

    // Confirm corrupt truncated JPG fell back cleanly to mtime (2026-03).
    let corrupt_item = plan
        .items
        .iter()
        .find(|i| i.entry.logical_rel_path == "corrupt/truncated.jpg")
        .unwrap();
    assert_eq!(corrupt_item.action, PlannedAction::Copy);
    assert_eq!(
        corrupt_item.date.as_ref().unwrap().source,
        DateSource::Mtime
    );
    assert_eq!(
        corrupt_item.planned_rel_path.as_deref(),
        Some("Media/2026/03 - March/Photos/truncated.jpg")
    );

    let tree = plan.render_before_after_tree();
    println!("{tree}");
    assert!(tree.contains("BEFORE (Source):"));
    assert!(tree.contains("AFTER (Sorted Output):"));
    assert!(tree.contains("DEDUP -> Media/2026/07 - July/Photos/exif_photo.jpg"));
    assert!(tree.contains("exif_photo_1.jpg"));
    assert!(tree.contains("exif_photo.heic"));
    assert!(tree.contains("quicktime_clip.mov"));
    assert!(tree.contains("Apps/"));
    assert!(tree.contains("WhatsApp/"));
    assert!(tree.contains("Telegram/"));
    assert!(tree.contains("Instagram/"));
    assert!(tree.contains("Documents/"));
    assert!(tree.contains("_Unsorted/"));
    assert!(tree.contains("SKIP: excluded"));

    // Also verify hash-supplied preview helper detects intra-batch dup without reading disk.
    let (e1, p1) = entry_for("camera/exif_photo.jpg", None);
    let (e2, p2) = entry_for("duplicates/exif_photo_copy.jpg", None);
    let mut hashes = HashMap::new();
    hashes.insert(
        e1.logical_rel_path.clone(),
        hash_file_blake3(&p1).unwrap().0,
    );
    hashes.insert(
        e2.logical_rel_path.clone(),
        hash_file_blake3(&p2).unwrap().0,
    );
    let preview =
        build_dry_run_plan_with_hashes(&[e1, e2], Some(&hashes), UsbMode::Adb, &cfg(), &idx)
            .unwrap();
    assert_eq!(preview.summary.to_copy, 1);
    assert_eq!(preview.summary.to_deduplicate, 1);
}

#[test]
fn max_file_size_skips_oversized_entries_with_clear_reason() {
    let idx = InMemoryIndex::default();
    let mut small = entry_for("camera/exif_photo.jpg", None).0;
    small.size_bytes = 1_500_000; // 1.5 MB
    let mut huge = entry_for("camera/quicktime_video.mp4", None).0;
    huge.size_bytes = 25_000_000; // 25 MB

    let mut limit_cfg = cfg();
    limit_cfg.max_file_size_bytes = Some(20_000_000); // 20 MB

    let plan = build_dry_run_plan(&[small, huge], UsbMode::Adb, &limit_cfg, &idx).unwrap();
    assert_eq!(plan.summary.to_copy, 1);
    assert_eq!(plan.summary.to_copy_bytes, 1_500_000);
    assert_eq!(plan.summary.skipped_excluded, 1);
    let tree = plan.render_before_after_tree();
    assert!(tree.contains("SKIP: exceeds --max-size"));
}
