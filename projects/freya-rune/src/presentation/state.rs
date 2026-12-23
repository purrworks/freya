//! Local presentation state for controlled inputs and interaction guards.
//!
//! [`PresentationState`] is owned by the Rune UI thread and keyed by the
//! contribution-scoped Rune node key (`freya:<escaped contribution>:<node key>`).
//! It never calls or awaits the runtime or Lua: the runtime's committed
//! [`UiSnapshot`] is applied through [`PresentationState::reconcile`] when the
//! bridge cache accepts a newer revision.
//!
//! # Text input reconciliation
//!
//! Each `text_input` node owns one long-lived [`TextEdit`] carrying its draft,
//! caret (`anchor`/`focus`), selection, focus flag and active IME composition.
//! Rendering passes that same editor to Rune's `text_input`, so typing, caret
//! movement, selection and IME preedit never dispatch actions per keystroke and
//! survive snapshot refreshes with the same scoped key.
//!
//! Reconciliation follows these rules:
//!
//! - A snapshot whose semantic `value` equals the last reconciled semantic
//!   value leaves the local draft, caret, selection, focus and composition
//!   untouched, so unrelated snapshot refreshes never reset an editor.
//! - A changed semantic value is applied only when the editor is not composing
//!   and the local draft still matches the previous semantic value (the user
//!   has no unsubmitted edits). The replacement preserves the focus flag and
//!   restores the previous caret and selection offsets clamped to the new text
//!   on character boundaries.
//! - While an IME composition is active the snapshot's semantic value is
//!   deferred: the composition and preedit are never interrupted. Once the
//!   composition ends, a later reconciliation either applies the deferred value
//!   if the text is still untouched or keeps the committed user draft and
//!   adopts the snapshot value as the new baseline.
//! - When the user has a divergent local draft, the draft wins and the new
//!   snapshot value becomes the baseline, so repeated snapshots do not clobber
//!   the draft. If a later snapshot matches the draft (for example after the
//!   action was accepted), the field is clean again.
//! - Removed nodes and disappeared contributions drop their editor state; a
//!   reused key starts a fresh editor from the new snapshot value instead of
//!   resurrecting a stale draft, selection or composition. Clearing the
//!   snapshot or switching app instances clears every editor and pending
//!   interaction guard. When the removed editor was focused, reconciliation
//!   flags the lost focus so the bridge update path can blur the removed
//!   element instead of leaving Rune focus pointing at a vanished editor.
//!
//! # Focus, scroll and transient controls
//!
//! Rune's retained element tree keeps keyboard focus and scroll offsets keyed
//! by the same stable scoped element keys; the presentation mapping never
//! remounts a keyed node merely because the snapshot revision advanced. The
//! focused [`TextEdit`] also carries Rune's synchronized `focused` flag.
//!
//! Checkbox presses record a transient optimistic checked value and every
//! interactive node records a pending action token for the current snapshot
//! revision. A second press for the same node while that token is pending is
//! ignored instead of double-dispatching; a newer snapshot revision replaces
//! the active tokens and clears pending guards, an action settlement (including
//! a clean unchanged-revision completion) releases its matching guard, and a
//! bridge diagnostic (such as a rejected or failed action) or a sink that
//! rejects a bounded submission releases them so the user may retry. The
//! optimistic checkbox value is discarded as soon as the snapshot or a
//! diagnostic supersedes it, keeping rendered control state reconciled with
//! the committed snapshot.
//!
//! # Select popups, submitted drafts and image handles
//!
//! Each controlled `select` keeps only its local popup open flag and
//! highlighted option index in [`PresentationState`]. Reconciliation prunes
//! removed selects and clamps a highlight past the current option list; the
//! visible selected option always comes from the committed snapshot. Buttons
//! or inputs with a declared draft record their submitted draft keyed by the
//! settling action token: an accepted snapshot whose semantic value no longer
//! matches the draft clears an unchanged local editor, while a rejection or a
//! newer local draft is preserved. Each live [`UiAssetId`] caches one Rune
//! `Pixels` handle built from the asset's shared RGBA buffer; reconciliation
//! drops handles for removed or revoked assets and `clear` drops every cached
//! handle on stop or instance switch.

use std::cell::RefCell;
use std::collections::{BTreeMap, BTreeSet, HashMap};
use std::sync::Arc;

use freya_runtime::{AppInstanceId, UiActionToken, UiAsset, UiAssetId, UiNode, UiSnapshot};
use rune::{Pixels, TextEdit};

use super::{escape_scope, scoped_key};

/// Rune app state that owns local presentation state for controlled inputs.
///
/// The state implements this trait so
/// [`map_snapshot_with_state`](super::map_snapshot_with_state) and
/// [`map_view_with_state`](super::map_view_with_state) can read controlled
/// editors while rendering and attach state-backed edit, submit and press
/// handlers. The trait has no runtime or Lua access: implementations mutate
/// only local presentation state on the Rune UI thread.
pub trait PresentationStateHost: 'static {
    /// Returns the local presentation state for rendering controlled inputs.
    fn presentation_state(&self) -> &PresentationState;

    /// Returns mutable local presentation state for Rune edit and action
    /// handlers running on the Rune UI thread.
    fn presentation_state_mut(&mut self) -> &mut PresentationState;
}

/// Local presentation state of one controlled text input.
///
/// The editor carries the local draft (`text`), caret and selection
/// (`anchor`/`focus`), focus flag and IME composition. `semantic_value` is the
/// last snapshot `value` reconciled into this editor.
#[derive(Debug)]
pub struct TextInputState {
    edit: TextEdit,
    semantic_value: Option<String>,
}

impl TextInputState {
    /// Returns the long-lived editor passed to Rune's `text_input`.
    pub fn edit(&self) -> &TextEdit {
        &self.edit
    }

    /// Returns the current local draft text.
    pub fn text(&self) -> &str {
        &self.edit.text
    }

    /// Returns the last snapshot semantic value reconciled into this input.
    pub fn semantic_value(&self) -> Option<&str> {
        self.semantic_value.as_deref()
    }

    /// Returns the local draft selection as `(anchor, focus)` byte offsets.
    pub const fn selection(&self) -> (usize, usize) {
        (self.edit.anchor, self.edit.focus)
    }

    /// Returns whether Rune last synchronized this input as focused.
    pub const fn is_focused(&self) -> bool {
        self.edit.focused
    }

    /// Returns whether an IME composition is currently active.
    pub fn is_composing(&self) -> bool {
        self.edit.is_composing()
    }

    /// Returns the active IME preedit text and optional byte cursor range.
    pub fn preedit(&self) -> Option<(&str, Option<(usize, usize)>)> {
        self.edit.preedit()
    }

    fn from_snapshot(value: &Option<String>) -> Self {
        let text = value.clone().unwrap_or_default();
        Self {
            edit: TextEdit::new(text),
            semantic_value: value.clone(),
        }
    }

    fn replace_local_text(&mut self, text: &str) {
        if self.edit.text == text {
            return;
        }
        self.edit.replace_text(text);
        let end = self.edit.text.len();
        self.edit.set_selection(end, end);
    }

    fn reconcile_value(&mut self, incoming: &Option<String>) {
        if self.semantic_value == *incoming {
            return;
        }
        // An active composition owns the draft until the input method ends it;
        // deferring the semantic value keeps the preedit and caret intact.
        if self.edit.is_composing() {
            return;
        }
        let previous_text = self.semantic_value.as_deref().unwrap_or("");
        let next_text = incoming.as_deref().unwrap_or("");
        if self.edit.text == previous_text && self.edit.text != next_text {
            let anchor = self.edit.anchor;
            let focus = self.edit.focus;
            self.edit.replace_text(next_text);
            let anchor = clamp_char_boundary(&self.edit.text, anchor);
            let focus = clamp_char_boundary(&self.edit.text, focus);
            self.edit.set_selection(anchor, focus);
        }
        // A divergent local draft wins; adopting `incoming` as the new
        // baseline stops repeated refreshes from clobbering the draft while
        // letting a later matching snapshot mark the field clean again.
        self.semantic_value = incoming.clone();
    }
}

#[derive(Debug)]
struct PendingAction {
    token: UiActionToken,
    checkbox_checked: Option<bool>,
}

#[derive(Clone, Copy, Debug, Default, PartialEq, Eq)]
struct SelectState {
    open: bool,
    highlighted: usize,
}

#[derive(Debug)]
struct SubmittedDraft {
    input_key: String,
    draft: String,
}

struct CachedImage {
    width: u32,
    height: u32,
    rgba: Arc<[u8]>,
    pixels: Pixels,
}

impl std::fmt::Debug for CachedImage {
    fn fmt(&self, formatter: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        formatter
            .debug_struct("CachedImage")
            .field("width", &self.width)
            .field("height", &self.height)
            .field("byte_len", &self.rgba.len())
            .field("pixels", &self.pixels)
            .finish()
    }
}

/// Local presentation state for controlled inputs, focus and transient controls.
///
/// The value is keyed by contribution-scoped Rune node keys and lives on the
/// Rune UI thread as part of [`BridgePresentation`](crate::BridgePresentation)
/// or another app-state composition root. It holds no runtime lock, plugin
/// context, Lua state, capability object or frontend window handle.
#[derive(Debug, Default)]
pub struct PresentationState {
    instance_id: Option<AppInstanceId>,
    revision: Option<u64>,
    text_inputs: BTreeMap<String, TextInputState>,
    selects: BTreeMap<String, SelectState>,
    active_actions: BTreeMap<String, UiActionToken>,
    pending_actions: BTreeMap<String, PendingAction>,
    submitted_drafts: HashMap<UiActionToken, SubmittedDraft>,
    images: RefCell<BTreeMap<UiAssetId, CachedImage>>,
    focus_lost: bool,
}

impl PresentationState {
    /// Creates an empty presentation state, typically reconciled with the first
    /// committed snapshot before rendering.
    pub fn new() -> Self {
        Self::default()
    }

    /// Returns the app instance whose snapshot last populated this state.
    pub fn instance_id(&self) -> Option<&AppInstanceId> {
        self.instance_id.as_ref()
    }

    /// Returns the snapshot revision last reconciled into this state.
    pub const fn revision(&self) -> Option<u64> {
        self.revision
    }

    /// Returns the local state of one controlled text input by its
    /// contribution-scoped node key.
    pub fn text_input(&self, scoped_key: &str) -> Option<&TextInputState> {
        self.text_inputs.get(scoped_key)
    }

    /// Returns the long-lived editor of one controlled text input by its
    /// contribution-scoped node key.
    pub fn text_edit(&self, scoped_key: &str) -> Option<&TextEdit> {
        self.text_inputs.get(scoped_key).map(|input| input.edit())
    }

    /// Returns the mutable editor of one controlled text input by its
    /// contribution-scoped node key.
    ///
    /// Rune's `on_edit` lens calls this from UI-thread input handling; other
    /// callers should treat the returned editor as read-only and reconcile
    /// semantic values through [`PresentationState::reconcile`].
    pub fn text_edit_mut(&mut self, scoped_key: &str) -> Option<&mut TextEdit> {
        self.text_inputs
            .get_mut(scoped_key)
            .map(|input| &mut input.edit)
    }

    /// Returns the action token awaiting completion for one interactive node,
    /// when a press from the current snapshot revision has been accepted.
    pub fn pending_action(&self, scoped_key: &str) -> Option<UiActionToken> {
        self.pending_actions
            .get(scoped_key)
            .map(|pending| pending.token)
    }

    /// Releases every pending interaction guard so a failed or rejected action
    /// can be retried without waiting for a newer snapshot revision.
    pub fn clear_pending_actions(&mut self) {
        self.pending_actions.clear();
    }

    /// Returns whether the select field at `scoped_key` has its local popup
    /// open.
    pub fn select_open(&self, scoped_key: &str) -> bool {
        self.selects
            .get(scoped_key)
            .is_some_and(|select| select.open)
    }

    /// Returns the highlighted option index of the select field at
    /// `scoped_key`.
    pub fn select_highlighted(&self, scoped_key: &str) -> Option<usize> {
        self.selects
            .get(scoped_key)
            .map(|select| select.highlighted)
    }

    /// Clears every editor, select popup, active action token, pending guard
    /// and cached image handle.
    ///
    /// Called when the bridge stops, clears the snapshot or switches app
    /// instances so no stale draft, focus, popup, image or action authority
    /// remains.
    pub fn clear(&mut self) {
        self.instance_id = None;
        self.revision = None;
        self.text_inputs.clear();
        self.selects.clear();
        self.active_actions.clear();
        self.pending_actions.clear();
        self.submitted_drafts.clear();
        self.images.borrow_mut().clear();
    }

    /// Returns a Rune pixel handle for `asset`, reusing one cached handle for
    /// the same live asset identity and pixel buffer.
    ///
    /// The pixel bytes are shared through [`UiAsset::shared_rgba`] and
    /// [`Pixels::from_shared`], so repeated snapshot mapping never copies the
    /// RGBA buffer or allocates a new pixel identity while the asset remains
    /// live. Reconciliation drops cached handles for assets that disappear from
    /// the snapshot, and [`PresentationState::clear`] drops every cached handle.
    pub(super) fn cached_pixels(&self, asset: &UiAsset) -> Pixels {
        let shared = asset.shared_rgba();
        let mut images = self.images.borrow_mut();
        if let Some(cached) = images.get(&asset.id()) {
            if cached.width == asset.width()
                && cached.height == asset.height()
                && Arc::ptr_eq(&cached.rgba, &shared)
            {
                return cached.pixels.clone();
            }
        }
        let pixels = Pixels::from_shared(asset.width(), asset.height(), Arc::clone(&shared));
        let _previous = images.insert(
            asset.id(),
            CachedImage {
                width: asset.width(),
                height: asset.height(),
                rgba: shared,
                pixels: pixels.clone(),
            },
        );
        pixels
    }

    #[cfg(test)]
    pub(super) fn cached_image_ids(&self) -> Vec<UiAssetId> {
        self.images.borrow().keys().copied().collect()
    }

    #[cfg(test)]
    pub(super) fn cached_pixels_debug(&self, asset: &UiAsset) -> String {
        format!("{:?}", self.cached_pixels(asset))
    }

    /// Reconciles local presentation state with a committed snapshot.
    ///
    /// Passing `None` clears all state. A different app instance also clears
    /// all state before populating the new instance's text inputs and active
    /// action tokens. A newer revision of the same instance drops pending
    /// guards and replaces active tokens while preserving editors whose
    /// semantic value did not change; removed nodes drop their state.
    pub fn reconcile(&mut self, snapshot: Option<&UiSnapshot>) {
        let Some(snapshot) = snapshot else {
            self.release_removed_focus();
            self.clear();
            return;
        };
        if self.instance_id.as_ref() != Some(snapshot.instance_id()) {
            self.release_removed_focus();
            self.clear();
            self.instance_id = Some(snapshot.instance_id().clone());
        }
        if self.revision != Some(snapshot.revision()) {
            self.pending_actions.clear();
            self.revision = Some(snapshot.revision());
        }

        let mut entries = Vec::new();
        for view in snapshot.views() {
            let scope = escape_scope(view.contribution_id());
            collect_actions(view.tree().root(), &scope, &mut entries);
        }

        let mut active = BTreeMap::new();
        let mut text_keys = BTreeSet::new();
        let mut next_selects = BTreeMap::new();
        for entry in entries {
            match entry {
                SnapshotAction::TextInput { key, action, value } => {
                    active.insert(key.clone(), action);
                    text_keys.insert(key.clone());
                    match self.text_inputs.get_mut(&key) {
                        Some(input) => input.reconcile_value(value),
                        None => {
                            let _previous = self
                                .text_inputs
                                .insert(key, TextInputState::from_snapshot(value));
                        }
                    }
                }
                SnapshotAction::Select {
                    key,
                    action,
                    selected_index,
                    option_count,
                } => {
                    active.insert(key.clone(), action);
                    let mut select = self.selects.remove(&key).unwrap_or_default();
                    if option_count == 0 {
                        select.open = false;
                        select.highlighted = 0;
                    } else if select.highlighted >= option_count {
                        select.highlighted = selected_index.unwrap_or(0).min(option_count - 1);
                    }
                    let _previous = next_selects.insert(key, select);
                }
                SnapshotAction::Control { key, action } => {
                    active.insert(key, action);
                }
            }
        }
        self.selects = next_selects;
        self.submitted_drafts
            .retain(|_, submitted| text_keys.contains(&submitted.input_key));
        let mut asset_ids = BTreeSet::new();
        for view in snapshot.views() {
            asset_ids.extend(view.tree().assets().keys().copied());
        }
        self.images
            .borrow_mut()
            .retain(|asset_id, _| asset_ids.contains(asset_id));

        let removed_focused = self
            .text_inputs
            .iter()
            .any(|(key, input)| !text_keys.contains(key) && input.is_focused());
        self.text_inputs.retain(|key, _| text_keys.contains(key));
        self.pending_actions
            .retain(|key, pending| active.get(key) == Some(&pending.token));
        self.active_actions = active;
        if removed_focused {
            self.focus_lost = true;
        }
    }

    /// Returns whether the last reconciliation removed a focused editor and
    /// resets the flag.
    pub(crate) fn take_focus_lost(&mut self) -> bool {
        let lost = self.focus_lost;
        self.focus_lost = false;
        lost
    }

    fn release_removed_focus(&mut self) {
        if self.text_inputs.values().any(TextInputState::is_focused) {
            self.focus_lost = true;
        }
    }

    pub(super) fn release_action(&mut self, scoped_key: &str, token: UiActionToken) {
        if self
            .pending_actions
            .get(scoped_key)
            .is_some_and(|pending| pending.token == token)
        {
            let _removed = self.pending_actions.remove(scoped_key);
        }
    }

    pub(super) fn claim_action(&mut self, scoped_key: &str, token: UiActionToken) -> bool {
        if self.active_actions.get(scoped_key).copied() != Some(token) {
            return false;
        }
        if self.pending_actions.contains_key(scoped_key) {
            return false;
        }
        let _previous = self.pending_actions.insert(
            scoped_key.to_owned(),
            PendingAction {
                token,
                checkbox_checked: None,
            },
        );
        true
    }

    pub(super) fn claim_checkbox_toggle(
        &mut self,
        scoped_key: &str,
        token: UiActionToken,
        checked: bool,
    ) -> bool {
        if self.active_actions.get(scoped_key).copied() != Some(token) {
            return false;
        }
        if self.pending_actions.contains_key(scoped_key) {
            return false;
        }
        let _previous = self.pending_actions.insert(
            scoped_key.to_owned(),
            PendingAction {
                token,
                checkbox_checked: Some(checked),
            },
        );
        true
    }

    pub(super) fn checkbox_checked(&self, scoped_key: &str, snapshot_checked: bool) -> bool {
        match self.pending_actions.get(scoped_key) {
            Some(pending) => pending.checkbox_checked.unwrap_or(snapshot_checked),
            None => snapshot_checked,
        }
    }

    pub(super) fn begin_select(
        &mut self,
        scoped_key: &str,
        token: UiActionToken,
        selected_index: usize,
    ) -> bool {
        if self.active_actions.get(scoped_key).copied() != Some(token) {
            return false;
        }
        let select = self.selects.entry(scoped_key.to_owned()).or_default();
        select.open = true;
        select.highlighted = selected_index;
        true
    }

    pub(super) fn close_select(&mut self, scoped_key: &str) {
        if let Some(select) = self.selects.get_mut(scoped_key) {
            select.open = false;
        }
    }

    pub(super) fn highlight_select(&mut self, scoped_key: &str, index: usize) {
        if let Some(select) = self.selects.get_mut(scoped_key) {
            select.highlighted = index;
        }
    }

    pub(super) fn select_state(&self, scoped_key: &str) -> Option<(bool, usize)> {
        self.selects
            .get(scoped_key)
            .map(|select| (select.open, select.highlighted))
    }

    pub(super) fn mark_submitted_draft(
        &mut self,
        token: UiActionToken,
        input_key: String,
        draft: String,
    ) {
        let _previous = self
            .submitted_drafts
            .insert(token, SubmittedDraft { input_key, draft });
    }

    /// Releases the pending guard whose action token was settled by the bridge
    /// on any path (success, rejection, cancellation or render failure).
    pub(crate) fn settle_action(&mut self, token: UiActionToken) -> bool {
        let before = self.pending_actions.len();
        self.pending_actions
            .retain(|_, pending| pending.token != token);
        self.pending_actions.len() != before
    }

    #[cfg(test)]
    pub(crate) fn claim_action_for_test(&mut self, scoped_key: &str, token: UiActionToken) -> bool {
        self.claim_action(scoped_key, token)
    }

    pub(crate) fn discard_submitted_draft(&mut self, token: UiActionToken) {
        let _removed = self.submitted_drafts.remove(&token);
    }

    pub(crate) fn settle_submitted_draft(&mut self, token: UiActionToken) {
        let Some(submitted) = self.submitted_drafts.remove(&token) else {
            return;
        };
        let Some(input) = self.text_inputs.get_mut(&submitted.input_key) else {
            return;
        };
        if input.edit.text != submitted.draft {
            return;
        }
        let semantic = input.semantic_value.clone().unwrap_or_default();
        if semantic != submitted.draft {
            input.replace_local_text(&semantic);
        }
    }
}

enum SnapshotAction<'a> {
    TextInput {
        key: String,
        action: UiActionToken,
        value: &'a Option<String>,
    },
    Select {
        key: String,
        action: UiActionToken,
        selected_index: Option<usize>,
        option_count: usize,
    },
    Control {
        key: String,
        action: UiActionToken,
    },
}

fn collect_actions<'a>(node: &'a UiNode, scope: &str, out: &mut Vec<SnapshotAction<'a>>) {
    match node {
        UiNode::Column { children, .. }
        | UiNode::Row { children, .. }
        | UiNode::Panel { children, .. }
        | UiNode::Scroll { children, .. } => {
            for child in children {
                collect_actions(child, scope, out);
            }
        }
        UiNode::Select {
            key,
            options,
            selected,
            action,
            ..
        } => {
            let selected_index = selected
                .as_deref()
                .and_then(|selected| options.iter().position(|option| option.value == selected));
            out.push(SnapshotAction::Select {
                key: scoped_key(scope, key),
                action: *action,
                selected_index,
                option_count: options.len(),
            });
        }
        UiNode::Button { key, action, .. } | UiNode::Checkbox { key, action, .. } => {
            out.push(SnapshotAction::Control {
                key: scoped_key(scope, key),
                action: *action,
            });
        }
        UiNode::TextInput {
            key, value, action, ..
        } => out.push(SnapshotAction::TextInput {
            key: scoped_key(scope, key),
            action: *action,
            value,
        }),
        UiNode::Spacer { .. }
        | UiNode::Divider { .. }
        | UiNode::Text { .. }
        | UiNode::Image { .. } => {}
    }
}

fn clamp_char_boundary(text: &str, offset: usize) -> usize {
    let mut offset = offset.min(text.len());
    while !text.is_char_boundary(offset) {
        offset -= 1;
    }
    offset
}
