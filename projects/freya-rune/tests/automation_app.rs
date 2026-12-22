//! Headless Rune desktop and trusted-shell integration for the built-in
//! Automation reference app.
//!
//! These tests compose the public desktop root against the real repository
//! bundles with a `profile/v1` document selecting `default_app = "freya.automation"`.
//! They assert the independent provider-less bundle, launcher entries, rendered
//! Automation view in the host `main` slot, controlled text input, select,
//! checkbox and button interaction through the headless shell, background job
//! results and failures in the presented snapshot, refresh and clear actions,
//! UI-thread responsiveness without runtime or Lua calls, and stop/relaunch
//! state cleanup.

use std::fmt;
use std::fs;
use std::path::{Path, PathBuf};
use std::sync::atomic::{AtomicU64, Ordering};
use std::time::{Duration, Instant};

use freya_rune::desktop::{compose_desktop, DesktopConfig};
use freya_rune::{BridgeStatus, ShellState};
use freya_runtime::{
    AppConfigSchemas, HostValue, PackageId, Profile, ProfileConfigAdapter, ProfileFileAdapter,
    ProfileId, ProfileName, ProfileStore, UiActionRequest, UiActionToken, UiNode, UiSlot,
    UiSnapshot,
};
use rune::{ElementInfo, Env, Key, KeyEvent, Mods, Runtime as RuneRuntime};

const AUTOMATION_ID: &str = "freya.automation";
const AUTOMATION_VIEW_ID: &str = "automation.main";
const CHAT_ID: &str = "freya.chat";
const EMPTY_JOBS_TEXT: &str = "No jobs yet. Submit a job to run it in the background.";
const LAUNCH_TIMEOUT: Duration = Duration::from_secs(10);

static NEXT_DIRECTORY: AtomicU64 = AtomicU64::new(1);

fn expect_ok<T, E: fmt::Display>(result: Result<T, E>, context: &str) -> T {
    match result {
        Ok(value) => value,
        Err(error) => panic!("{context}: {error}"),
    }
}

struct TestDirectory {
    path: PathBuf,
}

impl TestDirectory {
    fn new(label: &str) -> Self {
        let counter = NEXT_DIRECTORY.fetch_add(1, Ordering::Relaxed);
        let path = std::env::temp_dir().join(format!(
            "freya-rune-automation-app-{label}-{}-{counter}",
            std::process::id()
        ));
        expect_ok(fs::create_dir_all(&path), "create test directory");
        Self { path }
    }

    fn path(&self) -> &Path {
        &self.path
    }
}

impl Drop for TestDirectory {
    fn drop(&mut self) {
        let _ = fs::remove_dir_all(&self.path);
    }
}

fn workspace_bundles_root() -> PathBuf {
    Path::new(env!("CARGO_MANIFEST_DIR"))
        .join("..")
        .join("..")
        .join("bundles")
}

fn package_id(value: &str) -> PackageId {
    expect_ok(PackageId::new(value), "valid package id")
}

fn profile_id(value: &str) -> ProfileId {
    expect_ok(ProfileId::new(value), "valid profile id")
}

fn profile_name(value: &str) -> ProfileName {
    expect_ok(ProfileName::new(value), "valid profile name")
}

fn write_automation_profile(path: &Path) {
    let profile = Profile::new(profile_id("selected"), profile_name("Selected"))
        .with_default_app(package_id(AUTOMATION_ID));
    let mut store = ProfileStore::new();
    expect_ok(
        store.create_profile(profile, &AppConfigSchemas::new()),
        "create automation profile",
    );
    expect_ok(
        store.select_profile(&profile_id("selected")),
        "select profile",
    );
    expect_ok(
        ProfileFileAdapter::new(path).save(&store),
        "save automation profile",
    );
}

fn wait_for_state(
    rune: &mut RuneRuntime<ShellState>,
    timeout: Duration,
    mut ready: impl FnMut(&ShellState) -> bool,
) -> bool {
    let deadline = Instant::now() + timeout;
    loop {
        let _changed = rune.frame(1.0 / 60.0);
        if ready(&rune.state) {
            return true;
        }
        if Instant::now() >= deadline {
            return false;
        }
        std::thread::yield_now();
    }
}

fn element_with_key<'a>(elements: &'a [ElementInfo], key: &str) -> Option<&'a ElementInfo> {
    elements
        .iter()
        .find(|element| element.key.as_deref() == Some(key))
}

fn click(rune: &mut RuneRuntime<ShellState>, key: &str) {
    if let Err(error) = rune.try_click(key) {
        panic!("clicking {key} failed: {error:?}");
    }
}

fn focus_and_type(rune: &mut RuneRuntime<ShellState>, key: &str, text: &str) {
    click(rune, key);
    let _changed = rune.frame(0.0);
    rune.key(KeyEvent {
        key: Key::Text(text.to_owned()),
        mods: Mods::default(),
    });
    let _changed = rune.frame(0.0);
}

fn press_enter(rune: &mut RuneRuntime<ShellState>) {
    rune.key(KeyEvent::from(Key::Enter));
}

fn snapshot(rune: &RuneRuntime<ShellState>) -> UiSnapshot {
    match rune.state.presentation().snapshot() {
        Some(snapshot) => snapshot.clone(),
        None => panic!("the automation app must keep its committed snapshot"),
    }
}

fn node_texts(node: &UiNode, texts: &mut Vec<String>) {
    match node {
        UiNode::Column { children, .. }
        | UiNode::Row { children, .. }
        | UiNode::Panel { children, .. }
        | UiNode::Scroll { children, .. } => {
            for child in children {
                node_texts(child, texts);
            }
        }
        UiNode::Text { text, .. } => texts.push(text.clone()),
        UiNode::Button { label, .. } => texts.push(label.clone()),
        UiNode::Spacer { .. }
        | UiNode::Divider { .. }
        | UiNode::TextInput { .. }
        | UiNode::Select { .. }
        | UiNode::Checkbox { .. }
        | UiNode::Image { .. } => {}
    }
}

fn snapshot_texts(snapshot: &UiSnapshot) -> Vec<String> {
    let mut texts = Vec::new();
    for view in snapshot.views() {
        node_texts(view.tree().root(), &mut texts);
    }
    texts
}

fn snapshot_has_text(snapshot: &UiSnapshot, expected: &str) -> bool {
    snapshot_texts(snapshot).iter().any(|text| text == expected)
}

fn node_by_key<'a>(node: &'a UiNode, key: &str) -> Option<&'a UiNode> {
    match node {
        UiNode::Column {
            key: node_key,
            children,
            ..
        }
        | UiNode::Row {
            key: node_key,
            children,
            ..
        }
        | UiNode::Panel {
            key: node_key,
            children,
            ..
        }
        | UiNode::Scroll {
            key: node_key,
            children,
            ..
        } => {
            if node_key.as_str() == key {
                return Some(node);
            }
            children.iter().find_map(|child| node_by_key(child, key))
        }
        UiNode::Button { key: node_key, .. }
        | UiNode::TextInput { key: node_key, .. }
        | UiNode::Select { key: node_key, .. }
        | UiNode::Checkbox { key: node_key, .. }
        | UiNode::Spacer { key: node_key, .. }
        | UiNode::Divider { key: node_key, .. }
        | UiNode::Text { key: node_key, .. }
        | UiNode::Image { key: node_key, .. } => (node_key.as_str() == key).then_some(node),
    }
}

fn text_by_key(snapshot: &UiSnapshot, key: &str) -> Option<String> {
    snapshot
        .views()
        .iter()
        .find_map(|view| match node_by_key(view.tree().root(), key) {
            Some(UiNode::Text { text, .. }) => Some(text.clone()),
            _ => None,
        })
}

fn text_input_value(snapshot: &UiSnapshot, key: &str) -> Option<String> {
    snapshot
        .views()
        .iter()
        .find_map(|view| match node_by_key(view.tree().root(), key) {
            Some(UiNode::TextInput { value, .. }) => Some(value.clone().unwrap_or_default()),
            _ => None,
        })
}

fn select_value(snapshot: &UiSnapshot, key: &str) -> Option<String> {
    snapshot
        .views()
        .iter()
        .find_map(|view| match node_by_key(view.tree().root(), key) {
            Some(UiNode::Select { selected, .. }) => selected.clone(),
            _ => None,
        })
}

fn checkbox_checked(snapshot: &UiSnapshot, key: &str) -> Option<bool> {
    snapshot
        .views()
        .iter()
        .find_map(|view| match node_by_key(view.tree().root(), key) {
            Some(UiNode::Checkbox { checked, .. }) => Some(*checked),
            _ => None,
        })
}

fn snapshot_action_token(snapshot: &UiSnapshot, node_key: &str) -> Option<UiActionToken> {
    snapshot
        .views()
        .iter()
        .filter(|view| view.contribution_id().as_str() == AUTOMATION_VIEW_ID)
        .find_map(|view| match node_by_key(view.tree().root(), node_key) {
            Some(
                UiNode::Button { action, .. }
                | UiNode::TextInput { action, .. }
                | UiNode::Select { action, .. }
                | UiNode::Checkbox { action, .. },
            ) => Some(*action),
            _ => None,
        })
}

#[test]
fn desktop_composes_automation_default_app_and_headless_shell_round_trips_jobs_and_cleanup() {
    let directory = TestDirectory::new("desktop-compose");
    let profile_path = directory.path().join("profiles.json");
    write_automation_profile(&profile_path);
    let composition = expect_ok(
        compose_desktop(
            &DesktopConfig::new()
                .with_package_root(workspace_bundles_root())
                .with_profile_path(&profile_path),
        ),
        "compose desktop with built-in automation app",
    );
    assert!(!composition.uses_builtin_demo());
    assert!(composition
        .packages()
        .get(&package_id(AUTOMATION_ID))
        .is_some());
    assert!(composition.packages().get(&package_id(CHAT_ID)).is_some());
    assert!(
        composition.provider().is_none(),
        "the automation default app needs no configured model provider"
    );
    assert_eq!(composition.bundles().len(), 2);
    let bundle_ids: Vec<&str> = composition
        .bundles()
        .iter()
        .map(|bundle| bundle.app_id().as_str())
        .collect();
    assert_eq!(bundle_ids, vec![AUTOMATION_ID, CHAT_ID]);
    let automation_bundle = &composition.bundles()[0];
    assert_eq!(automation_bundle.launcher_title(), "Freya Automation");
    assert!(automation_bundle.plugins().is_empty());
    assert_eq!(
        composition
            .default_app_bundle()
            .map(|bundle| bundle.app_id().as_str()),
        Some(AUTOMATION_ID)
    );
    let shell_config = composition.shell_config();
    assert_eq!(shell_config.apps().len(), 2);
    assert_eq!(shell_config.apps()[0].title(), "Freya Automation");
    assert_eq!(shell_config.apps()[0].package_id(), AUTOMATION_ID);
    assert!(shell_config.apps()[0].plugins().is_empty());
    assert_eq!(shell_config.apps()[1].title(), "Freya Chat");
    assert_eq!(shell_config.apps()[1].package_id(), CHAT_ID);
    assert_eq!(shell_config.apps()[1].plugins().len(), 1);

    let shell = expect_ok(composition.build_shell(), "build desktop shell");
    let controller = shell.controller();
    let size = shell.size();
    expect_ok(
        composition.start_default_app(&shell),
        "submit default app launch",
    );
    let mut rune = shell.into_app().headless_runtime(size, Env::default());
    assert!(
        wait_for_state(&mut rune, LAUNCH_TIMEOUT, |state| {
            matches!(state.status(), BridgeStatus::Running(_))
                && state.presentation().snapshot().is_some_and(|snapshot| {
                    snapshot.views().iter().any(|view| {
                        view.contribution_id().as_str() == AUTOMATION_VIEW_ID
                            && view.slot() == UiSlot::Main
                            && view.title() == Some("Automation")
                    }) && snapshot_has_text(snapshot, EMPTY_JOBS_TEXT)
                })
        }),
        "the default Automation app did not publish its initial view through the bridge"
    );
    let _changed = rune.frame(0.0);
    let elements = rune.elements();
    assert!(
        element_with_key(&elements, "freya-shell:slot:main").is_some(),
        "the host main slot must exist"
    );
    let launcher = element_with_key(&elements, "freya-shell:launch:freya.automation")
        .unwrap_or_else(|| panic!("the composed automation launcher entry must render"));
    assert_eq!(launcher.label.as_deref(), Some("Launch Freya Automation"));
    assert!(
        element_with_key(&elements, "freya-shell:launch:freya.chat").is_some(),
        "the second built-in app must also stay in the composed launcher"
    );
    for key in [
        "freya:automation.main:task-input",
        "freya:automation.main:operation-select",
        "freya:automation.main:hide-finished",
        "freya:automation.main:submit-button",
        "freya:automation.main:cancel-button",
        "freya:automation.main:refresh-button",
        "freya:automation.main:clear-button",
        "freya:automation.main:job-select",
        "freya:automation.main:job-scroll",
    ] {
        assert!(
            element_with_key(&elements, key).is_some(),
            "the Automation view must render element `{key}`"
        );
    }
    assert!(
        element_with_key(&elements, "freya:chat.main:composer-input").is_none(),
        "the inactive Chat app must render no elements in the host slots"
    );

    // Controlled typing stays local on the UI thread and dispatches no action
    // until Return submits the composed draft.
    let initial_revision = snapshot(&rune).revision();
    focus_and_type(
        &mut rune,
        "freya:automation.main:task-input",
        "hello automation",
    );
    assert_eq!(
        snapshot(&rune).revision(),
        initial_revision,
        "local typing on the UI thread must not call the runtime or Lua"
    );
    assert!(rune.state.run().is_none(), "UI interaction is not a run");
    press_enter(&mut rune);
    assert!(
        wait_for_state(&mut rune, LAUNCH_TIMEOUT, |state| {
            state.presentation().snapshot().is_some_and(|snapshot| {
                snapshot.revision() > initial_revision
                    && text_input_value(snapshot, "task-input").as_deref()
                        == Some("hello automation")
                    && text_by_key(snapshot, "automation-status").as_deref()
                        == Some("Status: Ready")
            })
        }),
        "the composed task input action did not commit the controlled draft"
    );

    // Checkbox clicks toggle the host-owned controlled state and dispatch the
    // declared boolean action payload.
    let before_toggle = snapshot(&rune).revision();
    click(&mut rune, "freya:automation.main:hide-finished");
    assert!(
        wait_for_state(&mut rune, LAUNCH_TIMEOUT, |state| {
            state.presentation().snapshot().is_some_and(|snapshot| {
                snapshot.revision() > before_toggle
                    && checkbox_checked(snapshot, "hide-finished") == Some(true)
                    && text_by_key(snapshot, "automation-filter").as_deref()
                        == Some("Showing active jobs only")
            })
        }),
        "clicking the hide-finished checkbox did not update the snapshot"
    );
    let before_untoggle = snapshot(&rune).revision();
    click(&mut rune, "freya:automation.main:hide-finished");
    assert!(
        wait_for_state(&mut rune, LAUNCH_TIMEOUT, |state| {
            state.presentation().snapshot().is_some_and(|snapshot| {
                snapshot.revision() > before_untoggle
                    && checkbox_checked(snapshot, "hide-finished") == Some(false)
                    && text_by_key(snapshot, "automation-filter").as_deref()
                        == Some("Showing all jobs")
            })
        }),
        "clicking the hide-finished checkbox again did not restore the filter"
    );

    // Clicking the rendered select dispatches its current selected option; the
    // app action accepts it and publishes a newer revision. A later action from
    // the bounded frontend queue selects the words operation with the fresh
    // token without calling Lua or the runtime on the UI thread.
    let before_select_click = snapshot(&rune).revision();
    click(&mut rune, "freya:automation.main:operation-select");
    assert!(
        wait_for_state(&mut rune, LAUNCH_TIMEOUT, |state| {
            state.presentation().snapshot().is_some_and(|snapshot| {
                snapshot.revision() > before_select_click
                    && select_value(snapshot, "operation-select").as_deref() == Some("checksum")
            })
        }),
        "clicking the operation select did not round-trip through its action"
    );
    let select_token = match snapshot_action_token(&snapshot(&rune), "operation-select") {
        Some(token) => token,
        None => panic!("the operation select action token is missing from the snapshot"),
    };
    let select_request = UiActionRequest::new(
        select_token,
        HostValue::map([("selected".to_owned(), HostValue::String("words".to_owned()))]),
    );
    expect_ok(
        controller.action_queue().try_submit(select_request),
        "submit select action",
    );
    assert!(
        wait_for_state(&mut rune, LAUNCH_TIMEOUT, |state| {
            state.presentation().snapshot().is_some_and(|snapshot| {
                select_value(snapshot, "operation-select").as_deref() == Some("words")
            })
        }),
        "the queued operation select action did not update the snapshot"
    );

    // Submitting through the rendered primary button runs the Lua job callback
    // off the UI thread and publishes the bounded result into the snapshot.
    click(&mut rune, "freya:automation.main:submit-button");
    assert!(
        wait_for_state(&mut rune, LAUNCH_TIMEOUT, |state| {
            state.presentation().snapshot().is_some_and(|snapshot| {
                text_by_key(snapshot, "automation-summary").as_deref()
                    == Some("Jobs: 1 tracked, 0 active, 1 finished")
                    && snapshot_texts(snapshot)
                        .iter()
                        .any(|text| text == "Result: 2 words, 1 lines, 16 bytes")
                    && text_input_value(snapshot, "task-input").as_deref() == Some("")
                    && text_by_key(snapshot, "automation-status")
                        .unwrap_or_default()
                        .starts_with("Status: Submitted job:")
            })
        }),
        "the submitted words job did not publish its result in the Automation view"
    );
    let submitted_snapshot = snapshot(&rune);
    assert!(
        snapshot_texts(&submitted_snapshot)
            .iter()
            .any(|text| text.contains("| words | succeeded")),
        "{:?}",
        snapshot_texts(&submitted_snapshot)
    );
    assert!(rune.state.run().is_none(), "job submission is not a run");

    // The refresh button reconciles tracked jobs through freya.jobs.status and
    // updates the status line and snapshot revision.
    let before_refresh = snapshot(&rune).revision();
    click(&mut rune, "freya:automation.main:refresh-button");
    assert!(
        wait_for_state(&mut rune, LAUNCH_TIMEOUT, |state| {
            state.presentation().snapshot().is_some_and(|snapshot| {
                snapshot.revision() > before_refresh
                    && text_by_key(snapshot, "automation-status").as_deref()
                        == Some("Status: Refreshed 1 job")
            })
        }),
        "the refresh button did not reconcile and re-render the job summary"
    );

    // Select the pairs operation, compose malformed input and submit it; the
    // job failure is rendered as a bounded error line while history remains.
    let pairs_token = match snapshot_action_token(&snapshot(&rune), "operation-select") {
        Some(token) => token,
        None => panic!("the operation select token is missing before selecting pairs"),
    };
    let pairs_request = UiActionRequest::new(
        pairs_token,
        HostValue::map([("selected".to_owned(), HostValue::String("pairs".to_owned()))]),
    );
    expect_ok(
        controller.action_queue().try_submit(pairs_request),
        "submit pairs select action",
    );
    assert!(
        wait_for_state(&mut rune, LAUNCH_TIMEOUT, |state| {
            state.presentation().snapshot().is_some_and(|snapshot| {
                select_value(snapshot, "operation-select").as_deref() == Some("pairs")
            })
        }),
        "the pairs operation did not become selected"
    );
    focus_and_type(&mut rune, "freya:automation.main:task-input", "not a pair");
    press_enter(&mut rune);
    assert!(
        wait_for_state(&mut rune, LAUNCH_TIMEOUT, |state| {
            state.presentation().snapshot().is_some_and(|snapshot| {
                text_input_value(snapshot, "task-input").as_deref() == Some("not a pair")
            })
        }),
        "the malformed pairs input draft did not commit"
    );
    click(&mut rune, "freya:automation.main:submit-button");
    assert!(
        wait_for_state(&mut rune, LAUNCH_TIMEOUT, |state| {
            state.presentation().snapshot().is_some_and(|snapshot| {
                snapshot_texts(snapshot)
                    .iter()
                    .any(|text| text.contains("| pairs | failed") && text.contains("job:"))
                    && snapshot_texts(snapshot).iter().any(|text| {
                        text.starts_with("Error: CALLBACK_FAILED:")
                            && text.contains("AUTOMATION_INVALID_PAIRS")
                    })
                    && text_by_key(snapshot, "automation-summary").as_deref()
                        == Some("Jobs: 2 tracked, 0 active, 2 finished")
            })
        }),
        "the failed pairs job did not publish its bounded error status in the view"
    );
    let failed_snapshot = snapshot(&rune);
    let texts = snapshot_texts(&failed_snapshot);
    assert!(texts
        .iter()
        .any(|text| text == "Result: 2 words, 1 lines, 16 bytes"));
    assert_eq!(
        text_input_value(&failed_snapshot, "task-input").as_deref(),
        Some("")
    );

    // The clear button cancels/resets history and form state and removes the
    // rendered job elements on the next frame.
    let before_clear = failed_snapshot.revision();
    click(&mut rune, "freya:automation.main:clear-button");
    assert!(
        wait_for_state(&mut rune, LAUNCH_TIMEOUT, |state| {
            state.presentation().snapshot().is_some_and(|snapshot| {
                snapshot.revision() > before_clear
                    && snapshot_has_text(snapshot, EMPTY_JOBS_TEXT)
                    && text_by_key(snapshot, "automation-summary").as_deref()
                        == Some("Jobs: 0 tracked, 0 active, 0 finished")
                    && text_by_key(snapshot, "automation-status").as_deref()
                        == Some("Status: Ready")
                    && text_input_value(snapshot, "task-input").as_deref() == Some("")
                    && select_value(snapshot, "operation-select").as_deref() == Some("checksum")
                    && checkbox_checked(snapshot, "hide-finished") == Some(false)
            })
        }),
        "the clear button did not reset the Automation view"
    );
    let _changed = rune.frame(0.0);
    let elements = rune.elements();
    assert!(
        element_with_key(&elements, "freya:automation.main:jobs-empty").is_some(),
        "the cleared view must render its empty-state element"
    );
    assert!(
        !elements.iter().any(|element| {
            element
                .text
                .as_deref()
                .is_some_and(|text| text.contains("| pairs |"))
        }),
        "cleared jobs must leave no rendered job text elements"
    );

    // Stopping clears the snapshot and package slot elements; clicking the
    // host launcher entry relaunches a fresh instance with empty state.
    click(&mut rune, "freya-shell:stop");
    assert!(
        wait_for_state(&mut rune, LAUNCH_TIMEOUT, |state| {
            state.status() == &BridgeStatus::Idle
                && state.presentation().snapshot().is_none()
                && state.active_instance().is_none()
        }),
        "stopping the Automation app did not clear the shell presentation"
    );
    let _changed = rune.frame(0.0);
    let elements = rune.elements();
    assert!(
        element_with_key(&elements, "freya:automation.main:task-input").is_none(),
        "stopping the app must remove its slot elements"
    );
    assert!(
        element_with_key(&elements, "freya-shell:empty:main").is_some(),
        "the host slot placeholder must return after stop"
    );
    click(&mut rune, "freya-shell:launch:freya.automation");
    assert!(
        wait_for_state(&mut rune, LAUNCH_TIMEOUT, |state| {
            matches!(state.status(), BridgeStatus::Running(_))
                && state.presentation().snapshot().is_some_and(|snapshot| {
                    snapshot_has_text(snapshot, EMPTY_JOBS_TEXT)
                        && text_by_key(snapshot, "automation-summary").as_deref()
                            == Some("Jobs: 0 tracked, 0 active, 0 finished")
                        && text_input_value(snapshot, "task-input").as_deref() == Some("")
                        && select_value(snapshot, "operation-select").as_deref() == Some("checksum")
                })
        }),
        "relaunching the Automation app did not start a fresh isolated instance"
    );
    click(&mut rune, "freya-shell:stop");
    assert!(
        wait_for_state(&mut rune, LAUNCH_TIMEOUT, |state| {
            state.status() == &BridgeStatus::Idle && state.presentation().snapshot().is_none()
        }),
        "stopping the relaunched Automation app did not clear the presentation"
    );
    controller.shutdown();
    drop(composition);
}
