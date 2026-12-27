use crate::filename::extract_date_from_filename;
use crate::types::{DateSource, ResolvedDate};
use jiff::civil::Date;
use jiff::{Timestamp, Zoned};
use nom_exif::{Exif, ExifTag, MediaKind, MediaParser, MediaSource, TrackInfoTag};
use regex::Regex;
use std::fs::File;
use std::io::{Read, Seek, SeekFrom};
use std::path::Path;
use std::sync::LazyLock;

const MIN_VALID_YEAR: i16 = 1990;
/// Seconds between QuickTime/ISOBMFF epoch (1904-01-01) and Unix epoch (1970-01-01).
const QUICKTIME_EPOCH_OFFSET_SECS: i64 = 2_082_844_800;

static META_DATETIME_RE: LazyLock<Regex> = LazyLock::new(|| {
    Regex::new(
        r"(?P<y>(?:199|20[0-9])[0-9])[-:](?P<m>0[1-9]|1[0-2])[-:](?P<d>0[1-9]|[12][0-9]|3[01])[T ](?P<H>[01][0-9]|2[0-3]):(?P<M>[0-5][0-9]):(?P<S>[0-5][0-9])",
    )
    .expect("valid metadata datetime regex")
});

/// Reusable metadata extractor that caches `nom_exif::MediaParser` internal buffers
/// across large photo/video batches (JPG, HEIC, AVIF, RAW, MP4, MOV, MKV).
pub struct MetadataExtractor {
    parser: MediaParser,
}

impl Default for MetadataExtractor {
    fn default() -> Self {
        Self::new()
    }
}

impl MetadataExtractor {
    pub fn new() -> Self {
        Self {
            parser: MediaParser::new(),
        }
    }

    /// Extracts embedded capture date from a local image or video file via `nom-exif`.
    /// Gracefully returns `None` for stripped-EXIF, unsupported, or corrupt files.
    pub fn extract_embedded_date(&mut self, path: &Path, max_year: i16) -> Option<ResolvedDate> {
        match MediaSource::open(path) {
            Ok(ms) => match ms.kind() {
                MediaKind::Image => {
                    let exif: Exif = match self.parser.parse_exif(ms) {
                        Ok(iter) => iter.into(),
                        Err(err) => {
                            tracing::debug!(path = %path.display(), error = %err, "EXIF parse failed");
                            return None;
                        }
                    };
                    if let Some(val) = exif.get(ExifTag::DateTimeOriginal) {
                        if let Some(dt) = parse_metadata_timestamp(
                            &val.to_string(),
                            max_year,
                            DateSource::ExifOriginal,
                        ) {
                            return Some(dt);
                        }
                    }
                    if let Some(val) = exif.get(ExifTag::CreateDate) {
                        if let Some(dt) = parse_metadata_timestamp(
                            &val.to_string(),
                            max_year,
                            DateSource::ExifOriginal,
                        ) {
                            return Some(dt);
                        }
                    }
                    None
                }
                MediaKind::Track => {
                    if let Ok(info) = self.parser.parse_track(ms) {
                        if let Some(val) = info.get(TrackInfoTag::CreateDate) {
                            if let Some(dt) = parse_metadata_timestamp(
                                &val.to_string(),
                                max_year,
                                DateSource::VideoCreation,
                            ) {
                                return Some(dt);
                            }
                        }
                    }
                    // Fallback: inspect raw ISOBMFF/QuickTime `moov/mvhd` creation_time atom directly
                    // (handles minimal MP4/MOV files where no higher-level Apple/XMP metadata tag is present).
                    extract_mp4_mvhd_date(path, max_year)
                }
            },
            Err(err) => {
                tracing::debug!(path = %path.display(), error = %err, "MediaSource::open skipped");
                // Still attempt lightweight MP4/MOV mvhd inspection for ISOBMFF extensions.
                if is_isobmff_ext(path) {
                    extract_mp4_mvhd_date(path, max_year)
                } else {
                    None
                }
            }
        }
    }

    pub fn resolve_best_date(
        &mut self,
        local_path: Option<&Path>,
        file_name: &str,
        modified_at_epoch: Option<i64>,
        max_year: i16,
        is_preview: bool,
    ) -> Option<ResolvedDate> {
        if let Some(path) = local_path {
            if let Some(dt) = self.extract_embedded_date(path, max_year) {
                return Some(dt);
            }
        }

        if let Some(mut dt) = extract_date_from_filename(file_name, max_year) {
            if is_preview {
                dt.source = DateSource::FilenamePreview;
            }
            return Some(dt);
        }

        if let Some(epoch) = modified_at_epoch {
            if let Some(dt) = date_from_epoch(
                epoch,
                max_year,
                if is_preview {
                    DateSource::MtimePreview
                } else {
                    DateSource::Mtime
                },
            ) {
                return Some(dt);
            }
        }

        None
    }
}

/// Convenience one-shot wrapper around `MetadataExtractor::extract_embedded_date`.
pub fn extract_embedded_date(path: &Path, max_year: i16) -> Option<ResolvedDate> {
    MetadataExtractor::new().extract_embedded_date(path, max_year)
}

/// Resolves the best available date following spec priority:
/// 1. Embedded metadata (when `local_path` is available)
/// 2. Filename pattern
/// 3. File modified timestamp (UTC)
/// 4. `None` -> caller routes to `_Unsorted/`
pub fn resolve_best_date(
    local_path: Option<&Path>,
    file_name: &str,
    modified_at_epoch: Option<i64>,
    max_year: i16,
    is_preview: bool,
) -> Option<ResolvedDate> {
    MetadataExtractor::new().resolve_best_date(
        local_path,
        file_name,
        modified_at_epoch,
        max_year,
        is_preview,
    )
}

pub fn date_from_epoch(epoch_secs: i64, max_year: i16, source: DateSource) -> Option<ResolvedDate> {
    // Reject sentinel / zero / obviously bogus MTP timestamps (e.g. 1970-01-01 or 1980-01-01).
    if epoch_secs <= 0 {
        return None;
    }
    let ts = Timestamp::from_second(epoch_secs).ok()?;
    let zoned = Zoned::new(ts, jiff::tz::TimeZone::UTC);
    let year = zoned.year();
    if !(MIN_VALID_YEAR..=max_year).contains(&year) {
        return None;
    }
    let month = zoned.month() as u8;
    let day = zoned.day() as u8;
    let iso = format!(
        "{year:04}-{month:02}-{day:02}T{:02}:{:02}:{:02}Z",
        zoned.hour(),
        zoned.minute(),
        zoned.second()
    );
    Some(ResolvedDate {
        year,
        month,
        day,
        iso,
        source,
    })
}

fn parse_metadata_timestamp(raw: &str, max_year: i16, source: DateSource) -> Option<ResolvedDate> {
    let caps = META_DATETIME_RE.captures(raw)?;
    let year: i16 = caps.name("y")?.as_str().parse().ok()?;
    let month: u8 = caps.name("m")?.as_str().parse().ok()?;
    let day: u8 = caps.name("d")?.as_str().parse().ok()?;
    if !(MIN_VALID_YEAR..=max_year).contains(&year) {
        return None;
    }
    let _ = Date::new(year, month as i8, day as i8).ok()?;
    let hour = caps.name("H")?.as_str();
    let min = caps.name("M")?.as_str();
    let sec = caps.name("S")?.as_str();
    Some(ResolvedDate {
        year,
        month,
        day,
        iso: format!("{year:04}-{month:02}-{day:02}T{hour}:{min}:{sec}"),
        source,
    })
}

fn is_isobmff_ext(path: &Path) -> bool {
    path.extension()
        .and_then(|e| e.to_str())
        .map(|e| {
            matches!(
                e.to_ascii_lowercase().as_str(),
                "mp4" | "mov" | "m4v" | "3gp" | "m4a"
            )
        })
        .unwrap_or(false)
}

/// Parses the `creation_time` field from an MP4/QuickTime `moov` -> `mvhd` box.
/// Bounds-checked and handles both 32-bit (v0) and 64-bit (v1) `mvhd` headers.
fn extract_mp4_mvhd_date(path: &Path, max_year: i16) -> Option<ResolvedDate> {
    let mut file = File::open(path).ok()?;
    let file_len = file.metadata().ok()?.len();
    let mut pos = 0u64;
    let mut header = [0u8; 8];

    while pos + 8 <= file_len {
        file.seek(SeekFrom::Start(pos)).ok()?;
        file.read_exact(&mut header).ok()?;
        let mut size = u32::from_be_bytes([header[0], header[1], header[2], header[3]]) as u64;
        let box_type = &header[4..8];
        let mut header_len = 8u64;

        if size == 1 {
            if pos + 16 > file_len {
                return None;
            }
            let mut ext = [0u8; 8];
            file.read_exact(&mut ext).ok()?;
            size = u64::from_be_bytes(ext);
            header_len = 16;
        } else if size == 0 {
            size = file_len.saturating_sub(pos);
        }

        if size < header_len || pos + size > file_len {
            return None;
        }

        if box_type == b"moov" {
            let moov_end = pos + size;
            let mut inner = pos + header_len;
            while inner + 8 <= moov_end {
                file.seek(SeekFrom::Start(inner)).ok()?;
                file.read_exact(&mut header).ok()?;
                let child_size =
                    u32::from_be_bytes([header[0], header[1], header[2], header[3]]) as u64;
                if child_size < 8 || inner + child_size > moov_end {
                    return None;
                }
                if &header[4..8] == b"mvhd" && child_size >= 20 {
                    let mut mvhd = [0u8; 20];
                    file.read_exact(&mut mvhd).ok()?;
                    let version = mvhd[0];
                    let qt_secs: i64 = if version == 0 {
                        u32::from_be_bytes([mvhd[4], mvhd[5], mvhd[6], mvhd[7]]) as i64
                    } else if version == 1 && child_size >= 28 {
                        let mut v1 = [0u8; 16];
                        file.seek(SeekFrom::Start(inner + 8 + 4)).ok()?;
                        file.read_exact(&mut v1).ok()?;
                        u64::from_be_bytes([v1[0], v1[1], v1[2], v1[3], v1[4], v1[5], v1[6], v1[7]])
                            .try_into()
                            .ok()?
                    } else {
                        return None;
                    };
                    let unix_secs = qt_secs.checked_sub(QUICKTIME_EPOCH_OFFSET_SECS)?;
                    return date_from_epoch(unix_secs, max_year, DateSource::VideoCreation);
                }
                inner += child_size;
            }
            return None;
        }

        pos += size;
    }

    None
}
