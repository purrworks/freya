//! Rune element composition for the host shell and its semantic slots.

use std::collections::BTreeSet;

use freya_runtime::{
    ApprovalDecision, InteractionToken, UiProtocolVersion, UiSlot, UiSnapshot, UiStyle, UiTone,
    UiVariant,
};
use rune::{
    col, el, row, spacer, text, text_input as rune_text_input, tok, El, TextEdit, Tx, TxHandler,
};

use super::{appearance_color_scheme, ShellState};
use crate::bridge::{
    BridgeDiagnostic, BridgeDiagnosticKind, BridgeStatus, ContributionPlaceholder,
};
use crate::presentation::theme::{PresentationTheme, BORDER_WIDTH};
use crate::presentation::{
    escape_key_component, map_snapshot_with_state, MappedSnapshot, MappedView, UiAppearance,
};
use crate::run::{RunPresentation, MAX_RUN_COMMAND_NAME_BYTES, MAX_RUN_STEER_INPUT_BYTES};

const HOST_KEY_PREFIX: &str = "freya-shell:";

fn host_key(suffix: impl AsRef<str>) -> String {
    format!("{HOST_KEY_PREFIX}{}", suffix.as_ref())
}

enum ScreenedSnapshot<'a> {
    Missing,
    Invalid(String),
    Ready(&'a UiSnapshot),
}

struct SlotContent<'a> {
    mapped: Option<&'a MappedSnapshot>,
    placeholders: &'a [ContributionPlaceholder],
    snapshot_present: bool,
    invalid_message: Option<&'a str>,
}

enum SlotEntry<'a> {
    View(&'a MappedView),
    Placeholder(&'a ContributionPlaceholder),
}

fn screen_snapshot(state: &ShellState) -> ScreenedSnapshot<'_> {
    let presentation = state.presentation();
    let Some(snapshot) = presentation.snapshot() else {
        return ScreenedSnapshot::Missing;
    };
    if snapshot.protocol_version() != UiProtocolVersion::CURRENT {
        return ScreenedSnapshot::Invalid(format!(
            "Unsupported application UI protocol {}",
            snapshot.protocol_version()
        ));
    }
    let Some(active) = presentation.active_instance() else {
        return ScreenedSnapshot::Invalid(
            "The application snapshot has no active instance".to_owned(),
        );
    };
    if snapshot.instance_id() != active {
        return ScreenedSnapshot::Invalid(
            "The application snapshot does not match the active instance".to_owned(),
        );
    }
    if let Some(duplicate) = duplicate_contribution(snapshot) {
        return ScreenedSnapshot::Invalid(format!(
            "The application snapshot repeats contribution {duplicate}"
        ));
    }
    ScreenedSnapshot::Ready(snapshot)
}

fn duplicate_contribution(snapshot: &UiSnapshot) -> Option<&str> {
    let mut seen = BTreeSet::new();
    for view in snapshot.views() {
        if !seen.insert(view.contribution_id().as_str()) {
            return Some(view.contribution_id().as_str());
        }
    }
    None
}

pub(super) fn compose_shell(state: &ShellState) -> El {
    let theme = PresentationTheme::new(state.appearance());
    let screen = screen_snapshot(state);
    let mut invalid_message = match &screen {
        ScreenedSnapshot::Invalid(message) => Some(message.clone()),
        ScreenedSnapshot::Missing | ScreenedSnapshot::Ready(_) => None,
    };
    let mapped = match &screen {
        ScreenedSnapshot::Ready(snapshot) => match state.controller() {
            Some(controller) => Some(map_snapshot_with_state(
                snapshot,
                controller.action_sink(),
                state.appearance(),
                state,
            )),
            None => {
                invalid_message = Some("The shell action queue is unavailable".to_owned());
                None
            }
        },
        ScreenedSnapshot::Missing | ScreenedSnapshot::Invalid(_) => None,
    };
    let content = SlotContent {
        mapped: mapped.as_ref(),
        placeholders: state.presentation().placeholders(),
        snapshot_present: matches!(screen, ScreenedSnapshot::Ready(_)),
        invalid_message: invalid_message.as_deref(),
    };
    let sidebar = slot_region(UiSlot::Sidebar, &theme, &content);
    let main = slot_region(UiSlot::Main, &theme, &content);
    let panel = slot_region(UiSlot::Panel, &theme, &content);
    let status = slot_region(UiSlot::Status, &theme, &content);
    let body = row()
        .key(host_key("body"))
        .role("group")
        .label("Workspace")
        .w_full()
        .grow(1.0)
        .min_h(0.0)
        .gap(tok::space::S2)
        .padding(tok::space::S2)
        .child(sidebar)
        .child(main)
        .child(panel);
    let mut root = col()
        .key(host_key("root"))
        .role("application")
        .label(state.title().to_owned())
        .w_full()
        .h_full()
        .fill(theme.background())
        .child(compose_chrome(state, &theme))
        .child(body)
        .child(compose_footer(state, &theme, status));
    if let Some(dialog) = compose_dialog(state, &theme) {
        root = root.child(dialog);
    }
    root
}

/// Composes the host-owned modal approval dialog for the oldest pending
/// interaction request of the active app instance.
///
/// Packages cannot create dialogs: the dialog lives in the host
/// `freya-shell:` key namespace, outside every semantic slot, and renders only
/// from owned pending views delivered by the runtime. The buttons are host
/// chrome that submit non-blocking bridge commands resolving the opaque token
/// with approve, deny or cancel; they never call Lua or the runtime on the UI
/// thread.
fn compose_dialog(state: &ShellState, theme: &PresentationTheme) -> Option<El> {
    let active = state.presentation().active_instance()?;
    let pending = state.presentation().active_interaction()?;
    if pending.instance_id() != active {
        return None;
    }
    let token = pending.token();
    let title = pending.title().to_owned();
    let body = pending
        .body()
        .map(str::to_owned)
        .filter(|body| !body.is_empty());
    let pending_count = state.presentation().pending_interactions().len();
    let resolution_pending = state.presentation().interaction_resolution_pending(token);
    let mut dialog = col()
        .key(host_key("dialog"))
        .role("dialog")
        .label(title.clone())
        .modal_trap()
        .a11y_modal()
        .gap(tok::space::S2)
        .padding(tok::space::S3)
        .w(420.0)
        .fill(theme.card())
        .border(BORDER_WIDTH, theme.card_border())
        .radius(tok::radius::MD)
        .child(
            text(title)
                .key(host_key("dialog:title"))
                .font(tok::type_::SECTION)
                .color(theme.control_text_color()),
        );
    if let Some(body) = body {
        dialog = dialog.child(
            text(body)
                .key(host_key("dialog:body"))
                .font(tok::type_::BODY)
                .color(theme.control_text_color()),
        );
    }
    if pending_count > 1 {
        dialog = dialog.child(
            text(format!("{pending_count} pending requests"))
                .key(host_key("dialog:count"))
                .font(tok::type_::BODY)
                .color(theme.muted_text_color()),
        );
    }
    let actions = row()
        .key(host_key("dialog:actions"))
        .items_center()
        .gap(tok::space::S1)
        .child(
            host_action_button(
                host_key("dialog:approve"),
                "Approve".to_owned(),
                primary_style(),
                theme,
                interaction_handler(token, ApprovalDecision::Approve),
                resolution_pending,
            )
            .autofocus(),
        )
        .child(host_action_button(
            host_key("dialog:deny"),
            "Deny".to_owned(),
            secondary_style(Some(UiTone::Danger)),
            theme,
            interaction_handler(token, ApprovalDecision::Deny),
            resolution_pending,
        ))
        .child(host_action_button(
            host_key("dialog:cancel"),
            "Cancel".to_owned(),
            secondary_style(None),
            theme,
            interaction_handler(token, ApprovalDecision::Cancel),
            resolution_pending,
        ));
    dialog = dialog.child(actions);
    let overlay = el()
        .key(host_key("dialog-overlay"))
        .role("none")
        .absolute(0.0, 0.0)
        .w_full()
        .h_full()
        .center()
        .fill(theme.background());
    Some(overlay.child(dialog))
}

fn interaction_handler(token: InteractionToken, decision: ApprovalDecision) -> TxHandler {
    TxHandler::new(move |state: &mut ShellState, _tx: &mut Tx| {
        let _ignored = state.resolve_interaction(token, decision);
    })
}

fn compose_chrome(state: &ShellState, theme: &PresentationTheme) -> El {
    let mut chrome = row()
        .key(host_key("chrome"))
        .role("banner")
        .label("Shell chrome")
        .w_full()
        .items_center()
        .gap(tok::space::S2)
        .padding(tok::space::S2)
        .fill(theme.card())
        .border(BORDER_WIDTH, theme.card_border())
        .child(
            text(state.title().to_owned())
                .key(host_key("title"))
                .font(tok::type_::TITLE)
                .color(theme.control_text_color()),
        )
        .child(spacer());
    if !state.apps().is_empty() {
        let launcher = row()
            .key(host_key("launcher"))
            .role("navigation")
            .label("Application launcher")
            .gap(tok::space::S1)
            .children(state.apps().iter().enumerate().map(|(index, app)| {
                let key = host_key(format!("launch:{}", escape_key_component(app.package_id())));
                let label = format!("Launch {}", app.title());
                host_button(
                    key,
                    label,
                    primary_style(),
                    theme,
                    TxHandler::new(move |state: &mut ShellState, _tx: &mut Tx| {
                        let _ignored = state.launch_app(index);
                    }),
                )
            }));
        chrome = chrome.child(launcher);
    }
    chrome = chrome.child(host_button(
        host_key("appearance"),
        appearance_label(state.appearance()).to_owned(),
        secondary_style(None),
        theme,
        TxHandler::new(|state: &mut ShellState, tx: &mut Tx| {
            let appearance = state.toggle_appearance();
            tx.set_color_scheme(appearance_color_scheme(appearance));
            // A theme switch changes every host and slot surface at once; land it
            // in one instant commit instead of animating each colour spring.
            tx.instant();
        }),
    ));
    chrome.child(host_button(
        host_key("stop"),
        "Stop application".to_owned(),
        secondary_style(Some(UiTone::Danger)),
        theme,
        TxHandler::new(|state: &mut ShellState, _tx: &mut Tx| {
            let _ignored = state.stop_app();
        }),
    ))
}

fn compose_footer(state: &ShellState, theme: &PresentationTheme, status_slot: El) -> El {
    let mut status_line = row()
        .key(host_key("status-line"))
        .items_center()
        .gap(tok::space::S2)
        .w_full()
        .child(
            text(status_label(state.status()))
                .key(host_key("status"))
                .font(tok::type_::BODY)
                .color(theme.muted_text_color()),
        );
    if let Some(diagnostic) = state.diagnostics().last() {
        status_line = status_line.child(
            text(diagnostic_label(diagnostic))
                .key(host_key("diagnostic"))
                .font(tok::type_::BODY)
                .color(theme.accent_color(UiTone::Danger)),
        );
    }
    col()
        .key(host_key("footer"))
        .role("contentinfo")
        .label("Shell status")
        .w_full()
        .gap(tok::space::S1)
        .padding(tok::space::S2)
        .fill(theme.card())
        .border(BORDER_WIDTH, theme.card_border())
        .child(compose_run_bar(state, theme))
        .child(status_line)
        .child(status_slot)
}

/// Composes the host-owned run controls outside every semantic slot.
///
/// The strip renders only owned presentation data: the presented run status,
/// lag counter, bounded stream text, bounded event list and host-owned command,
/// steer and cancel controls using `freya-shell:` keys. Event handlers only
/// validate local drafts and enqueue bounded bridge commands; they never call
/// or await Lua or the runtime on the UI thread.
fn compose_run_bar(state: &ShellState, theme: &PresentationTheme) -> El {
    let run = state.run();
    let can_start =
        state.active_instance().is_some() && run.is_none_or(RunPresentation::can_start_new_run);
    let command_draft = state.run_command_draft();
    let command = command_draft.trim();
    let command_ready =
        can_start && !command.is_empty() && command.len() <= MAX_RUN_COMMAND_NAME_BYTES;
    let steer_draft = state.run_steer_draft();
    let can_steer = state.run().is_some_and(RunPresentation::can_steer);
    let steer_ready =
        can_steer && !steer_draft.is_empty() && steer_draft.len() <= MAX_RUN_STEER_INPUT_BYTES;
    let can_cancel = state.run().is_some_and(RunPresentation::can_cancel);
    let status_text = match run {
        Some(run) => {
            let mut label = format!("Run {}: {}", run.run_id().as_str(), run.state().as_str());
            if run.is_closed() {
                label.push_str(" (closed)");
            }
            label
        }
        None => "No active run".to_owned(),
    };
    let lag_text = format!(
        "Dropped events: {}",
        run.map_or(0, RunPresentation::lagged_sequences)
    );
    let stream_text = match run.map(RunPresentation::stream_text) {
        Some(stream) if !stream.is_empty() => stream.to_owned(),
        _ => "No stream output".to_owned(),
    };
    let mut events = col()
        .key(host_key("run:events"))
        .role("group")
        .label("Run events")
        .gap(tok::space::S1)
        .w_full()
        .min_h(0.0)
        .shrink();
    if let Some(run) = run {
        for event in run.events() {
            events = events.child(
                text(event.label())
                    .key(host_key(format!("run:event:{}", event.sequence().get())))
                    .font(tok::type_::BODY)
                    .color(theme.control_text_color()),
            );
        }
    }
    let controls = row()
        .key(host_key("run:controls"))
        .items_center()
        .gap(tok::space::S1)
        .child(host_text_input(HostTextInput {
            key: host_key("run:command-input"),
            label: "Run command",
            edit: state.presentation().run_command_draft(),
            theme,
            lens: ShellState::run_command_edit_mut,
            max_bytes: MAX_RUN_COMMAND_NAME_BYTES,
            disabled: !can_start,
            submit: |state: &mut ShellState, _tx: &mut Tx| {
                let _ignored = state.submit_run_command();
            },
        }))
        .child(host_action_button(
            host_key("run:start"),
            "Start run".to_owned(),
            primary_style(),
            theme,
            TxHandler::new(|state: &mut ShellState, _tx: &mut Tx| {
                let _ignored = state.submit_run_command();
            }),
            !command_ready,
        ))
        .child(host_text_input(HostTextInput {
            key: host_key("run:steer-input"),
            label: "Steer input",
            edit: state.presentation().run_steer_draft(),
            theme,
            lens: ShellState::run_steer_edit_mut,
            max_bytes: MAX_RUN_STEER_INPUT_BYTES,
            disabled: !can_steer,
            submit: |state: &mut ShellState, _tx: &mut Tx| {
                let _ignored = state.submit_run_steer();
            },
        }))
        .child(host_action_button(
            host_key("run:steer-send"),
            "Send steer".to_owned(),
            primary_style(),
            theme,
            TxHandler::new(|state: &mut ShellState, _tx: &mut Tx| {
                let _ignored = state.submit_run_steer();
            }),
            !steer_ready,
        ))
        .child(host_action_button(
            host_key("run:cancel"),
            "Cancel run".to_owned(),
            secondary_style(Some(UiTone::Danger)),
            theme,
            TxHandler::new(|state: &mut ShellState, _tx: &mut Tx| {
                let _ignored = state.cancel_run();
            }),
            !can_cancel,
        ));
    col()
        .key(host_key("run"))
        .role("region")
        .label("Run controls")
        .gap(tok::space::S1)
        .w_full()
        .min_h(0.0)
        .shrink()
        .child(
            text(status_text)
                .key(host_key("run:status"))
                .font(tok::type_::BODY)
                .color(theme.control_text_color()),
        )
        .child(
            text(lag_text)
                .key(host_key("run:lag"))
                .font(tok::type_::LABEL)
                .color(theme.muted_text_color()),
        )
        .child(
            text(stream_text)
                .key(host_key("run:stream"))
                .font(tok::type_::BODY)
                .color(theme.control_text_color()),
        )
        .child(events)
        .child(controls)
}

struct HostTextInput<'a, Submit> {
    key: String,
    label: &'a str,
    edit: &'a TextEdit,
    theme: &'a PresentationTheme,
    lens: for<'b> fn(&'b mut ShellState) -> &'b mut TextEdit,
    max_bytes: usize,
    disabled: bool,
    submit: Submit,
}

fn host_text_input<Submit>(input: HostTextInput<'_, Submit>) -> El
where
    Submit: Fn(&mut ShellState, &mut Tx) + 'static,
{
    let HostTextInput {
        key,
        label,
        edit,
        theme,
        lens,
        max_bytes,
        disabled,
        submit,
    } = input;
    let palette = theme.field_palette(UiStyle::default());
    let mut field = rune_text_input(edit, tok::type_::BODY)
        .key(key)
        .label(label.to_owned())
        .single_line()
        .focusable(!disabled)
        .disabled(disabled)
        .color(palette.text)
        .max_len(max_bytes);
    if let Some(fill) = palette.fill {
        field = field.fill(fill);
    }
    if let Some(border) = palette.border {
        field = field.border(BORDER_WIDTH, border);
    }
    field
        .px(tok::space::S2)
        .py(tok::space::S1)
        .radius(tok::radius::SM)
        .on_edit_opt(rune::edit_access_opt(move |state: &mut ShellState| {
            Some(lens(state))
        }))
        .on_input_change(move |state: &mut ShellState, _tx: &mut Tx| {
            truncate_text_edit_bytes(lens(state), max_bytes);
        })
        .on_submit(move |state: &mut ShellState, tx: &mut Tx| {
            submit(state, tx);
        })
}

fn truncate_text_edit_bytes(edit: &mut TextEdit, max_bytes: usize) {
    if edit.text.len() <= max_bytes {
        return;
    }
    let mut boundary = max_bytes;
    while boundary > 0 && !edit.text.is_char_boundary(boundary) {
        boundary -= 1;
    }
    let text = edit.text[..boundary].to_owned();
    let anchor = clamp_text_offset(&text, edit.anchor);
    let focus = clamp_text_offset(&text, edit.focus);
    edit.replace_text(text);
    edit.set_selection(anchor, focus);
}

fn clamp_text_offset(text: &str, offset: usize) -> usize {
    let mut offset = offset.min(text.len());
    while !text.is_char_boundary(offset) {
        offset -= 1;
    }
    offset
}

fn slot_region(slot: UiSlot, theme: &PresentationTheme, content: &SlotContent<'_>) -> El {
    let (role, label) = slot_role_label(slot);
    let mut region = col()
        .key(host_key(format!("slot:{}", slot.as_str())))
        .role(role)
        .label(label)
        .gap(tok::space::S1)
        .padding(tok::space::S2)
        .fill(theme.card())
        .border(BORDER_WIDTH, theme.card_border())
        .radius(tok::radius::MD);
    region = match slot {
        UiSlot::Sidebar => region.w(220.0).grow(0.0).min_h(0.0),
        UiSlot::Main => region.grow(1.0).min_w(0.0).min_h(0.0),
        UiSlot::Panel => region.w(260.0).grow(0.0).min_h(0.0),
        UiSlot::Status => region.w_full(),
    };
    let children = match content.mapped {
        Some(mapped) => {
            let mut entries: Vec<SlotEntry<'_>> =
                mapped.views_in_slot(slot).map(SlotEntry::View).collect();
            let mut placeholders: Vec<&ContributionPlaceholder> = content
                .placeholders
                .iter()
                .filter(|placeholder| placeholder.slot() == slot)
                .filter(|placeholder| {
                    !entries.iter().any(|entry| match entry {
                        SlotEntry::View(view) => {
                            view.contribution_id() == placeholder.contribution_id()
                        }
                        SlotEntry::Placeholder(_) => false,
                    })
                })
                .collect();
            placeholders.sort_by_key(|placeholder| placeholder.slot_index());
            for placeholder in placeholders {
                let index = placeholder.slot_index().min(entries.len());
                entries.insert(index, SlotEntry::Placeholder(placeholder));
            }
            if entries.is_empty() {
                vec![empty_slot_element(slot, content, theme)]
            } else {
                entries
                    .into_iter()
                    .map(|entry| match entry {
                        SlotEntry::View(view) => compose_view(view, slot, theme),
                        SlotEntry::Placeholder(placeholder) => {
                            compose_placeholder(placeholder, slot, theme)
                        }
                    })
                    .collect()
            }
        }
        None => vec![empty_slot_element(slot, content, theme)],
    };
    region.children(children)
}

fn slot_role_label(slot: UiSlot) -> (&'static str, &'static str) {
    match slot {
        UiSlot::Main => ("main", "Main"),
        UiSlot::Sidebar => ("complementary", "Sidebar"),
        UiSlot::Panel => ("region", "Panel"),
        UiSlot::Status => ("region", "Status"),
    }
}

fn compose_view(view: &MappedView, slot: UiSlot, theme: &PresentationTheme) -> El {
    let escaped = escape_key_component(view.contribution_id().as_str());
    let slot_name = slot.as_str();
    let key = host_key(format!("view:{slot_name}:{escaped}"));
    let mut wrapper = col()
        .key(key)
        .role("group")
        .gap(tok::space::S1)
        .w_full()
        .min_h(0.0)
        .shrink();
    match view.title() {
        Some(title) => {
            let title_key = host_key(format!("view-title:{slot_name}:{escaped}"));
            wrapper = wrapper
                .label(title.to_owned())
                .child(
                    text(title.to_owned())
                        .key(title_key)
                        .font(tok::type_::SECTION)
                        .color(theme.control_text_color()),
                )
                .child(view.tree().clone());
        }
        None => {
            wrapper = wrapper.child(view.tree().clone());
        }
    }
    wrapper
}

fn compose_placeholder(
    placeholder: &ContributionPlaceholder,
    slot: UiSlot,
    theme: &PresentationTheme,
) -> El {
    let escaped = escape_key_component(placeholder.contribution_id().as_str());
    let slot_name = slot.as_str();
    col()
        .key(host_key(format!("placeholder:{slot_name}:{escaped}")))
        .role("group")
        .label("Unavailable view")
        .gap(tok::space::S1)
        .w_full()
        .min_h(0.0)
        .shrink()
        .padding(tok::space::S2)
        .border(BORDER_WIDTH, theme.card_border())
        .radius(tok::radius::SM)
        .child(
            text("View unavailable".to_owned())
                .key(host_key(format!("placeholder-text:{slot_name}:{escaped}")))
                .font(tok::type_::BODY)
                .color(theme.muted_text_color()),
        )
}

fn empty_slot_element(slot: UiSlot, content: &SlotContent<'_>, theme: &PresentationTheme) -> El {
    let invalid = content.invalid_message.filter(|_| slot == UiSlot::Main);
    let (message, color) = match invalid {
        Some(message) => (message.to_owned(), theme.accent_color(UiTone::Danger)),
        None => (
            empty_slot_message(slot, content.snapshot_present).to_owned(),
            theme.muted_text_color(),
        ),
    };
    text(message)
        .key(host_key(format!("empty:{}", slot.as_str())))
        .font(tok::type_::BODY)
        .color(color)
}

fn empty_slot_message(slot: UiSlot, snapshot_present: bool) -> &'static str {
    match (slot, snapshot_present) {
        (UiSlot::Main, false) => "No application running",
        (UiSlot::Main, true) => "No main views",
        (UiSlot::Sidebar, false) => "No sidebar content",
        (UiSlot::Sidebar, true) => "No sidebar views",
        (UiSlot::Panel, false) => "No panel content",
        (UiSlot::Panel, true) => "No panel views",
        (UiSlot::Status, false) => "No status content",
        (UiSlot::Status, true) => "No status views",
    }
}

fn primary_style() -> UiStyle {
    UiStyle {
        variant: Some(UiVariant::Primary),
        ..UiStyle::default()
    }
}

fn secondary_style(tone: Option<UiTone>) -> UiStyle {
    UiStyle {
        variant: Some(UiVariant::Secondary),
        tone,
        ..UiStyle::default()
    }
}

fn host_button(
    key: String,
    label: String,
    style: UiStyle,
    theme: &PresentationTheme,
    handler: TxHandler,
) -> El {
    host_action_button(key, label, style, theme, handler, false)
}

fn host_action_button(
    key: String,
    label: String,
    style: UiStyle,
    theme: &PresentationTheme,
    handler: TxHandler,
    disabled: bool,
) -> El {
    let palette = theme.button_palette(style);
    let mut button = el()
        .key(key)
        .role("button")
        .label(label.clone())
        .focusable(!disabled)
        .disabled(disabled);
    if let Some(fill) = palette.fill {
        button = button.fill(fill);
    }
    if let Some(border) = palette.border {
        button = button.border(BORDER_WIDTH, border);
    }
    button
        .radius(tok::radius::SM)
        .px(tok::space::S2)
        .py(tok::space::S1)
        .child(text(label).font(tok::type_::LABEL).color(palette.text))
        .on_press(handler)
}

fn appearance_label(appearance: UiAppearance) -> &'static str {
    match appearance {
        UiAppearance::Light => "Switch to dark theme",
        UiAppearance::Dark => "Switch to light theme",
    }
}

fn status_label(status: &BridgeStatus) -> String {
    match status {
        BridgeStatus::Idle => "Idle".to_owned(),
        BridgeStatus::Starting => "Starting application".to_owned(),
        BridgeStatus::Running(instance) => format!("Running {}", instance.as_str()),
        BridgeStatus::Stopping(instance) => format!("Stopping {}", instance.as_str()),
    }
}

fn diagnostic_label(diagnostic: &BridgeDiagnostic) -> String {
    let kind = match diagnostic.kind() {
        BridgeDiagnosticKind::StartFailed => "Start failed",
        BridgeDiagnosticKind::StartRejected => "Start rejected",
        BridgeDiagnosticKind::StopFailed => "Stop failed",
        BridgeDiagnosticKind::SnapshotFailed => "Snapshot failed",
        BridgeDiagnosticKind::ActionFailed => "Action failed",
        BridgeDiagnosticKind::InteractionFailed => "Interaction failed",
        BridgeDiagnosticKind::RunStartFailed => "Run start failed",
        BridgeDiagnosticKind::RunRejected => "Run rejected",
        BridgeDiagnosticKind::RunSteerFailed => "Steer failed",
        BridgeDiagnosticKind::RunEventFailed => "Run event failed",
        BridgeDiagnosticKind::RunFailed => "Run failed",
        BridgeDiagnosticKind::RunEventLagged => "Run events lagged",
    };
    format!("{kind}: {}", diagnostic.message())
}
