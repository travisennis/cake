//! Prompt-attachment acceptance for `cake serve`.
//!
//! A client may attach images to a serve prompt as a session file path, an
//! inline base64 payload, or a content-addressed blob in the session store.
//! The owner resolves every source before accepting the prompt, then reuses the
//! same request-image planner that governs tool images so text prompts and
//! image prompts share one budget and downscale path.

use std::path::Path;
use std::sync::Arc;

use base64::Engine as _;

use crate::clients::ToolContext;
use crate::clients::image_budget::{
    ImageOwner, ImagePlanEntry, ImageSlot, MAX_SOURCE_PIXELS, is_supported_media_type,
    plan_admitted_images, source_dimensions,
};
use crate::clients::image_source;
use crate::config::BlobStore;
use crate::config::blob_store::ContentId;
use crate::config::settings::ResolvedImagePolicy;
use crate::types::ImagePart;

/// Hard cap on one prompt image source, even when `read_image_max_bytes` is
/// configured as unlimited.
const MAX_IMAGE_SOURCE_BYTES: usize = 32 * 1024 * 1024;

/// Hard cap on the decoded bytes of every image in one prompt.
const MAX_TOTAL_IMAGE_SOURCE_BYTES: usize = 32 * 1024 * 1024;

/// One image reference carried by a serve prompt frame.
#[derive(Debug, Clone)]
pub enum PromptImageSource {
    /// An absolute path inside the session's read grants.
    Path {
        path: String,
        media_type: Option<String>,
    },
    /// Standard base64 image bytes, without a data-URL prefix.
    Base64 {
        data_base64: String,
        media_type: Option<String>,
    },
    /// A lowercase SHA-256 digest in this session's blob store.
    Blob {
        content_id: String,
        media_type: Option<String>,
    },
}

impl PromptImageSource {
    /// The optional client-declared media type.
    pub(crate) fn media_type(&self) -> Option<&str> {
        match self {
            Self::Path { media_type, .. }
            | Self::Base64 { media_type, .. }
            | Self::Blob { media_type, .. } => media_type.as_deref(),
        }
    }
}

/// Resolve prompt image references against one owner's fixed image policy.
#[derive(Clone, Debug)]
pub struct PromptImageValidator {
    context: Arc<ToolContext>,
    policy: ResolvedImagePolicy,
    supports_images: bool,
    model: String,
    source_cap: usize,
    blobs: BlobStore,
}

impl PromptImageValidator {
    /// Build a validator for the session's fixed model, grants, and blob store.
    pub(crate) fn new(
        context: Arc<ToolContext>,
        policy: ResolvedImagePolicy,
        supports_images: bool,
        model: String,
        read_image_max_bytes: Option<usize>,
        blobs: BlobStore,
    ) -> Self {
        let source_cap = read_image_max_bytes
            .unwrap_or(MAX_IMAGE_SOURCE_BYTES)
            .min(MAX_IMAGE_SOURCE_BYTES);
        Self {
            context,
            policy,
            supports_images,
            model,
            source_cap,
            blobs,
        }
    }

    /// Whether the selected model accepts image input.
    pub(crate) const fn supports_images(&self) -> bool {
        self.supports_images
    }

    /// Reject prompt attachments the owner's fixed policy cannot accept at
    /// all, before any image bytes are read.
    pub(crate) fn check_request(&self, sources: &[PromptImageSource]) -> Result<(), String> {
        if sources.is_empty() {
            return Ok(());
        }
        if !self.supports_images {
            return Err(format!(
                "the selected model '{}' does not accept image input; remove the images or use a vision-capable model",
                self.model
            ));
        }
        if sources.len() > self.policy.max_images {
            return Err(format!(
                "prompt has {} images but the request image limit is {}",
                sources.len(),
                self.policy.max_images
            ));
        }
        Ok(())
    }

    /// Resolve every image reference for one prompt into inline images.
    ///
    /// Preparation performs the blocking file reads, base64 decode/encode,
    /// media-type detection, and dimension probes without consulting the
    /// projected request. The caller must apply [`Self::check_budget`] later
    /// in admission order before accepting the prompt.
    pub(crate) fn prepare(&self, sources: &[PromptImageSource]) -> Result<Vec<ImagePart>, String> {
        self.check_request(sources)?;
        if sources.is_empty() {
            return Ok(Vec::new());
        }

        let mut images = Vec::with_capacity(sources.len());
        let mut total_bytes = 0usize;
        for (index, source) in sources.iter().enumerate() {
            let bytes = self.read_source(index, source)?;
            total_bytes = total_bytes.saturating_add(bytes.len());
            if total_bytes > MAX_TOTAL_IMAGE_SOURCE_BYTES {
                return Err(format!(
                    "prompt images exceed the {MAX_TOTAL_IMAGE_SOURCE_BYTES}-byte source limit for one prompt"
                ));
            }
            let media_type = Self::media_type(index, source.media_type(), &bytes)?;
            Self::probe_dimensions(index, media_type, &bytes)?;
            images.push(ImagePart {
                media_type: media_type.to_string(),
                data_base64: base64::engine::general_purpose::STANDARD.encode(&bytes),
                content_id: None,
            });
        }

        Ok(images)
    }

    fn read_source(&self, index: usize, source: &PromptImageSource) -> Result<Vec<u8>, String> {
        match source {
            PromptImageSource::Path { path, .. } => self.read_path(index, path),
            PromptImageSource::Base64 { data_base64, .. } => self.read_base64(index, data_base64),
            PromptImageSource::Blob { content_id, .. } => self.read_blob(index, content_id),
        }
    }

    fn read_path(&self, index: usize, path: &str) -> Result<Vec<u8>, String> {
        let number = index + 1;
        if !Path::new(path).is_absolute() {
            return Err(format!(
                "prompt image {number} path must be absolute: '{path}'"
            ));
        }
        let (canonical, file) = self
            .context
            .open_read_file(path)
            .map_err(|error| format!("prompt image {number} cannot be read: {error}"))?;
        image_source::read_bounded(&file, &canonical, Some(self.source_cap))
            .map_err(|error| format!("prompt image {number}: {error}"))
    }

    fn read_base64(&self, index: usize, data_base64: &str) -> Result<Vec<u8>, String> {
        let number = index + 1;
        if data_base64.is_empty() {
            return Err(format!("prompt image {number} has empty base64 data"));
        }
        if data_base64.len() > base64_encoded_len(self.source_cap) {
            return Err(format!(
                "prompt image {number} is too large: the encoded data exceeds the limit for a {}-byte source",
                self.source_cap
            ));
        }
        let bytes = base64::engine::general_purpose::STANDARD
            .decode(data_base64)
            .map_err(|error| format!("prompt image {number} has invalid base64 data: {error}"))?;
        if bytes.len() > self.source_cap {
            return Err(format!(
                "prompt image {number} is too large: {} bytes exceeds the {}-byte source limit",
                bytes.len(),
                self.source_cap
            ));
        }
        Ok(bytes)
    }

    fn read_blob(&self, index: usize, content_id: &str) -> Result<Vec<u8>, String> {
        let number = index + 1;
        let id = ContentId::parse(content_id)
            .map_err(|error| format!("prompt image {number} has an invalid content id: {error}"))?;
        let bytes = self.blobs.read_verified(&id).map_err(|error| {
            format!("prompt image {number} references an unreadable blob '{id}': {error:#}")
        })?;
        if bytes.len() > self.source_cap {
            return Err(format!(
                "prompt image {number} is too large: {} bytes exceeds the {}-byte source limit",
                bytes.len(),
                self.source_cap
            ));
        }
        Ok(bytes)
    }

    fn media_type(
        index: usize,
        declared: Option<&str>,
        bytes: &[u8],
    ) -> Result<&'static str, String> {
        let number = index + 1;
        let Some(detected) = image_source::detect_media_type(bytes) else {
            return Err(format!(
                "prompt image {number} is not a recognized image; use PNG, JPEG, GIF, or WebP"
            ));
        };
        if !is_supported_media_type(detected) {
            return Err(format!(
                "prompt image {number} has unsupported image format '{detected}'; use PNG, JPEG, GIF, or WebP"
            ));
        }
        if let Some(declared) = declared {
            let declared = declared.trim().to_ascii_lowercase();
            if !is_supported_media_type(&declared) {
                return Err(format!(
                    "prompt image {number} declares unsupported media type '{declared}'; use image/png, image/jpeg, image/gif, or image/webp"
                ));
            }
            if declared != detected {
                return Err(format!(
                    "prompt image {number} declares media type '{declared}' but the bytes are '{detected}'"
                ));
            }
        }
        Ok(detected)
    }

    fn probe_dimensions(index: usize, media_type: &str, bytes: &[u8]) -> Result<(), String> {
        let number = index + 1;
        let dimensions = source_dimensions(bytes, media_type)
            .map_err(|error| format!("prompt image {number} has unreadable dimensions: {error}"))?;
        let Some((width, height)) = dimensions else {
            return Err(format!("prompt image {number} has no readable dimensions"));
        };
        if width == 0 || height == 0 {
            return Err(format!(
                "prompt image {number} reports a zero dimension ({width}x{height})"
            ));
        }
        let pixels = u64::from(width) * u64::from(height);
        if pixels > MAX_SOURCE_PIXELS {
            return Err(format!(
                "prompt image {number} is {width}x{height} ({pixels} pixels), above the {MAX_SOURCE_PIXELS}-pixel source limit; crop or resize it first"
            ));
        }
        Ok(())
    }

    /// Plan the projected request for an already prepared prompt.
    ///
    /// `prior` is the image sequence in the projected request before this
    /// prompt: retained history for an idle prompt, plus earlier queued
    /// prompts while a task is active. Returns a human-readable reason the
    /// prompt must be rejected if any of its own images would be omitted. The
    /// prompt is never accepted with some of its images silently dropped.
    pub(crate) fn check_budget(
        &self,
        prior: &[&ImagePart],
        images: &[ImagePart],
    ) -> Result<(), String> {
        if images.is_empty() {
            return Ok(());
        }
        let slots: Vec<ImageSlot<'_>> = prior
            .iter()
            .copied()
            .chain(images.iter())
            .enumerate()
            .map(|(index, image)| ImageSlot {
                ordinal: index + 1,
                owner: ImageOwner {
                    item: 0,
                    image: index,
                },
                image,
                pinned: false,
            })
            .collect();
        let plan = plan_admitted_images(&slots, &self.policy)
            .map_err(|error| format!("prompt image budget validation failed: {error}"))?;
        for (index, entry) in plan.entries.iter().skip(prior.len()).enumerate() {
            if let ImagePlanEntry::Omit { reason, .. } = entry {
                let record = &plan.report.images[prior.len() + index];
                return Err(format!(
                    "prompt image {} ({}) would be omitted from the request ({reason}) after retained history and queued prompts; reduce its size, compact the session, or send fewer images",
                    index + 1,
                    record.media_type
                ));
            }
        }
        Ok(())
    }
}

const fn base64_encoded_len(bytes: usize) -> usize {
    bytes.saturating_add(2) / 3 * 4
}
