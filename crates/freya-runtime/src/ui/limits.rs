//! Bounds applied to one semantic UI tree before publication.

use crate::error::{RuntimeError, RuntimeErrorCode};

/// Limits enforced when the runtime validates a semantic UI tree.
///
/// Every dimension that affects tree walk cost, memory use or frontend render
/// work is bounded. [`UiLimits::validate`] rejects a limit set with a zero in
/// any dimension, so a tree is never validated against an unbounded budget.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub struct UiLimits {
    /// Maximum node nesting depth. The root node has depth zero.
    pub max_depth: usize,
    /// Maximum number of nodes in one tree, including the root node.
    pub max_nodes: usize,
    /// Maximum number of children one container node may contain.
    pub max_children: usize,
    /// Maximum UTF-8 byte length of any single string in a tree.
    ///
    /// This applies to node keys, labels, text content, input values,
    /// placeholders, action names, option values and labels, selected values
    /// and image asset handles.
    pub max_text_bytes: usize,
    /// Maximum total UTF-8 bytes of all retained strings in one tree.
    ///
    /// Every node key, label, text, input value, placeholder, action name,
    /// option value and label, selected value and image asset handle counts
    /// once toward this whole-tree budget, so many individually valid strings
    /// cannot make the owned Rust tree expansion unbounded.
    pub max_total_text_bytes: usize,
    /// Maximum number of options one select node may declare.
    pub max_options: usize,
    /// Maximum number of action references one tree may contain.
    pub max_actions: usize,
    /// Maximum number of distinct local UI assets one tree may reference.
    ///
    /// Each `image` node resolves one runtime-issued asset handle; repeated
    /// references to the same asset count once because the snapshot stores one
    /// owned copy of its pixels.
    pub max_assets: usize,
}

impl UiLimits {
    /// Rejects a limit set that could not bound a tree.
    ///
    /// Every dimension must be greater than zero.
    ///
    /// # Errors
    ///
    /// Returns [`RuntimeErrorCode::InvalidArgument`] when any limit is zero.
    pub fn validate(&self) -> Result<(), RuntimeError> {
        if self.max_depth == 0
            || self.max_nodes == 0
            || self.max_children == 0
            || self.max_text_bytes == 0
            || self.max_total_text_bytes == 0
            || self.max_options == 0
            || self.max_actions == 0
            || self.max_assets == 0
        {
            return Err(RuntimeError::new(
                RuntimeErrorCode::InvalidArgument,
                "UI limits must all be greater than zero",
            ));
        }
        Ok(())
    }
}

impl Default for UiLimits {
    fn default() -> Self {
        Self {
            max_depth: 32,
            max_nodes: 4096,
            max_children: 256,
            max_text_bytes: 65_536,
            max_total_text_bytes: 4 * 1024 * 1024,
            max_options: 256,
            max_actions: 256,
            max_assets: 32,
        }
    }
}
