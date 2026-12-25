//! Shared bounded reads and media-type detection for image sources.
//!
//! `ReadImage` and serve prompt attachments both supply an already-validated
//! regular-file descriptor to the bounded reader and identify its codec.
//! Keeping the read cap and content detection here means the two entry paths
//! cannot disagree about which bytes are an image.

use std::fs::File;
use std::io::Read as _;
use std::path::Path;

/// Read a validated file descriptor's bytes, enforcing an optional byte cap.
///
/// The read stops at `cap + 1` bytes, so memory stays bounded no matter how
/// large the file is; a file longer than the cap is rejected with a
/// model-visible error instead of being returned. `None` disables the cap.
pub fn read_bounded(file: &File, path: &Path, cap: Option<usize>) -> Result<Vec<u8>, String> {
    let mut reader = file;
    let mut bytes = Vec::new();
    match cap {
        Some(cap) => {
            reader
                .take(cap as u64 + 1)
                .read_to_end(&mut bytes)
                .map_err(|e| format!("Failed to read file '{}': {e}", path.display()))?;
            if bytes.len() > cap {
                return Err(format!(
                    "Image file is too large: {} exceeds the read_image_max_bytes limit of {cap} bytes",
                    path.display()
                ));
            }
        },
        None => {
            reader
                .read_to_end(&mut bytes)
                .map_err(|e| format!("Failed to read file '{}': {e}", path.display()))?;
        },
    }

    Ok(bytes)
}

/// Detect the MIME type of raw bytes using content-based detection.
pub fn detect_media_type(data: &[u8]) -> Option<&'static str> {
    infer::get(data).map(|kind| kind.mime_type())
}

/// Return the MIME type only when the bytes are in a supported image format.
pub fn detect_supported_media_type(data: &[u8]) -> Option<&'static str> {
    detect_media_type(data)
        .filter(|media_type| crate::clients::image_budget::is_supported_media_type(media_type))
}
