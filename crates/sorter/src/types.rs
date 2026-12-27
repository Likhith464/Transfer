use crate::error::SortError;
use serde::{Deserialize, Serialize};
use std::fmt;

/// Active USB permission scope detected from the connected device.
#[derive(Debug, Clone, Copy, PartialEq, Eq, Hash, Serialize, Deserialize)]
#[serde(rename_all = "snake_case")]
pub enum UsbMode {
    /// PTP: Photos & Videos only.
    PhotoTransferPtp,
    /// MTP: Full user storage (Media, Apps, Documents).
    FileTransferMtp,
    /// ADB: Full user storage over USB Debugging (preferred / fastest).
    Adb,
}

impl UsbMode {
    pub fn as_db_str(self) -> &'static str {
        match self {
            Self::PhotoTransferPtp => "photo_transfer_ptp",
            Self::FileTransferMtp => "file_transfer_mtp",
            Self::Adb => "adb",
        }
    }

    pub fn display_label(self) -> &'static str {
        match self {
            Self::PhotoTransferPtp => "Photo Transfer (PTP)",
            Self::FileTransferMtp => "File Transfer (MTP)",
            Self::Adb => "File Transfer (ADB)",
        }
    }

    pub fn allows_non_media(self) -> bool {
        !matches!(self, Self::PhotoTransferPtp)
    }
}

/// Platform-agnostic description of a regular file discovered on a connected device.
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
pub struct RemoteEntry {
    /// Logical volume identifier (e.g. `"primary"` or WPD functional object ID).
    pub storage_id: String,
    /// Normalized forward-slash path relative to storage root (e.g. `"DCIM/Camera/IMG_1.jpg"`).
    pub logical_rel_path: String,
    /// Transport-specific handle (absolute device path for ADB, ephemeral object ID for WPD).
    pub backend_handle: String,
    pub file_name: String,
    pub size_bytes: u64,
    /// Unix epoch seconds (UTC), if reported by the device.
    pub modified_at_epoch: Option<i64>,
    pub mime_hint: Option<String>,
}

/// Logical destination bucket for a discovered file.
#[derive(Debug, Clone, Copy, PartialEq, Eq, Hash, Serialize, Deserialize)]
#[serde(rename_all = "snake_case")]
pub enum MediaCategory {
    Photo,
    Video,
    Screenshot,
    ScreenRecording,
    App,
    Document,
    Audio,
}

impl MediaCategory {
    pub fn as_db_str(self) -> &'static str {
        match self {
            Self::Photo => "photo",
            Self::Video => "video",
            Self::Screenshot => "screenshot",
            Self::ScreenRecording => "screen_recording",
            Self::App => "app",
            Self::Document => "document",
            Self::Audio => "audio",
        }
    }

    pub fn is_media_for_ptp(self) -> bool {
        matches!(
            self,
            Self::Photo | Self::Video | Self::Screenshot | Self::ScreenRecording
        )
    }
}

/// Result of classifying a `RemoteEntry`.
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
pub struct Classification {
    pub category: MediaCategory,
    /// Populated when `category == MediaCategory::App` (e.g. `"WhatsApp"`, `"Telegram"`).
    pub app_name: Option<String>,
    /// True if permitted under the active `UsbMode`.
    pub include_in_mode: bool,
}

/// Provenance of the timestamp chosen for folder bucketing.
#[derive(Debug, Clone, Copy, PartialEq, Eq, Hash, Serialize, Deserialize)]
#[serde(rename_all = "snake_case")]
pub enum DateSource {
    ExifOriginal,
    VideoCreation,
    Filename,
    Mtime,
    FilenamePreview,
    MtimePreview,
    Unsorted,
}

impl DateSource {
    pub fn as_db_str(self) -> &'static str {
        match self {
            Self::ExifOriginal => "exif_original",
            Self::VideoCreation => "video_creation",
            Self::Filename => "filename",
            Self::Mtime => "mtime",
            Self::FilenamePreview => "filename_preview",
            Self::MtimePreview => "mtime_preview",
            Self::Unsorted => "unsorted",
        }
    }
}

/// Validated calendar date chosen to place a file into `YYYY/MM - Month/`.
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
pub struct ResolvedDate {
    pub year: i16,
    pub month: u8,
    pub day: u8,
    /// ISO-formatted timestamp or date string (`YYYY-MM-DD` or `YYYY-MM-DDTHH:MM:SS`).
    pub iso: String,
    pub source: DateSource,
}

impl ResolvedDate {
    pub fn month_folder_name(&self) -> String {
        let label = match self.month {
            1 => "January",
            2 => "February",
            3 => "March",
            4 => "April",
            5 => "May",
            6 => "June",
            7 => "July",
            8 => "August",
            9 => "September",
            10 => "October",
            11 => "November",
            12 => "December",
            _ => "Unknown",
        };
        format!("{:02} - {label}", self.month)
    }

    pub fn year_folder_name(&self) -> String {
        format!("{:04}", self.year)
    }
}

/// Raw 32-byte BLAKE3 digest with compact hex formatting.
#[derive(Clone, Copy, PartialEq, Eq, Hash)]
pub struct Blake3Digest(pub [u8; 32]);

impl Blake3Digest {
    pub fn as_bytes(&self) -> &[u8; 32] {
        &self.0
    }

    pub fn to_hex(self) -> String {
        const HEX: &[u8; 16] = b"0123456789abcdef";
        let mut out = String::with_capacity(64);
        for b in self.0 {
            out.push(HEX[(b >> 4) as usize] as char);
            out.push(HEX[(b & 0x0f) as usize] as char);
        }
        out
    }

    pub fn from_hex(s: &str) -> Result<Self, SortError> {
        let s = s.trim();
        if s.len() != 64 {
            return Err(SortError::InvalidDigestHex(format!(
                "expected 64 hex chars, got {}",
                s.len()
            )));
        }
        let mut bytes = [0u8; 32];
        let raw = s.as_bytes();
        for i in 0..32 {
            let hi = decode_nibble(raw[i * 2])?;
            let lo = decode_nibble(raw[i * 2 + 1])?;
            bytes[i] = (hi << 4) | lo;
        }
        Ok(Self(bytes))
    }
}

fn decode_nibble(b: u8) -> Result<u8, SortError> {
    match b {
        b'0'..=b'9' => Ok(b - b'0'),
        b'a'..=b'f' => Ok(b - b'a' + 10),
        b'A'..=b'F' => Ok(b - b'A' + 10),
        other => Err(SortError::InvalidDigestHex(format!(
            "invalid hex byte: 0x{other:02x}"
        ))),
    }
}

impl fmt::Debug for Blake3Digest {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        write!(f, "Blake3Digest({})", &self.to_hex()[..12])
    }
}

impl fmt::Display for Blake3Digest {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        f.write_str(&self.to_hex())
    }
}

impl Serialize for Blake3Digest {
    fn serialize<S: serde::Serializer>(&self, serializer: S) -> Result<S::Ok, S::Error> {
        serializer.serialize_str(&self.to_hex())
    }
}

impl<'de> Deserialize<'de> for Blake3Digest {
    fn deserialize<D: serde::Deserializer<'de>>(deserializer: D) -> Result<Self, D::Error> {
        let s = String::deserialize(deserializer)?;
        Self::from_hex(&s).map_err(serde::de::Error::custom)
    }
}

/// Action planned for a single remote file.
#[derive(Debug, Clone, Copy, PartialEq, Eq, Serialize, Deserialize)]
#[serde(rename_all = "snake_case")]
pub enum PlannedAction {
    Copy,
    Deduplicate,
    SkipAlreadySynced,
    SkipOutOfScope,
    SkipExcluded,
}

#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
pub struct PlannedItem {
    pub entry: RemoteEntry,
    pub source_identity: String,
    pub action: PlannedAction,
    pub category: Option<MediaCategory>,
    pub app_name: Option<String>,
    pub date: Option<ResolvedDate>,
    pub planned_rel_path: Option<String>,
    pub collision_renamed: bool,
    pub existing_canonical_path: Option<String>,
    pub reason: Option<String>,
}

#[derive(Debug, Clone, Default, PartialEq, Eq, Serialize, Deserialize)]
pub struct PlanSummary {
    pub total_discovered: u64,
    pub to_copy: u64,
    pub to_copy_bytes: u64,
    pub to_deduplicate: u64,
    pub skipped_already_synced: u64,
    pub skipped_out_of_scope: u64,
    pub skipped_excluded: u64,
    pub unsorted_count: u64,
    pub collision_count: u64,
}

#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
pub struct SortPlan {
    pub mode: UsbMode,
    pub items: Vec<PlannedItem>,
    pub summary: PlanSummary,
}

/// Synchronous lookup abstraction implemented in-memory for unit tests and
/// backed by SQLite (`StateStore`) in `usb-sync-core`.
pub trait DedupeLookup {
    /// Returns true if this exact `(storage, path, size, mtime)` source item
    /// has already been committed, deduplicated, or deleted on this device.
    fn is_source_synced(&self, source_identity: &str) -> Result<bool, SortError>;

    /// Returns the existing canonical relative path for a known BLAKE3 digest.
    fn find_by_hash(&self, digest: &Blake3Digest) -> Result<Option<String>, SortError>;

    /// Returns true if `rel_path` is already occupied by a different file
    /// (different hash, or unknown hash during preview).
    fn path_occupied_by_other(
        &self,
        rel_path: &str,
        candidate_hash: Option<&Blake3Digest>,
    ) -> Result<bool, SortError>;
}
