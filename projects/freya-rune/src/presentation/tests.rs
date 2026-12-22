//! Unit tests for the `ui/v1` to Rune presentation mapping.

use std::cell::RefCell;
use std::collections::BTreeMap;
use std::rc::Rc;

use freya_runtime::{
    AppInstanceId, HostValue, UiActionRequest, UiActionToken, UiAlign, UiAsset, UiAssetId,
    UiAssetPixels, UiContributionId, UiImageFit, UiJustify, UiKey, UiNode, UiOption,
    UiProtocolVersion, UiSlot, UiSnapshot, UiSpacing, UiStyle, UiTone, UiTree, UiVariant,
    UiViewSnapshot,
};
use rune::a11y::{HasPopup as A11yHasPopup, Node as A11yNode, Role as A11yRole, Toggled};
use rune::tok;
use rune::{
    col, Color, Cx, El, ElementInfo, Env, FlexAlign, FlexDirection, FlexJustify, Ime, Key,
    KeyEvent, Mods, Runtime,
};

use super::{
    map_snapshot, map_view, map_view_with_state, scoped_node_key, PresentationState,
    PresentationStateHost, UiActionSink, UiAppearance, MAX_CONTROLLED_TEXT_INPUT_BYTES,
};

#[derive(Default)]
struct RecordingSink {
    requests: RefCell<Vec<UiActionRequest>>,
    reject: std::cell::Cell<bool>,
}

impl RecordingSink {
    fn take(&self) -> Vec<UiActionRequest> {
        self.requests.borrow_mut().drain(..).collect()
    }

    fn set_rejecting(&self, reject: bool) {
        self.reject.set(reject);
    }
}

impl UiActionSink for RecordingSink {
    fn submit(&self, request: UiActionRequest) {
        self.requests.borrow_mut().push(request);
    }

    fn submit_accepted(&self, request: UiActionRequest) -> bool {
        let reject = self.reject.get();
        self.requests.borrow_mut().push(request);
        !reject
    }
}

fn token(raw: u64) -> UiActionToken {
    UiActionToken::for_test(raw)
}

fn key(name: &str) -> UiKey {
    UiKey::new(name)
}

fn scoped_key(scope: &str, node_key: &str) -> String {
    format!("freya:{scope}:{node_key}")
}

fn text_node(key_name: &str, content: &str) -> UiNode {
    UiNode::Text {
        key: key(key_name),
        text: content.to_owned(),
        style: UiStyle::default(),
    }
}

fn sample_style() -> UiStyle {
    UiStyle {
        gap: Some(UiSpacing::Medium),
        padding: Some(UiSpacing::Large),
        align: Some(UiAlign::Center),
        justify: Some(UiJustify::SpaceBetween),
        tone: Some(UiTone::Accent),
        variant: Some(UiVariant::Primary),
        fit: None,
    }
}

fn sample_tree() -> UiTree {
    UiTree::new(UiNode::Column {
        key: key("root"),
        label: Some("Chat".to_owned()),
        style: sample_style(),
        children: vec![
            UiNode::Row {
                key: key("toolbar"),
                label: None,
                style: UiStyle::default(),
                children: vec![
                    UiNode::Text {
                        key: key("heading"),
                        text: "Chat".to_owned(),
                        style: UiStyle {
                            tone: Some(UiTone::Muted),
                            ..UiStyle::default()
                        },
                    },
                    UiNode::Spacer {
                        key: key("toolbar.spacer"),
                        style: UiStyle::default(),
                    },
                    UiNode::Divider {
                        key: key("toolbar.divider"),
                        style: UiStyle::default(),
                    },
                    UiNode::Button {
                        key: key("send"),
                        label: "Send".to_owned(),
                        action: token(1),
                        draft_input: None,
                        style: UiStyle {
                            variant: Some(UiVariant::Primary),
                            ..UiStyle::default()
                        },
                    },
                ],
            },
            UiNode::Scroll {
                key: key("transcript"),
                label: Some("Conversation".to_owned()),
                style: UiStyle::default(),
                children: vec![UiNode::Panel {
                    key: key("empty"),
                    label: Some("Empty conversation".to_owned()),
                    style: UiStyle::default(),
                    children: vec![text_node("empty.text", "No messages")],
                }],
            },
            UiNode::TextInput {
                key: key("prompt"),
                label: "Prompt".to_owned(),
                value: None,
                placeholder: Some("Write a message".to_owned()),
                action: token(2),
                style: UiStyle::default(),
            },
            UiNode::TextInput {
                key: key("name"),
                label: "Name".to_owned(),
                value: Some("Ada".to_owned()),
                placeholder: None,
                action: token(3),
                style: UiStyle::default(),
            },
            UiNode::Select {
                key: key("model"),
                label: "Model".to_owned(),
                options: vec![
                    UiOption::new("scripted/model", "Scripted model"),
                    UiOption::new("other/model", "Other model"),
                ],
                selected: Some("scripted/model".to_owned()),
                action: token(4),
                style: UiStyle::default(),
            },
            UiNode::Select {
                key: key("unset"),
                label: "Unset".to_owned(),
                options: vec![UiOption::new("only", "Only")],
                selected: None,
                action: token(5),
                style: UiStyle::default(),
            },
            UiNode::Checkbox {
                key: key("stream"),
                label: "Stream responses".to_owned(),
                checked: true,
                action: token(6),
                style: UiStyle::default(),
            },
            UiNode::Checkbox {
                key: key("notify"),
                label: "Notify".to_owned(),
                checked: false,
                action: token(7),
                style: UiStyle::default(),
            },
        ],
    })
}

fn sample_view() -> UiViewSnapshot {
    UiViewSnapshot::new(
        UiContributionId::new("chat.main"),
        UiSlot::Main,
        Some("Chat".to_owned()),
        sample_tree(),
    )
}

fn styled_tree() -> UiTree {
    UiTree::new(UiNode::Column {
        key: key("stack"),
        label: None,
        style: UiStyle {
            gap: Some(UiSpacing::Large),
            padding: Some(UiSpacing::Small),
            align: Some(UiAlign::End),
            justify: Some(UiJustify::Center),
            tone: Some(UiTone::Danger),
            variant: Some(UiVariant::Primary),
            fit: None,
        },
        children: vec![
            UiNode::Row {
                key: key("row"),
                label: None,
                style: UiStyle {
                    gap: Some(UiSpacing::Small),
                    align: Some(UiAlign::Stretch),
                    justify: Some(UiJustify::End),
                    ..UiStyle::default()
                },
                children: Vec::new(),
            },
            UiNode::Row {
                key: key("row_start"),
                label: None,
                style: UiStyle {
                    align: Some(UiAlign::Start),
                    justify: Some(UiJustify::Start),
                    ..UiStyle::default()
                },
                children: Vec::new(),
            },
            UiNode::Text {
                key: key("text"),
                text: "Styled".to_owned(),
                style: UiStyle {
                    padding: Some(UiSpacing::Medium),
                    tone: Some(UiTone::Success),
                    ..UiStyle::default()
                },
            },
            UiNode::Text {
                key: key("neutral_text"),
                text: "Neutral".to_owned(),
                style: UiStyle {
                    tone: Some(UiTone::Neutral),
                    ..UiStyle::default()
                },
            },
            UiNode::Spacer {
                key: key("spacer"),
                style: UiStyle {
                    gap: Some(UiSpacing::Small),
                    padding: Some(UiSpacing::Large),
                    align: Some(UiAlign::Center),
                    justify: Some(UiJustify::Start),
                    tone: Some(UiTone::Accent),
                    variant: Some(UiVariant::Primary),
                    fit: Some(UiImageFit::Stretch),
                },
            },
            UiNode::Divider {
                key: key("divider"),
                style: UiStyle {
                    tone: Some(UiTone::Warning),
                    ..UiStyle::default()
                },
            },
            UiNode::Panel {
                key: key("panel"),
                label: None,
                style: UiStyle {
                    padding: Some(UiSpacing::Large),
                    tone: Some(UiTone::Muted),
                    ..UiStyle::default()
                },
                children: Vec::new(),
            },
            UiNode::Button {
                key: key("primary"),
                label: "Primary".to_owned(),
                action: token(10),
                draft_input: None,
                style: UiStyle {
                    variant: Some(UiVariant::Primary),
                    tone: Some(UiTone::Accent),
                    ..UiStyle::default()
                },
            },
            UiNode::Button {
                key: key("secondary"),
                label: "Secondary".to_owned(),
                action: token(11),
                draft_input: None,
                style: UiStyle {
                    variant: Some(UiVariant::Secondary),
                    tone: Some(UiTone::Warning),
                    ..UiStyle::default()
                },
            },
            UiNode::Button {
                key: key("ghost"),
                label: "Ghost".to_owned(),
                action: token(12),
                draft_input: None,
                style: UiStyle {
                    variant: Some(UiVariant::Ghost),
                    tone: Some(UiTone::Success),
                    ..UiStyle::default()
                },
            },
            UiNode::Button {
                key: key("default_button"),
                label: "Default".to_owned(),
                action: token(13),
                draft_input: None,
                style: UiStyle::default(),
            },
            UiNode::TextInput {
                key: key("field_primary"),
                label: "Field".to_owned(),
                value: Some("x".to_owned()),
                placeholder: None,
                action: token(14),
                style: UiStyle {
                    variant: Some(UiVariant::Primary),
                    tone: Some(UiTone::Danger),
                    ..UiStyle::default()
                },
            },
            UiNode::TextInput {
                key: key("field_ghost"),
                label: "Ghost field".to_owned(),
                value: Some("y".to_owned()),
                placeholder: None,
                action: token(15),
                style: UiStyle {
                    variant: Some(UiVariant::Ghost),
                    tone: Some(UiTone::Muted),
                    ..UiStyle::default()
                },
            },
            UiNode::Select {
                key: key("select_secondary"),
                label: "Pick".to_owned(),
                options: vec![UiOption::new("a", "A")],
                selected: Some("a".to_owned()),
                action: token(16),
                style: UiStyle {
                    variant: Some(UiVariant::Secondary),
                    tone: Some(UiTone::Accent),
                    ..UiStyle::default()
                },
            },
            UiNode::Checkbox {
                key: key("checked_box"),
                label: "Checked".to_owned(),
                checked: true,
                action: token(17),
                style: UiStyle {
                    padding: Some(UiSpacing::Large),
                    tone: Some(UiTone::Danger),
                    ..UiStyle::default()
                },
            },
            UiNode::Checkbox {
                key: key("unchecked_box"),
                label: "Unchecked".to_owned(),
                checked: false,
                action: token(18),
                style: UiStyle {
                    tone: Some(UiTone::Warning),
                    ..UiStyle::default()
                },
            },
        ],
    })
}

fn action_tree() -> UiTree {
    UiTree::new(UiNode::Column {
        key: key("root"),
        label: None,
        style: UiStyle::default(),
        children: vec![
            UiNode::Button {
                key: key("save"),
                label: "Save".to_owned(),
                action: token(101),
                draft_input: None,
                style: UiStyle::default(),
            },
            UiNode::TextInput {
                key: key("empty_input"),
                label: "Prompt".to_owned(),
                value: None,
                placeholder: Some("Type".to_owned()),
                action: token(102),
                style: UiStyle::default(),
            },
            UiNode::TextInput {
                key: key("text_input"),
                label: "Name".to_owned(),
                value: Some("Ada".to_owned()),
                placeholder: None,
                action: token(103),
                style: UiStyle::default(),
            },
            UiNode::Select {
                key: key("selected_select"),
                label: "Model".to_owned(),
                options: vec![
                    UiOption::new("scripted/model", "Scripted model"),
                    UiOption::new("other/model", "Other model"),
                ],
                selected: Some("scripted/model".to_owned()),
                action: token(104),
                style: UiStyle::default(),
            },
            UiNode::Select {
                key: key("empty_select"),
                label: "Unset".to_owned(),
                options: vec![UiOption::new("only", "Only")],
                selected: None,
                action: token(105),
                style: UiStyle::default(),
            },
            UiNode::Checkbox {
                key: key("checked_box"),
                label: "Stream".to_owned(),
                checked: true,
                action: token(106),
                style: UiStyle::default(),
            },
            UiNode::Checkbox {
                key: key("unchecked_box"),
                label: "Notify".to_owned(),
                checked: false,
                action: token(107),
                style: UiStyle::default(),
            },
        ],
    })
}

struct ViewState {
    view: UiViewSnapshot,
    actions: Rc<RecordingSink>,
    appearance: UiAppearance,
}

impl ViewState {
    fn new(view: UiViewSnapshot) -> Self {
        Self {
            view,
            actions: Rc::new(RecordingSink::default()),
            appearance: UiAppearance::Light,
        }
    }
}

fn render_view(state: &ViewState, _: &mut Cx<ViewState>) -> El {
    map_view(&state.view, &state.actions, state.appearance).into_tree()
}

fn render_runtime(state: ViewState) -> Runtime<ViewState> {
    let mut runtime = Runtime::new(state, render_view, (900.0, 1400.0), Env::new(false, 1.0));
    runtime.frame(0.0);
    runtime
}

fn rendered_for(tree: UiTree) -> (Runtime<ViewState>, Rc<RecordingSink>) {
    let state = ViewState::new(UiViewSnapshot::new(
        UiContributionId::new("chat.main"),
        UiSlot::Main,
        None,
        tree,
    ));
    let actions = Rc::clone(&state.actions);
    (render_runtime(state), actions)
}

struct Rendered {
    elements: Vec<ElementInfo>,
    index_by_key: BTreeMap<String, usize>,
}

impl Rendered {
    fn new(runtime: &Runtime<ViewState>) -> Self {
        let elements = runtime.elements();
        let mut index_by_key = BTreeMap::new();
        for (index, element) in elements.iter().enumerate() {
            if let Some(element_key) = &element.key {
                let _previous = index_by_key.insert(element_key.clone(), index);
            }
        }
        Self {
            elements,
            index_by_key,
        }
    }

    fn keyed(&self, scope: &str, node_key: &str) -> &ElementInfo {
        let full_key = scoped_key(scope, node_key);
        let index = match self.index_by_key.get(&full_key) {
            Some(index) => *index,
            None => panic!("missing keyed element {full_key}"),
        };
        &self.elements[index]
    }

    fn index_of(&self, scope: &str, node_key: &str) -> usize {
        let full_key = scoped_key(scope, node_key);
        match self.index_by_key.get(&full_key) {
            Some(index) => *index,
            None => panic!("missing keyed element {full_key}"),
        }
    }

    fn children<'a>(&'a self, parent: usize) -> impl Iterator<Item = &'a ElementInfo> + 'a {
        self.elements
            .iter()
            .filter(move |element| element.parent == Some(parent))
    }

    fn child_with_role(&self, parent: usize, role: &str) -> &ElementInfo {
        match self.children(parent).find(|element| element.role == role) {
            Some(element) => element,
            None => panic!("no child with role {role} under element {parent}"),
        }
    }

    fn child_with_text(&self, parent: usize, content: &str) -> &ElementInfo {
        match self
            .children(parent)
            .find(|element| element.text.as_deref() == Some(content))
        {
            Some(element) => element,
            None => panic!("no child with text {content:?} under element {parent}"),
        }
    }

    fn keyed_keys(&self) -> Vec<&str> {
        self.elements
            .iter()
            .filter_map(|element| element.key.as_deref())
            .collect()
    }
}

fn layout(element: &ElementInfo) -> &rune::FlexInfo {
    match &element.layout {
        Some(layout) => layout,
        None => panic!("element {:?} must have flex layout", element.key),
    }
}

fn label_text<'a>(rendered: &'a Rendered, scope: &str, node_key: &str) -> &'a ElementInfo {
    let index = rendered.index_of(scope, node_key);
    rendered.child_with_role(index, "text")
}

fn a11y_node_by_label<'a>(
    nodes: &'a [(rune::a11y::NodeId, A11yNode)],
    label: &str,
) -> &'a A11yNode {
    for (_, node) in nodes {
        if node.label() == Some(label) {
            return node;
        }
    }
    panic!("no accessibility node labeled {label:?}");
}

fn a11y_node_with_role_and_label<'a>(
    nodes: &'a [(rune::a11y::NodeId, A11yNode)],
    role: A11yRole,
    label: &str,
) -> &'a A11yNode {
    for (_, node) in nodes {
        if node.role() == role && node.label() == Some(label) {
            return node;
        }
    }
    panic!("no accessibility node with role {role:?} and label {label:?}");
}

fn click<S>(runtime: &mut Runtime<S>, key: &str) {
    if let Err(error) = runtime.try_click(key) {
        panic!("clicking {key} failed: {error:?}");
    }
}

#[test]
fn mapping_preserves_every_ui_node_variant_with_roles_keys_and_labels() {
    let view = sample_view();
    let mapped = map_view(
        &view,
        &Rc::new(RecordingSink::default()),
        UiAppearance::Light,
    );
    assert_eq!(
        mapped.contribution_id(),
        &UiContributionId::new("chat.main")
    );
    assert_eq!(mapped.slot(), UiSlot::Main);
    assert_eq!(mapped.title(), Some("Chat"));
    assert_eq!(
        mapped.tree().key_ref(),
        Some("freya:chat.main:root"),
        "the root key is scoped by the contribution id"
    );

    let runtime = render_runtime(ViewState::new(view));
    let rendered = Rendered::new(&runtime);
    let scope = "chat.main";
    let theme = tok::theme(false);

    let expected_keys = [
        "root",
        "toolbar",
        "heading",
        "toolbar.spacer",
        "toolbar.divider",
        "send",
        "transcript",
        "empty",
        "empty.text",
        "prompt",
        "name",
        "model",
        "unset",
        "stream",
        "notify",
    ];
    let mut expected_scoped: Vec<String> = expected_keys
        .iter()
        .map(|node_key| scoped_key(scope, node_key))
        .collect();
    expected_scoped.sort();
    let mut actual_keys = rendered.keyed_keys();
    actual_keys.sort_unstable();
    assert_eq!(
        actual_keys, expected_scoped,
        "every semantic node maps to exactly one scoped Rune key"
    );

    let root = rendered.keyed(scope, "root");
    assert_eq!(root.role, "group");
    assert_eq!(root.label.as_deref(), Some("Chat"));
    assert_eq!(root.accessible_name.as_deref(), Some("Chat"));
    assert_eq!(layout(root).direction, FlexDirection::Column);
    assert_eq!(layout(root).gap, [8.0, 8.0]);
    assert_eq!(layout(root).align, FlexAlign::Center);
    assert_eq!(layout(root).justify, FlexJustify::SpaceBetween);
    assert_eq!(root.inset, [12.0, 12.0, 12.0, 12.0]);
    assert_eq!(root.border_color, Some(tok::accent(0, false)));

    let toolbar = rendered.keyed(scope, "toolbar");
    assert_eq!(toolbar.role, "group");
    assert_eq!(layout(toolbar).direction, FlexDirection::Row);

    let heading = rendered.keyed(scope, "heading");
    assert_eq!(heading.role, "text");
    assert_eq!(heading.text.as_deref(), Some("Chat"));
    assert_eq!(heading.text_color, Some(theme.text_secondary));

    let spacer = rendered.keyed(scope, "toolbar.spacer");
    assert_eq!(layout(spacer).grow, 1.0);

    let divider = rendered.keyed(scope, "toolbar.divider");
    assert_eq!(divider.role, "separator");
    assert_eq!(divider.border_color, Some(theme.separator));

    let send = rendered.keyed(scope, "send");
    assert_eq!(send.role, "button");
    assert_eq!(send.label.as_deref(), Some("Send"));
    assert_eq!(send.accessible_name.as_deref(), Some("Send"));
    assert!(send.focusable);
    assert_eq!(send.fill, tok::accent(0, false));
    assert_eq!(send.inset, [8.0, 4.0, 8.0, 4.0]);
    let send_text = label_text(&rendered, scope, "send");
    assert_eq!(send_text.text.as_deref(), Some("Send"));
    assert_eq!(send_text.text_color, Some(theme.bg));

    let transcript = rendered.keyed(scope, "transcript");
    assert_eq!(transcript.role, "region");
    assert_eq!(transcript.label.as_deref(), Some("Conversation"));
    assert_eq!(layout(transcript).direction, FlexDirection::Column);
    assert!(
        transcript.clips,
        "a scroll node maps to a clipping viewport"
    );

    let empty = rendered.keyed(scope, "empty");
    assert_eq!(empty.role, "region");
    assert_eq!(empty.label.as_deref(), Some("Empty conversation"));
    assert_eq!(empty.fill, theme.card);
    assert_eq!(empty.border_color, Some(theme.card_border));
    assert_eq!(empty.radius, tok::radius::MD);

    let empty_text = rendered.keyed(scope, "empty.text");
    assert_eq!(empty_text.role, "text");
    assert_eq!(empty_text.text.as_deref(), Some("No messages"));

    let prompt = rendered.keyed(scope, "prompt");
    assert_eq!(prompt.role, "textbox");
    assert_eq!(prompt.label.as_deref(), Some("Prompt"));
    assert_eq!(prompt.accessible_name.as_deref(), Some("Prompt"));
    assert!(prompt.focusable);
    assert_eq!(prompt.fill, theme.card);
    assert_eq!(prompt.border_color, Some(theme.card_border));
    assert_eq!(prompt.radius, tok::radius::SM);
    assert_eq!(prompt.inset, [8.0, 4.0, 8.0, 4.0]);
    let prompt_index = rendered.index_of(scope, "prompt");
    let placeholder = rendered.child_with_text(prompt_index, "Write a message");
    assert_eq!(placeholder.text_color, Some(theme.text_secondary));

    let name = rendered.keyed(scope, "name");
    assert_eq!(name.role, "textbox");
    assert_eq!(name.label.as_deref(), Some("Name"));
    let name_index = rendered.index_of(scope, "name");
    let name_text = rendered.child_with_text(name_index, "Ada");
    assert_eq!(name_text.text_color, Some(theme.text));

    let model = rendered.keyed(scope, "model");
    assert_eq!(model.role, "combobox");
    assert_eq!(model.label.as_deref(), Some("Model"));
    assert!(model.focusable);
    let model_index = rendered.index_of(scope, "model");
    let selected_label = rendered.child_with_text(model_index, "Scripted model");
    assert_eq!(selected_label.text_color, Some(theme.text));

    let unset = rendered.keyed(scope, "unset");
    assert_eq!(unset.role, "combobox");
    assert_eq!(unset.label.as_deref(), Some("Unset"));
    assert_eq!(
        rendered.children(rendered.index_of(scope, "unset")).count(),
        0
    );

    let stream = rendered.keyed(scope, "stream");
    assert_eq!(stream.role, "checkbox");
    assert_eq!(stream.label.as_deref(), Some("Stream responses"));
    assert!(stream.focusable);
    assert_eq!(layout(stream).gap, [4.0, 4.0]);
    let stream_index = rendered.index_of(scope, "stream");
    let stream_indicator = rendered.child_with_role(stream_index, "group");
    assert_eq!(stream_indicator.fill, tok::accent(0, false));
    assert_eq!(stream_indicator.border_color, Some(tok::accent(0, false)));
    assert_eq!(stream_indicator.radius, tok::radius::SM);
    let stream_label = rendered.child_with_text(stream_index, "Stream responses");
    assert_eq!(stream_label.text_color, Some(theme.text));

    let notify = rendered.keyed(scope, "notify");
    assert_eq!(notify.role, "checkbox");
    assert_eq!(notify.label.as_deref(), Some("Notify"));
    let notify_index = rendered.index_of(scope, "notify");
    let notify_indicator = rendered.child_with_role(notify_index, "group");
    assert_eq!(notify_indicator.fill, theme.card);
    assert_eq!(notify_indicator.border_color, Some(theme.card_border));
}

#[test]
fn accessibility_tree_exposes_control_states_values_and_popup_semantics() {
    let state = controlled_state(sample_view(), 1);
    let mut runtime = Runtime::new(
        state,
        render_controlled,
        (900.0, 1400.0),
        Env::new(false, 1.0),
    );
    let _changed = runtime.frame(0.0);
    let tree = runtime.accessibility_tree();

    let button = a11y_node_with_role_and_label(&tree.nodes, A11yRole::Button, "Send");
    assert_eq!(button.label(), Some("Send"));
    assert_eq!(button.value(), None);

    let checked =
        a11y_node_with_role_and_label(&tree.nodes, A11yRole::CheckBox, "Stream responses");
    assert_eq!(checked.toggled(), Some(Toggled::True));
    let unchecked = a11y_node_with_role_and_label(&tree.nodes, A11yRole::CheckBox, "Notify");
    assert_eq!(unchecked.toggled(), Some(Toggled::False));

    let selected = a11y_node_with_role_and_label(&tree.nodes, A11yRole::ComboBox, "Model");
    assert_eq!(selected.value(), Some("Scripted model"));
    assert_eq!(selected.has_popup(), Some(A11yHasPopup::Listbox));
    let unset = a11y_node_with_role_and_label(&tree.nodes, A11yRole::ComboBox, "Unset");
    assert!(
        unset.value().is_none_or(str::is_empty),
        "an unset select announces no selected option label"
    );
    assert_eq!(unset.has_popup(), Some(A11yHasPopup::Listbox));

    let named = a11y_node_by_label(&tree.nodes, "Name");
    assert_eq!(named.value(), Some("Ada"));
    let prompt = a11y_node_by_label(&tree.nodes, "Prompt");
    assert!(
        prompt.value().is_none_or(str::is_empty),
        "an empty controlled input announces no value"
    );

    let group = a11y_node_by_label(&tree.nodes, "Chat");
    assert_eq!(group.role(), A11yRole::Group);
    let conversation = a11y_node_by_label(&tree.nodes, "Conversation");
    assert_eq!(conversation.role(), A11yRole::Region);
    let empty = a11y_node_by_label(&tree.nodes, "Empty conversation");
    assert_eq!(empty.role(), A11yRole::Region);
}

#[test]
fn style_tokens_map_only_through_closed_rune_design_tokens() {
    let tree = styled_tree();
    let scope = "chat.main";
    let theme = tok::theme(false);
    let (runtime, _) = rendered_for(tree);
    let rendered = Rendered::new(&runtime);

    let stack = rendered.keyed(scope, "stack");
    assert_eq!(layout(stack).gap, [12.0, 12.0]);
    assert_eq!(layout(stack).align, FlexAlign::FlexEnd);
    assert_eq!(layout(stack).justify, FlexJustify::Center);
    assert_eq!(stack.inset, [4.0, 4.0, 4.0, 4.0]);
    assert_eq!(stack.border_color, Some(tok::accent(2, false)));

    let row = rendered.keyed(scope, "row");
    assert_eq!(layout(row).gap, [4.0, 4.0]);
    assert_eq!(layout(row).align, FlexAlign::Stretch);
    assert_eq!(layout(row).justify, FlexJustify::FlexEnd);

    let row_start = rendered.keyed(scope, "row_start");
    assert_eq!(layout(row_start).align, FlexAlign::FlexStart);
    assert_eq!(layout(row_start).justify, FlexJustify::FlexStart);

    let text = rendered.keyed(scope, "text");
    assert_eq!(text.text_color, Some(tok::accent(4, false)));
    assert_eq!(text.inset, [8.0, 8.0, 8.0, 8.0]);

    let neutral_text = rendered.keyed(scope, "neutral_text");
    assert_eq!(neutral_text.text_color, Some(theme.text));
    assert_eq!(neutral_text.inset, [0.0, 0.0, 0.0, 0.0]);

    let spacer = rendered.keyed(scope, "spacer");
    assert_eq!(spacer.fill, Color::TRANSPARENT);
    assert_eq!(spacer.border_color, None);
    assert_eq!(spacer.inset, [0.0, 0.0, 0.0, 0.0]);

    let divider = rendered.keyed(scope, "divider");
    assert_eq!(divider.border_color, Some(tok::accent(3, false)));

    let panel = rendered.keyed(scope, "panel");
    assert_eq!(panel.fill, theme.card);
    assert_eq!(panel.border_color, Some(theme.text_secondary));
    assert_eq!(panel.inset, [12.0, 12.0, 12.0, 12.0]);
    assert_eq!(panel.radius, tok::radius::MD);

    let primary = rendered.keyed(scope, "primary");
    assert_eq!(primary.fill, tok::accent(0, false));
    assert_eq!(primary.border_color, None);
    assert_eq!(
        label_text(&rendered, scope, "primary").text_color,
        Some(theme.bg)
    );

    let secondary = rendered.keyed(scope, "secondary");
    assert_eq!(secondary.fill, theme.card);
    assert_eq!(secondary.border_color, Some(tok::accent(3, false)));
    assert_eq!(
        label_text(&rendered, scope, "secondary").text_color,
        Some(tok::accent(3, false))
    );

    let ghost = rendered.keyed(scope, "ghost");
    assert_eq!(ghost.fill, Color::TRANSPARENT);
    assert_eq!(ghost.border_color, None);
    assert_eq!(
        label_text(&rendered, scope, "ghost").text_color,
        Some(tok::accent(4, false))
    );

    let default_button = rendered.keyed(scope, "default_button");
    assert_eq!(default_button.fill, theme.card);
    assert_eq!(default_button.border_color, Some(theme.card_border));
    assert_eq!(
        label_text(&rendered, scope, "default_button").text_color,
        Some(theme.text)
    );

    let field_primary = rendered.keyed(scope, "field_primary");
    assert_eq!(field_primary.fill, theme.card);
    assert_eq!(field_primary.border_color, Some(tok::accent(2, false)));
    assert_eq!(field_primary.inset, [8.0, 4.0, 8.0, 4.0]);

    let field_ghost = rendered.keyed(scope, "field_ghost");
    assert_eq!(field_ghost.fill, Color::TRANSPARENT);
    assert_eq!(field_ghost.border_color, None);

    let select = rendered.keyed(scope, "select_secondary");
    assert_eq!(select.fill, theme.card);
    assert_eq!(select.border_color, Some(tok::accent(0, false)));
    let select_index = rendered.index_of(scope, "select_secondary");
    assert_eq!(
        rendered.child_with_text(select_index, "A").text_color,
        Some(theme.text)
    );

    let checked_box = rendered.keyed(scope, "checked_box");
    assert_eq!(checked_box.inset, [12.0, 12.0, 12.0, 12.0]);
    let checked_index = rendered.index_of(scope, "checked_box");
    let checked_indicator = rendered.child_with_role(checked_index, "group");
    assert_eq!(checked_indicator.fill, tok::accent(2, false));
    assert_eq!(checked_indicator.border_color, Some(tok::accent(2, false)));

    let unchecked_box = rendered.keyed(scope, "unchecked_box");
    assert_eq!(unchecked_box.inset, [0.0, 0.0, 0.0, 0.0]);
    let unchecked_index = rendered.index_of(scope, "unchecked_box");
    let unchecked_indicator = rendered.child_with_role(unchecked_index, "group");
    assert_eq!(unchecked_indicator.fill, theme.card);
    assert_eq!(
        unchecked_indicator.border_color,
        Some(tok::accent(3, false))
    );
}

#[test]
fn mapping_accepts_a_shared_trait_object_sink() {
    let recording = Rc::new(RecordingSink::default());
    let sink: Rc<dyn UiActionSink> = recording;
    let view = sample_view();
    let mapped = map_view(&view, &sink, UiAppearance::Light);
    assert_eq!(mapped.tree().key_ref(), Some("freya:chat.main:root"));
    let snapshot = UiSnapshot::new(AppInstanceId::for_test(2), 4, vec![view]);
    let mapped = map_snapshot(&snapshot, &sink, UiAppearance::Dark);
    assert_eq!(mapped.revision(), 4);
    assert_eq!(mapped.views().len(), 1);
}

#[test]
fn dark_appearance_selects_dark_rune_theme_tokens() {
    let tree = UiTree::new(UiNode::Column {
        key: key("root"),
        label: None,
        style: UiStyle::default(),
        children: vec![
            text_node("text", "Dark"),
            UiNode::Button {
                key: key("button"),
                label: "Go".to_owned(),
                action: token(1),
                draft_input: None,
                style: UiStyle {
                    variant: Some(UiVariant::Primary),
                    ..UiStyle::default()
                },
            },
        ],
    });
    let view = UiViewSnapshot::new(UiContributionId::new("chat.main"), UiSlot::Main, None, tree);
    let state = ViewState {
        view,
        actions: Rc::new(RecordingSink::default()),
        appearance: UiAppearance::Dark,
    };
    let runtime = render_runtime(state);
    let rendered = Rendered::new(&runtime);
    let dark = tok::theme(true);
    assert_eq!(
        rendered.keyed("chat.main", "text").text_color,
        Some(dark.text)
    );
    assert_eq!(
        rendered.keyed("chat.main", "button").fill,
        tok::accent(0, true)
    );
    assert_ne!(dark.text, tok::theme(false).text);
}

#[test]
fn action_handlers_emit_requests_with_opaque_tokens_and_input_values() {
    let state = ViewState::new(UiViewSnapshot::new(
        UiContributionId::new("actions.main"),
        UiSlot::Main,
        None,
        action_tree(),
    ));
    let actions = Rc::clone(&state.actions);
    let mut runtime = render_runtime(state);
    let scope = "actions.main";
    assert!(
        actions.take().is_empty(),
        "rendering must not submit actions"
    );

    click(&mut runtime, &scoped_key(scope, "save"));
    assert_request(
        &actions,
        token(101),
        HostValue::map(std::iter::empty::<(String, HostValue)>()),
        "button",
    );

    click(&mut runtime, &scoped_key(scope, "empty_input"));
    assert_request(
        &actions,
        token(102),
        HostValue::map([("value".to_owned(), HostValue::String(String::new()))]),
        "empty text input",
    );

    click(&mut runtime, &scoped_key(scope, "text_input"));
    assert_request(
        &actions,
        token(103),
        HostValue::map([("value".to_owned(), HostValue::String("Ada".to_owned()))]),
        "text input with a value",
    );

    click(&mut runtime, &scoped_key(scope, "selected_select"));
    assert_request(
        &actions,
        token(104),
        HostValue::map([(
            "selected".to_owned(),
            HostValue::String("scripted/model".to_owned()),
        )]),
        "select with a selection",
    );

    click(&mut runtime, &scoped_key(scope, "empty_select"));
    assert_request(
        &actions,
        token(105),
        HostValue::map([("selected".to_owned(), HostValue::String(String::new()))]),
        "select without a selection",
    );

    click(&mut runtime, &scoped_key(scope, "checked_box"));
    assert_request(
        &actions,
        token(106),
        HostValue::map([("checked".to_owned(), HostValue::Bool(false))]),
        "checked checkbox toggles off",
    );

    click(&mut runtime, &scoped_key(scope, "unchecked_box"));
    assert_request(
        &actions,
        token(107),
        HostValue::map([("checked".to_owned(), HostValue::Bool(true))]),
        "unchecked checkbox toggles on",
    );
}

fn assert_request(
    actions: &RecordingSink,
    expected_token: UiActionToken,
    expected_values: HostValue,
    context: &str,
) {
    let requests = actions.take();
    assert_eq!(requests.len(), 1, "{context}: expected exactly one request");
    let request = &requests[0];
    assert_eq!(request.token(), expected_token, "{context}: token mismatch");
    assert_eq!(
        request.values(),
        &expected_values,
        "{context}: input values mismatch"
    );
}

struct ComposedState {
    snapshot: UiSnapshot,
    actions: Rc<RecordingSink>,
}

fn render_composed(state: &ComposedState, _: &mut Cx<ComposedState>) -> El {
    let mapped = map_snapshot(&state.snapshot, &state.actions, UiAppearance::Light);
    col().children(mapped.into_views().into_iter().map(|view| view.into_tree()))
}

#[test]
fn snapshot_mapping_preserves_view_slots_and_scopes_colliding_keys() {
    let instance = AppInstanceId::for_test(7);
    let view = |id: &str, slot: UiSlot, title: Option<&str>, label: &str, action: u64| {
        UiViewSnapshot::new(
            UiContributionId::from(id),
            slot,
            title.map(str::to_owned),
            UiTree::new(UiNode::Column {
                key: key("root"),
                label: Some(label.to_owned()),
                style: UiStyle::default(),
                children: vec![UiNode::Button {
                    key: key("send"),
                    label: label.to_owned(),
                    action: token(action),
                    draft_input: None,
                    style: UiStyle::default(),
                }],
            }),
        )
    };
    let snapshot = UiSnapshot::new(
        instance.clone(),
        9,
        vec![
            view("alpha.main", UiSlot::Main, Some("Alpha"), "Alpha", 201),
            view("zeta.panel", UiSlot::Sidebar, None, "Zeta", 202),
            view("weird%:view", UiSlot::Panel, Some("Weird"), "Weird", 203),
        ],
    );

    let actions = Rc::new(RecordingSink::default());
    let mapped = map_snapshot(&snapshot, &actions, UiAppearance::Light);
    assert_eq!(mapped.protocol_version(), UiProtocolVersion::CURRENT);
    assert_eq!(mapped.instance_id(), &instance);
    assert_eq!(mapped.revision(), 9);
    assert_eq!(mapped.views().len(), 3);

    let expected = [
        (
            "alpha.main",
            UiSlot::Main,
            Some("Alpha"),
            "freya:alpha.main:root",
        ),
        ("zeta.panel", UiSlot::Sidebar, None, "freya:zeta.panel:root"),
        (
            "weird%:view",
            UiSlot::Panel,
            Some("Weird"),
            "freya:weird%25%3Aview:root",
        ),
    ];
    for (mapped_view, (id, slot, title, root_key)) in mapped.views().iter().zip(expected) {
        assert_eq!(mapped_view.contribution_id().as_str(), id);
        assert_eq!(mapped_view.slot(), slot);
        assert_eq!(mapped_view.title(), title);
        assert_eq!(mapped_view.tree().key_ref(), Some(root_key));
    }

    let main_ids: Vec<&str> = mapped
        .views_in_slot(UiSlot::Main)
        .map(|view| view.contribution_id().as_str())
        .collect();
    assert_eq!(main_ids, vec!["alpha.main"]);
    let sidebar_ids: Vec<&str> = mapped
        .views_in_slot(UiSlot::Sidebar)
        .map(|view| view.contribution_id().as_str())
        .collect();
    assert_eq!(sidebar_ids, vec!["zeta.panel"]);
    let panel_ids: Vec<&str> = mapped
        .views_in_slot(UiSlot::Panel)
        .map(|view| view.contribution_id().as_str())
        .collect();
    assert_eq!(panel_ids, vec!["weird%:view"]);
    assert_eq!(mapped.views_in_slot(UiSlot::Status).count(), 0);

    let into_views = mapped.into_views();
    assert_eq!(into_views.len(), 3);

    let actions = Rc::new(RecordingSink::default());
    let mut runtime = Runtime::new(
        ComposedState {
            snapshot,
            actions: Rc::clone(&actions),
        },
        render_composed,
        (900.0, 1400.0),
        Env::new(false, 1.0),
    );
    runtime.frame(0.0);

    let elements = runtime.elements();
    let mut keys = Vec::new();
    for element in &elements {
        if let Some(element_key) = &element.key {
            keys.push(element_key.clone());
        }
    }
    let unique: std::collections::BTreeSet<&str> = keys.iter().map(String::as_str).collect();
    assert_eq!(
        unique.len(),
        keys.len(),
        "composed views must not collide on Rune keys"
    );
    for expected_key in [
        "freya:alpha.main:root",
        "freya:alpha.main:send",
        "freya:zeta.panel:root",
        "freya:zeta.panel:send",
        "freya:weird%25%3Aview:root",
        "freya:weird%25%3Aview:send",
    ] {
        assert!(
            unique.contains(expected_key),
            "composed tree must contain scoped key {expected_key}"
        );
    }

    if let Err(error) = runtime.try_click("freya:alpha.main:send") {
        panic!("clicking alpha send failed: {error:?}");
    }
    assert_request(
        &actions,
        token(201),
        HostValue::map(std::iter::empty::<(String, HostValue)>()),
        "alpha button",
    );
    if let Err(error) = runtime.try_click("freya:zeta.panel:send") {
        panic!("clicking zeta send failed: {error:?}");
    }
    assert_request(
        &actions,
        token(202),
        HostValue::map(std::iter::empty::<(String, HostValue)>()),
        "zeta button",
    );
}

struct ControlledState {
    view: UiViewSnapshot,
    actions: Rc<RecordingSink>,
    presentation: PresentationState,
}

impl PresentationStateHost for ControlledState {
    fn presentation_state(&self) -> &PresentationState {
        &self.presentation
    }

    fn presentation_state_mut(&mut self) -> &mut PresentationState {
        &mut self.presentation
    }
}

fn controlled_key(scope: &str, node_key: &str) -> String {
    scoped_node_key(&UiContributionId::from(scope), node_key)
}

fn controlled_view(tree: UiTree) -> UiViewSnapshot {
    UiViewSnapshot::new(
        UiContributionId::new("controlled.main"),
        UiSlot::Main,
        None,
        tree,
    )
}

fn controlled_state(view: UiViewSnapshot, revision: u64) -> ControlledState {
    let snapshot = UiSnapshot::new(AppInstanceId::for_test(1), revision, vec![view.clone()]);
    let mut presentation = PresentationState::default();
    presentation.reconcile(Some(&snapshot));
    ControlledState {
        view,
        actions: Rc::new(RecordingSink::default()),
        presentation,
    }
}

fn render_controlled(state: &ControlledState, _: &mut Cx<ControlledState>) -> El {
    map_view_with_state(&state.view, &state.actions, UiAppearance::Light, state).into_tree()
}

fn controlled_runtime(state: ControlledState) -> (Runtime<ControlledState>, Rc<RecordingSink>) {
    let actions = Rc::clone(&state.actions);
    let mut runtime = Runtime::new(
        state,
        render_controlled,
        (900.0, 1400.0),
        Env::new(false, 1.0),
    );
    let _changed = runtime.frame(0.0);
    (runtime, actions)
}

fn apply_controlled_view(
    runtime: &mut Runtime<ControlledState>,
    view: UiViewSnapshot,
    revision: u64,
) {
    let snapshot = UiSnapshot::new(AppInstanceId::for_test(1), revision, vec![view.clone()]);
    runtime.update(|state, _| {
        state.view = view;
        state.presentation.reconcile(Some(&snapshot));
    });
    let _changed = runtime.frame(0.0);
}

fn element_by_key<'a>(elements: &'a [ElementInfo], key: &str) -> &'a ElementInfo {
    match elements
        .iter()
        .find(|element| element.key.as_deref() == Some(key))
    {
        Some(element) => element,
        None => panic!("missing keyed element {key}"),
    }
}

fn focused_input<'a>(
    runtime: &'a Runtime<ControlledState>,
    key: &str,
) -> &'a super::TextInputState {
    match runtime.state.presentation.text_input(key) {
        Some(input) => input,
        None => panic!("missing controlled text input state for {key}"),
    }
}

fn controlled_action_tree(
    button_token: u64,
    prompt_token: u64,
    select_token: u64,
    checkbox_token: u64,
) -> UiTree {
    controlled_action_tree_values(
        button_token,
        prompt_token,
        select_token,
        checkbox_token,
        "a",
        true,
    )
}

fn controlled_action_tree_values(
    button_token: u64,
    prompt_token: u64,
    select_token: u64,
    checkbox_token: u64,
    selected: &str,
    checked: bool,
) -> UiTree {
    UiTree::new(UiNode::Column {
        key: key("root"),
        label: None,
        style: UiStyle::default(),
        children: vec![
            UiNode::Button {
                key: key("button"),
                label: "Send".to_owned(),
                action: token(button_token),
                draft_input: None,
                style: UiStyle::default(),
            },
            UiNode::TextInput {
                key: key("prompt"),
                label: "Prompt".to_owned(),
                value: Some("Ada".to_owned()),
                placeholder: Some("Write".to_owned()),
                action: token(prompt_token),
                style: UiStyle::default(),
            },
            UiNode::Select {
                key: key("model"),
                label: "Model".to_owned(),
                options: vec![UiOption::new("a", "A"), UiOption::new("b", "B")],
                selected: Some(selected.to_owned()),
                action: token(select_token),
                style: UiStyle::default(),
            },
            UiNode::Checkbox {
                key: key("stream"),
                label: "Stream".to_owned(),
                checked,
                action: token(checkbox_token),
                style: UiStyle::default(),
            },
        ],
    })
}

#[test]
fn controlled_text_input_edits_draft_and_submits_current_text_once_per_revision() {
    let view = controlled_view(controlled_action_tree(201, 202, 203, 204));
    let (mut runtime, actions) = controlled_runtime(controlled_state(view, 1));
    let prompt_key = controlled_key("controlled.main", "prompt");
    let elements = runtime.elements();
    let field = element_by_key(&elements, &prompt_key);
    assert_eq!(field.role, "textbox");
    assert_eq!(field.label.as_deref(), Some("Prompt"));
    assert!(field.focusable);

    if let Err(error) = runtime.try_click(&prompt_key) {
        panic!("focusing the controlled text input failed: {error:?}");
    }
    let _changed = runtime.frame(0.0);
    assert_eq!(runtime.presented_focus_key(), Some(prompt_key.as_str()));
    assert!(focused_input(&runtime, &prompt_key).is_focused());

    runtime.key(KeyEvent {
        key: Key::Text("!".to_owned()),
        mods: Mods::default(),
    });
    let _changed = runtime.frame(0.0);
    let draft = focused_input(&runtime, &prompt_key).text().to_owned();
    assert_eq!(draft, "Ada!");
    assert_eq!(focused_input(&runtime, &prompt_key).selection(), (4, 4));
    assert!(
        actions.take().is_empty(),
        "local edits must not dispatch an action per keystroke"
    );

    runtime.key(KeyEvent::from(Key::Enter));
    let _changed = runtime.frame(0.0);
    assert_request(
        &actions,
        token(202),
        HostValue::map([("value".to_owned(), HostValue::String("Ada!".to_owned()))]),
        "controlled text input submit",
    );
    let tree = runtime.accessibility_tree();
    let prompt = a11y_node_by_label(&tree.nodes, "Prompt");
    assert_eq!(prompt.role(), A11yRole::TextInput);
    assert_eq!(prompt.value(), Some("Ada!"));

    runtime.key(KeyEvent::from(Key::Enter));
    let _changed = runtime.frame(0.0);
    assert!(
        actions.take().is_empty(),
        "a second submit for the same snapshot revision must not double-dispatch"
    );
    assert_eq!(runtime.presented_focus_key(), Some(prompt_key.as_str()));
}

#[test]
fn controlled_text_input_rejects_an_oversized_draft_without_dispatching() {
    let view = controlled_view(controlled_action_tree(201, 202, 203, 204));
    let (mut runtime, actions) = controlled_runtime(controlled_state(view, 1));
    let prompt_key = controlled_key("controlled.main", "prompt");
    if let Err(error) = runtime.try_click(&prompt_key) {
        panic!("focusing the controlled text input failed: {error:?}");
    }
    let _changed = runtime.frame(0.0);

    let oversized = "x".repeat(MAX_CONTROLLED_TEXT_INPUT_BYTES + 1);
    runtime.update(|state, _| {
        if let Some(edit) = state.presentation.text_edit_mut(&prompt_key) {
            edit.replace_text(&oversized);
        }
    });
    let _changed = runtime.frame(0.0);
    runtime.key(KeyEvent::from(Key::Enter));
    let _changed = runtime.frame(0.0);
    assert!(
        actions.take().is_empty(),
        "an oversized controlled draft must be rejected without calling the sink"
    );
    assert_eq!(
        focused_input(&runtime, &prompt_key).text().len(),
        MAX_CONTROLLED_TEXT_INPUT_BYTES + 1,
        "the rejected draft must stay in the local editor"
    );

    runtime.update(|state, _| {
        if let Some(edit) = state.presentation.text_edit_mut(&prompt_key) {
            edit.replace_text("ok");
        }
    });
    let _changed = runtime.frame(0.0);
    runtime.key(KeyEvent::from(Key::Enter));
    let _changed = runtime.frame(0.0);
    assert_request(
        &actions,
        token(202),
        HostValue::map([("value".to_owned(), HostValue::String("ok".to_owned()))]),
        "a bounded draft still submits after an oversized rejection",
    );
}

#[test]
fn controlled_text_input_preserves_focus_selection_and_draft_across_snapshot_refresh() {
    let view = controlled_view(controlled_action_tree(201, 202, 203, 204));
    let (mut runtime, actions) = controlled_runtime(controlled_state(view, 1));
    let prompt_key = controlled_key("controlled.main", "prompt");
    if let Err(error) = runtime.try_click(&prompt_key) {
        panic!("focusing the controlled text input failed: {error:?}");
    }
    let _changed = runtime.frame(0.0);
    runtime.key(KeyEvent {
        key: Key::Text("!".to_owned()),
        mods: Mods::default(),
    });
    runtime.key(KeyEvent {
        key: Key::Left,
        mods: Mods::SHIFT,
    });
    let _changed = runtime.frame(0.0);
    let selection_before = focused_input(&runtime, &prompt_key).selection();
    assert_eq!(focused_input(&runtime, &prompt_key).text(), "Ada!");
    assert!(
        focused_input(&runtime, &prompt_key).edit().selected() == "!",
        "shift-left must select the last character"
    );

    // The same semantic value on a newer revision and token must not reset the
    // local draft, focus or selection, and the new tree token is used.
    let refreshed = controlled_view(UiTree::new(UiNode::Column {
        key: key("root"),
        label: None,
        style: UiStyle::default(),
        children: vec![
            UiNode::Text {
                key: key("status"),
                text: "revision 2".to_owned(),
                style: UiStyle::default(),
            },
            UiNode::TextInput {
                key: key("prompt"),
                label: "Prompt".to_owned(),
                value: Some("Ada".to_owned()),
                placeholder: Some("Write".to_owned()),
                action: token(212),
                style: UiStyle::default(),
            },
        ],
    }));
    apply_controlled_view(&mut runtime, refreshed, 2);
    assert_eq!(runtime.presented_focus_key(), Some(prompt_key.as_str()));
    assert_eq!(focused_input(&runtime, &prompt_key).text(), "Ada!");
    assert_eq!(
        focused_input(&runtime, &prompt_key).selection(),
        selection_before
    );
    assert!(focused_input(&runtime, &prompt_key).is_focused());

    runtime.key(KeyEvent::from(Key::Enter));
    let _changed = runtime.frame(0.0);
    assert_request(
        &actions,
        token(212),
        HostValue::map([("value".to_owned(), HostValue::String("Ada!".to_owned()))]),
        "submit after refresh uses the new snapshot token",
    );
}

#[test]
fn controlled_text_input_reconciles_external_values_removal_and_key_changes() {
    let view = controlled_view(controlled_action_tree(201, 202, 203, 204));
    let (mut runtime, _actions) = controlled_runtime(controlled_state(view, 1));
    let prompt_key = controlled_key("controlled.main", "prompt");
    runtime.update(|state, _| {
        if let Some(edit) = state.presentation.text_edit_mut(&prompt_key) {
            edit.set_selection(1, 2);
        }
    });
    let _changed = runtime.frame(0.0);

    let external_view = |value: &str, prompt_key_name: &str, token_value: u64| {
        controlled_view(UiTree::new(UiNode::TextInput {
            key: key(prompt_key_name),
            label: "Prompt".to_owned(),
            value: Some(value.to_owned()),
            placeholder: None,
            action: token(token_value),
            style: UiStyle::default(),
        }))
    };

    // A clean draft adopts an external semantic change and preserves the
    // selection offsets clamped to the new text.
    apply_controlled_view(&mut runtime, external_view("Grace", "prompt", 302), 2);
    let input = focused_input(&runtime, &prompt_key);
    assert_eq!(input.text(), "Grace");
    assert_eq!(input.selection(), (1, 2));
    assert_eq!(input.semantic_value(), Some("Grace"));
    let tree = runtime.accessibility_tree();
    let prompt = a11y_node_by_label(&tree.nodes, "Prompt");
    assert_eq!(
        prompt.value(),
        Some("Grace"),
        "the rendered text input must reflect the reconciled external value"
    );

    // A divergent local draft wins over an external change.
    runtime.update(|state, _| {
        if let Some(edit) = state.presentation.text_edit_mut(&prompt_key) {
            edit.replace_text("Grace!");
        }
    });
    let _changed = runtime.frame(0.0);
    apply_controlled_view(&mut runtime, external_view("External", "prompt", 303), 3);
    let input = focused_input(&runtime, &prompt_key);
    assert_eq!(input.text(), "Grace!");
    assert_eq!(input.semantic_value(), Some("External"));

    // A snapshot matching the draft makes the field clean again, so a later
    // external change applies.
    apply_controlled_view(&mut runtime, external_view("Grace!", "prompt", 304), 4);
    assert_eq!(focused_input(&runtime, &prompt_key).text(), "Grace!");
    apply_controlled_view(&mut runtime, external_view("Server", "prompt", 305), 5);
    assert_eq!(focused_input(&runtime, &prompt_key).text(), "Server");

    // Removing the node drops its editor state.
    apply_controlled_view(
        &mut runtime,
        controlled_view(UiTree::new(UiNode::Column {
            key: key("root"),
            label: None,
            style: UiStyle::default(),
            children: vec![UiNode::Button {
                key: key("button"),
                label: "Send".to_owned(),
                action: token(306),
                draft_input: None,
                style: UiStyle::default(),
            }],
        })),
        6,
    );
    runtime.settle_all();
    let _changed = runtime.frame(0.0);
    assert!(runtime.state.presentation.text_input(&prompt_key).is_none());
    assert!(runtime
        .elements()
        .iter()
        .all(|element| element.key.as_deref() != Some(prompt_key.as_str())));

    // A changed node key starts a fresh editor from the new snapshot value.
    apply_controlled_view(&mut runtime, external_view("New", "prompt2", 307), 7);
    let new_key = controlled_key("controlled.main", "prompt2");
    assert!(runtime.state.presentation.text_input(&prompt_key).is_none());
    assert_eq!(
        runtime
            .state
            .presentation
            .text_input(&new_key)
            .map(|input| input.text().to_owned()),
        Some("New".to_owned())
    );
}

#[test]
fn controlled_text_input_defers_snapshot_values_while_ime_is_composing() {
    let view = controlled_view(controlled_action_tree(201, 202, 203, 204));
    let (mut runtime, _actions) = controlled_runtime(controlled_state(view, 1));
    let prompt_key = controlled_key("controlled.main", "prompt");
    if let Err(error) = runtime.try_click(&prompt_key) {
        panic!("focusing the controlled text input failed: {error:?}");
    }
    let _changed = runtime.frame(0.0);
    runtime.ime(Ime::Preedit("に".to_owned(), Some((0, 3)), Vec::new()));
    let _changed = runtime.frame(0.0);
    assert_eq!(
        runtime.focused_preedit(),
        Some(("に", Some((0, 3)))),
        "the IME preedit must reach the focused controlled input"
    );
    assert!(focused_input(&runtime, &prompt_key).is_composing());
    assert_eq!(focused_input(&runtime, &prompt_key).text(), "Ada");

    let changed = controlled_view(UiTree::new(UiNode::TextInput {
        key: key("prompt"),
        label: "Prompt".to_owned(),
        value: Some("External".to_owned()),
        placeholder: None,
        action: token(402),
        style: UiStyle::default(),
    }));
    apply_controlled_view(&mut runtime, changed, 2);
    assert_eq!(
        runtime.focused_preedit(),
        Some(("に", Some((0, 3)))),
        "a snapshot refresh must not interrupt an active IME composition"
    );
    assert!(focused_input(&runtime, &prompt_key).is_composing());
    assert_eq!(focused_input(&runtime, &prompt_key).text(), "Ada");
    assert_eq!(runtime.presented_focus_key(), Some(prompt_key.as_str()));

    runtime.ime(Ime::Commit("日".to_owned()));
    let _changed = runtime.frame(0.0);
    assert_eq!(focused_input(&runtime, &prompt_key).text(), "Ada日");
    assert!(!focused_input(&runtime, &prompt_key).is_composing());

    // The committed user draft wins over the deferred external value.
    let next = controlled_view(UiTree::new(UiNode::TextInput {
        key: key("prompt"),
        label: "Prompt".to_owned(),
        value: Some("External".to_owned()),
        placeholder: None,
        action: token(403),
        style: UiStyle::default(),
    }));
    apply_controlled_view(&mut runtime, next, 3);
    assert_eq!(focused_input(&runtime, &prompt_key).text(), "Ada日");
    assert_eq!(
        focused_input(&runtime, &prompt_key).semantic_value(),
        Some("External")
    );
}

#[test]
fn controlled_text_input_applies_deferred_external_value_after_composition_cancels() {
    let view = controlled_view(UiTree::new(UiNode::TextInput {
        key: key("prompt"),
        label: "Prompt".to_owned(),
        value: Some("Ada".to_owned()),
        placeholder: None,
        action: token(501),
        style: UiStyle::default(),
    }));
    let (mut runtime, _actions) = controlled_runtime(controlled_state(view, 1));
    let prompt_key = controlled_key("controlled.main", "prompt");
    if let Err(error) = runtime.try_click(&prompt_key) {
        panic!("focusing the controlled text input failed: {error:?}");
    }
    let _changed = runtime.frame(0.0);
    runtime.ime(Ime::Preedit("x".to_owned(), Some((0, 1)), Vec::new()));
    let _changed = runtime.frame(0.0);
    let changed = controlled_view(UiTree::new(UiNode::TextInput {
        key: key("prompt"),
        label: "Prompt".to_owned(),
        value: Some("External".to_owned()),
        placeholder: None,
        action: token(502),
        style: UiStyle::default(),
    }));
    apply_controlled_view(&mut runtime, changed, 2);
    assert!(focused_input(&runtime, &prompt_key).is_composing());
    assert_eq!(focused_input(&runtime, &prompt_key).text(), "Ada");

    runtime.ime(Ime::Preedit(String::new(), None, Vec::new()));
    let _changed = runtime.frame(0.0);
    assert!(!focused_input(&runtime, &prompt_key).is_composing());
    assert_eq!(focused_input(&runtime, &prompt_key).text(), "Ada");

    let next = controlled_view(UiTree::new(UiNode::TextInput {
        key: key("prompt"),
        label: "Prompt".to_owned(),
        value: Some("External".to_owned()),
        placeholder: None,
        action: token(503),
        style: UiStyle::default(),
    }));
    apply_controlled_view(&mut runtime, next, 3);
    assert_eq!(focused_input(&runtime, &prompt_key).text(), "External");
    assert_eq!(
        focused_input(&runtime, &prompt_key).semantic_value(),
        Some("External")
    );
}

#[test]
fn controlled_button_with_declared_draft_input_submits_current_draft_and_keeps_it_until_accepted() {
    let tree = UiTree::new(UiNode::Column {
        key: key("root"),
        label: None,
        style: UiStyle::default(),
        children: vec![
            UiNode::TextInput {
                key: key("prompt"),
                label: "Prompt".to_owned(),
                value: Some("Ada".to_owned()),
                placeholder: None,
                action: token(401),
                style: UiStyle::default(),
            },
            UiNode::Button {
                key: key("send"),
                label: "Send".to_owned(),
                action: token(402),
                draft_input: Some(key("prompt")),
                style: UiStyle::default(),
            },
        ],
    });
    let view = controlled_view(tree.clone());
    let (mut runtime, actions) = controlled_runtime(controlled_state(view, 1));
    let prompt_key = controlled_key("controlled.main", "prompt");
    let button_key = controlled_key("controlled.main", "send");
    click(&mut runtime, &prompt_key);
    let _changed = runtime.frame(0.0);
    runtime.key(KeyEvent {
        key: Key::Text("!".to_owned()),
        mods: Mods::default(),
    });
    let _changed = runtime.frame(0.0);
    assert_eq!(focused_input(&runtime, &prompt_key).text(), "Ada!");

    click(&mut runtime, &button_key);
    assert_request(
        &actions,
        token(402),
        HostValue::map([("value".to_owned(), HostValue::String("Ada!".to_owned()))]),
        "button declared draft input",
    );
    assert_eq!(
        runtime.state.presentation.pending_action(&button_key),
        Some(token(402))
    );

    // Settlement reconciles a still-matching submitted draft with the latest
    // committed semantic value.
    let accepted = controlled_view(tree);
    let snapshot = UiSnapshot::new(AppInstanceId::for_test(1), 2, vec![accepted.clone()]);
    runtime.update(|state, _| {
        state.view = accepted;
        state.presentation.reconcile(Some(&snapshot));
        state.presentation.settle_submitted_draft(token(402));
    });
    let _changed = runtime.frame(0.0);
    assert_eq!(
        focused_input(&runtime, &prompt_key).text(),
        "Ada",
        "an accepted snapshot clears a submitted draft that still matched the submitted text"
    );
}

#[test]
fn presented_submitted_draft_survives_unrelated_refreshes_and_rejections() {
    fn prompt_view(value: &str, token_value: u64) -> UiViewSnapshot {
        controlled_view(UiTree::new(UiNode::TextInput {
            key: key("prompt"),
            label: "Prompt".to_owned(),
            value: Some(value.to_owned()),
            placeholder: None,
            action: token(token_value),
            style: UiStyle::default(),
        }))
    }
    let instance = AppInstanceId::for_test(1);
    let first = UiSnapshot::new(instance.clone(), 1, vec![prompt_view("", 501)]);
    let mut state = PresentationState::default();
    state.reconcile(Some(&first));
    let prompt_key = controlled_key("controlled.main", "prompt");
    if let Some(edit) = state.text_edit_mut(&prompt_key) {
        edit.replace_text("hello");
    }
    state.mark_submitted_draft(token(601), prompt_key.clone(), "hello".to_owned());

    // An unrelated refresh does not clear the draft before the action settles.
    let unrelated = UiSnapshot::new(instance.clone(), 2, vec![prompt_view("", 502)]);
    state.reconcile(Some(&unrelated));
    assert_eq!(
        state.text_input(&prompt_key).map(|i| i.text()),
        Some("hello")
    );

    // A rejection that preserves the draft in the snapshot keeps the local draft.
    let rejected = UiSnapshot::new(instance.clone(), 3, vec![prompt_view("hello", 503)]);
    state.reconcile(Some(&rejected));
    state.settle_submitted_draft(token(601));
    assert_eq!(
        state.text_input(&prompt_key).map(|i| i.text()),
        Some("hello")
    );

    // A later accepted submit that clears the semantic value clears the draft.
    if let Some(edit) = state.text_edit_mut(&prompt_key) {
        edit.replace_text("hello");
    }
    state.mark_submitted_draft(token(602), prompt_key.clone(), "hello".to_owned());
    let cleared = UiSnapshot::new(instance, 4, vec![prompt_view("", 504)]);
    state.reconcile(Some(&cleared));
    state.settle_submitted_draft(token(602));
    assert_eq!(state.text_input(&prompt_key).map(|i| i.text()), Some(""));
}

#[test]
fn controlled_select_popup_opens_lists_options_and_selects_by_pointer_and_keyboard() {
    let view = controlled_view(controlled_action_tree(201, 202, 203, 204));
    let (mut runtime, actions) = controlled_runtime(controlled_state(view, 1));
    let model_key = controlled_key("controlled.main", "model");
    let listbox_key = format!("{model_key}:listbox");
    let option_a = format!("{model_key}:option:a");
    let option_b = format!("{model_key}:option:b");

    let tree = runtime.accessibility_tree();
    let combo = a11y_node_with_role_and_label(&tree.nodes, A11yRole::ComboBox, "Model");
    assert_eq!(combo.value(), Some("A"));
    assert_eq!(combo.has_popup(), Some(A11yHasPopup::Listbox));
    assert_eq!(combo.is_expanded(), Some(false));
    assert!(actions.take().is_empty());

    // Pointer open lists options without dispatching the declared action.
    click(&mut runtime, &model_key);
    let _changed = runtime.frame(0.0);
    assert!(actions.take().is_empty());
    assert!(runtime.state.presentation.select_open(&model_key));
    assert_eq!(
        runtime.state.presentation.select_highlighted(&model_key),
        Some(0)
    );
    let elements = runtime.elements();
    assert_eq!(element_by_key(&elements, &model_key).expanded, Some(true));
    assert_eq!(element_by_key(&elements, &listbox_key).role, "listbox");
    assert_eq!(element_by_key(&elements, &option_a).role, "option");
    assert_eq!(element_by_key(&elements, &option_b).role, "option");
    assert_eq!(
        runtime.presented_focus_key(),
        Some(option_a.as_str()),
        "modal initial focus lands on the highlighted selected option"
    );
    let tree = runtime.accessibility_tree();
    let combo = a11y_node_with_role_and_label(&tree.nodes, A11yRole::ComboBox, "Model");
    assert_eq!(combo.is_expanded(), Some(true));
    a11y_node_with_role_and_label(&tree.nodes, A11yRole::ListBox, "Model options");
    let option_node_a = a11y_node_with_role_and_label(&tree.nodes, A11yRole::ListBoxOption, "A");
    let option_node_b = a11y_node_with_role_and_label(&tree.nodes, A11yRole::ListBoxOption, "B");
    assert_eq!(option_node_a.is_selected(), Some(true));
    assert_eq!(option_node_b.is_selected(), Some(false));

    // Pointer option click dispatches that option's value and closes the popup.
    click(&mut runtime, &option_b);
    let _changed = runtime.frame(0.0);
    assert_request(
        &actions,
        token(203),
        HostValue::map([("selected".to_owned(), HostValue::String("b".to_owned()))]),
        "pointer option selection",
    );
    assert!(!runtime.state.presentation.select_open(&model_key));
    let elements = runtime.elements();
    assert_eq!(element_by_key(&elements, &model_key).expanded, Some(false));
    assert!(
        elements
            .iter()
            .all(|element| element.key.as_deref() != Some(listbox_key.as_str()) || element.exiting),
        "closing the select removes its listbox"
    );

    // The next controlled snapshot carries the new committed selection and
    // fresh action token.
    let updated = controlled_view(controlled_action_tree_values(211, 212, 213, 214, "b", true));
    apply_controlled_view(&mut runtime, updated, 2);
    let _changed = runtime.frame(0.0);
    let tree = runtime.accessibility_tree();
    let combo = a11y_node_with_role_and_label(&tree.nodes, A11yRole::ComboBox, "Model");
    assert_eq!(combo.value(), Some("B"));

    // Escape closes without dispatching and returns focus to the trigger.
    click(&mut runtime, &model_key);
    let _changed = runtime.frame(0.0);
    assert!(runtime.state.presentation.select_open(&model_key));
    runtime.key(KeyEvent::from(Key::Escape));
    let _changed = runtime.frame(0.0);
    assert!(actions.take().is_empty());
    assert!(!runtime.state.presentation.select_open(&model_key));
    assert_eq!(runtime.presented_focus_key(), Some(model_key.as_str()));

    // Keyboard open (Space), arrow to another option, Enter selects it with
    // the refreshed token.
    runtime.key(KeyEvent {
        key: Key::Text(" ".to_owned()),
        mods: Mods::default(),
    });
    let _changed = runtime.frame(0.0);
    assert!(runtime.state.presentation.select_open(&model_key));
    assert_eq!(
        runtime.state.presentation.select_highlighted(&model_key),
        Some(1)
    );
    assert_eq!(runtime.presented_focus_key(), Some(option_b.as_str()));
    runtime.key(KeyEvent::from(Key::Down));
    let _changed = runtime.frame(0.0);
    assert_eq!(
        runtime.state.presentation.select_highlighted(&model_key),
        Some(0)
    );
    assert_eq!(runtime.presented_focus_key(), Some(option_a.as_str()));
    runtime.key(KeyEvent::from(Key::Enter));
    let _changed = runtime.frame(0.0);
    assert_request(
        &actions,
        token(213),
        HostValue::map([("selected".to_owned(), HostValue::String("a".to_owned()))]),
        "keyboard option selection",
    );
    assert!(!runtime.state.presentation.select_open(&model_key));
}

#[test]
fn controlled_controls_reconcile_snapshot_state_and_guard_duplicate_or_stale_actions() {
    let view = controlled_view(controlled_action_tree(201, 202, 203, 204));
    let (mut runtime, actions) = controlled_runtime(controlled_state(view, 1));
    let button_key = controlled_key("controlled.main", "button");
    let model_key = controlled_key("controlled.main", "model");
    let stream_key = controlled_key("controlled.main", "stream");

    click(&mut runtime, &button_key);
    assert_request(
        &actions,
        token(201),
        HostValue::map(std::iter::empty::<(String, HostValue)>()),
        "controlled button",
    );
    click(&mut runtime, &button_key);
    assert!(
        actions.take().is_empty(),
        "the same revision token must not dispatch twice"
    );

    click(&mut runtime, &model_key);
    let _changed = runtime.frame(0.0);
    click(&mut runtime, &format!("{model_key}:option:a"));
    assert_request(
        &actions,
        token(203),
        HostValue::map([("selected".to_owned(), HostValue::String("a".to_owned()))]),
        "controlled select",
    );

    click(&mut runtime, &stream_key);
    assert_request(
        &actions,
        token(204),
        HostValue::map([("checked".to_owned(), HostValue::Bool(false))]),
        "controlled checkbox",
    );
    let _changed = runtime.frame(0.0);
    let tree = runtime.accessibility_tree();
    let stream = a11y_node_with_role_and_label(&tree.nodes, A11yRole::CheckBox, "Stream");
    assert_eq!(
        stream.toggled(),
        Some(Toggled::False),
        "the transient optimistic checkbox value renders until the snapshot arrives"
    );
    click(&mut runtime, &stream_key);
    assert!(
        actions.take().is_empty(),
        "a pending checkbox action must not double-dispatch"
    );

    // A newer revision supplies fresh tokens and committed control values; it
    // clears pending guards and reconciles the optimistic checkbox state.
    let updated = controlled_view(controlled_action_tree_values(
        211, 212, 213, 214, "b", false,
    ));
    apply_controlled_view(&mut runtime, updated, 2);
    let _changed = runtime.frame(0.0);
    let tree = runtime.accessibility_tree();
    let stream = a11y_node_with_role_and_label(&tree.nodes, A11yRole::CheckBox, "Stream");
    assert_eq!(stream.toggled(), Some(Toggled::False));
    assert_eq!(runtime.state.presentation.pending_action(&stream_key), None);

    click(&mut runtime, &button_key);
    assert_request(
        &actions,
        token(211),
        HostValue::map(std::iter::empty::<(String, HostValue)>()),
        "updated button token",
    );
    click(&mut runtime, &stream_key);
    assert_request(
        &actions,
        token(214),
        HostValue::map([("checked".to_owned(), HostValue::Bool(true))]),
        "updated checkbox token",
    );
    click(&mut runtime, &model_key);
    let _changed = runtime.frame(0.0);
    click(&mut runtime, &format!("{model_key}:option:b"));
    assert_request(
        &actions,
        token(213),
        HostValue::map([("selected".to_owned(), HostValue::String("b".to_owned()))]),
        "updated select token and reconciled selection",
    );

    // Direct state checks cover stale tokens and diagnostic release.
    let first = UiSnapshot::new(
        AppInstanceId::for_test(9),
        1,
        vec![controlled_view(controlled_action_tree(301, 302, 303, 304))],
    );
    let second = UiSnapshot::new(
        AppInstanceId::for_test(9),
        2,
        vec![controlled_view(controlled_action_tree(311, 312, 313, 314))],
    );
    let mut state = PresentationState::default();
    state.reconcile(Some(&first));
    assert!(state.claim_action(&button_key, token(301)));
    assert!(!state.claim_action(&button_key, token(301)));
    state.reconcile(Some(&second));
    assert_eq!(state.pending_action(&button_key), None);
    assert!(
        !state.claim_action(&button_key, token(301)),
        "a stale token must be rejected after the revision changes"
    );
    assert!(state.claim_action(&button_key, token(311)));
    state.clear_pending_actions();
    assert!(state.claim_action(&button_key, token(311)));
    state.reconcile(None);
    assert!(state
        .text_input(&controlled_key("controlled.main", "prompt"))
        .is_none());
    assert!(state.instance_id().is_none());
}

// Rewrites the checkbox node in the controlled action tree to unchecked while
// keeping the tree's other values identical.
#[test]
fn controlled_scroll_offset_is_retained_across_snapshot_refresh() {
    fn scroll_view(revision: u64) -> UiViewSnapshot {
        let mut rows = Vec::new();
        for index in 0..40 {
            rows.push(UiNode::Text {
                key: key(&format!("row{index}")),
                text: format!("Row {index} revision {revision}"),
                style: UiStyle::default(),
            });
        }
        UiViewSnapshot::new(
            UiContributionId::new("controlled.scroll"),
            UiSlot::Main,
            None,
            UiTree::new(UiNode::Column {
                key: key("root"),
                label: None,
                style: UiStyle::default(),
                children: vec![UiNode::Scroll {
                    key: key("viewport"),
                    label: None,
                    style: UiStyle::default(),
                    children: rows,
                }],
            }),
        )
    }

    struct ScrollHost {
        inner: ControlledState,
    }

    impl PresentationStateHost for ScrollHost {
        fn presentation_state(&self) -> &PresentationState {
            &self.inner.presentation
        }

        fn presentation_state_mut(&mut self) -> &mut PresentationState {
            &mut self.inner.presentation
        }
    }

    fn render_scroll(state: &ScrollHost, _: &mut Cx<ScrollHost>) -> El {
        let mapped = map_view_with_state(
            &state.inner.view,
            &state.inner.actions,
            UiAppearance::Light,
            state,
        );
        col().size(320.0, 160.0).child(mapped.into_tree())
    }

    let view = scroll_view(1);
    let snapshot = UiSnapshot::new(AppInstanceId::for_test(3), 1, vec![view.clone()]);
    let mut presentation = PresentationState::default();
    presentation.reconcile(Some(&snapshot));
    let state = ScrollHost {
        inner: ControlledState {
            view,
            actions: Rc::new(RecordingSink::default()),
            presentation,
        },
    };
    let mut runtime = Runtime::new(state, render_scroll, (320.0, 160.0), Env::new(false, 1.0));
    let _changed = runtime.frame(0.0);
    let scroll_key = controlled_key("controlled.scroll", "viewport");
    let rect = element_by_key(&runtime.elements(), &scroll_key).rect;
    let center_x = rect[0] + rect[2] / 2.0;
    let center_y = rect[1] + rect[3] / 2.0;
    runtime.wheel(center_x, center_y, -240.0);
    for _ in 0..120 {
        let _changed = runtime.frame(1.0 / 60.0);
    }
    let before = match runtime.scroll_offset_f64(&scroll_key) {
        Some((_x, y)) if y > 1.0 => y,
        other => panic!("the scroll viewport did not scroll: {other:?}"),
    };

    let refreshed = scroll_view(2);
    let snapshot2 = UiSnapshot::new(AppInstanceId::for_test(3), 2, vec![refreshed.clone()]);
    runtime.update(|state, _| {
        state.inner.view = refreshed;
        state.inner.presentation.reconcile(Some(&snapshot2));
    });
    let _changed = runtime.frame(0.0);
    let after = match runtime.scroll_offset_f64(&scroll_key) {
        Some((_x, y)) => y,
        None => panic!("the scroll viewport disappeared after refresh"),
    };
    assert!(
        (after - before).abs() < 1.0,
        "the scroll offset must survive a snapshot refresh: before {before}, after {after}"
    );
}

#[test]
fn presentation_state_scopes_keys_by_contribution_and_resets_on_instance_change() {
    fn view(contribution: &str, value: &str, token_value: u64) -> UiViewSnapshot {
        UiViewSnapshot::new(
            UiContributionId::from(contribution),
            UiSlot::Main,
            None,
            UiTree::new(UiNode::TextInput {
                key: key("prompt"),
                label: "Prompt".to_owned(),
                value: Some(value.to_owned()),
                placeholder: None,
                action: token(token_value),
                style: UiStyle::default(),
            }),
        )
    }

    let instance_one = AppInstanceId::for_test(10);
    let first = UiSnapshot::new(
        instance_one.clone(),
        1,
        vec![
            view("alpha.main", "Alpha", 701),
            view("beta.main", "Beta", 702),
        ],
    );
    let alpha_key = controlled_key("alpha.main", "prompt");
    let beta_key = controlled_key("beta.main", "prompt");
    let mut state = PresentationState::default();
    state.reconcile(Some(&first));
    assert_eq!(
        state
            .text_input(&alpha_key)
            .map(|input| input.text().to_owned()),
        Some("Alpha".to_owned())
    );
    assert_eq!(
        state
            .text_input(&beta_key)
            .map(|input| input.text().to_owned()),
        Some("Beta".to_owned())
    );
    assert!(state.claim_action(&alpha_key, token(701)));
    assert!(state.claim_action(&beta_key, token(702)));

    // Editing one contribution's local draft does not touch the other.
    if let Some(edit) = state.text_edit_mut(&alpha_key) {
        edit.replace_text("Alpha draft");
    }
    let second = UiSnapshot::new(
        instance_one,
        2,
        vec![
            view("alpha.main", "Alpha", 711),
            view("beta.main", "Beta", 712),
        ],
    );
    state.reconcile(Some(&second));
    assert_eq!(
        state
            .text_input(&alpha_key)
            .map(|input| input.text().to_owned()),
        Some("Alpha draft".to_owned())
    );
    assert_eq!(
        state
            .text_input(&beta_key)
            .map(|input| input.text().to_owned()),
        Some("Beta".to_owned())
    );
    assert_eq!(state.instance_id(), Some(&AppInstanceId::for_test(10)));

    // Switching app instances clears every draft and pending guard; the same
    // contribution key starts fresh from the new instance's snapshot.
    let other_instance = AppInstanceId::for_test(11);
    let third = UiSnapshot::new(
        other_instance.clone(),
        1,
        vec![view("alpha.main", "Fresh", 721)],
    );
    state.reconcile(Some(&third));
    assert_eq!(state.instance_id(), Some(&other_instance));
    assert_eq!(state.revision(), Some(1));
    assert!(state.text_input(&beta_key).is_none());
    assert_eq!(
        state
            .text_input(&alpha_key)
            .map(|input| input.text().to_owned()),
        Some("Fresh".to_owned())
    );
    assert_eq!(state.pending_action(&alpha_key), None);
    assert!(!state.claim_action(&alpha_key, token(701)));
    assert!(state.claim_action(&alpha_key, token(721)));
}

#[test]
fn controlled_action_released_when_sink_rejects_submission() {
    let view = controlled_view(controlled_action_tree(801, 802, 803, 804));
    let (mut runtime, actions) = controlled_runtime(controlled_state(view, 1));
    let button_key = controlled_key("controlled.main", "button");
    actions.set_rejecting(true);
    click(&mut runtime, &button_key);
    let requests = actions.take();
    assert_eq!(
        requests.len(),
        1,
        "the rejected request still reaches the sink once"
    );
    let _changed = runtime.frame(0.0);
    assert_eq!(
        runtime.state.presentation.pending_action(&button_key),
        None,
        "a rejected submission must not leave the node stuck pending"
    );

    // While the sink rejects requests the user can retry; once it accepts one,
    // the pending guard blocks a duplicate press for the same revision.
    click(&mut runtime, &button_key);
    assert_eq!(actions.take().len(), 1);
    actions.set_rejecting(false);
    click(&mut runtime, &button_key);
    assert_eq!(actions.take().len(), 1);
    assert_eq!(
        runtime.state.presentation.pending_action(&button_key),
        Some(token(801))
    );
    click(&mut runtime, &button_key);
    assert!(
        actions.take().is_empty(),
        "an accepted request keeps the pending guard until the revision changes"
    );
}

#[test]
fn controlled_controls_preserve_retained_focus_across_snapshot_refresh() {
    let view = controlled_view(controlled_action_tree(901, 902, 903, 904));
    let (mut runtime, _actions) = controlled_runtime(controlled_state(view, 1));
    let model_key = controlled_key("controlled.main", "model");
    runtime.update(|_, tx| tx.focus(&model_key, false));
    let _changed = runtime.frame(0.0);
    assert_eq!(runtime.presented_focus_key(), Some(model_key.as_str()));
    assert!(element_by_key(&runtime.elements(), &model_key).focused);

    let refreshed = controlled_view(controlled_action_tree_values(
        911, 912, 913, 914, "b", false,
    ));
    apply_controlled_view(&mut runtime, refreshed, 2);
    assert_eq!(
        runtime.presented_focus_key(),
        Some(model_key.as_str()),
        "stable scoped keys must keep Rune-retained focus across snapshot refresh"
    );
    assert!(element_by_key(&runtime.elements(), &model_key).focused);
}

#[test]
fn presentation_state_drops_removed_focused_editor_and_reused_keys_start_fresh() {
    fn input_view(
        contribution: &str,
        value: &str,
        prompt_token: u64,
        flag_token: u64,
    ) -> UiViewSnapshot {
        UiViewSnapshot::new(
            UiContributionId::from(contribution),
            UiSlot::Main,
            None,
            UiTree::new(UiNode::Column {
                key: key("root"),
                label: None,
                style: UiStyle::default(),
                children: vec![
                    UiNode::TextInput {
                        key: key("prompt"),
                        label: "Prompt".to_owned(),
                        value: Some(value.to_owned()),
                        placeholder: None,
                        action: token(prompt_token),
                        style: UiStyle::default(),
                    },
                    UiNode::Checkbox {
                        key: key("flag"),
                        label: "Flag".to_owned(),
                        checked: false,
                        action: token(flag_token),
                        style: UiStyle::default(),
                    },
                ],
            }),
        )
    }

    let instance = AppInstanceId::for_test(21);
    let alpha_prompt = controlled_key("alpha.main", "prompt");
    let alpha_flag = controlled_key("alpha.main", "flag");
    let beta_prompt = controlled_key("beta.main", "prompt");

    let first = UiSnapshot::new(
        instance.clone(),
        1,
        vec![
            input_view("alpha.main", "Alpha", 901, 902),
            input_view("beta.main", "Beta", 911, 912),
        ],
    );
    let mut state = PresentationState::default();
    state.reconcile(Some(&first));
    assert!(!state.take_focus_lost());

    if let Some(edit) = state.text_edit_mut(&alpha_prompt) {
        edit.replace_text("Alpha draft");
        edit.focused = true;
    }
    if let Some(edit) = state.text_edit_mut(&beta_prompt) {
        edit.replace_text("Beta draft");
        edit.set_selection(1, 2);
    }
    assert!(state.claim_checkbox_toggle(&alpha_flag, token(902), true));
    assert!(state.checkbox_checked(&alpha_flag, false));

    let second = UiSnapshot::new(
        instance.clone(),
        2,
        vec![input_view("beta.main", "Beta", 921, 922)],
    );
    state.reconcile(Some(&second));
    assert!(
        state.text_input(&alpha_prompt).is_none(),
        "a removed contribution drops its editor draft, caret and composition"
    );
    assert_eq!(state.pending_action(&alpha_flag), None);
    assert_eq!(state.pending_action(&alpha_prompt), None);
    assert!(
        state.take_focus_lost(),
        "removing the focused editor must flag a UI focus cleanup"
    );
    assert!(!state.take_focus_lost());
    match state.text_input(&beta_prompt) {
        Some(input) => {
            assert_eq!(input.text(), "Beta draft");
            assert_eq!(input.selection(), (1, 2));
            assert_eq!(input.semantic_value(), Some("Beta"));
        }
        None => panic!("an unaffected contribution must keep its editor state"),
    }
    assert_eq!(state.pending_action(&beta_prompt), None);
    assert!(state.claim_action(&beta_prompt, token(921)));

    let third = UiSnapshot::new(
        instance,
        3,
        vec![
            input_view("alpha.main", "Fresh", 931, 932),
            input_view("beta.main", "Beta", 941, 942),
        ],
    );
    state.reconcile(Some(&third));
    match state.text_input(&alpha_prompt) {
        Some(input) => {
            assert_eq!(
                input.text(),
                "Fresh",
                "reusing a removed contribution key starts from the new snapshot value"
            );
            assert_eq!(input.semantic_value(), Some("Fresh"));
            assert!(!input.is_focused());
            assert!(!input.is_composing());
        }
        None => panic!("the reloaded contribution must have fresh editor state"),
    }
    assert!(!state.claim_action(&alpha_prompt, token(901)));
    assert!(state.claim_action(&alpha_prompt, token(931)));
    assert_eq!(state.pending_action(&alpha_prompt), Some(token(931)));

    // Clearing the snapshot drops every remaining editor and flags focus cleanup
    // when the cleared editor was focused.
    if let Some(edit) = state.text_edit_mut(&beta_prompt) {
        edit.focused = true;
    }
    state.reconcile(None);
    assert!(state.take_focus_lost());
    assert!(state.text_input(&beta_prompt).is_none());
    assert!(state.instance_id().is_none());
    assert_eq!(state.revision(), None);
}

fn image_asset(width: u32, height: u32, fill: u8) -> (UiAssetId, UiAsset) {
    let id = UiAssetId::for_test(u64::from(width) * 1000 + u64::from(height));
    let pixels =
        match UiAssetPixels::from_rgba(width, height, vec![fill; (width * height * 4) as usize]) {
            Ok(pixels) => pixels,
            Err(error) => panic!("test pixels must be valid: {error}"),
        };
    (id, UiAsset::from_pixels(id, pixels))
}

fn image_view(tree: UiTree) -> ViewState {
    ViewState::new(UiViewSnapshot::new(
        UiContributionId::new("chat.main"),
        UiSlot::Main,
        None,
        tree,
    ))
}

fn image_column(child: UiNode) -> UiTree {
    UiTree::new(UiNode::Column {
        key: key("root"),
        label: None,
        style: UiStyle::default(),
        children: vec![child],
    })
}

#[test]
fn image_assets_become_rune_pixels_with_their_owned_size_and_rgba_data() {
    let (_, asset) = image_asset(3, 2, 5);
    let pixels = rune::Pixels::from_shared(asset.width(), asset.height(), asset.shared_rgba());
    assert_eq!(pixels.size(), (3, 2));
    let (width, height, rgba) = match pixels.to_rgba() {
        Some(rgba) => rgba,
        None => panic!("validated asset pixels must keep CPU RGBA8 data"),
    };
    assert_eq!(width, 3);
    assert_eq!(height, 2);
    assert_eq!(rgba, vec![5; 24]);
}

#[test]
fn image_nodes_map_owned_assets_to_rune_image_elements_with_scoped_keys() {
    let (asset_id, asset) = image_asset(3, 2, 5);
    let tree = image_column(UiNode::Image {
        key: key("logo"),
        label: Some("Logo".to_owned()),
        asset: asset_id,
        style: UiStyle {
            fit: Some(UiImageFit::Fill),
            ..UiStyle::default()
        },
    })
    .with_test_asset(asset);
    let state = image_view(tree);
    let mapped = map_view(&state.view, &state.actions, state.appearance);
    assert_eq!(mapped.tree().key_ref(), Some("freya:chat.main:root"));
    assert!(
        rune::memo::el_has_pixels(mapped.tree()),
        "a validated image node must map owned asset data to a Rune Pixels handle"
    );
    let runtime = render_runtime(state);
    let rendered = Rendered::new(&runtime);
    let logo = rendered.keyed("chat.main", "logo");
    assert_eq!(logo.role, "image");
    assert_eq!(logo.label.as_deref(), Some("Logo"));
    assert_eq!(logo.rect[2], 3.0);
    assert_eq!(logo.rect[3], 2.0);
}

#[test]
fn controlled_image_mapping_caches_shared_pixels_and_drops_revoked_assets() {
    let (asset_id, asset) = image_asset(4, 2, 9);
    let tree = UiTree::new(UiNode::Column {
        key: key("root"),
        label: None,
        style: UiStyle::default(),
        children: vec![UiNode::Image {
            key: key("logo"),
            label: Some("Logo".to_owned()),
            asset: asset_id,
            style: UiStyle::default(),
        }],
    })
    .with_test_asset(asset.clone());
    let view = UiViewSnapshot::new(
        UiContributionId::new("controlled.main"),
        UiSlot::Main,
        None,
        tree,
    );
    let mut state = controlled_state(view, 1);
    let first = state.presentation.cached_pixels_debug(&asset);
    let second = state.presentation.cached_pixels_debug(&asset);
    assert_eq!(
        first, second,
        "repeated mapping reuses one pixel handle identity"
    );
    assert_eq!(state.presentation.cached_image_ids(), vec![asset_id]);

    let _mapped = map_view_with_state(&state.view, &state.actions, UiAppearance::Light, &state);
    assert_eq!(
        state.presentation.cached_pixels_debug(&asset),
        first,
        "mapping the same snapshot reuses the cached Rune Pixels handle"
    );

    let snapshot = UiSnapshot::new(AppInstanceId::for_test(1), 2, vec![state.view.clone()]);
    state.presentation.reconcile(Some(&snapshot));
    assert_eq!(
        state.presentation.cached_pixels_debug(&asset),
        first,
        "a snapshot refresh with the same live asset keeps the cached handle"
    );

    let without_asset = UiViewSnapshot::new(
        UiContributionId::new("controlled.main"),
        UiSlot::Main,
        None,
        UiTree::new(UiNode::Text {
            key: key("status"),
            text: "asset revoked".to_owned(),
            style: UiStyle::default(),
        }),
    );
    let revoked = UiSnapshot::new(AppInstanceId::for_test(1), 3, vec![without_asset]);
    state.presentation.reconcile(Some(&revoked));
    assert!(
        state.presentation.cached_image_ids().is_empty(),
        "a revoked or removed asset drops its cached Rune Pixels handle"
    );
    assert_ne!(
        state.presentation.cached_pixels_debug(&asset),
        first,
        "a later mapping after revocation cannot reuse the stale handle"
    );
}

#[test]
fn image_fit_style_tokens_map_to_the_closed_rune_surface_fits() {
    use rune::SurfaceFit;

    assert_eq!(super::surface_fit(UiImageFit::Fit), SurfaceFit::Fit);
    assert_eq!(super::surface_fit(UiImageFit::Fill), SurfaceFit::Fill);
    assert_eq!(super::surface_fit(UiImageFit::Stretch), SurfaceFit::Stretch);

    for fit in [UiImageFit::Fit, UiImageFit::Fill, UiImageFit::Stretch] {
        let (asset_id, asset) = image_asset(12, 6, 9);
        let tree = image_column(UiNode::Image {
            key: key("photo"),
            label: Some("Photo".to_owned()),
            asset: asset_id,
            style: UiStyle {
                padding: Some(UiSpacing::Large),
                fit: Some(fit),
                ..UiStyle::default()
            },
        })
        .with_test_asset(asset);
        let state = image_view(tree);
        let mapped = map_view(&state.view, &state.actions, state.appearance);
        assert!(rune::memo::el_has_pixels(mapped.tree()));
    }
}

#[test]
fn a_missing_image_asset_maps_to_a_neutral_placeholder_without_panicking() {
    let missing = UiAssetId::for_test(404);
    let tree = image_column(UiNode::Image {
        key: key("missing"),
        label: Some("Missing picture".to_owned()),
        asset: missing,
        style: UiStyle::default(),
    });
    let state = image_view(tree);
    let mapped = map_view(&state.view, &state.actions, state.appearance);
    assert!(
        !rune::memo::el_has_pixels(mapped.tree()),
        "a missing asset must not draw unvalidated pixels"
    );
    let runtime = render_runtime(state);
    let rendered = Rendered::new(&runtime);
    let placeholder = rendered.keyed("chat.main", "missing");
    assert_eq!(placeholder.role, "image");
    assert_eq!(placeholder.label.as_deref(), Some("Missing picture"));
    assert_eq!(placeholder.rect[2], 96.0);
    assert_eq!(placeholder.rect[3], 96.0);
}
