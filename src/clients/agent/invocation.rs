//! Invocation-scoped recovery state for one `Agent::send` call.
//!
//! The turn mode and the one-shot recovery allowances live here so the send
//! loop and the provider-turn stack read as a transition driver instead of
//! correlated flags. Fields are private; every transition has one method and no
//! caller mutates a flag directly.

use crate::clients::termination::TerminationVerdict;

/// Maximum number of corrective turns after a final message fails
/// output-schema validation.
const MAX_SCHEMA_CORRECTION_TURNS: u32 = 2;

/// How the current turn may use tools and which recovery produced it.
///
/// One-way within an invocation: [`TurnMode::Normal`] is the only mode that
/// offers tools, and neither recovery mode returns to it. Every `send` starts a
/// fresh invocation in `Normal`.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub(super) enum TurnMode {
    Normal,
    SchemaCorrection,
    SemanticRecovery,
}

impl TurnMode {
    pub(super) const fn tools_disabled(self) -> bool {
        !matches!(self, Self::Normal)
    }
}

/// One invocation's recovery budgets and turn mode.
///
/// Created by `Agent::send` and dropped when it returns, so follow-up sends
/// get fresh budgets while the run-scoped counters on `Agent` persist. The
/// allowances are independent and consumed at fixed points: one
/// context-pressure recovery, one image drop per provider turn, at most two
/// schema corrections, and one semantic continuation.
#[derive(Debug)]
pub(super) struct InvocationState {
    turn_mode: TurnMode,
    corrections_used: u32,
    semantic_recovery_used: bool,
    pressure: PressureRecoveryGuard,
}

impl InvocationState {
    pub(super) const fn new() -> Self {
        Self {
            turn_mode: TurnMode::Normal,
            corrections_used: 0,
            semantic_recovery_used: false,
            pressure: PressureRecoveryGuard::new(),
        }
    }

    pub(super) const fn turn_mode(&self) -> TurnMode {
        self.turn_mode
    }

    /// Enter [`TurnMode::SemanticRecovery`] when the verdict permits
    /// continuation and the one-shot allowance is unspent.
    ///
    /// Returns `false` without changing state when the transition is not
    /// available; the caller then reports the cut-off.
    pub(super) const fn begin_semantic_recovery(&mut self, verdict: &TerminationVerdict) -> bool {
        if self.semantic_recovery_used || !verdict.allows_semantic_continuation() {
            return false;
        }
        self.semantic_recovery_used = true;
        self.turn_mode = TurnMode::SemanticRecovery;
        true
    }

    /// Enter [`TurnMode::SchemaCorrection`] after a failed final message.
    pub(super) const fn begin_schema_correction(&mut self) -> CorrectionOutcome {
        if self.corrections_used >= MAX_SCHEMA_CORRECTION_TURNS {
            return CorrectionOutcome::Exhausted {
                attempts: self.corrections_used.saturating_add(1),
            };
        }
        self.corrections_used += 1;
        self.turn_mode = TurnMode::SchemaCorrection;
        CorrectionOutcome::Started
    }

    /// Whether semantic continuation already ran in this invocation.
    pub(super) const fn semantic_recovery_used(&self) -> bool {
        self.semantic_recovery_used
    }

    /// Consume the invocation's single context-pressure recovery.
    pub(super) const fn consume_pressure_recovery(&mut self) -> bool {
        self.pressure.consume()
    }
}

/// Outcome of asking to enter schema-correction mode.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub(super) enum CorrectionOutcome {
    /// The transition was taken.
    Started,
    /// The budget is spent; `attempts` is the response number that just failed.
    Exhausted { attempts: u32 },
}

/// The invocation's single context-pressure recovery allowance.
///
/// Shared by every pressure verdict in one `Agent::send` invocation, including
/// an HTTP input overflow and an in-band Responses context failure. The guard
/// is consumed before recovery preparation, so a second pressure verdict ends
/// the invocation instead of compacting again.
#[derive(Debug)]
struct PressureRecoveryGuard {
    spent: bool,
}

impl PressureRecoveryGuard {
    const fn new() -> Self {
        Self { spent: false }
    }

    const fn consume(&mut self) -> bool {
        let available = !self.spent;
        self.spent = true;
        available
    }
}

/// Recovery latches for one provider turn, reset for each turn of an
/// invocation.
///
/// `images_dropped` is one-way within the turn: once the provider rejects the
/// conversation's images and cake retries without them, a second image
/// rejection is terminal.
#[derive(Debug)]
pub(super) struct TurnRecovery {
    images_dropped: bool,
}

impl TurnRecovery {
    pub(super) const fn new() -> Self {
        Self {
            images_dropped: false,
        }
    }

    /// Consume the turn's one image-drop recovery.
    pub(super) const fn consume_image_recovery(&mut self) -> bool {
        let available = !self.images_dropped;
        self.images_dropped = true;
        available
    }
}

/// Run-scoped latch for the provider's native structured-output constraint.
///
/// Starts [`NativeConstraintState::Enabled`] and moves to
/// [`NativeConstraintState::Disabled`] when a provider rejects the constrained
/// request with HTTP 400. It stays disabled for every later send in the run;
/// there is no transition back.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub(super) enum NativeConstraintState {
    Enabled,
    Disabled,
}

impl NativeConstraintState {
    pub(super) const fn is_enabled(self) -> bool {
        matches!(self, Self::Enabled)
    }

    /// Disable the constraint after a provider rejects the constrained
    /// request.
    pub(super) const fn reject(&mut self) {
        *self = Self::Disabled;
    }
}
