//! Owned, revisioned semantic UI snapshots.

use crate::identity::AppInstanceId;
use crate::ui::{UiContributionId, UiProtocolVersion, UiSlot, UiTree};

/// One committed view contribution inside a snapshot.
#[derive(Clone, Debug, PartialEq, Eq)]
pub struct UiViewSnapshot {
    contribution_id: UiContributionId,
    slot: UiSlot,
    title: Option<String>,
    tree: UiTree,
}

impl UiViewSnapshot {
    /// Creates a view snapshot for one committed contribution.
    pub fn new(
        contribution_id: UiContributionId,
        slot: UiSlot,
        title: Option<String>,
        tree: UiTree,
    ) -> Self {
        Self {
            contribution_id,
            slot,
            title,
            tree,
        }
    }

    /// Returns the contribution identity of the view.
    pub fn contribution_id(&self) -> &UiContributionId {
        &self.contribution_id
    }

    /// Returns the authorized slot the view is rendered in.
    pub const fn slot(&self) -> UiSlot {
        self.slot
    }

    /// Returns the optional view title.
    pub fn title(&self) -> Option<&str> {
        self.title.as_deref()
    }

    /// Returns the validated semantic tree.
    pub fn tree(&self) -> &UiTree {
        &self.tree
    }
}

/// An owned, read-only snapshot of the committed views for one app instance.
///
/// A snapshot carries one monotonic revision and the committed view trees
/// only. It never exposes a plugin context, Lua state, Rust capability object,
/// frontend element or window handle. Frontends treat it as read-only data and
/// route user input back as action requests carrying opaque tokens.
#[derive(Clone, Debug, PartialEq, Eq)]
pub struct UiSnapshot {
    protocol_version: UiProtocolVersion,
    instance_id: AppInstanceId,
    revision: u64,
    views: Vec<UiViewSnapshot>,
}

impl UiSnapshot {
    /// Creates a version 1 snapshot for one app instance revision.
    pub fn new(instance_id: AppInstanceId, revision: u64, views: Vec<UiViewSnapshot>) -> Self {
        Self {
            protocol_version: UiProtocolVersion::CURRENT,
            instance_id,
            revision,
            views,
        }
    }

    /// Returns the protocol version carried by the snapshot.
    pub const fn protocol_version(&self) -> UiProtocolVersion {
        self.protocol_version
    }

    /// Returns the app instance that owns the snapshot.
    pub fn instance_id(&self) -> &AppInstanceId {
        &self.instance_id
    }

    /// Returns the monotonic revision assigned by the runtime.
    pub const fn revision(&self) -> u64 {
        self.revision
    }

    /// Returns the committed view snapshots in display order.
    pub fn views(&self) -> &[UiViewSnapshot] {
        &self.views
    }
}
