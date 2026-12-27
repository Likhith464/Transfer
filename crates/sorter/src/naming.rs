use crate::error::SortError;
use crate::types::{Blake3Digest, Classification, DedupeLookup, MediaCategory, ResolvedDate};

const WINDOWS_RESERVED_STEMS: &[&str] = &[
    "CON", "PRN", "AUX", "NUL", "COM1", "COM2", "COM3", "COM4", "COM5", "COM6", "COM7", "COM8",
    "COM9", "LPT1", "LPT2", "LPT3", "LPT4", "LPT5", "LPT6", "LPT7", "LPT8", "LPT9",
];

/// Sanitizes a single path component for safe creation on Windows NTFS.
pub fn sanitize_windows_component(raw: &str) -> String {
    let mut out = String::with_capacity(raw.len());
    for ch in raw.chars() {
        let forbidden = matches!(ch, '<' | '>' | ':' | '"' | '/' | '\\' | '|' | '?' | '*')
            || (ch as u32) < 0x20;
        if forbidden {
            out.push('_');
        } else {
            out.push(ch);
        }
    }

    // Windows forbids trailing spaces and dots.
    let trimmed = out.trim_end_matches([' ', '.']).to_string();
    let base = if trimmed.is_empty() {
        "unnamed".to_string()
    } else {
        trimmed
    };

    let stem = base
        .split_once('.')
        .map(|(s, _)| s)
        .unwrap_or(&base)
        .to_ascii_uppercase();
    if WINDOWS_RESERVED_STEMS.contains(&stem.as_str()) {
        format!("_{base}")
    } else {
        base
    }
}

/// Builds the canonical normalized forward-slash relative path matching `spec.md`:
/// - `Media/YYYY/MM - Month/Photos/<file>`
/// - `Media/YYYY/MM - Month/Videos/<file>` (or `Screen Recordings/` if configured)
/// - `Media/YYYY/MM - Month/Screenshots/<file>`
/// - `Apps/<AppName>/YYYY/MM - Month/<file>`
/// - `Documents/<file>`
/// - `Media/_Unsorted/<file>` / `Apps/<AppName>/_Unsorted/<file>` when no valid date exists
pub fn build_output_rel_path(
    classification: &Classification,
    date: Option<&ResolvedDate>,
    original_file_name: &str,
    separate_screen_recordings: bool,
) -> String {
    let safe_name = sanitize_windows_component(original_file_name);

    match classification.category {
        MediaCategory::Photo => match date {
            Some(dt) => format!(
                "Media/{}/{}/Photos/{safe_name}",
                dt.year_folder_name(),
                dt.month_folder_name()
            ),
            None => format!("Media/_Unsorted/{safe_name}"),
        },
        MediaCategory::Video => match date {
            Some(dt) => format!(
                "Media/{}/{}/Videos/{safe_name}",
                dt.year_folder_name(),
                dt.month_folder_name()
            ),
            None => format!("Media/_Unsorted/{safe_name}"),
        },
        MediaCategory::Screenshot => match date {
            Some(dt) => format!(
                "Media/{}/{}/Screenshots/{safe_name}",
                dt.year_folder_name(),
                dt.month_folder_name()
            ),
            None => format!("Media/_Unsorted/{safe_name}"),
        },
        MediaCategory::ScreenRecording => {
            let bucket = if separate_screen_recordings {
                "Screen Recordings"
            } else {
                "Videos"
            };
            match date {
                Some(dt) => format!(
                    "Media/{}/{}/{bucket}/{safe_name}",
                    dt.year_folder_name(),
                    dt.month_folder_name()
                ),
                None => format!("Media/_Unsorted/{safe_name}"),
            }
        }
        MediaCategory::App => {
            let app = sanitize_windows_component(
                classification.app_name.as_deref().unwrap_or("Other"),
            );
            match date {
                Some(dt) => format!(
                    "Apps/{app}/{}/{}/{safe_name}",
                    dt.year_folder_name(),
                    dt.month_folder_name()
                ),
                None => format!("Apps/{app}/_Unsorted/{safe_name}"),
            }
        }
        MediaCategory::Document | MediaCategory::Audio => format!("Documents/{safe_name}"),
    }
}

/// Ensures we never overwrite a different file when two distinct files map to the same path.
/// Appends `_1`, `_2`, ... before the file extension.
pub fn resolve_collision_path<L: DedupeLookup + ?Sized>(
    desired_rel_path: &str,
    candidate_hash: Option<&Blake3Digest>,
    lookup: &L,
) -> Result<(String, bool), SortError> {
    if !lookup.path_occupied_by_other(desired_rel_path, candidate_hash)? {
        return Ok((desired_rel_path.to_string(), false));
    }

    let (dir_prefix, file_name) = match desired_rel_path.rsplit_once('/') {
        Some((d, f)) => (Some(d), f),
        None => (None, desired_rel_path),
    };
    let (stem, ext) = match file_name.rsplit_once('.') {
        Some((s, e)) if !s.is_empty() => (s, Some(e)),
        _ => (file_name, None),
    };

    for idx in 1..100_000u32 {
        let candidate_name = match ext {
            Some(e) => format!("{stem}_{idx}.{e}"),
            None => format!("{stem}_{idx}"),
        };
        let candidate_rel = match dir_prefix {
            Some(d) => format!("{d}/{candidate_name}"),
            None => candidate_name,
        };
        if !lookup.path_occupied_by_other(&candidate_rel, candidate_hash)? {
            return Ok((candidate_rel, true));
        }
    }

    Err(SortError::Index(format!(
        "exhausted collision suffixes for '{desired_rel_path}'"
    )))
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn sanitizes_windows_forbidden_chars_and_reserved_names() {
        assert_eq!(sanitize_windows_component("a:b*c?d.jpg"), "a_b_c_d.jpg");
        assert_eq!(sanitize_windows_component("CON.txt"), "_CON.txt");
        assert_eq!(sanitize_windows_component("nul"), "_nul");
        assert_eq!(sanitize_windows_component("photo.jpg... "), "photo.jpg");
    }
}
