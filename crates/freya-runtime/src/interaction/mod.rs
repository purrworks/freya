//! Versioned (`interaction/v1`) generic interaction request and approval primitive.
//!
//! This module owns the runtime's application-independent approval primitive:
//! a requester registers a pending [`InteractionRequest`] describing bounded
//! text and a bounded [`HostValue`] payload, the runtime binds it to the live
//! app instance, optional run, plugin, activation generation, kernel scope and
//! [`CapabilitySubject`], and exposes read-only [`PendingInteraction`] views to
//! frontends with an opaque, revocable [`InteractionToken`].
//!
//! The contract is one-shot and fail-closed:
//!
//! - [`RuntimeHandle::request_interaction`](crate::RuntimeHandle::request_interaction)
//!   validates the requester [`CallContext`](crate::CallContext) binding and
//!   pending capacity, registers the request and returns an
//!   [`InteractionHandle`] whose wait yields the single
//!   [`InteractionResolution`] or a structured
//!   [`RuntimeErrorCode::InteractionCancelled`](crate::RuntimeErrorCode::InteractionCancelled).
//! - [`RuntimeHandle::pending_interactions`](crate::RuntimeHandle::pending_interactions)
//!   returns owned read-only views carrying the token; views hold no runtime
//!   table, Lua state, Rust capability object or other authority handle.
//! - [`RuntimeHandle::pending_interaction_snapshot`](crate::RuntimeHandle::pending_interaction_snapshot)
//!   and [`RuntimeHandle::wait_pending_interaction_snapshot`](crate::RuntimeHandle::wait_pending_interaction_snapshot)
//!   expose the same pending table as a revisioned owned
//!   [`PendingInteractionSnapshot`], letting a frontend wake without polling
//!   when requests open, resolve, are revoked or the instance stops.
//! - [`RuntimeHandle::resolve_interaction`](crate::RuntimeHandle::resolve_interaction)
//!   validates the token against the expected app instance and the live
//!   instance, scope, plugin generation and run binding before recording the
//!   single [`ApprovalDecision`] and bounded response payload. Replays and
//!   unknown, forged, foreign, stale, revoked or terminal tokens are rejected
//!   with [`RuntimeErrorCode::InteractionRejected`](crate::RuntimeErrorCode::InteractionRejected).
//! - Revocation is idempotent by request, token, run, plugin activation
//!   generation and app instance. Run cancellation or terminal completion, a
//!   dropped run handle, plugin unload or reload, and instance stop, abort or
//!   dropped start revoke pending requests and wake waiters with a structured
//!   cancellation so no stale approval authority or table entry remains.
//!
//! `interaction/v1` is a generic platform primitive, not an agent policy: a
//! Lua plugin decides when and why to request an approval and interprets the
//! returned decision. The Lua `freya.approval` SDK and the Rune trusted-shell
//! dialog consume this primitive; the guarded tool dispatcher approval policy
//! and any model or chat semantics remain later milestones.
//!
//! [`HostValue`]: freya_lua_host::HostValue
//! [`CapabilitySubject`]: crate::CapabilitySubject

mod coordinator;
mod protocol;

#[cfg(test)]
mod tests;

pub use coordinator::InteractionHandle;
pub(crate) use coordinator::{
    interaction_rejected, InteractionCoordinator, DEFAULT_INTERACTION_CAPACITY,
};
pub use protocol::{
    ApprovalDecision, InteractionKind, InteractionPrompt, InteractionProtocolVersion,
    InteractionRequest, InteractionRequestId, InteractionResolution, InteractionResponse,
    InteractionToken, PendingInteraction, PendingInteractionSnapshot,
};
