//! Semantic node trees for `ui/v1`.

use std::collections::{BTreeMap, HashMap};

use crate::ui::{UiActionToken, UiAsset, UiAssetId, UiKey, UiStyle};

/// One selectable option declared by a select node.
#[derive(Clone, Debug, PartialEq, Eq)]
pub struct UiOption {
    /// The stable value returned in an action request when selected.
    pub value: String,
    /// The user-visible label.
    pub label: String,
}

impl UiOption {
    /// Creates an option from its value and user-visible label.
    pub fn new(value: impl Into<String>, label: impl Into<String>) -> Self {
        Self {
            value: value.into(),
            label: label.into(),
        }
    }
}

/// A semantic UI tree for one committed view.
///
/// The tree owns its root node and contains only plain data: it carries no
/// closures, HTML, CSS, URLs, file paths, frontend elements or host handles.
/// The runtime validates a package's returned tree against `UiLimits` and
/// replaces action names with opaque tokens before wrapping it in a `UiTree`.
#[derive(Clone, Debug, PartialEq, Eq)]
pub struct UiTree {
    root: UiNode,
    assets: BTreeMap<UiAssetId, UiAsset>,
}

impl UiTree {
    /// Creates a tree from its root node with no local UI assets.
    pub const fn new(root: UiNode) -> Self {
        Self {
            root,
            assets: BTreeMap::new(),
        }
    }

    /// Creates a tree with its validated owned local UI assets.
    pub(crate) fn with_validated_assets(
        root: UiNode,
        assets: BTreeMap<UiAssetId, UiAsset>,
    ) -> Self {
        Self { root, assets }
    }

    /// Returns the owned local UI assets referenced by image nodes in this tree.
    ///
    /// The map is keyed by the opaque runtime [`UiAssetId`] each image node
    /// carries. Asset data is plain owned pixel data; no handle string,
    /// runtime registry, path or URL appears here.
    pub fn assets(&self) -> &BTreeMap<UiAssetId, UiAsset> {
        &self.assets
    }

    /// Adds one owned local asset to this tree for presentation fixtures.
    ///
    /// Validated runtime trees build their asset map during `ui/v1` validation;
    /// this builder lets adapter tests construct a tree with renderable asset
    /// data without a runtime.
    #[cfg(any(test, feature = "test-support"))]
    #[doc(hidden)]
    pub fn with_test_asset(mut self, asset: UiAsset) -> Self {
        let _previous = self.assets.insert(asset.id(), asset);
        self
    }

    /// Returns the root node.
    pub const fn root(&self) -> &UiNode {
        &self.root
    }

    /// Returns every action token in depth-first display order.
    ///
    /// The runtime uses this to refresh committed tokens when a snapshot
    /// revision advances without re-rendering an unchanged view.
    pub(crate) fn action_tokens(&self) -> Vec<UiActionToken> {
        let mut tokens = Vec::new();
        collect_action_tokens(&self.root, &mut tokens);
        tokens
    }

    /// Replaces action tokens present in `replacements` in place.
    ///
    /// Tokens without a replacement remain unchanged; the runtime only calls
    /// this after issuing fresh bindings for every token it can re-authorize.
    pub(crate) fn remap_actions(&mut self, replacements: &HashMap<UiActionToken, UiActionToken>) {
        remap_node(&mut self.root, replacements);
    }
}

fn collect_action_tokens(node: &UiNode, tokens: &mut Vec<UiActionToken>) {
    match node {
        UiNode::Column { children, .. }
        | UiNode::Row { children, .. }
        | UiNode::Panel { children, .. }
        | UiNode::Scroll { children, .. } => {
            for child in children {
                collect_action_tokens(child, tokens);
            }
        }
        UiNode::Button { action, .. }
        | UiNode::TextInput { action, .. }
        | UiNode::Select { action, .. }
        | UiNode::Checkbox { action, .. } => tokens.push(*action),
        UiNode::Spacer { .. }
        | UiNode::Divider { .. }
        | UiNode::Text { .. }
        | UiNode::Image { .. } => {}
    }
}

fn remap_node(node: &mut UiNode, replacements: &HashMap<UiActionToken, UiActionToken>) {
    match node {
        UiNode::Column { children, .. }
        | UiNode::Row { children, .. }
        | UiNode::Panel { children, .. }
        | UiNode::Scroll { children, .. } => {
            for child in children {
                remap_node(child, replacements);
            }
        }
        UiNode::Button { action, .. }
        | UiNode::TextInput { action, .. }
        | UiNode::Select { action, .. }
        | UiNode::Checkbox { action, .. } => {
            if let Some(replacement) = replacements.get(action) {
                *action = *replacement;
            }
        }
        UiNode::Spacer { .. }
        | UiNode::Divider { .. }
        | UiNode::Text { .. }
        | UiNode::Image { .. } => {}
    }
}

/// One semantic node in a `ui/v1` tree.
///
/// Every variant carries a stable [`UiKey`] and optional semantic [`UiStyle`]
/// tokens. Interactive nodes additionally carry the opaque [`UiActionToken`]
/// that authorizes their action. Labels are semantic accessibility content, not
/// frontend markup.
#[derive(Clone, Debug, PartialEq, Eq)]
pub enum UiNode {
    /// A vertical container that stacks its children in display order.
    Column {
        /// Stable node key, unique within the view tree.
        key: UiKey,
        /// Optional accessibility label for the container.
        label: Option<String>,
        /// Semantic style tokens applied to the container.
        style: UiStyle,
        /// Child nodes in display order.
        children: Vec<UiNode>,
    },
    /// A horizontal container that lays out its children in display order.
    Row {
        /// Stable node key, unique within the view tree.
        key: UiKey,
        /// Optional accessibility label for the container.
        label: Option<String>,
        /// Semantic style tokens applied to the container.
        style: UiStyle,
        /// Child nodes in display order.
        children: Vec<UiNode>,
    },
    /// A content region that groups related children.
    Panel {
        /// Stable node key, unique within the view tree.
        key: UiKey,
        /// Optional accessibility label naming the region.
        label: Option<String>,
        /// Semantic style tokens applied to the region.
        style: UiStyle,
        /// Child nodes in display order.
        children: Vec<UiNode>,
    },
    /// A scrollable viewport around its children.
    ///
    /// The scroll offset remains frontend state rather than semantic app state.
    Scroll {
        /// Stable node key, unique within the view tree.
        key: UiKey,
        /// Optional accessibility label naming the scroll region.
        label: Option<String>,
        /// Semantic style tokens applied to the viewport.
        style: UiStyle,
        /// Child nodes in display order.
        children: Vec<UiNode>,
    },
    /// Flexible empty space used for alignment in a container.
    Spacer {
        /// Stable node key, unique within the view tree.
        key: UiKey,
        /// Semantic style tokens applied to the spacer.
        style: UiStyle,
    },
    /// A decorative visual separator.
    Divider {
        /// Stable node key, unique within the view tree.
        key: UiKey,
        /// Semantic style tokens applied to the divider.
        style: UiStyle,
    },
    /// A local image rendered from a runtime-resolved asset handle.
    ///
    /// The node carries only the opaque runtime [`UiAssetId`] and its optional
    /// accessibility label; the owned bounded pixels live in
    /// [`UiTree::assets`]. Lua code cannot name a path, URL or raw pixels here:
    /// validation accepts only a handle the runtime issued to the rendering
    /// package's exact live activation.
    Image {
        /// Stable node key, unique within the view tree.
        key: UiKey,
        /// Optional accessibility label describing the image.
        label: Option<String>,
        /// Opaque runtime identity of the resolved local asset.
        asset: UiAssetId,
        /// Semantic style tokens applied to the image.
        style: UiStyle,
    },
    /// A read-only block of text.
    Text {
        /// Stable node key, unique within the view tree.
        key: UiKey,
        /// Text content to display.
        text: String,
        /// Semantic style tokens applied to the text.
        style: UiStyle,
    },
    /// A button that dispatches its bound action.
    Button {
        /// Stable node key, unique within the view tree.
        key: UiKey,
        /// Visible button label, also used as its accessible name.
        label: String,
        /// Opaque token authorizing the button's action.
        action: UiActionToken,
        /// Optional key of a `text_input` node in the same tree whose current
        /// controlled draft is attached to the button's action payload as
        /// `{"value": <draft>}`.
        draft_input: Option<UiKey>,
        /// Semantic style tokens applied to the button.
        style: UiStyle,
    },
    /// A single-line text input.
    TextInput {
        /// Stable node key, unique within the view tree.
        key: UiKey,
        /// Accessible label describing the expected input.
        label: String,
        /// Semantic value bound by the view, when one is supplied.
        value: Option<String>,
        /// Hint text shown while the input is empty.
        placeholder: Option<String>,
        /// Opaque token authorizing the input's action.
        action: UiActionToken,
        /// Semantic style tokens applied to the input.
        style: UiStyle,
    },
    /// A single-choice selection field.
    Select {
        /// Stable node key, unique within the view tree.
        key: UiKey,
        /// Accessible label describing the choice.
        label: String,
        /// Declared options in display order.
        options: Vec<UiOption>,
        /// Currently selected option value, when one is selected.
        selected: Option<String>,
        /// Opaque token authorizing the selection's action.
        action: UiActionToken,
        /// Semantic style tokens applied to the field.
        style: UiStyle,
    },
    /// A boolean checkbox.
    Checkbox {
        /// Stable node key, unique within the view tree.
        key: UiKey,
        /// Visible checkbox label, also used as its accessible name.
        label: String,
        /// Whether the checkbox is currently checked.
        checked: bool,
        /// Opaque token authorizing the checkbox's action.
        action: UiActionToken,
        /// Semantic style tokens applied to the checkbox.
        style: UiStyle,
    },
}
