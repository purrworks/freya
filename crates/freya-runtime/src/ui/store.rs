//! Per-instance committed UI state and snapshot revisions.
//!
//! The runtime owns one [`UiStateStore`] for each live app instance. The store
//! keeps the committed [`UiViewSnapshot`] of every contributed view keyed by
//! [`UiContributionId`] and assigns one increasing revision to every committed
//! change. [`UiStateStore::snapshot`] returns an owned [`UiSnapshot`] that
//! borrows neither the store nor a lock, so a later commit leaves an already
//! delivered snapshot unchanged.
//!
//! A publication accepts only an already validated [`UiTree`](crate::ui::UiTree). Validation
//! happens before publication through
//! [`UiTree::from_host_value`](crate::ui::UiTree::from_host_value), so a
//! rejected tree never partly replaces the last committed state. Every value
//! here is plain data: no Rune, DOM, GPU, window or Lua state type
//! appears in the store, and frontends only consume owned [`UiSnapshot`]
//! values rather than a store. The store type is public so later runtime
//! snapshot and scheduling services can share its commit and revision rules;
//! `RuntimeHandle` never exposes a store.
//!
//! Every revision-changing mutation (`publish`, removing a present contribution
//! and clearing a non-empty store) also advances the revision monotonically.
//! Dirty marks, removing an absent contribution and clearing an empty store do
//! not change the revision. The owning [`UiRenderScheduler`](crate::UiRenderScheduler)
//! and its coordinator publish revision notifications to waiters; a live
//! instance's [`RuntimeHandle`](crate::RuntimeHandle) waiters park without
//! polling and wake on the next committed revision or instance stop.

use std::collections::{BTreeMap, BTreeSet};

use tokio::sync::watch;

use crate::identity::AppInstanceId;
use crate::ui::{UiContributionId, UiSnapshot, UiViewSnapshot};

/// The committed UI contributions of one app instance.
///
/// The store starts empty at revision zero. Publishing or replacing a
/// contribution, removing a present contribution and clearing a non-empty
/// store each commit one change and advance the revision by one. Snapshots
/// order views by ascending [`UiContributionId`], so the same committed
/// contributions always produce the same view order regardless of the order
/// they were published.
///
/// Dirty marks are scheduling state for a later render pass. They are not part
/// of a snapshot and never advance the revision.
///
/// The runtime owns one store per live app instance and never exposes it
/// through `RuntimeHandle`; frontends receive owned [`UiSnapshot`] values only.
#[derive(Debug)]
pub struct UiStateStore {
    instance_id: AppInstanceId,
    revision: u64,
    views: BTreeMap<UiContributionId, UiViewSnapshot>,
    dirty: BTreeSet<UiContributionId>,
    revision_changed: watch::Sender<u64>,
}

impl Clone for UiStateStore {
    fn clone(&self) -> Self {
        let (revision_changed, _receiver) = watch::channel(self.revision);
        Self {
            instance_id: self.instance_id.clone(),
            revision: self.revision,
            views: self.views.clone(),
            dirty: self.dirty.clone(),
            revision_changed,
        }
    }
}

impl PartialEq for UiStateStore {
    fn eq(&self, other: &Self) -> bool {
        self.instance_id == other.instance_id
            && self.revision == other.revision
            && self.views == other.views
            && self.dirty == other.dirty
    }
}

impl Eq for UiStateStore {}

impl UiStateStore {
    /// Creates an empty store for one app instance at revision zero.
    pub fn new(instance_id: AppInstanceId) -> Self {
        let (revision_changed, _receiver) = watch::channel(0);
        Self {
            instance_id,
            revision: 0,
            views: BTreeMap::new(),
            dirty: BTreeSet::new(),
            revision_changed,
        }
    }

    /// Returns the app instance that owns the store.
    pub fn instance_id(&self) -> &AppInstanceId {
        &self.instance_id
    }

    /// Returns the current snapshot revision.
    ///
    /// The revision starts at zero for an empty store and advances by one on
    /// each committed change. It never decreases, including when the store is
    /// cleared on instance stop.
    pub const fn revision(&self) -> u64 {
        self.revision
    }

    /// Publishes or replaces one committed view contribution.
    ///
    /// The tree must already have been validated through
    /// [`UiTree::from_host_value`](crate::ui::UiTree::from_host_value). The
    /// contribution is keyed by its [`UiContributionId`]; a contribution with
    /// an existing id has its slot, title and tree replaced. Every publication
    /// is a committed change: it clears any dirty mark for the contribution,
    /// advances the revision by one, wakes revision waiters and returns the
    /// new revision.
    pub fn publish(&mut self, view: UiViewSnapshot) -> u64 {
        let contribution_id = view.contribution_id().clone();
        let _previous = self.views.insert(contribution_id.clone(), view);
        let _removed = self.dirty.remove(&contribution_id);
        self.advance_revision()
    }

    /// Publishes or replaces one contribution and refreshes peer views in one
    /// commit.
    ///
    /// The store advances its revision once for the whole update. `refreshed`
    /// carries already built snapshots for unchanged views whose action tokens
    /// were reissued for the new revision. Only the published contribution's
    /// dirty mark is cleared; dirty marks belonging to peer views stay as
    /// scheduling state.
    pub(crate) fn publish_with_refresh(
        &mut self,
        view: UiViewSnapshot,
        refreshed: Vec<UiViewSnapshot>,
    ) -> u64 {
        let contribution_id = view.contribution_id().clone();
        let _previous = self.views.insert(contribution_id.clone(), view);
        let _removed = self.dirty.remove(&contribution_id);
        for peer in refreshed {
            let _previous = self.views.insert(peer.contribution_id().clone(), peer);
        }
        self.advance_revision()
    }

    /// Returns whether a committed view exists for `contribution_id`.
    pub(crate) fn contains_view(&self, contribution_id: &UiContributionId) -> bool {
        self.views.contains_key(contribution_id)
    }

    /// Removes one committed contribution and refreshes peer views in one
    /// commit.
    ///
    /// Returns `None` without changing the revision when the contribution was
    /// not committed. A present contribution is removed together with its
    /// dirty mark, `refreshed` peer snapshots replace their committed views and
    /// the revision advances by one.
    pub(crate) fn remove_with_refresh(
        &mut self,
        contribution_id: &UiContributionId,
        refreshed: Vec<UiViewSnapshot>,
    ) -> Option<u64> {
        let _dirty = self.dirty.remove(contribution_id);
        let _removed = self.views.remove(contribution_id)?;
        for peer in refreshed {
            let _previous = self.views.insert(peer.contribution_id().clone(), peer);
        }
        Some(self.advance_revision())
    }

    /// Removes one committed view contribution.
    ///
    /// A present contribution is removed together with its dirty mark, the
    /// revision advances by one, revision waiters are woken and the new
    /// revision is returned. Removing an absent contribution only clears any
    /// pending dirty mark for that id, does not notify waiters and returns
    /// `None` without advancing the revision.
    pub fn remove(&mut self, contribution_id: &UiContributionId) -> Option<u64> {
        let _dirty = self.dirty.remove(contribution_id);
        let _removed = self.views.remove(contribution_id)?;
        Some(self.advance_revision())
    }

    /// Removes every committed contribution and clears all dirty marks.
    ///
    /// Clearing a non-empty store is one committed change: it advances the
    /// revision by one, wakes revision waiters and returns the new revision.
    /// Clearing an empty store, or a store that only has dirty marks, leaves
    /// the revision unchanged, wakes no waiter and returns `None`. The store
    /// keeps its instance id and never lowers the revision, so stopping an
    /// instance cannot make an earlier snapshot look current.
    pub fn clear(&mut self) -> Option<u64> {
        self.dirty.clear();
        if self.views.is_empty() {
            return None;
        }
        self.views.clear();
        Some(self.advance_revision())
    }

    /// Marks a contribution as needing a refreshed tree.
    ///
    /// The mark is scheduling state for a later render pass: it does not
    /// change committed views or the snapshot revision. A contribution may be
    /// marked before its first tree is published; publishing or removing that
    /// contribution clears the mark.
    pub fn mark_dirty(&mut self, contribution_id: &UiContributionId) {
        let _inserted = self.dirty.insert(contribution_id.clone());
    }

    /// Returns whether a contribution is marked dirty.
    pub fn is_dirty(&self, contribution_id: &UiContributionId) -> bool {
        self.dirty.contains(contribution_id)
    }

    /// Returns the dirty contribution ids in ascending contribution id order.
    pub fn dirty_views(&self) -> impl Iterator<Item = &UiContributionId> + '_ {
        self.dirty.iter()
    }

    /// Builds an owned snapshot of the current committed views.
    ///
    /// The snapshot carries the store's instance id, current revision and
    /// committed views sorted by ascending [`UiContributionId`]. It owns all
    /// its data, holds no lock or reference to the store and is unchanged by
    /// later publications, removals or clears. Dirty marks and uncommitted
    /// work are not included.
    pub fn snapshot(&self) -> UiSnapshot {
        let views = self.views.values().cloned().collect();
        UiSnapshot::new(self.instance_id.clone(), self.revision, views)
    }

    /// Subscribes to snapshot revision changes in store unit tests.
    #[cfg(test)]
    pub(crate) fn subscribe_revision(&self) -> watch::Receiver<u64> {
        self.revision_changed.subscribe()
    }

    fn advance_revision(&mut self) -> u64 {
        self.revision += 1;
        let revision = self.revision;
        let _modified = self.revision_changed.send_if_modified(|latest| {
            if revision > *latest {
                *latest = revision;
                true
            } else {
                false
            }
        });
        revision
    }
}

#[cfg(test)]
mod tests {
    use freya_kernel::KernelName;

    use super::*;
    use crate::error::RuntimeErrorCode;
    use crate::ui::{
        UiActionToken, UiKey, UiLimits, UiNode, UiProtocolVersion, UiSlot, UiStyle, UiTree,
        UiViewSnapshot,
    };
    use crate::HostValue;

    fn test_instance(sequence: u64) -> AppInstanceId {
        AppInstanceId::from_name(KernelName::from_string(format!(
            "freya.instance.{sequence}"
        )))
    }

    fn text_tree(text: &str) -> UiTree {
        UiTree::new(UiNode::Text {
            key: UiKey::new("root"),
            text: text.to_owned(),
            style: UiStyle::default(),
        })
    }

    fn text_of(tree: &UiTree) -> &str {
        match tree.root() {
            UiNode::Text { text, .. } => text,
            _ => panic!("the test tree root must be a text node"),
        }
    }

    fn view(id: &str, slot: UiSlot, title: Option<&str>, text: &str) -> UiViewSnapshot {
        UiViewSnapshot::new(
            UiContributionId::from(id),
            slot,
            title.map(str::to_owned),
            text_tree(text),
        )
    }

    #[test]
    fn an_initial_store_snapshots_an_empty_revision_zero_instance() {
        let instance = test_instance(1);
        let store = UiStateStore::new(instance.clone());

        assert_eq!(store.instance_id(), &instance);
        assert_eq!(store.revision(), 0);
        assert!(store.dirty_views().next().is_none());

        let snapshot = store.snapshot();
        assert_eq!(snapshot.protocol_version(), UiProtocolVersion::V1);
        assert_eq!(snapshot.instance_id(), &instance);
        assert_eq!(snapshot.revision(), 0);
        assert!(snapshot.views().is_empty());
    }

    #[test]
    fn publishing_a_contribution_advances_revision_and_appears_in_the_snapshot() {
        let instance = test_instance(1);
        let mut store = UiStateStore::new(instance.clone());

        let revision = store.publish(view("chat.main", UiSlot::Main, Some("Chat"), "hello"));
        assert_eq!(revision, 1);
        assert_eq!(store.revision(), 1);

        let snapshot = store.snapshot();
        assert_eq!(snapshot.revision(), 1);
        assert_eq!(snapshot.instance_id(), &instance);
        assert_eq!(snapshot.views().len(), 1);
        let committed = &snapshot.views()[0];
        assert_eq!(
            committed.contribution_id(),
            &UiContributionId::new("chat.main")
        );
        assert_eq!(committed.slot(), UiSlot::Main);
        assert_eq!(committed.title(), Some("Chat"));
        assert_eq!(text_of(committed.tree()), "hello");
    }

    #[test]
    fn replacing_a_contribution_updates_its_slot_title_and_tree_and_advances_revision() {
        let mut store = UiStateStore::new(test_instance(1));
        let _first = store.publish(view("chat.main", UiSlot::Main, Some("Chat"), "first"));

        let revision = store.publish(view("chat.main", UiSlot::Panel, Some("Updated"), "second"));
        assert_eq!(revision, 2);
        assert_eq!(store.revision(), 2);

        let snapshot = store.snapshot();
        assert_eq!(snapshot.revision(), 2);
        assert_eq!(snapshot.views().len(), 1);
        let committed = &snapshot.views()[0];
        assert_eq!(
            committed.contribution_id(),
            &UiContributionId::new("chat.main")
        );
        assert_eq!(committed.slot(), UiSlot::Panel);
        assert_eq!(committed.title(), Some("Updated"));
        assert_eq!(text_of(committed.tree()), "second");
    }

    #[test]
    fn publishing_the_same_contribution_again_still_commits_a_new_revision() {
        let mut store = UiStateStore::new(test_instance(1));
        let repeated = view("chat.main", UiSlot::Main, None, "same");
        let first = store.publish(repeated.clone());
        let second = store.publish(repeated);

        assert_eq!(first, 1);
        assert_eq!(second, 2);
        assert_eq!(store.snapshot().revision(), 2);
    }

    #[test]
    fn removing_a_contribution_advances_revision_and_removes_it_from_the_snapshot() {
        let mut store = UiStateStore::new(test_instance(1));
        let _chat = store.publish(view("chat.main", UiSlot::Main, Some("Chat"), "chat"));
        let _status = store.publish(view("chat.status", UiSlot::Status, None, "ready"));
        assert_eq!(store.revision(), 2);

        let removed = store.remove(&UiContributionId::new("chat.main"));
        assert_eq!(removed, Some(3));
        let snapshot = store.snapshot();
        assert_eq!(snapshot.revision(), 3);
        assert_eq!(snapshot.views().len(), 1);
        assert_eq!(
            snapshot.views()[0].contribution_id(),
            &UiContributionId::new("chat.status")
        );

        assert_eq!(store.remove(&UiContributionId::new("chat.main")), None);
        assert_eq!(
            store.revision(),
            3,
            "removing an absent view is not a commit"
        );
        assert_eq!(store.snapshot().views().len(), 1);
    }

    #[test]
    fn clearing_removes_every_contribution_in_one_monotonic_commit() {
        let instance = test_instance(1);
        let mut store = UiStateStore::new(instance.clone());
        let _chat = store.publish(view("chat.main", UiSlot::Main, Some("Chat"), "chat"));
        let _sidebar = store.publish(view("chat.sidebar", UiSlot::Sidebar, None, "side"));
        let _status = store.publish(view("chat.status", UiSlot::Status, None, "ready"));
        store.mark_dirty(&UiContributionId::new("chat.main"));
        assert_eq!(store.revision(), 3);

        let revision = store.clear();
        assert_eq!(revision, Some(4));
        assert_eq!(store.revision(), 4);
        assert_eq!(store.instance_id(), &instance);
        assert!(store.dirty_views().next().is_none());

        let snapshot = store.snapshot();
        assert_eq!(snapshot.revision(), 4);
        assert_eq!(snapshot.instance_id(), &instance);
        assert!(snapshot.views().is_empty());

        assert_eq!(store.clear(), None);
        assert_eq!(
            store.revision(),
            4,
            "clearing an empty store is not a commit"
        );
    }

    #[test]
    fn clearing_an_empty_store_drops_pending_dirty_marks_without_advancing_revision() {
        let mut store = UiStateStore::new(test_instance(1));
        let id = UiContributionId::new("chat.main");
        store.mark_dirty(&id);

        assert_eq!(store.clear(), None);
        assert_eq!(store.revision(), 0);
        assert!(!store.is_dirty(&id));
        assert!(store.snapshot().views().is_empty());
    }

    #[test]
    fn a_snapshot_is_owned_and_unchanged_by_later_store_mutations() {
        let mut store = UiStateStore::new(test_instance(1));
        let _first = store.publish(view("chat.main", UiSlot::Main, None, "first"));
        let snapshot = store.snapshot();

        let _replaced = store.publish(view("chat.main", UiSlot::Main, Some("New"), "second"));
        let _added = store.publish(view("chat.status", UiSlot::Status, None, "ready"));
        let _removed = store.remove(&UiContributionId::new("chat.main"));

        assert_eq!(snapshot.revision(), 1);
        assert_eq!(snapshot.views().len(), 1);
        assert_eq!(snapshot.views()[0].title(), None);
        assert_eq!(text_of(snapshot.views()[0].tree()), "first");

        drop(store);
        assert_eq!(snapshot.revision(), 1);
        assert_eq!(text_of(snapshot.views()[0].tree()), "first");
    }

    #[test]
    fn views_are_ordered_by_contribution_id_regardless_of_publication_order() {
        let instance = test_instance(1);
        let mut first_store = UiStateStore::new(instance.clone());
        let _zeta = first_store.publish(view("chat.zeta", UiSlot::Status, None, "z"));
        let _alpha = first_store.publish(view("chat.alpha", UiSlot::Main, None, "a"));
        let _middle = first_store.publish(view("chat.middle", UiSlot::Panel, None, "m"));

        let mut second_store = UiStateStore::new(instance);
        let _middle = second_store.publish(view("chat.middle", UiSlot::Panel, None, "m"));
        let _zeta = second_store.publish(view("chat.zeta", UiSlot::Status, None, "z"));
        let _alpha = second_store.publish(view("chat.alpha", UiSlot::Main, None, "a"));

        let first_snapshot = first_store.snapshot();
        let first_order: Vec<&str> = first_snapshot
            .views()
            .iter()
            .map(|view| view.contribution_id().as_str())
            .collect();
        assert_eq!(first_order, ["chat.alpha", "chat.middle", "chat.zeta"]);
        assert_eq!(first_snapshot, second_store.snapshot());
    }

    #[test]
    fn dirty_marks_are_scheduling_state_and_do_not_change_the_snapshot() {
        let mut store = UiStateStore::new(test_instance(1));
        let _chat = store.publish(view("chat.main", UiSlot::Main, None, "chat"));
        let before = store.snapshot();
        let chat = UiContributionId::new("chat.main");
        let status = UiContributionId::new("chat.status");

        store.mark_dirty(&chat);
        store.mark_dirty(&status);
        assert!(store.is_dirty(&chat));
        assert!(store.is_dirty(&status));
        assert_eq!(
            store.dirty_views().cloned().collect::<Vec<_>>(),
            vec![chat.clone(), status.clone()]
        );
        assert_eq!(store.revision(), 1);
        assert_eq!(store.snapshot(), before);

        let _replaced = store.publish(view("chat.main", UiSlot::Main, None, "updated"));
        assert!(!store.is_dirty(&chat), "publishing clears the dirty mark");
        assert!(store.is_dirty(&status));
        assert_eq!(store.revision(), 2);

        let _removed = store.remove(&status);
        assert!(!store.is_dirty(&status), "removing clears the dirty mark");
        assert!(store.dirty_views().next().is_none());
    }

    #[test]
    fn a_rejected_host_value_tree_never_reaches_the_committed_snapshot() {
        let mut store = UiStateStore::new(test_instance(1));
        let _chat = store.publish(view("chat.main", UiSlot::Main, None, "valid"));
        let before = store.snapshot();

        let invalid = HostValue::Map(
            [
                ("type".to_owned(), HostValue::from("column")),
                ("key".to_owned(), HostValue::from("root")),
                (
                    "children".to_owned(),
                    HostValue::array([
                        HostValue::Map(
                            [
                                ("type".to_owned(), HostValue::from("text")),
                                ("key".to_owned(), HostValue::from("child")),
                                ("text".to_owned(), HostValue::from("valid child")),
                            ]
                            .into_iter()
                            .collect(),
                        ),
                        HostValue::Map(
                            [
                                ("type".to_owned(), HostValue::from("canvas")),
                                ("key".to_owned(), HostValue::from("bad")),
                            ]
                            .into_iter()
                            .collect(),
                        ),
                    ]),
                ),
            ]
            .into_iter()
            .collect(),
        );
        let error = match UiTree::from_host_value(&invalid, &UiLimits::default(), |_| {
            Ok(UiActionToken::for_test(1))
        }) {
            Ok(_) => panic!("a tree with an unknown node type must be rejected"),
            Err(error) => error,
        };
        assert_eq!(error.code(), RuntimeErrorCode::UiTreeInvalid);

        assert_eq!(store.revision(), 1);
        assert_eq!(store.snapshot(), before);
    }

    fn revision_has_changed(receiver: &watch::Receiver<u64>) -> bool {
        match receiver.has_changed() {
            Ok(changed) => changed,
            Err(error) => panic!("the revision channel closed: {error}"),
        }
    }

    #[test]
    fn revision_waiters_are_notified_only_when_a_mutation_commits() {
        let mut store = UiStateStore::new(test_instance(1));
        let mut receiver = store.subscribe_revision();
        let chat = UiContributionId::new("chat.main");

        assert!(!revision_has_changed(&receiver));
        store.mark_dirty(&chat);
        assert!(
            !revision_has_changed(&receiver),
            "marking a view dirty does not change the revision"
        );
        assert_eq!(store.remove(&chat), None);
        assert!(
            !revision_has_changed(&receiver),
            "removing an absent view does not notify revision waiters"
        );
        assert_eq!(store.clear(), None);
        assert!(
            !revision_has_changed(&receiver),
            "clearing an empty store does not notify revision waiters"
        );

        assert_eq!(
            store.publish(view("chat.main", UiSlot::Main, None, "first")),
            1
        );
        assert!(revision_has_changed(&receiver));
        let _ = receiver.borrow_and_update();
        assert!(!revision_has_changed(&receiver));

        assert_eq!(store.remove(&chat), Some(2));
        assert!(revision_has_changed(&receiver));
        let _ = receiver.borrow_and_update();
        assert!(!revision_has_changed(&receiver));

        assert_eq!(
            store.publish(view("chat.main", UiSlot::Main, None, "second")),
            3
        );
        let _ = receiver.borrow_and_update();
        assert_eq!(store.clear(), Some(4));
        assert!(
            revision_has_changed(&receiver),
            "clearing committed views notifies revision waiters"
        );
    }
}
