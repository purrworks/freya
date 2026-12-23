//! Security and lifecycle invariants of the runtime-owned `ui/v1` contract.
//!
//! These tests drive the public snapshot, store, action-binding and render
//! scheduling APIs from outside the crate. They assert the rules the runtime UI
//! mechanism exists to preserve: invalid trees keep the last good snapshot,
//! store revisions stay monotonic and snapshots remain owned, generation
//! fencing discards stale and removed renders, and revoked action tokens never
//! authorize again.

use std::collections::VecDeque;
use std::future::Future;
use std::pin::Pin;
use std::sync::{Arc, Mutex, MutexGuard};
use std::task::{Context, Poll, Waker};

use async_trait::async_trait;
use freya_capabilities::ScriptedGenerator;
use freya_kernel::{Generation, PluginId, Scope, ScopeId};
use freya_runtime::{
    AppInstanceId, HostValue, LuaPackage, PackageSource, Runtime, RuntimeError, RuntimeErrorCode,
    UiActionBinding, UiActionBindings, UiActionToken, UiContributionId, UiKey, UiLimits, UiNode,
    UiRenderFailure, UiRenderJob, UiRenderOutcome, UiRenderRequest, UiRenderScheduler, UiSlot,
    UiStateStore, UiStyle, UiTree, UiViewProvider, UiViewRegistration, UiViewSnapshot,
};
use purr_kit::inference::Provider;
use tokio::sync::Semaphore;

fn lock<T>(mutex: &Mutex<T>) -> MutexGuard<'_, T> {
    match mutex.lock() {
        Ok(guard) => guard,
        Err(poisoned) => poisoned.into_inner(),
    }
}

fn expect_ok<T, E: std::fmt::Display>(result: Result<T, E>, context: &str) -> T {
    match result {
        Ok(value) => value,
        Err(error) => panic!("{context}: {error}"),
    }
}

fn expect_err<T, E>(result: Result<T, E>, context: &str) -> E {
    match result {
        Ok(_) => panic!("{context}: expected an error"),
        Err(error) => error,
    }
}

fn expect_ready<F: Future>(future: &mut Pin<Box<F>>, context: &str) -> F::Output {
    let mut task_context = Context::from_waker(Waker::noop());
    match future.as_mut().poll(&mut task_context) {
        Poll::Ready(output) => output,
        Poll::Pending => panic!("{context}: expected the future to be ready"),
    }
}

fn expect_pending<F: Future>(future: &mut Pin<Box<F>>, context: &str) {
    let mut task_context = Context::from_waker(Waker::noop());
    match future.as_mut().poll(&mut task_context) {
        Poll::Pending => {}
        Poll::Ready(_) => panic!("{context}: expected the future to wait"),
    }
}

fn run_ready<F: Future>(future: F, context: &str) -> F::Output {
    let mut future = Box::pin(future);
    expect_ready(&mut future, context)
}

fn expect_published(outcome: UiRenderOutcome) -> u64 {
    match outcome {
        UiRenderOutcome::Published { revision } => revision,
        other => panic!("expected a published render outcome, got {other:?}"),
    }
}

fn expect_failed(outcome: UiRenderOutcome) -> UiRenderFailure {
    match outcome {
        UiRenderOutcome::Failed(failure) => failure,
        other => panic!("expected a failed render outcome, got {other:?}"),
    }
}

fn expect_job(scheduler: &UiRenderScheduler, id: &str) -> UiRenderJob {
    match scheduler.next_job() {
        Some(job) => {
            assert_eq!(job.contribution_id(), &UiContributionId::from(id));
            job
        }
        None => panic!("expected a runnable render job for {id}"),
    }
}

fn test_instance() -> AppInstanceId {
    let generator = match ScriptedGenerator::with_text("scripted/model", "hi") {
        Ok(generator) => generator,
        Err(error) => panic!("the scripted generator failed: {error}"),
    };
    let runtime = Runtime::new(Provider::new(Arc::new(generator)));
    let app =
        LuaPackage::new("lua.ui.security.identity", "1.0.0").with_source(PackageSource::inline(
            r#"freya.app.command("run", function() return { ready = true } end)"#,
            "@lua.ui.security.identity/init.lua",
        ));
    let session = match tokio::runtime::Builder::new_current_thread()
        .enable_all()
        .build()
    {
        Ok(session) => session,
        Err(error) => panic!("the test runtime could not start: {error}"),
    };
    let instance = expect_ok(
        session.block_on(runtime.start_app(app, Vec::new())),
        "start identity app",
    );
    let _report = expect_ok(
        session.block_on(runtime.stop_app(&instance)),
        "stop identity app",
    );
    instance
}

fn test_scope() -> ScopeId {
    Scope::new_root().id()
}

fn test_binding(
    instance: &AppInstanceId,
    scope: ScopeId,
    plugin: &PluginId,
    generation: Generation,
    contribution: &str,
    action: &str,
    revision: u64,
) -> UiActionBinding {
    UiActionBinding::new(
        instance.clone(),
        scope,
        plugin.clone(),
        generation,
        UiContributionId::from(contribution),
        action,
        revision,
    )
}

fn assert_rejected(result: Result<UiActionBinding, RuntimeError>, context: &str) {
    match result {
        Ok(binding) => panic!(
            "{context}: expected a rejection but authorized action {}",
            binding.action()
        ),
        Err(error) => {
            assert_eq!(
                error.code(),
                RuntimeErrorCode::UiActionRejected,
                "{context}"
            );
            assert!(
                !error.message().is_empty(),
                "{context}: a rejection carries a message"
            );
        }
    }
}

fn assert_tokens_unique(tokens: &[UiActionToken]) {
    assert!(
        tokens.len() > 1,
        "the uniqueness check must inspect several issued tokens"
    );
    for (index, token) in tokens.iter().enumerate() {
        for earlier in &tokens[..index] {
            assert_ne!(token, earlier, "every issued action token must be unique");
        }
    }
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

fn button_tree(action: UiActionToken) -> UiTree {
    UiTree::new(UiNode::Button {
        key: UiKey::new("send"),
        label: "Send".to_owned(),
        action,
        draft_input: None,
        style: UiStyle::default(),
    })
}

fn action_of(tree: &UiTree) -> UiActionToken {
    match tree.root() {
        UiNode::Button { action, .. } => *action,
        _ => panic!("the test tree root must be a button node"),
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

fn registration(id: &str, slot: UiSlot, title: Option<&str>) -> UiViewRegistration {
    UiViewRegistration::new(UiContributionId::from(id), slot, title.map(str::to_owned))
}

struct ScriptedProvider {
    results: Mutex<VecDeque<Result<UiTree, RuntimeError>>>,
}

impl ScriptedProvider {
    fn new(results: Vec<Result<UiTree, RuntimeError>>) -> Self {
        Self {
            results: Mutex::new(results.into()),
        }
    }
}

#[async_trait]
impl UiViewProvider for ScriptedProvider {
    async fn render(&self, _request: UiRenderRequest) -> Result<UiTree, RuntimeError> {
        match lock(&self.results).pop_front() {
            Some(result) => result,
            None => Err(RuntimeError::new(
                RuntimeErrorCode::ProviderFailed,
                "the scripted provider had no render result left",
            )),
        }
    }
}

struct GatedProvider {
    started: Mutex<Vec<UiRenderRequest>>,
    permits: Arc<Semaphore>,
}

impl GatedProvider {
    fn new() -> (Arc<Self>, Arc<Semaphore>) {
        let permits = Arc::new(Semaphore::new(0));
        (
            Arc::new(Self {
                started: Mutex::new(Vec::new()),
                permits: Arc::clone(&permits),
            }),
            permits,
        )
    }

    fn requests(&self) -> Vec<UiRenderRequest> {
        lock(&self.started).clone()
    }
}

#[async_trait]
impl UiViewProvider for GatedProvider {
    async fn render(&self, request: UiRenderRequest) -> Result<UiTree, RuntimeError> {
        lock(&self.started).push(request.clone());
        let permit = match self.permits.acquire().await {
            Ok(permit) => permit,
            Err(_) => {
                return Err(RuntimeError::new(
                    RuntimeErrorCode::ProviderFailed,
                    "the test render gate closed",
                ))
            }
        };
        permit.forget();
        Ok(text_tree(&format!(
            "rendered@{}",
            request.generation().value()
        )))
    }
}

fn gated_scheduler(
    instance: AppInstanceId,
) -> (UiRenderScheduler, Arc<GatedProvider>, Arc<Semaphore>) {
    let (provider, permits) = GatedProvider::new();
    let provider_arc = Arc::clone(&provider);
    let view_provider: Arc<dyn UiViewProvider> = provider_arc;
    (
        UiRenderScheduler::new(instance, view_provider),
        provider,
        permits,
    )
}

#[test]
fn invalid_tree_and_provider_failure_keep_the_last_good_tree_until_a_valid_retry() {
    let instance = test_instance();
    let mut token_source = UiActionBindings::new();
    let unused_token = token_source.issue(test_binding(
        &instance,
        test_scope(),
        &PluginId::new("chat.panel"),
        Generation::allocate(),
        "chat.main",
        "send",
        1,
    ));
    let invalid_value = HostValue::map([
        ("type".to_owned(), HostValue::from("canvas")),
        ("key".to_owned(), HostValue::from("bad-root")),
    ]);
    let invalid_error =
        match UiTree::from_host_value(&invalid_value, &UiLimits::default(), |_| Ok(unused_token)) {
            Ok(_) => panic!("an unknown node type must be rejected"),
            Err(error) => error,
        };
    assert_eq!(invalid_error.code(), RuntimeErrorCode::UiTreeInvalid);
    assert_eq!(invalid_error.code().as_str(), "UI_TREE_INVALID");

    let provider = ScriptedProvider::new(vec![
        Ok(text_tree("good")),
        Err(invalid_error),
        Err(RuntimeError::new(
            RuntimeErrorCode::ProviderFailed,
            "the view callback failed",
        )),
        Ok(text_tree("recovered")),
    ]);
    let scheduler = UiRenderScheduler::new(instance.clone(), Arc::new(provider));
    assert_eq!(scheduler.instance_id(), &instance);
    let contribution = UiContributionId::new("chat.main");
    let first_generation =
        scheduler.register_view(registration("chat.main", UiSlot::Main, Some("Chat")));
    let first_job = expect_job(&scheduler, "chat.main");
    assert_eq!(first_job.generation(), first_generation);
    let revision = expect_published(run_ready(scheduler.render_job(first_job), "first render"));
    assert_eq!(revision, 1);
    let good_snapshot = scheduler.snapshot();
    assert_eq!(good_snapshot.revision(), 1);
    assert_eq!(good_snapshot.views().len(), 1);
    assert_eq!(text_of(good_snapshot.views()[0].tree()), "good");
    assert!(scheduler.render_failure(&contribution).is_none());
    assert!(scheduler.is_idle());

    assert!(scheduler.mark_dirty(&contribution));
    let invalid_job = expect_job(&scheduler, "chat.main");
    let invalid_generation = invalid_job.generation();
    let failure = expect_failed(run_ready(
        scheduler.render_job(invalid_job),
        "invalid tree render",
    ));
    assert_eq!(failure.contribution_id(), &contribution);
    assert_eq!(failure.generation(), invalid_generation);
    assert_eq!(failure.error().code(), RuntimeErrorCode::UiTreeInvalid);
    assert_eq!(failure.error().code().as_str(), "UI_TREE_INVALID");
    assert_eq!(
        scheduler.revision(),
        1,
        "an invalid tree must not advance the revision"
    );
    assert_eq!(
        scheduler.snapshot(),
        good_snapshot,
        "an invalid tree must not replace the last good snapshot"
    );
    assert_eq!(
        scheduler.render_failure(&contribution),
        Some(failure.clone())
    );
    assert_eq!(scheduler.render_failures(), vec![failure]);
    assert!(scheduler.is_dirty(&contribution));
    assert!(
        scheduler.is_idle(),
        "a failed generation is not retried automatically"
    );
    assert!(scheduler.next_job().is_none());
    assert!(run_ready(scheduler.run_once(), "idle scheduler turn").is_none());

    assert!(scheduler.mark_dirty(&contribution));
    let failed_job = expect_job(&scheduler, "chat.main");
    let failed_generation = failed_job.generation();
    assert!(failed_generation > invalid_generation);
    let failure = expect_failed(run_ready(
        scheduler.render_job(failed_job),
        "provider failure render",
    ));
    assert_eq!(failure.error().code(), RuntimeErrorCode::ProviderFailed);
    assert_eq!(failure.error().message(), "the view callback failed");
    assert_eq!(scheduler.revision(), 1);
    assert_eq!(scheduler.snapshot(), good_snapshot);
    assert_eq!(scheduler.render_failure(&contribution), Some(failure));
    assert!(scheduler.render_failures().len() == 1);
    assert!(scheduler.is_idle());

    assert!(scheduler.mark_dirty(&contribution));
    let recovery_job = expect_job(&scheduler, "chat.main");
    assert!(recovery_job.generation() > failed_generation);
    let revision = expect_published(run_ready(
        scheduler.render_job(recovery_job),
        "recovery render",
    ));
    assert_eq!(revision, 2);
    let snapshot = scheduler.snapshot();
    assert_eq!(snapshot.revision(), 2);
    assert_eq!(snapshot.views().len(), 1);
    assert_eq!(text_of(snapshot.views()[0].tree()), "recovered");
    assert!(scheduler.render_failure(&contribution).is_none());
    assert!(scheduler.render_failures().is_empty());
    assert!(!scheduler.is_dirty(&contribution));
    assert!(scheduler.is_idle());
}

#[test]
fn store_revisions_are_monotonic_and_snapshots_remain_owned_across_mutations() {
    let instance = test_instance();
    let mut store = UiStateStore::new(instance.clone());
    assert_eq!(store.instance_id(), &instance);
    assert_eq!(store.revision(), 0);
    let initial = store.snapshot();
    assert_eq!(initial.instance_id(), &instance);
    assert_eq!(initial.revision(), 0);
    assert!(initial.views().is_empty());

    let first_revision = store.publish(view("chat.main", UiSlot::Main, Some("Chat"), "first"));
    assert_eq!(first_revision, 1);
    let first_snapshot = store.snapshot();
    assert_eq!(first_snapshot.revision(), 1);
    assert_eq!(first_snapshot.views().len(), 1);
    assert_eq!(text_of(first_snapshot.views()[0].tree()), "first");

    let second_revision = store.publish(view("chat.status", UiSlot::Status, None, "ready"));
    assert_eq!(second_revision, 2);
    let second_snapshot = store.snapshot();
    assert_eq!(second_snapshot.revision(), 2);
    assert_eq!(second_snapshot.views().len(), 2);
    assert_eq!(
        first_snapshot.views().len(),
        1,
        "an owned snapshot must not grow after later commits"
    );
    assert_eq!(text_of(first_snapshot.views()[0].tree()), "first");

    let replacement_revision =
        store.publish(view("chat.main", UiSlot::Panel, Some("Updated"), "second"));
    assert_eq!(replacement_revision, 3);
    let replacement_snapshot = store.snapshot();
    assert_eq!(replacement_snapshot.revision(), 3);
    assert_eq!(replacement_snapshot.views().len(), 2);
    let main = &replacement_snapshot.views()[0];
    assert_eq!(main.contribution_id(), &UiContributionId::new("chat.main"));
    assert_eq!(main.slot(), UiSlot::Panel);
    assert_eq!(main.title(), Some("Updated"));
    assert_eq!(text_of(main.tree()), "second");
    assert_eq!(text_of(second_snapshot.views()[0].tree()), "first");
    assert_eq!(text_of(first_snapshot.views()[0].tree()), "first");

    let main_id = UiContributionId::new("chat.main");
    store.mark_dirty(&main_id);
    assert_eq!(
        store.revision(),
        3,
        "a dirty mark is not a committed change"
    );
    let removed_revision = match store.remove(&main_id) {
        Some(revision) => revision,
        None => panic!("removing a committed view must commit a revision"),
    };
    assert_eq!(removed_revision, 4);
    let removed_snapshot = store.snapshot();
    assert_eq!(removed_snapshot.revision(), 4);
    assert_eq!(removed_snapshot.views().len(), 1);
    assert_eq!(
        removed_snapshot.views()[0].contribution_id(),
        &UiContributionId::new("chat.status")
    );
    assert_eq!(store.remove(&main_id), None);
    assert_eq!(
        store.revision(),
        4,
        "removing an absent view is not a commit"
    );

    let cleared_revision = match store.clear() {
        Some(revision) => revision,
        None => panic!("clearing committed views must commit a revision"),
    };
    assert_eq!(cleared_revision, 5);
    let cleared_snapshot = store.snapshot();
    assert_eq!(cleared_snapshot.revision(), 5);
    assert!(cleared_snapshot.views().is_empty());
    assert_eq!(store.clear(), None);
    assert_eq!(
        store.revision(),
        5,
        "clearing an empty store is not a commit"
    );

    let revisions = [
        first_revision,
        second_revision,
        replacement_revision,
        removed_revision,
        cleared_revision,
    ];
    for pair in revisions.windows(2) {
        assert!(pair[1] > pair[0], "store revisions must stay monotonic");
    }

    assert_eq!(first_snapshot.revision(), 1);
    assert_eq!(text_of(first_snapshot.views()[0].tree()), "first");
    assert_eq!(second_snapshot.views().len(), 2);
    assert_eq!(replacement_snapshot.views()[0].title(), Some("Updated"));
    assert_eq!(removed_snapshot.views().len(), 1);
    assert!(cleared_snapshot.views().is_empty());
    let cloned = cleared_snapshot.clone();
    drop(store);
    assert_eq!(cloned, cleared_snapshot);
    assert_eq!(first_snapshot.revision(), 1);
    assert_eq!(text_of(first_snapshot.views()[0].tree()), "first");
}

#[test]
fn an_invalidated_slow_render_is_discarded_and_coalesced_invalidations_publish_once() {
    let (scheduler, provider, permits) = gated_scheduler(test_instance());
    let contribution = UiContributionId::new("chat.main");
    let first_generation = scheduler.register_view(registration("chat.main", UiSlot::Main, None));

    let mut first_render = Box::pin(scheduler.run_once());
    expect_pending(&mut first_render, "the gated first render");
    let requests = provider.requests();
    assert_eq!(requests.len(), 1);
    assert_eq!(requests[0].contribution_id(), &contribution);
    assert_eq!(requests[0].generation(), first_generation);
    assert!(scheduler.is_dirty(&contribution));
    assert!(scheduler.is_in_flight(&contribution));

    assert!(scheduler.mark_dirty(&contribution));
    assert!(scheduler.mark_dirty(&contribution));
    assert!(scheduler.is_in_flight(&contribution));
    assert!(
        scheduler.next_job().is_none(),
        "an in-flight view never starts a second render"
    );
    let mut second_attempt = Box::pin(scheduler.run_once());
    assert_eq!(
        expect_ready(&mut second_attempt, "the competing worker"),
        None
    );
    assert_eq!(
        provider.requests().len(),
        1,
        "invalidations must coalesce instead of queuing renders"
    );
    assert_eq!(scheduler.revision(), 0, "no render has published yet");
    assert!(scheduler.snapshot().views().is_empty());

    permits.add_permits(1);
    let first_outcome = expect_ready(&mut first_render, "the released slow render");
    assert_eq!(first_outcome, Some(UiRenderOutcome::DiscardedStale));
    assert_eq!(
        scheduler.revision(),
        0,
        "a stale result must never publish a revision"
    );
    assert!(scheduler.snapshot().views().is_empty());
    assert!(scheduler.is_dirty(&contribution));
    assert!(scheduler.render_failure(&contribution).is_none());
    assert!(!scheduler.is_idle());

    let mut latest_render = Box::pin(scheduler.run_once());
    expect_pending(&mut latest_render, "the latest coalesced render");
    let requests = provider.requests();
    assert_eq!(
        requests.len(),
        2,
        "coalesced invalidations produce one latest render"
    );
    let latest_request = &requests[1];
    assert_eq!(latest_request.contribution_id(), &contribution);
    assert_eq!(
        latest_request.generation().value(),
        first_generation.value() + 2,
        "two invalidations advance one latest generation fence"
    );
    assert!(scheduler.is_in_flight(&contribution));
    assert!(scheduler.next_job().is_none());
    permits.add_permits(1);
    let latest_outcome = expect_ready(&mut latest_render, "the latest render");
    assert_eq!(
        latest_outcome,
        Some(UiRenderOutcome::Published { revision: 1 })
    );
    assert_eq!(provider.requests().len(), 2, "no extra render was queued");
    assert_eq!(scheduler.revision(), 1);
    let snapshot = scheduler.snapshot();
    assert_eq!(snapshot.revision(), 1);
    assert_eq!(snapshot.views().len(), 1);
    assert_eq!(
        text_of(snapshot.views()[0].tree()),
        format!("rendered@{}", latest_request.generation().value())
    );
    assert!(!scheduler.is_dirty(&contribution));
    assert!(scheduler.is_idle());
}

#[test]
fn a_replacement_fences_a_slow_render_and_publishes_only_the_new_generation() {
    let (scheduler, provider, permits) = gated_scheduler(test_instance());
    let contribution = UiContributionId::new("chat.main");
    let first_generation =
        scheduler.register_view(registration("chat.main", UiSlot::Panel, Some("Old")));
    let mut first_render = Box::pin(scheduler.run_once());
    expect_pending(&mut first_render, "the first gated render");
    permits.add_permits(1);
    let first_outcome = expect_ready(&mut first_render, "the first render");
    assert_eq!(
        first_outcome,
        Some(UiRenderOutcome::Published { revision: 1 })
    );
    let published = scheduler.snapshot();
    assert_eq!(published.views()[0].slot(), UiSlot::Panel);
    assert_eq!(published.views()[0].title(), Some("Old"));
    assert_eq!(
        text_of(published.views()[0].tree()),
        format!("rendered@{}", first_generation.value())
    );

    assert!(scheduler.mark_dirty(&contribution));
    let mut slow_render = Box::pin(scheduler.run_once());
    expect_pending(&mut slow_render, "the slow gated render");
    let requests = provider.requests();
    assert_eq!(requests.len(), 2);
    let slow_generation = requests[1].generation();
    assert!(slow_generation > first_generation);
    assert!(scheduler.is_in_flight(&contribution));

    let replacement_generation =
        scheduler.register_view(registration("chat.main", UiSlot::Main, Some("New")));
    assert!(replacement_generation > slow_generation);
    assert!(scheduler.is_dirty(&contribution));
    assert!(scheduler.is_in_flight(&contribution));
    assert!(
        scheduler.next_job().is_none(),
        "the fenced slow render still occupies the single in-flight slot"
    );
    let mut competing = Box::pin(scheduler.run_once());
    assert_eq!(expect_ready(&mut competing, "the blocked render"), None);
    assert_eq!(provider.requests().len(), 2);
    assert_eq!(
        scheduler.revision(),
        1,
        "replacing a view does not change the committed snapshot"
    );
    assert_eq!(
        scheduler.snapshot(),
        published,
        "the previous tree stays visible until the replacement publishes"
    );

    permits.add_permits(1);
    let slow_outcome = expect_ready(&mut slow_render, "the fenced slow render");
    assert_eq!(slow_outcome, Some(UiRenderOutcome::DiscardedStale));
    assert_eq!(scheduler.revision(), 1);
    assert_eq!(scheduler.snapshot(), published);
    assert!(scheduler.render_failure(&contribution).is_none());

    let mut replacement_render = Box::pin(scheduler.run_once());
    expect_pending(&mut replacement_render, "the replacement render");
    let requests = provider.requests();
    assert_eq!(requests.len(), 3);
    let replacement_request = &requests[2];
    assert_eq!(replacement_request.contribution_id(), &contribution);
    assert_eq!(replacement_request.generation(), replacement_generation);
    assert!(scheduler.next_job().is_none());
    permits.add_permits(1);
    let replacement_outcome = expect_ready(&mut replacement_render, "the replacement render");
    assert_eq!(
        replacement_outcome,
        Some(UiRenderOutcome::Published { revision: 2 })
    );
    assert_eq!(provider.requests().len(), 3);
    let replaced = scheduler.snapshot();
    assert_eq!(replaced.revision(), 2);
    assert_eq!(replaced.views().len(), 1);
    assert_eq!(replaced.views()[0].slot(), UiSlot::Main);
    assert_eq!(replaced.views()[0].title(), Some("New"));
    assert_eq!(
        text_of(replaced.views()[0].tree()),
        format!("rendered@{}", replacement_generation.value())
    );
    assert_ne!(
        text_of(replaced.views()[0].tree()),
        text_of(published.views()[0].tree())
    );
    assert!(!scheduler.is_dirty(&contribution));
    assert!(scheduler.is_idle());
}

#[test]
fn removing_a_contribution_discards_its_slow_render_and_never_resurrects_a_tree() {
    let (scheduler, provider, permits) = gated_scheduler(test_instance());
    let contribution = UiContributionId::new("chat.main");
    let _first_generation = scheduler.register_view(registration("chat.main", UiSlot::Main, None));
    let mut first_render = Box::pin(scheduler.run_once());
    expect_pending(&mut first_render, "the uncommitted gated render");
    assert_eq!(provider.requests().len(), 1);
    assert_eq!(
        scheduler.remove_view(&contribution),
        None,
        "removing an uncommitted view is not a commit"
    );
    assert_eq!(scheduler.revision(), 0);
    assert!(scheduler.snapshot().views().is_empty());
    assert!(scheduler.is_in_flight(&contribution));
    assert!(scheduler.next_job().is_none());
    permits.add_permits(1);
    let first_outcome = expect_ready(&mut first_render, "the removed uncommitted render");
    assert_eq!(first_outcome, Some(UiRenderOutcome::DiscardedRemoved));
    assert_eq!(scheduler.revision(), 0);
    assert!(scheduler.snapshot().views().is_empty());
    assert!(!scheduler.is_dirty(&contribution));
    assert!(!scheduler.is_in_flight(&contribution));
    assert!(scheduler.is_idle());

    let second_generation =
        scheduler.register_view(registration("chat.main", UiSlot::Panel, Some("Panel")));
    let mut second_render = Box::pin(scheduler.run_once());
    expect_pending(&mut second_render, "the committed gated render");
    let requests = provider.requests();
    assert_eq!(requests.len(), 2);
    assert_eq!(requests[1].generation(), second_generation);
    permits.add_permits(1);
    let second_outcome = expect_ready(&mut second_render, "the committed render");
    assert_eq!(
        second_outcome,
        Some(UiRenderOutcome::Published { revision: 1 })
    );
    let committed_snapshot = scheduler.snapshot();
    assert_eq!(committed_snapshot.revision(), 1);
    assert_eq!(
        text_of(committed_snapshot.views()[0].tree()),
        format!("rendered@{}", second_generation.value())
    );

    assert!(scheduler.mark_dirty(&contribution));
    let mut slow_render = Box::pin(scheduler.run_once());
    expect_pending(&mut slow_render, "the slow render of the committed view");
    let requests = provider.requests();
    assert_eq!(requests.len(), 3);
    let slow_generation = requests[2].generation();
    assert!(slow_generation > second_generation);

    assert_eq!(
        scheduler.remove_view(&contribution),
        Some(2),
        "removing a committed view advances the revision"
    );
    assert_eq!(scheduler.revision(), 2);
    assert!(scheduler.snapshot().views().is_empty());
    assert!(scheduler.is_in_flight(&contribution));
    permits.add_permits(1);
    let slow_outcome = expect_ready(&mut slow_render, "the removed slow render");
    assert_eq!(slow_outcome, Some(UiRenderOutcome::DiscardedRemoved));
    assert_eq!(
        scheduler.revision(),
        2,
        "the discarded late tree must not advance or replace the revision"
    );
    assert!(scheduler.snapshot().views().is_empty());
    assert!(!scheduler.is_dirty(&contribution));
    assert!(!scheduler.is_in_flight(&contribution));
    assert!(scheduler.is_idle());

    let replacement_generation =
        scheduler.register_view(registration("chat.main", UiSlot::Main, Some("Fresh")));
    assert!(replacement_generation > slow_generation);
    let mut fresh_render = Box::pin(scheduler.run_once());
    expect_pending(&mut fresh_render, "the fresh render after removal");
    let requests = provider.requests();
    assert_eq!(requests.len(), 4);
    assert_eq!(requests[3].generation(), replacement_generation);
    permits.add_permits(1);
    let fresh_outcome = expect_ready(&mut fresh_render, "the fresh render");
    assert_eq!(
        fresh_outcome,
        Some(UiRenderOutcome::Published { revision: 3 })
    );
    let fresh_snapshot = scheduler.snapshot();
    assert_eq!(fresh_snapshot.revision(), 3);
    assert_eq!(fresh_snapshot.views().len(), 1);
    assert_eq!(
        text_of(fresh_snapshot.views()[0].tree()),
        format!("rendered@{}", replacement_generation.value())
    );
    assert_ne!(
        text_of(fresh_snapshot.views()[0].tree()),
        text_of(committed_snapshot.views()[0].tree()),
        "the removed tree must never be resurrected"
    );
}

#[test]
fn a_discarded_stale_render_cannot_publish_a_tree_or_make_an_old_token_current() {
    let instance = test_instance();
    let scope = test_scope();
    let plugin = PluginId::new("chat.panel");
    let generation = Generation::allocate();
    let mut bindings = UiActionBindings::new();
    let old_token = bindings.issue(test_binding(
        &instance,
        scope,
        &plugin,
        generation,
        "chat.main",
        "send",
        1,
    ));
    let scheduler = UiRenderScheduler::new(
        instance.clone(),
        Arc::new(ScriptedProvider::new(Vec::new())),
    );
    let contribution = UiContributionId::new("chat.main");
    let first_generation =
        scheduler.register_view(registration("chat.main", UiSlot::Main, Some("Chat")));
    let first_job = expect_job(&scheduler, "chat.main");
    assert_eq!(first_job.generation(), first_generation);
    assert_eq!(
        expect_published(scheduler.complete(first_job, Ok(button_tree(old_token)))),
        1
    );
    let first_snapshot = scheduler.snapshot();
    assert_eq!(action_of(first_snapshot.views()[0].tree()), old_token);
    assert!(bindings.authorize(old_token, &instance, 1).is_ok());

    assert!(scheduler.mark_dirty(&contribution));
    let stale_job = expect_job(&scheduler, "chat.main");
    let stale_generation = stale_job.generation();
    assert!(scheduler.mark_dirty(&contribution));
    let stale_token = bindings.issue(test_binding(
        &instance,
        scope,
        &plugin,
        generation,
        "chat.main",
        "send",
        1,
    ));
    assert_ne!(stale_token, old_token);
    assert_eq!(
        scheduler.complete(stale_job, Ok(button_tree(stale_token))),
        UiRenderOutcome::DiscardedStale
    );
    assert_eq!(scheduler.revision(), 1);
    assert_eq!(
        scheduler.snapshot(),
        first_snapshot,
        "a stale tree must not replace the committed tree"
    );
    assert_eq!(
        action_of(scheduler.snapshot().views()[0].tree()),
        old_token,
        "the snapshot must keep its committed tree"
    );
    assert_ne!(
        action_of(scheduler.snapshot().views()[0].tree()),
        stale_token
    );

    let latest_job = expect_job(&scheduler, "chat.main");
    assert!(latest_job.generation() > stale_generation);
    let new_token = bindings.issue(test_binding(
        &instance,
        scope,
        &plugin,
        generation,
        "chat.main",
        "send",
        2,
    ));
    assert_tokens_unique(&[old_token, stale_token, new_token]);
    assert_eq!(
        expect_published(scheduler.complete(latest_job, Ok(button_tree(new_token)))),
        2
    );
    let latest_snapshot = scheduler.snapshot();
    assert_eq!(latest_snapshot.revision(), 2);
    assert_eq!(action_of(latest_snapshot.views()[0].tree()), new_token);
    assert_eq!(
        expect_err(
            bindings.authorize(old_token, &instance, 2),
            "old token at the current revision"
        )
        .code(),
        RuntimeErrorCode::UiActionRejected
    );
    assert_eq!(
        expect_err(
            bindings.authorize(stale_token, &instance, 2),
            "stale render token at the current revision"
        )
        .code(),
        RuntimeErrorCode::UiActionRejected
    );
    assert!(bindings.authorize(new_token, &instance, 2).is_ok());
    assert_eq!(
        bindings.revoke_contribution(&contribution),
        3,
        "revoking the view clears every token bound to it"
    );
    assert_eq!(
        expect_err(
            bindings.authorize(new_token, &instance, 2),
            "revoked latest token"
        )
        .code(),
        RuntimeErrorCode::UiActionRejected
    );
}

#[test]
fn revocation_is_idempotent_and_revoked_tokens_are_never_reissued() {
    let instance = test_instance();
    let scope = test_scope();
    let plugin = PluginId::new("chat.panel");
    let generation = Generation::allocate();
    let main = UiContributionId::new("chat.main");
    let mut bindings = UiActionBindings::new();
    let first = bindings.issue(test_binding(
        &instance,
        scope,
        &plugin,
        generation,
        "chat.main",
        "send",
        1,
    ));
    let second = bindings.issue(test_binding(
        &instance,
        scope,
        &plugin,
        generation,
        "chat.status",
        "refresh",
        1,
    ));
    let third = bindings.issue(test_binding(
        &instance,
        scope,
        &plugin,
        generation,
        "chat.main",
        "cancel",
        2,
    ));
    assert_tokens_unique(&[first, second, third]);

    assert_eq!(bindings.revoke_contribution(&main), 2);
    assert_eq!(
        bindings.revoke_contribution(&main),
        0,
        "repeated revocation is idempotent"
    );
    assert_rejected(
        bindings.authorize(first, &instance, 1),
        "revoked send token",
    );
    assert_rejected(
        bindings.authorize(third, &instance, 2),
        "revoked cancel token",
    );
    assert!(
        bindings.authorize(second, &instance, 1).is_ok(),
        "an unrelated view's token must remain valid"
    );

    let replacement = bindings.issue(test_binding(
        &instance,
        scope,
        &plugin,
        generation,
        "chat.main",
        "send",
        2,
    ));
    assert_ne!(replacement, first, "a revoked token must never be reissued");
    assert_tokens_unique(&[first, second, third, replacement]);
    assert_rejected(
        bindings.authorize(first, &instance, 1),
        "old revoked token after a new token is issued",
    );
    let authorized = expect_ok(
        bindings.authorize(replacement, &instance, 2),
        "replacement token",
    );
    assert_eq!(authorized.action(), "send");
    assert_eq!(authorized.revision(), 2);

    assert_eq!(
        bindings.clear(),
        2,
        "the live replacement and unrelated token are cleared"
    );
    assert_eq!(bindings.clear(), 0, "repeated clearing is idempotent");
    assert_rejected(
        bindings.authorize(replacement, &instance, 2),
        "cleared replacement token",
    );
    assert_rejected(
        bindings.authorize(second, &instance, 1),
        "cleared unrelated token",
    );
    assert_eq!(
        bindings.revoke_contribution(&main),
        0,
        "revoking after clearing is idempotent"
    );

    let after_clear = bindings.issue(test_binding(
        &instance,
        scope,
        &plugin,
        generation,
        "chat.main",
        "send",
        2,
    ));
    assert_ne!(after_clear, replacement);
    assert_ne!(after_clear, first);
    assert!(
        bindings.authorize(after_clear, &instance, 2).is_ok(),
        "a token issued after clearing authorizes normally"
    );
    assert_rejected(
        bindings.authorize(replacement, &instance, 2),
        "revoked token stays invalid after a new token is issued",
    );
}
