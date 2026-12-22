//! Versioned (`ui/v1`) semantic UI protocol data types consumed by the Rune adapter.
//!
//! This module defines the owned semantic presentation contract:
//! layout, content and interactive [`UiNode`] trees, owned [`UiSnapshot`]
//! revisions, view contributions in authorized [`UiSlot`]s, opaque
//! [`UiActionToken`] references and the [`UiLimits`] that bound a tree. Every
//! value is plain data: no Rune, DOM, GPU, window or Lua state type appears
//! here, and no serialization dependency is required.
//!
//! [`UiTree::from_host_value`] converts and validates a Lua `HostValue` tree
//! against the closed `ui/v1` schema and [`UiLimits`]. Image nodes use opaque
//! runtime-resolved handles: [`UiAssetPixels`] carries validated host-supplied
//! RGBA8 pixels, [`UiAssetId`] and [`UiAsset`] identify and carry owned snapshot
//! asset data, and the crate-private `UiAssetStore` binds live registrations to
//! one app instance, scope, plugin and activation generation. [`UiStateStore`]
//! owns the
//! committed contributions of one app instance, assigns a monotonic revision to
//! every committed change and builds owned snapshots in deterministic
//! contribution id order. [`UiActionBindings`] issues opaque [`UiActionToken`]
//! values for declared view actions and authorizes or revokes them against the
//! owning instance and snapshot revision. [`UiRenderScheduler`] is the runtime-
//! owned render scheduling skeleton over a [`UiStateStore`] and a fakeable
//! [`UiViewProvider`]: it coalesces invalidations with latest-wins generation
//! fencing and wakes snapshot waiters when a committed revision changes.
//! The Rune adapter consumes owned [`UiSnapshot`] values;
//! [`RuntimeHandle`](crate::RuntimeHandle) returns owned snapshots, waits for
//! revision changes without polling and dispatches authorized action requests.
//! The per-instance UI coordinator wires committed Lua views into this
//! scheduler: it authorizes contribution slots and unique ids at activation,
//! renders view callbacks on their realm owner thread, validates returned host
//! values with tokens bound to the exact published revision and schedules
//! coalesced re-renders after invalidations and actions. The Rune desktop
//! adapter consumes these snapshots and dispatches authorized action requests.

mod action;
mod asset;
mod bindings;
mod coordinator;
mod id;
mod limits;
mod node;
mod protocol;
mod schedule;
mod snapshot;
mod store;
mod style;
mod validate;

#[cfg(test)]
mod tests;

pub(crate) use asset::UiAssetStore;
pub(crate) use coordinator::{
    ClaimActivation, LuaPackageRole, UiCoordinator, RUNTIME_UI_ADAPTER,
    UI_CONTRIBUTION_DUPLICATE_CODE, UI_SLOT_UNAUTHORIZED_CODE,
};
pub(crate) use schedule::UiActionIssuer;

pub use action::{UiActionRequest, UiActionToken};
pub use asset::{
    UiAsset, UiAssetId, UiAssetPixels, MAX_UI_ASSETS_PER_INSTANCE, MAX_UI_ASSET_DIMENSION,
    MAX_UI_ASSET_NAME_BYTES, MAX_UI_ASSET_RGBA_BYTES,
};
pub use bindings::{UiActionBinding, UiActionBindings};
pub use id::{UiContributionId, UiKey};
pub use limits::UiLimits;
pub use node::{UiNode, UiOption, UiTree};
pub use protocol::{UiProtocolVersion, UiSlot};
pub use schedule::{
    UiRenderFailure, UiRenderGeneration, UiRenderJob, UiRenderOutcome, UiRenderRequest,
    UiRenderScheduler, UiViewProvider, UiViewRegistration,
};
pub use snapshot::{UiSnapshot, UiViewSnapshot};
pub use store::UiStateStore;
pub use style::{UiAlign, UiImageFit, UiJustify, UiSpacing, UiStyle, UiTone, UiVariant};
