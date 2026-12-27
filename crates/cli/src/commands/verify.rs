use anyhow::Result;
use serde::Serialize;
use std::path::{Path, PathBuf};
use usb_sync_core::{StateStore, default_dest_root};
use usb_sync_sorter::{Blake3Digest, hash_file_blake3_rayon};

#[derive(Serialize)]
struct VerifySummary {
    dest_root: String,
    checked: u64,
    ok: u64,
    missing: Vec<String>,
    mismatched: Vec<String>,
}

pub fn run(state_db: &Path, dest: Option<PathBuf>, rehash: bool, json: bool) -> Result<()> {
    let dest_root = dest.unwrap_or_else(default_dest_root);
    let dest_str = dest_root.display().to_string();
    let store = StateStore::open(state_db)?;
    let blobs = store.list_blobs_for_dest(&dest_str)?;

    let mut summary = VerifySummary {
        dest_root: dest_str,
        checked: 0,
        ok: 0,
        missing: Vec::new(),
        mismatched: Vec::new(),
    };

    for blob in blobs {
        summary.checked += 1;
        let abs = dest_root.join(
            blob.canonical_rel_path
                .replace('/', std::path::MAIN_SEPARATOR_STR),
        );
        if !abs.exists() {
            summary.missing.push(blob.canonical_rel_path);
            continue;
        }
        if rehash {
            let expected = Blake3Digest(blob.blake3_hash);
            match hash_file_blake3_rayon(&abs) {
                Ok((actual, len)) if actual == expected && len == blob.size_bytes => {
                    store.mark_blob_verified(&summary.dest_root, expected)?;
                    summary.ok += 1;
                }
                _ => summary.mismatched.push(blob.canonical_rel_path),
            }
        } else {
            let size_ok = std::fs::metadata(&abs)
                .map(|m| m.is_file() && m.len() == blob.size_bytes)
                .unwrap_or(false);
            if size_ok {
                summary.ok += 1;
            } else {
                summary.mismatched.push(blob.canonical_rel_path);
            }
        }
    }

    if json {
        println!("{}", serde_json::to_string_pretty(&summary)?);
    } else {
        println!(
            "Verified {} blobs under '{}': {} OK, {} missing, {} mismatched",
            summary.checked,
            summary.dest_root,
            summary.ok,
            summary.missing.len(),
            summary.mismatched.len()
        );
        for m in &summary.missing {
            println!("  [MISSING]  {m}");
        }
        for m in &summary.mismatched {
            println!("  [MISMATCH] {m}");
        }
    }

    if !summary.missing.is_empty() || !summary.mismatched.is_empty() {
        anyhow::bail!("integrity check reported missing or mismatched files");
    }
    Ok(())
}
