use crate::types::{Classification, MediaCategory, RemoteEntry, UsbMode};
use regex::Regex;
use std::sync::LazyLock;

static WA_FILENAME_RE: LazyLock<Regex> =
    LazyLock::new(|| Regex::new(r"(?i)-WA\d{4,}").expect("valid WhatsApp filename regex"));

/// Default directory prefixes/segments excluded during scanning and sorting.
pub fn should_prune_dir(rel_dir: &str, include_whatsapp_sent: bool) -> bool {
    let norm = rel_dir.replace('\\', "/").to_ascii_lowercase();
    let trimmed = norm.trim_matches('/');
    if trimmed.is_empty() {
        return false;
    }

    let last = trimmed.rsplit('/').next().unwrap_or(trimmed);
    if matches!(
        last,
        ".thumbnails" | ".trash" | ".trashbin" | "cache" | ".cache"
    ) {
        return true;
    }
    if trimmed.starts_with("android/data") || trimmed.starts_with("android/obb") {
        return true;
    }
    if trimmed.contains("whatsapp/databases") || trimmed.contains("whatsapp/backups") {
        return true;
    }
    if !include_whatsapp_sent && trimmed.contains("whatsapp") && last == "sent" {
        return true;
    }
    false
}

/// Returns true if an individual file path should be ignored as noise/temp data.
pub fn is_excluded_path(rel_path: &str, include_whatsapp_sent: bool) -> bool {
    let norm = rel_path.replace('\\', "/").to_ascii_lowercase();
    if let Some((parent, _)) = norm.rsplit_once('/') {
        for ancestor in parent.split('/').scan(String::new(), |acc, part| {
            if !acc.is_empty() {
                acc.push('/');
            }
            acc.push_str(part);
            Some(acc.clone())
        }) {
            if should_prune_dir(&ancestor, include_whatsapp_sent) {
                return true;
            }
        }
    }
    let file_name = norm.rsplit('/').next().unwrap_or(&norm);
    matches!(file_name, ".nomedia" | "thumbs.db" | "desktop.ini")
        || file_name.ends_with(".tmp")
        || file_name.ends_with(".part")
        || file_name.ends_with(".aae")
        || file_name.starts_with(".pending-")
        || file_name.starts_with(".trashed-")
}

/// Classifies a remote file into `Media`, `Apps/<AppName>`, or `Documents`,
/// and flags whether it is permitted under `mode`.
pub fn classify_entry(entry: &RemoteEntry, mode: UsbMode) -> Classification {
    let path_lower = entry
        .logical_rel_path
        .replace('\\', "/")
        .to_ascii_lowercase();
    let name_lower = entry.file_name.to_ascii_lowercase();
    let ext = extension_lower(&name_lower);

    // 1. In PTP (Photo Transfer) mode, only include photos & videos regardless of app folder.
    if mode == UsbMode::PhotoTransferPtp {
        let category = if is_screenshot(&path_lower, &name_lower) {
            Some(MediaCategory::Screenshot)
        } else if is_screen_recording(&path_lower, &name_lower) {
            Some(MediaCategory::ScreenRecording)
        } else if is_photo_ext(ext) {
            Some(MediaCategory::Photo)
        } else if is_video_ext(ext) {
            Some(MediaCategory::Video)
        } else {
            None
        };
        return match category {
            Some(cat) => Classification {
                category: cat,
                app_name: None,
                include_in_mode: cat.is_media_for_ptp(),
            },
            None => Classification {
                category: MediaCategory::Document,
                app_name: None,
                include_in_mode: false,
            },
        };
    }

    // 2. App-specific folder / filename detection (MTP & ADB modes).
    if let Some(app_name) = detect_app_name(&path_lower, &entry.file_name) {
        return Classification {
            category: MediaCategory::App,
            app_name: Some(app_name.to_string()),
            include_in_mode: true,
        };
    }

    // 3. Core media buckets.
    if is_screenshot(&path_lower, &name_lower) && is_photo_ext(ext) {
        return Classification {
            category: MediaCategory::Screenshot,
            app_name: None,
            include_in_mode: true,
        };
    }
    if is_screen_recording(&path_lower, &name_lower) && is_video_ext(ext) {
        return Classification {
            category: MediaCategory::ScreenRecording,
            app_name: None,
            include_in_mode: true,
        };
    }
    if is_photo_ext(ext) {
        return Classification {
            category: MediaCategory::Photo,
            app_name: None,
            include_in_mode: true,
        };
    }
    if is_video_ext(ext) {
        return Classification {
            category: MediaCategory::Video,
            app_name: None,
            include_in_mode: true,
        };
    }

    // 4. Audio vs general documents / downloads.
    if is_audio_ext(ext) {
        return Classification {
            category: MediaCategory::Audio,
            app_name: None,
            include_in_mode: true,
        };
    }

    Classification {
        category: MediaCategory::Document,
        app_name: None,
        include_in_mode: true,
    }
}

fn detect_app_name(path_lower: &str, file_name: &str) -> Option<&'static str> {
    if path_lower.contains("com.whatsapp.w4b") || path_lower.contains("whatsapp business") {
        return Some("WhatsApp Business");
    }
    if path_lower.contains("com.whatsapp")
        || path_lower.contains("/whatsapp/")
        || path_lower.starts_with("whatsapp/")
        || WA_FILENAME_RE.is_match(file_name)
    {
        return Some("WhatsApp");
    }
    if path_lower.contains("org.telegram.messenger")
        || path_lower.contains("/telegram/")
        || path_lower.starts_with("telegram/")
    {
        return Some("Telegram");
    }
    if path_lower.contains("com.instagram.android")
        || path_lower.contains("/instagram/")
        || path_lower.starts_with("instagram/")
    {
        return Some("Instagram");
    }
    if path_lower.contains("com.snapchat.android")
        || path_lower.contains("/snapchat/")
        || path_lower.starts_with("snapchat/")
    {
        return Some("Snapchat");
    }
    None
}

fn is_screenshot(path_lower: &str, name_lower: &str) -> bool {
    path_lower.contains("/screenshots/")
        || path_lower.starts_with("screenshots/")
        || name_lower.starts_with("screenshot")
        || name_lower.starts_with("screen_shot")
}

fn is_screen_recording(path_lower: &str, name_lower: &str) -> bool {
    path_lower.contains("/screenrecordings/")
        || path_lower.contains("/screen_recordings/")
        || path_lower.contains("/screen recordings/")
        || name_lower.starts_with("screen_recording")
        || name_lower.starts_with("screenrecording")
}

fn extension_lower(name_lower: &str) -> &str {
    name_lower
        .rsplit_once('.')
        .map(|(_, ext)| ext)
        .unwrap_or("")
}

fn is_photo_ext(ext: &str) -> bool {
    matches!(
        ext,
        "jpg"
            | "jpeg"
            | "jpe"
            | "png"
            | "webp"
            | "gif"
            | "heic"
            | "heif"
            | "avif"
            | "bmp"
            | "tif"
            | "tiff"
            | "dng"
            | "raw"
            | "cr2"
            | "cr3"
            | "nef"
            | "arw"
            | "raf"
            | "orf"
            | "rw2"
    )
}

fn is_video_ext(ext: &str) -> bool {
    matches!(
        ext,
        "mp4" | "mov" | "m4v" | "3gp" | "3g2" | "mkv" | "webm" | "avi" | "wmv" | "mts" | "m2ts"
    )
}

fn is_audio_ext(ext: &str) -> bool {
    matches!(
        ext,
        "mp3" | "m4a" | "wav" | "flac" | "ogg" | "opus" | "aac" | "amr" | "wma"
    )
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn classifies_iphone_heic_heif_mov_and_excludes_aae() {
        let heic = RemoteEntry {
            storage_id: "s1".into(),
            logical_rel_path: "DCIM/100APPLE/IMG_0001.HEIC".into(),
            backend_handle: "o1".into(),
            file_name: "IMG_0001.HEIC".into(),
            size_bytes: 1_500_000,
            modified_at_epoch: None,
            mime_hint: None,
        };
        let heif = RemoteEntry {
            file_name: "IMG_0002.heif".into(),
            logical_rel_path: "DCIM/100APPLE/IMG_0002.heif".into(),
            ..heic.clone()
        };
        let mov = RemoteEntry {
            file_name: "IMG_0003.MOV".into(),
            logical_rel_path: "DCIM/100APPLE/IMG_0003.MOV".into(),
            ..heic.clone()
        };

        let c_heic = classify_entry(&heic, UsbMode::PhotoTransferPtp);
        assert_eq!(c_heic.category, MediaCategory::Photo);
        assert!(c_heic.include_in_mode);

        let c_heif = classify_entry(&heif, UsbMode::PhotoTransferPtp);
        assert_eq!(c_heif.category, MediaCategory::Photo);
        assert!(c_heif.include_in_mode);

        let c_mov = classify_entry(&mov, UsbMode::PhotoTransferPtp);
        assert_eq!(c_mov.category, MediaCategory::Video);
        assert!(c_mov.include_in_mode);

        assert!(is_excluded_path("DCIM/100APPLE/IMG_0001.AAE", true));
        assert!(is_excluded_path("DCIM/100APPLE/IMG_E0002.aae", true));
        assert!(!is_excluded_path("DCIM/100APPLE/IMG_0001.HEIC", true));
    }
}
