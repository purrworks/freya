//! Unit tests for the `ui/v1` protocol DTOs.

use std::collections::BTreeMap;

use freya_kernel::KernelName;

use crate::error::RuntimeErrorCode;
use crate::identity::AppInstanceId;
use crate::ui::{
    UiActionRequest, UiActionToken, UiAlign, UiContributionId, UiJustify, UiKey, UiLimits, UiNode,
    UiOption, UiProtocolVersion, UiSlot, UiSnapshot, UiSpacing, UiStyle, UiTone, UiTree, UiVariant,
    UiViewSnapshot,
};
use crate::HostValue;

fn test_token(raw: u64) -> UiActionToken {
    UiActionToken::for_test(raw)
}

fn test_instance(sequence: u64) -> AppInstanceId {
    AppInstanceId::from_name(KernelName::from_string(format!(
        "freya.instance.{sequence}"
    )))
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
        key: UiKey::new("root"),
        label: Some("Chat".to_owned()),
        style: sample_style(),
        children: vec![
            UiNode::Row {
                key: UiKey::new("toolbar"),
                label: None,
                style: UiStyle::default(),
                children: vec![
                    UiNode::Text {
                        key: UiKey::new("heading"),
                        text: "Chat".to_owned(),
                        style: UiStyle {
                            tone: Some(UiTone::Muted),
                            ..UiStyle::default()
                        },
                    },
                    UiNode::Spacer {
                        key: UiKey::new("toolbar.spacer"),
                        style: UiStyle::default(),
                    },
                    UiNode::Divider {
                        key: UiKey::new("toolbar.divider"),
                        style: UiStyle::default(),
                    },
                    UiNode::Button {
                        key: UiKey::new("send"),
                        label: "Send".to_owned(),
                        action: test_token(1),
                        draft_input: None,
                        style: UiStyle {
                            variant: Some(UiVariant::Primary),
                            ..UiStyle::default()
                        },
                    },
                ],
            },
            UiNode::Scroll {
                key: UiKey::new("transcript"),
                label: Some("Conversation".to_owned()),
                style: UiStyle::default(),
                children: vec![UiNode::Panel {
                    key: UiKey::new("empty"),
                    label: Some("Empty conversation".to_owned()),
                    style: UiStyle::default(),
                    children: vec![UiNode::Text {
                        key: UiKey::new("empty.text"),
                        text: "No messages".to_owned(),
                        style: UiStyle::default(),
                    }],
                }],
            },
            UiNode::TextInput {
                key: UiKey::new("prompt"),
                label: "Prompt".to_owned(),
                value: None,
                placeholder: Some("Write a message".to_owned()),
                action: test_token(2),
                style: UiStyle::default(),
            },
            UiNode::Select {
                key: UiKey::new("model"),
                label: "Model".to_owned(),
                options: vec![
                    UiOption::new("scripted/model", "Scripted model"),
                    UiOption::new("other/model", "Other model"),
                ],
                selected: Some("scripted/model".to_owned()),
                action: test_token(3),
                style: UiStyle::default(),
            },
            UiNode::Checkbox {
                key: UiKey::new("stream"),
                label: "Stream responses".to_owned(),
                checked: true,
                action: test_token(4),
                style: UiStyle::default(),
            },
        ],
    })
}

#[test]
fn protocol_version_uses_the_stable_ui_v1_spelling() {
    assert_eq!(UiProtocolVersion::V1.as_str(), "ui/v1");
    assert_eq!(UiProtocolVersion::CURRENT, UiProtocolVersion::V1);
    assert_eq!(UiProtocolVersion::CURRENT.to_string(), "ui/v1");
}

#[test]
fn slots_map_to_their_stable_lowercase_names() {
    let slots = [
        (UiSlot::Main, "main"),
        (UiSlot::Sidebar, "sidebar"),
        (UiSlot::Panel, "panel"),
        (UiSlot::Status, "status"),
    ];
    for (slot, spelling) in slots {
        assert_eq!(slot.as_str(), spelling);
        assert_eq!(slot.to_string(), spelling);
    }
}

#[test]
fn semantic_style_tokens_have_stable_spellings_and_default_to_absent() {
    let spacing = [
        (UiSpacing::Small, "small"),
        (UiSpacing::Medium, "medium"),
        (UiSpacing::Large, "large"),
    ];
    for (token, spelling) in spacing {
        assert_eq!(token.as_str(), spelling);
        assert_eq!(token.to_string(), spelling);
    }

    let align = [
        (UiAlign::Start, "start"),
        (UiAlign::Center, "center"),
        (UiAlign::End, "end"),
        (UiAlign::Stretch, "stretch"),
    ];
    for (token, spelling) in align {
        assert_eq!(token.as_str(), spelling);
        assert_eq!(token.to_string(), spelling);
    }

    let justify = [
        (UiJustify::Start, "start"),
        (UiJustify::Center, "center"),
        (UiJustify::End, "end"),
        (UiJustify::SpaceBetween, "space_between"),
    ];
    for (token, spelling) in justify {
        assert_eq!(token.as_str(), spelling);
        assert_eq!(token.to_string(), spelling);
    }

    let tones = [
        (UiTone::Neutral, "neutral"),
        (UiTone::Muted, "muted"),
        (UiTone::Accent, "accent"),
        (UiTone::Success, "success"),
        (UiTone::Warning, "warning"),
        (UiTone::Danger, "danger"),
    ];
    for (token, spelling) in tones {
        assert_eq!(token.as_str(), spelling);
        assert_eq!(token.to_string(), spelling);
    }

    let variants = [
        (UiVariant::Primary, "primary"),
        (UiVariant::Secondary, "secondary"),
        (UiVariant::Ghost, "ghost"),
    ];
    for (token, spelling) in variants {
        assert_eq!(token.as_str(), spelling);
        assert_eq!(token.to_string(), spelling);
    }

    assert_eq!(
        UiStyle::default(),
        UiStyle {
            gap: None,
            padding: None,
            align: None,
            justify: None,
            tone: None,
            variant: None,
            fit: None,
        }
    );
    let style = sample_style();
    assert_eq!(style.gap, Some(UiSpacing::Medium));
    assert_eq!(style.padding, Some(UiSpacing::Large));
    assert_eq!(style.align, Some(UiAlign::Center));
    assert_eq!(style.justify, Some(UiJustify::SpaceBetween));
    assert_eq!(style.tone, Some(UiTone::Accent));
    assert_eq!(style.variant, Some(UiVariant::Primary));
}

#[test]
fn contribution_ids_compare_by_spelling() {
    let literal = UiContributionId::new("chat.messages");
    let owned = UiContributionId::from_string("chat.messages".to_owned());
    assert_eq!(literal, owned);
    assert_eq!(literal.as_str(), "chat.messages");
    assert_eq!(literal.to_string(), "chat.messages");
    assert_ne!(literal, UiContributionId::new("chat.sidebar"));
}

#[test]
fn node_keys_report_their_stable_text() {
    let key = UiKey::new("composer.input");
    assert_eq!(key.as_str(), "composer.input");
    assert_eq!(key.to_string(), "composer.input");
    assert_eq!(key, UiKey::new("composer.input".to_owned()));
    assert_ne!(key, UiKey::new("composer.send"));
}

#[test]
fn default_ui_limits_bound_every_dimension_and_validate() {
    let limits = UiLimits::default();
    assert!(limits.validate().is_ok());
    assert_eq!(limits.max_depth, 32);
    assert_eq!(limits.max_nodes, 4096);
    assert_eq!(limits.max_children, 256);
    assert_eq!(limits.max_text_bytes, 65_536);
    assert_eq!(limits.max_total_text_bytes, 4 * 1024 * 1024);
    assert_eq!(limits.max_options, 256);
    assert_eq!(limits.max_actions, 256);

    let custom = UiLimits {
        max_nodes: 16,
        ..UiLimits::default()
    };
    assert!(custom.validate().is_ok());
    assert_eq!(custom.max_nodes, 16);
    assert_eq!(custom.max_options, limits.max_options);
}

#[test]
fn zero_ui_limits_are_rejected_with_invalid_argument() {
    let cases = [
        UiLimits {
            max_depth: 0,
            ..UiLimits::default()
        },
        UiLimits {
            max_nodes: 0,
            ..UiLimits::default()
        },
        UiLimits {
            max_children: 0,
            ..UiLimits::default()
        },
        UiLimits {
            max_text_bytes: 0,
            ..UiLimits::default()
        },
        UiLimits {
            max_total_text_bytes: 0,
            ..UiLimits::default()
        },
        UiLimits {
            max_options: 0,
            ..UiLimits::default()
        },
        UiLimits {
            max_actions: 0,
            ..UiLimits::default()
        },
        UiLimits {
            max_assets: 0,
            ..UiLimits::default()
        },
    ];
    for limits in cases {
        let error = match limits.validate() {
            Ok(()) => panic!("expected zero UI limit to be rejected: {limits:?}"),
            Err(error) => error,
        };
        assert_eq!(error.code(), RuntimeErrorCode::InvalidArgument);
    }
}

#[test]
fn a_tree_owns_its_root_and_preserves_every_semantic_node_variant() {
    let tree = sample_tree();
    assert_eq!(tree, UiTree::new(sample_tree().root().clone()));

    let UiNode::Column {
        key,
        label,
        style,
        children,
    } = tree.root()
    else {
        panic!("the sample tree root must be a column");
    };
    assert_eq!(key, &UiKey::new("root"));
    assert_eq!(label.as_deref(), Some("Chat"));
    assert_eq!(style.gap, Some(UiSpacing::Medium));
    assert_eq!(children.len(), 5);

    let Some(UiNode::Row {
        children: row_children,
        ..
    }) = children.first()
    else {
        panic!("the first column child must be a row");
    };
    assert_eq!(row_children.len(), 4);
    let Some(UiNode::Button {
        key: button_key,
        label: button_label,
        action,
        ..
    }) = row_children.get(3)
    else {
        panic!("the toolbar must contain its button");
    };
    assert_eq!(button_key, &UiKey::new("send"));
    assert_eq!(button_label, "Send");
    assert_eq!(*action, test_token(1));

    let Some(UiNode::Scroll {
        children: scroll_children,
        ..
    }) = children.get(1)
    else {
        panic!("the second column child must be a scroll region");
    };
    assert_eq!(scroll_children.len(), 1);

    let Some(UiNode::TextInput {
        label: input_label,
        value,
        placeholder,
        action,
        ..
    }) = children.get(2)
    else {
        panic!("the third column child must be a text input");
    };
    assert_eq!(input_label, "Prompt");
    assert_eq!(value.as_deref(), None);
    assert_eq!(placeholder.as_deref(), Some("Write a message"));
    assert_eq!(*action, test_token(2));

    let Some(UiNode::Select {
        options,
        selected,
        action,
        ..
    }) = children.get(3)
    else {
        panic!("the fourth column child must be a select");
    };
    assert_eq!(
        options,
        &[
            UiOption::new("scripted/model", "Scripted model"),
            UiOption::new("other/model", "Other model"),
        ]
    );
    assert_eq!(selected.as_deref(), Some("scripted/model"));
    assert_eq!(*action, test_token(3));

    let Some(UiNode::Checkbox {
        label: checkbox_label,
        checked,
        action,
        ..
    }) = children.get(4)
    else {
        panic!("the fifth column child must be a checkbox");
    };
    assert_eq!(checkbox_label, "Stream responses");
    assert!(*checked);
    assert_eq!(*action, test_token(4));
}

#[test]
fn snapshot_reports_protocol_revision_instance_and_committed_views() {
    let instance = test_instance(1);
    let tree = sample_tree();
    let expected_tree = tree.clone();
    let view = UiViewSnapshot::new(
        UiContributionId::new("chat.main"),
        UiSlot::Main,
        Some("Chat".to_owned()),
        tree,
    );
    let snapshot = UiSnapshot::new(instance.clone(), 1, vec![view.clone()]);

    assert_eq!(snapshot.protocol_version(), UiProtocolVersion::V1);
    assert_eq!(snapshot.instance_id(), &instance);
    assert_eq!(snapshot.revision(), 1);
    assert_eq!(snapshot.views(), std::slice::from_ref(&view));

    assert_eq!(view.contribution_id(), &UiContributionId::new("chat.main"));
    assert_eq!(view.slot(), UiSlot::Main);
    assert_eq!(view.title(), Some("Chat"));
    assert_eq!(view.tree(), &expected_tree);

    let untitled = UiViewSnapshot::new(
        UiContributionId::new("chat.status"),
        UiSlot::Status,
        None,
        sample_tree(),
    );
    assert_eq!(untitled.title(), None);
    assert_eq!(untitled.slot(), UiSlot::Status);

    let next = UiSnapshot::new(instance, 2, vec![view]);
    assert!(next.revision() > snapshot.revision());
}

#[test]
fn action_request_carries_its_opaque_token_and_bounded_host_values() {
    let token = test_token(42);
    let copied = token;
    assert_eq!(copied, token);

    let mut values = BTreeMap::new();
    let _inserted = values.insert("text".to_owned(), HostValue::String("hello".to_owned()));
    let _inserted = values.insert("checked".to_owned(), HostValue::Bool(true));
    let payload = HostValue::Map(values);
    let request = UiActionRequest::new(token, payload.clone());

    assert_eq!(request.token(), token);
    assert_eq!(request.values(), &payload);
    assert_eq!(request.clone().token(), token);
    assert_eq!(request.into_values(), payload);
}
