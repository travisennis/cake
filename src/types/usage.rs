//! Usage statistics types.
//!
//! These domain types represent token usage normalized across all backends.
//! API-specific usage shapes (`ApiUsage`, `ChatUsage`) stay in their
//! respective `*_types.rs` files with their `From` impls.

use serde::{Deserialize, Serialize};

/// Whether a provider response reported the required token counters.
///
/// A provider may omit the usage object entirely, or send one with some
/// required counters absent. Both cases read as zero in [`Usage`], so this
/// marker is what keeps an unknown value from reading as a measured zero.
#[derive(Serialize, Deserialize, Debug, Clone, Copy, PartialEq, Eq, Default)]
#[serde(rename_all = "snake_case")]
pub enum UsagePresence {
    /// The response carried no usage object, or the attempt failed before one
    /// could be reported.
    #[default]
    Unreported,
    /// The response carried a usage object with at least one required counter
    /// absent. Absent counters read as zero in [`Usage`] and are not known.
    Partial,
    /// The response carried a usage object with every required counter present.
    Complete,
}

impl UsagePresence {
    /// Presence of a provider usage object whose required counters are each
    /// optional, given in wire order: input, output, and total tokens.
    ///
    /// A caller that found no usage object at all reports [`Self::Unreported`]
    /// instead of calling this.
    pub const fn from_required_counters(
        input_tokens: Option<u64>,
        output_tokens: Option<u64>,
        total_tokens: Option<u64>,
    ) -> Self {
        if input_tokens.is_some() && output_tokens.is_some() && total_tokens.is_some() {
            Self::Complete
        } else {
            Self::Partial
        }
    }
}

/// Provider-reported usage and whether every required counter was reported.
///
/// Carried as one value so usage and its presence cannot drift apart while
/// they travel from a provider parser to the attempt and turn records.
#[derive(Debug, Clone, Copy)]
pub struct ReportedUsage {
    pub usage: Usage,
    pub presence: UsagePresence,
}

impl ReportedUsage {
    pub const fn new(usage: Usage, presence: UsagePresence) -> Self {
        Self { usage, presence }
    }
}

/// Usage statistics for API calls.
///
/// Required counters use zero plus [`UsagePresence`]. Optional detail counters
/// are `Option<u64>` so an unreported provider detail is distinguishable from
/// a reported zero: `None` means the provider did not send the detail, while
/// `Some(0)` is a measured zero. An empty detail object is omitted when
/// serialized.
#[derive(Serialize, Deserialize, Debug, Clone, Copy, Default)]
pub struct Usage {
    pub input_tokens: u64,
    #[serde(default, skip_serializing_if = "InputTokensDetails::is_empty")]
    pub input_tokens_details: InputTokensDetails,
    pub output_tokens: u64,
    #[serde(default, skip_serializing_if = "OutputTokensDetails::is_empty")]
    pub output_tokens_details: OutputTokensDetails,
    pub total_tokens: u64,
}

/// Details about input tokens.
///
/// Each counter is optional because providers may omit either detail. `None`
/// means unreported; `Some(0)` means a reported zero.
#[derive(Serialize, Deserialize, Debug, Clone, Copy, Default, PartialEq, Eq)]
pub struct InputTokensDetails {
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub cached_tokens: Option<u64>,
    /// Tokens written to the provider's prompt cache on this request.
    ///
    /// Providers may omit this field.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub cache_write_tokens: Option<u64>,
}

impl InputTokensDetails {
    /// Whether no detail counter was reported.
    #[must_use]
    pub const fn is_empty(&self) -> bool {
        self.cached_tokens.is_none() && self.cache_write_tokens.is_none()
    }

    /// Add one reported detail set, preserving unreported values.
    pub fn add(&mut self, other: Self) {
        add_counter(&mut self.cached_tokens, other.cached_tokens);
        add_counter(&mut self.cache_write_tokens, other.cache_write_tokens);
    }
}

/// Details about output tokens.
///
/// The counter is optional because providers may omit it. `None` means
/// unreported; `Some(0)` means a reported zero.
#[derive(Serialize, Deserialize, Debug, Clone, Copy, Default, PartialEq, Eq)]
pub struct OutputTokensDetails {
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub reasoning_tokens: Option<u64>,
}

impl OutputTokensDetails {
    /// Whether no detail counter was reported.
    #[must_use]
    pub const fn is_empty(&self) -> bool {
        self.reasoning_tokens.is_none()
    }

    /// Add one reported detail set, preserving unreported values.
    pub fn add(&mut self, other: Self) {
        add_counter(&mut self.reasoning_tokens, other.reasoning_tokens);
    }
}

fn add_counter(total: &mut Option<u64>, value: Option<u64>) {
    if let Some(value) = value {
        *total = Some(total.unwrap_or(0).saturating_add(value));
    }
}

impl Usage {
    /// Validate that reported optional detail counters do not exceed their
    /// parent token totals.
    ///
    /// The provider usage mapper normalizes live provider usage before
    /// persistence, so an out-of-range detail in a persisted record is
    /// corrupt. Persisted-record validation calls this at decode time rather
    /// than in [`Usage`]'s own `Deserialize`, which keeps raw provider
    /// responses decodable until the mapper normalizes them.
    pub(crate) fn validate_details(&self) -> anyhow::Result<()> {
        if let Some(cached_tokens) = self.input_tokens_details.cached_tokens {
            anyhow::ensure!(
                cached_tokens <= self.input_tokens,
                "usage cached_tokens {cached_tokens} exceeds input_tokens {}",
                self.input_tokens
            );
        }
        if let Some(cache_write_tokens) = self.input_tokens_details.cache_write_tokens {
            anyhow::ensure!(
                cache_write_tokens <= self.input_tokens,
                "usage cache_write_tokens {cache_write_tokens} exceeds input_tokens {}",
                self.input_tokens
            );
        }
        if let Some(reasoning_tokens) = self.output_tokens_details.reasoning_tokens {
            anyhow::ensure!(
                reasoning_tokens <= self.output_tokens,
                "usage reasoning_tokens {reasoning_tokens} exceeds output_tokens {}",
                self.output_tokens
            );
        }
        Ok(())
    }
}
