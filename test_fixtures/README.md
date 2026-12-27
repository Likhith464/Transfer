# Test Fixtures

Synthetic, clean, license-free fixture corpus used by `crates/sorter/tests/fixtures.rs`.

| File | Scenario | Expected Date Source | Expected Output Path |
| --- | --- | --- | --- |
| `camera/exif_photo.jpg` | Camera JPEG with EXIF `DateTimeOriginal = 2026:07:14 18:30:45` | `exif_original` | `Media/2026/07 - July/Photos/exif_photo.jpg` |
| `camera/exif_photo.heic` | HEIC image with `meta` (`iinf`/`iloc`) Exif `DateTimeOriginal = 2026:09:05 14:22:33` | `exif_original` | `Media/2026/09 - September/Photos/exif_photo.heic` |
| `camera/quicktime_video.mp4` | ISOBMFF MP4 with `mvhd` creation time `2026-08-20T10:15:00Z` | `video_creation` | `Media/2026/08 - August/Videos/quicktime_video.mp4` |
| `camera/quicktime_clip.mov` | QuickTime MOV (`ftypqt  `) with `mvhd` creation time `2026-10-12T08:45:00Z` | `video_creation` | `Media/2026/10 - October/Videos/quicktime_clip.mov` |
| `whatsapp/IMG-20261227-WA0001.jpg` | Stripped-EXIF WhatsApp photo | `filename` | `Apps/WhatsApp/2026/12 - December/IMG-20261227-WA0001.jpg` |
| `whatsapp/VID-20261227-WA0002.mp4` | Stripped-metadata WhatsApp video | `filename` | `Apps/WhatsApp/2026/12 - December/VID-20261227-WA0002.mp4` |
| `whatsapp/Android/media/com.whatsapp/WhatsApp/Databases/msgstore.db` | WhatsApp database noise | excluded | Skipped |
| `telegram/Telegram Images/IMG_20261103_091500.jpg` | Telegram app photo | `filename` | `Apps/Telegram/2026/11 - November/IMG_20261103_091500.jpg` |
| `instagram/Instagram/2026-06-15_20-10-00.jpg` | Instagram app photo | `filename` | `Apps/Instagram/2026/06 - June/2026-06-15_20-10-00.jpg` |
| `screenshots/Screenshot_20261227-111500.png` | Android screenshot PNG | `filename` | `Media/2026/12 - December/Screenshots/Screenshot_20261227-111500.png` |
| `screen_recordings/Screen_Recording_20261227_140000.mp4` | Android screen recording MP4 | `filename` | `Media/2026/12 - December/Videos/` (or `Screen Recordings/` when enabled) |
| `duplicates/exif_photo_copy.jpg` | Byte-identical copy of `camera/exif_photo.jpg` | dedup | Deduplicated via BLAKE3 digest match |
| `collisions/exif_photo.jpg` | Same filename as `camera/exif_photo.jpg`, different bytes | `exif_original` | Suffixed (`exif_photo_1.jpg`) to avoid overwrite |
| `documents/invoice.pdf` | Minimal valid PDF document | n/a | `Documents/invoice.pdf` |
| `documents/budget.xlsx` | Office spreadsheet stub | n/a | `Documents/budget.xlsx` |
| `documents/voice_note.m4a` | Minimal audio file | n/a | `Documents/voice_note.m4a` |
| `unsorted/random_blob.jpg` | No EXIF, no filename date, invalid/zero mtime | `unsorted` | `Media/_Unsorted/random_blob.jpg` |
| `corrupt/truncated.jpg` | Truncated JPEG header | `unsorted` | Graceful fallback without panic |
| `noise/.thumbnails/thumb.jpg` | Thumbnail cache directory | excluded | Skipped |
| `noise/.nomedia` | Android `.nomedia` marker | excluded | Skipped |
