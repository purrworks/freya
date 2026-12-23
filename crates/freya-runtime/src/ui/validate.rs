//! Fail-closed conversion from Lua host values into `ui/v1` semantic trees.
//!
//! The public contract, schema and validation rules are documented on
//! [`UiTree::from_host_value`]. This module implements that validator, including
//! the closed node, field and style-token vocabulary and every [`UiLimits`]
//! dimension. Validation is fail-closed: the first unknown node type, field,
//! style key or token, wrong value type or exceeded limit rejects the whole
//! tree.

use std::collections::{BTreeMap, BTreeSet};

use freya_lua_host::HostValue;

use crate::error::{RuntimeError, RuntimeErrorCode};
use crate::ui::{
    UiActionToken, UiAlign, UiAsset, UiAssetId, UiImageFit, UiJustify, UiKey, UiLimits, UiNode,
    UiOption, UiSpacing, UiStyle, UiTone, UiTree, UiVariant,
};

impl UiTree {
    /// Converts and validates one `HostValue` node tree as a `ui/v1` tree.
    ///
    /// `resolve_action` is called once for each interactive node in
    /// depth-first display order with its validated, non-empty action name. It
    /// returns the opaque [`UiActionToken`] that replaces the name in the
    /// converted tree. Production token issuance and binding live in the
    /// runtime's action binding table; this function only validates and
    /// transforms names through the supplied resolver.
    ///
    /// # `ui/v1` value schema
    ///
    /// Every node is a string-keyed map with the required fields `type` and
    /// `key`, and the optional field `style`. `type` is one of the closed node
    /// types below. `key` is a non-empty stable key that is unique within the
    /// tree. `style`, when present, is a map containing only the closed style
    /// tokens `gap` and `padding` (`small`, `medium`, `large`), `align`
    /// (`start`, `center`, `end`, `stretch`), `justify` (`start`, `center`,
    /// `end`, `space_between`), `tone` (`neutral`, `muted`, `accent`,
    /// `success`, `warning`, `danger`), `variant` (`primary`, `secondary`,
    /// `ghost`) and `fit` (`fit`, `fill`, `stretch`).
    ///
    /// Each node type adds exactly these fields:
    ///
    /// - `column`, `row`, `panel`, `scroll`: optional `label`, optional
    ///   `children`.
    /// - `spacer`, `divider`: no additional fields.
    /// - `text`: required `text`.
    /// - `image`: required `asset` (a non-empty runtime-issued opaque handle)
    ///   and optional `label`.
    /// - `button`: required `label`, required `action`, optional `draft_input`
    ///   naming a `text_input` node key in the same tree whose current
    ///   controlled draft is sent as `{"value": <draft>}`.
    /// - `text_input`: required `label`, required `action`, optional `value`,
    ///   optional `placeholder`.
    /// - `select`: required `label`, required `action`, optional `options`,
    ///   optional `selected`.
    /// - `checkbox`: required `label`, required `checked`, required `action`.
    ///
    /// `children` is an array of child nodes and `options` is an array of maps
    /// with required string `value` and `label` fields. Both are empty when
    /// omitted. Either also accepts an empty [`HostValue::Map`] as an empty
    /// sequence because a Lua empty table crosses the boundary as an empty
    /// map; a non-empty map is rejected as the wrong type.
    ///
    /// Optional fields are optional only when absent: a present field must
    /// carry its declared [`HostValue`] type, and [`HostValue::Null`] is not
    /// accepted in place of `None`. Unknown fields on a node, on an option or
    /// inside `style` are rejected.
    ///
    /// # Validation rules
    ///
    /// - `key` must be non-empty and unique within the tree.
    /// - Action names and option values must be non-empty. Option values must
    ///   be unique within one `select`, and a `selected` value must equal one
    ///   of the node's option values. A button's optional `draft_input` must
    ///   name a `text_input` node declared in the same tree.
    /// - All other string fields may be empty but remain bounded by
    ///   `max_text_bytes` like every key, label, text, value, placeholder,
    ///   option, selected value, action name and image asset handle.
    /// - Every [`UiLimits`] dimension is enforced: the root has depth zero,
    ///   node and action counts include every occurrence, child and option
    ///   counts are per node, `max_text_bytes` bounds the UTF-8 byte length of
    ///   every key, label, text, value, placeholder, option, selected value,
    ///   action name and asset handle, and `max_total_text_bytes` bounds the
    ///   sum of all those retained strings across the whole tree so the owned
    ///   Rust tree cannot grow without bound through many individually valid
    ///   strings. Invalid limits are rejected before any conversion work.
    /// - The converter never loads resources, evaluates code or accepts URLs,
    ///   file paths, base64 or data URIs, raw pixels or frontend handles:
    ///   values are pure data. An `image` node's `asset` field is an opaque
    ///   handle string that only the runtime can issue; validation resolves it
    ///   through the asset resolver, which must accept only handles owned by
    ///   the rendering package's exact live activation. Unknown, forged,
    ///   unissued, foreign, stale and revoked handles fail closed.
    /// - Distinct resolved assets in one tree are capped by
    ///   [`UiLimits::max_assets`]; repeated references to the same asset share
    ///   one owned snapshot copy.
    ///
    /// This entry point validates with no asset resolver available, so every
    /// `image` node fails closed with [`RuntimeErrorCode::UiTreeInvalid`]. Use
    /// [`UiTree::from_host_value_with_assets`] when a live asset resolver is
    /// available.
    ///
    /// # Errors
    ///
    /// Returns [`RuntimeErrorCode::InvalidArgument`] when `limits` is invalid,
    /// [`RuntimeErrorCode::UiTreeInvalid`] when the value violates the `ui/v1`
    /// schema or a limit, and returns an error produced by `resolve_action`
    /// unchanged.
    pub fn from_host_value<F>(
        value: &HostValue,
        limits: &UiLimits,
        resolve_action: F,
    ) -> Result<Self, RuntimeError>
    where
        F: FnMut(&str) -> Result<UiActionToken, RuntimeError>,
    {
        Self::from_host_value_with_assets(value, limits, resolve_action, |_| {
            Err(invalid(
                "image nodes require a runtime-issued local asset handle resolver",
            ))
        })
    }

    /// Converts and validates one `HostValue` node tree with local UI assets.
    ///
    /// This is [`UiTree::from_host_value`] with an asset resolver seam.
    /// `resolve_asset` is called once for each `image` node in depth-first
    /// display order with its validated non-empty opaque asset handle string.
    /// It returns the owned bounded asset data the runtime resolved for the
    /// tree's owning live package activation; the converter stores that asset
    /// in [`UiTree::assets`] keyed by [`UiAssetId`] and records the identity
    /// on the node. Resolver errors propagate unchanged, and the runtime
    /// resolver reports unknown, forged, unissued, foreign, stale or revoked
    /// handles as [`RuntimeErrorCode::UiTreeInvalid`].
    ///
    /// # Errors
    ///
    /// Returns [`RuntimeErrorCode::InvalidArgument`] when `limits` is invalid,
    /// [`RuntimeErrorCode::UiTreeInvalid`] when the value violates the `ui/v1`
    /// schema or a limit, and returns an error produced by `resolve_action` or
    /// `resolve_asset` unchanged.
    pub fn from_host_value_with_assets<F, A>(
        value: &HostValue,
        limits: &UiLimits,
        resolve_action: F,
        resolve_asset: A,
    ) -> Result<Self, RuntimeError>
    where
        F: FnMut(&str) -> Result<UiActionToken, RuntimeError>,
        A: FnMut(&str) -> Result<UiAsset, RuntimeError>,
    {
        limits.validate()?;
        let mut validator = TreeValidator {
            limits,
            resolver: resolve_action,
            asset_resolver: resolve_asset,
            keys: BTreeSet::new(),
            assets: BTreeMap::new(),
            node_count: 0,
            action_count: 0,
            text_bytes: 0,
        };
        let root = validator.node(value, 0)?;
        validate_button_draft_inputs(&root)?;
        Ok(Self::with_validated_assets(root, validator.assets))
    }
}

struct TreeValidator<'a, F, A> {
    limits: &'a UiLimits,
    resolver: F,
    asset_resolver: A,
    keys: BTreeSet<String>,
    assets: BTreeMap<UiAssetId, UiAsset>,
    node_count: usize,
    action_count: usize,
    text_bytes: usize,
}

impl<F, A> TreeValidator<'_, F, A>
where
    F: FnMut(&str) -> Result<UiActionToken, RuntimeError>,
    A: FnMut(&str) -> Result<UiAsset, RuntimeError>,
{
    fn node(&mut self, value: &HostValue, depth: usize) -> Result<UiNode, RuntimeError> {
        if depth > self.limits.max_depth {
            return Err(invalid(format!(
                "UI tree exceeded maximum depth of {}",
                self.limits.max_depth
            )));
        }
        self.node_count += 1;
        if self.node_count > self.limits.max_nodes {
            return Err(invalid(format!(
                "UI tree exceeded maximum of {} nodes",
                self.limits.max_nodes
            )));
        }

        let HostValue::Map(fields) = value else {
            return Err(invalid("UI node must be a map"));
        };
        let node_type = match fields.get("type") {
            None => return Err(invalid("UI node is missing required field `type`")),
            Some(HostValue::String(text)) => text.as_str(),
            Some(_) => return Err(invalid("UI node field `type` must be a string")),
        };
        match node_type {
            "column" | "row" | "panel" | "scroll" => self.container(fields, node_type, depth),
            "spacer" | "divider" => self.decorative(fields, node_type),
            "text" => self.text(fields),
            "image" => self.image(fields),
            "button" => self.button(fields),
            "text_input" => self.text_input(fields),
            "select" => self.select(fields),
            "checkbox" => self.checkbox(fields),
            other => Err(invalid(format!("unknown UI node type `{other}`"))),
        }
    }

    fn container(
        &mut self,
        fields: &BTreeMap<String, HostValue>,
        node_type: &str,
        depth: usize,
    ) -> Result<UiNode, RuntimeError> {
        reject_unknown_fields(
            fields,
            &["type", "key", "label", "style", "children"],
            node_type,
        )?;
        let key = self.key(fields, node_type)?;
        let label = self.optional_string(fields, node_type, "label")?;
        let style = parse_style(fields, node_type)?;
        let child_values = optional_sequence(fields, node_type, "children")?;
        if child_values.len() > self.limits.max_children {
            return Err(invalid(format!(
                "`{node_type}` node exceeded maximum of {} children",
                self.limits.max_children
            )));
        }
        let mut children = Vec::with_capacity(child_values.len());
        for child in child_values {
            children.push(self.node(child, depth + 1)?);
        }
        match node_type {
            "column" => Ok(UiNode::Column {
                key,
                label,
                style,
                children,
            }),
            "row" => Ok(UiNode::Row {
                key,
                label,
                style,
                children,
            }),
            "panel" => Ok(UiNode::Panel {
                key,
                label,
                style,
                children,
            }),
            "scroll" => Ok(UiNode::Scroll {
                key,
                label,
                style,
                children,
            }),
            other => Err(invalid(format!("unknown UI node type `{other}`"))),
        }
    }

    fn decorative(
        &mut self,
        fields: &BTreeMap<String, HostValue>,
        node_type: &str,
    ) -> Result<UiNode, RuntimeError> {
        reject_unknown_fields(fields, &["type", "key", "style"], node_type)?;
        let key = self.key(fields, node_type)?;
        let style = parse_style(fields, node_type)?;
        match node_type {
            "spacer" => Ok(UiNode::Spacer { key, style }),
            "divider" => Ok(UiNode::Divider { key, style }),
            other => Err(invalid(format!("unknown UI node type `{other}`"))),
        }
    }

    fn text(&mut self, fields: &BTreeMap<String, HostValue>) -> Result<UiNode, RuntimeError> {
        reject_unknown_fields(fields, &["type", "key", "text", "style"], "text")?;
        let key = self.key(fields, "text")?;
        let text = self.required_string(fields, "text", "text")?;
        let style = parse_style(fields, "text")?;
        Ok(UiNode::Text { key, text, style })
    }

    fn image(&mut self, fields: &BTreeMap<String, HostValue>) -> Result<UiNode, RuntimeError> {
        reject_unknown_fields(fields, &["type", "key", "label", "asset", "style"], "image")?;
        let key = self.key(fields, "image")?;
        let label = self.optional_string(fields, "image", "label")?;
        let style = parse_style(fields, "image")?;
        let handle = self.required_string(fields, "image", "asset")?;
        if handle.is_empty() {
            return Err(invalid("`image` node asset handle must not be empty"));
        }
        let asset = (self.asset_resolver)(&handle)?;
        let asset_id = asset.id();
        if let Some(existing) = self.assets.get(&asset_id) {
            if existing != &asset {
                return Err(invalid(format!(
                    "UI asset identity {asset_id} resolved to conflicting pixel data"
                )));
            }
        } else {
            if self.assets.len() >= self.limits.max_assets {
                return Err(invalid(format!(
                    "UI tree exceeded maximum of {} assets",
                    self.limits.max_assets
                )));
            }
            let _previous = self.assets.insert(asset_id, asset);
        }
        Ok(UiNode::Image {
            key,
            label,
            asset: asset_id,
            style,
        })
    }

    fn button(&mut self, fields: &BTreeMap<String, HostValue>) -> Result<UiNode, RuntimeError> {
        reject_unknown_fields(
            fields,
            &["type", "key", "label", "action", "draft_input", "style"],
            "button",
        )?;
        let key = self.key(fields, "button")?;
        let label = self.required_string(fields, "button", "label")?;
        let draft_input = self.optional_string(fields, "button", "draft_input")?;
        if draft_input.as_deref() == Some("") {
            return Err(invalid("`button` node draft_input must not be empty"));
        }
        let draft_input = draft_input.map(UiKey::new);
        let style = parse_style(fields, "button")?;
        let action = self.action(fields, "button")?;
        Ok(UiNode::Button {
            key,
            label,
            action,
            draft_input,
            style,
        })
    }

    fn text_input(&mut self, fields: &BTreeMap<String, HostValue>) -> Result<UiNode, RuntimeError> {
        reject_unknown_fields(
            fields,
            &[
                "type",
                "key",
                "label",
                "value",
                "placeholder",
                "action",
                "style",
            ],
            "text_input",
        )?;
        let key = self.key(fields, "text_input")?;
        let label = self.required_string(fields, "text_input", "label")?;
        let value = self.optional_string(fields, "text_input", "value")?;
        let placeholder = self.optional_string(fields, "text_input", "placeholder")?;
        let style = parse_style(fields, "text_input")?;
        let action = self.action(fields, "text_input")?;
        Ok(UiNode::TextInput {
            key,
            label,
            value,
            placeholder,
            action,
            style,
        })
    }

    fn select(&mut self, fields: &BTreeMap<String, HostValue>) -> Result<UiNode, RuntimeError> {
        reject_unknown_fields(
            fields,
            &[
                "type", "key", "label", "options", "selected", "action", "style",
            ],
            "select",
        )?;
        let key = self.key(fields, "select")?;
        let label = self.required_string(fields, "select", "label")?;
        let style = parse_style(fields, "select")?;
        let option_values = optional_sequence(fields, "select", "options")?;
        if option_values.len() > self.limits.max_options {
            return Err(invalid(format!(
                "`select` node exceeded maximum of {} options",
                self.limits.max_options
            )));
        }
        let mut seen_values = BTreeSet::new();
        let mut options = Vec::with_capacity(option_values.len());
        for option_value in option_values {
            let option = self.parse_option(option_value)?;
            if !seen_values.insert(option.value.clone()) {
                return Err(invalid(format!(
                    "duplicate option value `{}` in `select` node",
                    option.value
                )));
            }
            options.push(option);
        }
        let selected = self.optional_string(fields, "select", "selected")?;
        if let Some(selected) = &selected {
            if !options.iter().any(|option| option.value == *selected) {
                return Err(invalid(format!(
                    "`select` selected value `{selected}` is not declared in its options"
                )));
            }
        }
        let action = self.action(fields, "select")?;
        Ok(UiNode::Select {
            key,
            label,
            options,
            selected,
            action,
            style,
        })
    }

    fn checkbox(&mut self, fields: &BTreeMap<String, HostValue>) -> Result<UiNode, RuntimeError> {
        reject_unknown_fields(
            fields,
            &["type", "key", "label", "checked", "action", "style"],
            "checkbox",
        )?;
        let key = self.key(fields, "checkbox")?;
        let label = self.required_string(fields, "checkbox", "label")?;
        let checked = required_bool(fields, "checkbox", "checked")?;
        let style = parse_style(fields, "checkbox")?;
        let action = self.action(fields, "checkbox")?;
        Ok(UiNode::Checkbox {
            key,
            label,
            checked,
            action,
            style,
        })
    }

    fn key(
        &mut self,
        fields: &BTreeMap<String, HostValue>,
        node_type: &str,
    ) -> Result<UiKey, RuntimeError> {
        let key = self.required_string(fields, node_type, "key")?;
        if key.is_empty() {
            return Err(invalid(format!("`{node_type}` node key must not be empty")));
        }
        if !self.keys.insert(key.clone()) {
            return Err(invalid(format!("duplicate UI node key `{key}`")));
        }
        Ok(UiKey::new(key))
    }

    fn action(
        &mut self,
        fields: &BTreeMap<String, HostValue>,
        node_type: &str,
    ) -> Result<UiActionToken, RuntimeError> {
        let name = self.required_string(fields, node_type, "action")?;
        if name.is_empty() {
            return Err(invalid(format!(
                "`{node_type}` node action name must not be empty"
            )));
        }
        if self.action_count >= self.limits.max_actions {
            return Err(invalid(format!(
                "UI tree exceeded maximum of {} actions",
                self.limits.max_actions
            )));
        }
        self.action_count += 1;
        (self.resolver)(&name)
    }

    fn parse_option(&mut self, value: &HostValue) -> Result<UiOption, RuntimeError> {
        let HostValue::Map(fields) = value else {
            return Err(invalid("`select` option must be a map"));
        };
        reject_unknown_fields(fields, &["value", "label"], "select option")?;
        let option_value = self.required_string(fields, "select option", "value")?;
        if option_value.is_empty() {
            return Err(invalid("`select` option value must not be empty"));
        }
        let label = self.required_string(fields, "select option", "label")?;
        Ok(UiOption::new(option_value, label))
    }

    fn required_string(
        &mut self,
        fields: &BTreeMap<String, HostValue>,
        node_type: &str,
        field: &str,
    ) -> Result<String, RuntimeError> {
        match fields.get(field) {
            None => Err(invalid(format!(
                "`{node_type}` node is missing required field `{field}`"
            ))),
            Some(HostValue::String(text)) => {
                self.check_text(field, text)?;
                Ok(text.clone())
            }
            Some(_) => Err(invalid(format!(
                "`{node_type}` node field `{field}` must be a string"
            ))),
        }
    }

    fn optional_string(
        &mut self,
        fields: &BTreeMap<String, HostValue>,
        node_type: &str,
        field: &str,
    ) -> Result<Option<String>, RuntimeError> {
        match fields.get(field) {
            None => Ok(None),
            Some(HostValue::String(text)) => {
                self.check_text(field, text)?;
                Ok(Some(text.clone()))
            }
            Some(_) => Err(invalid(format!(
                "`{node_type}` node field `{field}` must be a string when present"
            ))),
        }
    }

    fn check_text(&mut self, field: &str, text: &str) -> Result<(), RuntimeError> {
        if text.len() > self.limits.max_text_bytes {
            return Err(invalid(format!(
                "UI field `{field}` exceeded maximum of {} bytes",
                self.limits.max_text_bytes
            )));
        }
        self.text_bytes = self.text_bytes.saturating_add(text.len());
        if self.text_bytes > self.limits.max_total_text_bytes {
            return Err(invalid(format!(
                "UI tree exceeded maximum of {} text bytes",
                self.limits.max_total_text_bytes
            )));
        }
        Ok(())
    }
}

fn validate_button_draft_inputs(root: &UiNode) -> Result<(), RuntimeError> {
    let mut text_inputs = BTreeSet::new();
    collect_text_input_keys(root, &mut text_inputs);
    validate_button_draft_inputs_in(root, &text_inputs)
}

fn collect_text_input_keys(node: &UiNode, out: &mut BTreeSet<UiKey>) {
    match node {
        UiNode::Column { children, .. }
        | UiNode::Row { children, .. }
        | UiNode::Panel { children, .. }
        | UiNode::Scroll { children, .. } => {
            for child in children {
                collect_text_input_keys(child, out);
            }
        }
        UiNode::TextInput { key, .. } => {
            let _inserted = out.insert(key.clone());
        }
        UiNode::Button { .. }
        | UiNode::Select { .. }
        | UiNode::Checkbox { .. }
        | UiNode::Spacer { .. }
        | UiNode::Divider { .. }
        | UiNode::Text { .. }
        | UiNode::Image { .. } => {}
    }
}

fn validate_button_draft_inputs_in(
    node: &UiNode,
    text_inputs: &BTreeSet<UiKey>,
) -> Result<(), RuntimeError> {
    match node {
        UiNode::Column { children, .. }
        | UiNode::Row { children, .. }
        | UiNode::Panel { children, .. }
        | UiNode::Scroll { children, .. } => {
            for child in children {
                validate_button_draft_inputs_in(child, text_inputs)?;
            }
        }
        UiNode::Button {
            key,
            draft_input: Some(draft_input),
            ..
        } => {
            if !text_inputs.contains(draft_input) {
                return Err(invalid(format!(
                    "`button` node `{key}` draft_input `{draft_input}` must name a `text_input` node in the same tree"
                )));
            }
        }
        UiNode::Button { .. }
        | UiNode::TextInput { .. }
        | UiNode::Select { .. }
        | UiNode::Checkbox { .. }
        | UiNode::Spacer { .. }
        | UiNode::Divider { .. }
        | UiNode::Text { .. }
        | UiNode::Image { .. } => {}
    }
    Ok(())
}

fn reject_unknown_fields(
    fields: &BTreeMap<String, HostValue>,
    allowed: &[&str],
    node_type: &str,
) -> Result<(), RuntimeError> {
    for field in fields.keys() {
        if !allowed.contains(&field.as_str()) {
            return Err(invalid(format!(
                "unknown field `{field}` on `{node_type}` UI node"
            )));
        }
    }
    Ok(())
}

fn required_bool(
    fields: &BTreeMap<String, HostValue>,
    node_type: &str,
    field: &str,
) -> Result<bool, RuntimeError> {
    match fields.get(field) {
        None => Err(invalid(format!(
            "`{node_type}` node is missing required field `{field}`"
        ))),
        Some(HostValue::Bool(value)) => Ok(*value),
        Some(_) => Err(invalid(format!(
            "`{node_type}` node field `{field}` must be a boolean"
        ))),
    }
}

fn optional_sequence<'a>(
    fields: &'a BTreeMap<String, HostValue>,
    node_type: &str,
    field: &str,
) -> Result<&'a [HostValue], RuntimeError> {
    match fields.get(field) {
        None => Ok(&[]),
        Some(HostValue::Array(values)) => Ok(values.as_slice()),
        Some(HostValue::Map(values)) if values.is_empty() => Ok(&[]),
        Some(_) => Err(invalid(format!(
            "`{node_type}` node field `{field}` must be an array"
        ))),
    }
}

fn parse_style(
    fields: &BTreeMap<String, HostValue>,
    node_type: &str,
) -> Result<UiStyle, RuntimeError> {
    match fields.get("style") {
        None => Ok(UiStyle::default()),
        Some(HostValue::Map(tokens)) => parse_style_tokens(tokens, node_type),
        Some(_) => Err(invalid(format!(
            "`{node_type}` node field `style` must be a map"
        ))),
    }
}

fn parse_style_tokens(
    tokens: &BTreeMap<String, HostValue>,
    node_type: &str,
) -> Result<UiStyle, RuntimeError> {
    let mut style = UiStyle::default();
    for (key, value) in tokens {
        let token = match value {
            HostValue::String(token) => token.as_str(),
            _ => {
                return Err(invalid(format!(
                    "`{node_type}` node style `{key}` must be a string token"
                )));
            }
        };
        match key.as_str() {
            "gap" => style.gap = Some(parse_spacing(key, token)?),
            "padding" => style.padding = Some(parse_spacing(key, token)?),
            "align" => style.align = Some(parse_align(key, token)?),
            "justify" => style.justify = Some(parse_justify(key, token)?),
            "tone" => style.tone = Some(parse_tone(key, token)?),
            "variant" => style.variant = Some(parse_variant(key, token)?),
            "fit" => style.fit = Some(parse_image_fit(key, token)?),
            _ => {
                return Err(invalid(format!(
                    "unknown style key `{key}` on `{node_type}` UI node"
                )));
            }
        }
    }
    Ok(style)
}

fn parse_spacing(field: &str, token: &str) -> Result<UiSpacing, RuntimeError> {
    match token {
        "small" => Ok(UiSpacing::Small),
        "medium" => Ok(UiSpacing::Medium),
        "large" => Ok(UiSpacing::Large),
        _ => Err(unknown_style_token(field, token)),
    }
}

fn parse_align(field: &str, token: &str) -> Result<UiAlign, RuntimeError> {
    match token {
        "start" => Ok(UiAlign::Start),
        "center" => Ok(UiAlign::Center),
        "end" => Ok(UiAlign::End),
        "stretch" => Ok(UiAlign::Stretch),
        _ => Err(unknown_style_token(field, token)),
    }
}

fn parse_justify(field: &str, token: &str) -> Result<UiJustify, RuntimeError> {
    match token {
        "start" => Ok(UiJustify::Start),
        "center" => Ok(UiJustify::Center),
        "end" => Ok(UiJustify::End),
        "space_between" => Ok(UiJustify::SpaceBetween),
        _ => Err(unknown_style_token(field, token)),
    }
}

fn parse_tone(field: &str, token: &str) -> Result<UiTone, RuntimeError> {
    match token {
        "neutral" => Ok(UiTone::Neutral),
        "muted" => Ok(UiTone::Muted),
        "accent" => Ok(UiTone::Accent),
        "success" => Ok(UiTone::Success),
        "warning" => Ok(UiTone::Warning),
        "danger" => Ok(UiTone::Danger),
        _ => Err(unknown_style_token(field, token)),
    }
}

fn parse_variant(field: &str, token: &str) -> Result<UiVariant, RuntimeError> {
    match token {
        "primary" => Ok(UiVariant::Primary),
        "secondary" => Ok(UiVariant::Secondary),
        "ghost" => Ok(UiVariant::Ghost),
        _ => Err(unknown_style_token(field, token)),
    }
}

fn parse_image_fit(field: &str, token: &str) -> Result<UiImageFit, RuntimeError> {
    match token {
        "fit" => Ok(UiImageFit::Fit),
        "fill" => Ok(UiImageFit::Fill),
        "stretch" => Ok(UiImageFit::Stretch),
        _ => Err(unknown_style_token(field, token)),
    }
}

fn unknown_style_token(field: &str, token: &str) -> RuntimeError {
    invalid(format!("unknown `{field}` style token `{token}`"))
}

fn invalid(message: impl Into<String>) -> RuntimeError {
    RuntimeError::new(RuntimeErrorCode::UiTreeInvalid, message)
}

#[cfg(test)]
mod tests {
    use std::collections::BTreeMap;

    use freya_lua_host::HostValue;

    use crate::error::{RuntimeError, RuntimeErrorCode};
    use crate::ui::{
        UiActionToken, UiAlign, UiAsset, UiAssetId, UiAssetPixels, UiImageFit, UiJustify, UiKey,
        UiLimits, UiNode, UiOption, UiSpacing, UiStyle, UiTone, UiTree, UiVariant,
    };

    fn host_map(entries: impl IntoIterator<Item = (&'static str, HostValue)>) -> HostValue {
        HostValue::Map(
            entries
                .into_iter()
                .map(|(key, value)| (key.to_owned(), value))
                .collect(),
        )
    }

    fn option_value(value: &str, label: &str) -> HostValue {
        host_map([
            ("value", HostValue::from(value)),
            ("label", HostValue::from(label)),
        ])
    }

    fn text_node(key: &str, text: &str) -> HostValue {
        host_map([
            ("type", HostValue::from("text")),
            ("key", HostValue::from(key)),
            ("text", HostValue::from(text)),
        ])
    }

    fn button_node(key: &str, label: &str, action: &str) -> HostValue {
        host_map([
            ("type", HostValue::from("button")),
            ("key", HostValue::from(key)),
            ("label", HostValue::from(label)),
            ("action", HostValue::from(action)),
        ])
    }

    fn checkbox_node(key: &str, label: &str, checked: bool, action: &str) -> HostValue {
        host_map([
            ("type", HostValue::from("checkbox")),
            ("key", HostValue::from(key)),
            ("label", HostValue::from(label)),
            ("checked", HostValue::Bool(checked)),
            ("action", HostValue::from(action)),
        ])
    }

    fn text_input_node(key: &str, label: &str, action: &str) -> HostValue {
        host_map([
            ("type", HostValue::from("text_input")),
            ("key", HostValue::from(key)),
            ("label", HostValue::from(label)),
            ("action", HostValue::from(action)),
        ])
    }

    fn select_node(options: Vec<HostValue>, selected: Option<&str>) -> HostValue {
        let mut fields = vec![
            ("type", HostValue::from("select")),
            ("key", HostValue::from("choice")),
            ("label", HostValue::from("Choice")),
            ("action", HostValue::from("choose")),
            ("options", HostValue::Array(options)),
        ];
        if let Some(selected) = selected {
            fields.push(("selected", HostValue::from(selected)));
        }
        host_map(fields)
    }

    fn column_node(key: &str, children: Vec<HostValue>) -> HostValue {
        host_map([
            ("type", HostValue::from("column")),
            ("key", HostValue::from(key)),
            ("children", HostValue::Array(children)),
        ])
    }

    fn nested_columns(depth: usize) -> HostValue {
        let mut node = text_node("leaf", "bottom");
        for level in (0..depth).rev() {
            node = column_node(&format!("level_{level}"), vec![node]);
        }
        node
    }

    fn text_with_style(tokens: HostValue) -> HostValue {
        host_map([
            ("type", HostValue::from("text")),
            ("key", HostValue::from("styled")),
            ("text", HostValue::from("x")),
            ("style", tokens),
        ])
    }

    fn token_resolver(_: &str) -> Result<UiActionToken, RuntimeError> {
        Ok(UiActionToken::for_test(1))
    }

    fn expect_tree(result: Result<UiTree, RuntimeError>) -> UiTree {
        match result {
            Ok(tree) => tree,
            Err(error) => panic!("expected a valid UI tree, got {error}"),
        }
    }

    fn expect_ui_tree_invalid(value: &HostValue, limits: &UiLimits) -> RuntimeError {
        match UiTree::from_host_value(value, limits, token_resolver) {
            Ok(_) => panic!("expected the UI tree to be rejected"),
            Err(error) => {
                assert_eq!(error.code(), RuntimeErrorCode::UiTreeInvalid);
                error
            }
        }
    }

    struct RecordingResolver {
        names: Vec<String>,
        next: u64,
    }

    impl RecordingResolver {
        fn new() -> Self {
            Self {
                names: Vec::new(),
                next: 0,
            }
        }

        fn resolve(&mut self, name: &str) -> Result<UiActionToken, RuntimeError> {
            self.names.push(name.to_owned());
            self.next += 1;
            Ok(UiActionToken::for_test(self.next))
        }
    }

    #[test]
    fn every_node_variant_converts_with_resolved_action_tokens_and_style_tokens() {
        let value = host_map([
            ("type", HostValue::from("column")),
            ("key", HostValue::from("root")),
            ("label", HostValue::from("Chat")),
            (
                "style",
                host_map([
                    ("gap", HostValue::from("medium")),
                    ("padding", HostValue::from("large")),
                    ("align", HostValue::from("center")),
                    ("justify", HostValue::from("space_between")),
                    ("tone", HostValue::from("accent")),
                    ("variant", HostValue::from("primary")),
                ]),
            ),
            (
                "children",
                HostValue::array([
                    host_map([
                        ("type", HostValue::from("row")),
                        ("key", HostValue::from("toolbar")),
                        (
                            "children",
                            HostValue::array([
                                host_map([
                                    ("type", HostValue::from("spacer")),
                                    ("key", HostValue::from("toolbar.spacer")),
                                ]),
                                host_map([
                                    ("type", HostValue::from("divider")),
                                    ("key", HostValue::from("toolbar.divider")),
                                ]),
                                host_map([
                                    ("type", HostValue::from("text")),
                                    ("key", HostValue::from("heading")),
                                    ("text", HostValue::from("Chat")),
                                    ("style", host_map([("tone", HostValue::from("muted"))])),
                                ]),
                                host_map([
                                    ("type", HostValue::from("button")),
                                    ("key", HostValue::from("send")),
                                    ("label", HostValue::from("Send")),
                                    ("action", HostValue::from("send")),
                                    ("style", host_map([("variant", HostValue::from("primary"))])),
                                ]),
                            ]),
                        ),
                    ]),
                    host_map([
                        ("type", HostValue::from("panel")),
                        ("key", HostValue::from("body")),
                        ("label", HostValue::from("Body")),
                        (
                            "children",
                            HostValue::array([host_map([
                                ("type", HostValue::from("scroll")),
                                ("key", HostValue::from("transcript")),
                                ("label", HostValue::from("Conversation")),
                                (
                                    "children",
                                    HostValue::array([
                                        host_map([
                                            ("type", HostValue::from("text_input")),
                                            ("key", HostValue::from("prompt")),
                                            ("label", HostValue::from("Prompt")),
                                            ("value", HostValue::from("hello")),
                                            ("placeholder", HostValue::from("Write a message")),
                                            ("action", HostValue::from("submit")),
                                        ]),
                                        host_map([
                                            ("type", HostValue::from("select")),
                                            ("key", HostValue::from("model")),
                                            ("label", HostValue::from("Model")),
                                            (
                                                "options",
                                                HostValue::array([
                                                    option_value("scripted", "Scripted"),
                                                    option_value("other", "Other"),
                                                ]),
                                            ),
                                            ("selected", HostValue::from("scripted")),
                                            ("action", HostValue::from("select_model")),
                                        ]),
                                        host_map([
                                            ("type", HostValue::from("checkbox")),
                                            ("key", HostValue::from("stream")),
                                            ("label", HostValue::from("Stream")),
                                            ("checked", HostValue::Bool(true)),
                                            ("action", HostValue::from("toggle_stream")),
                                        ]),
                                    ]),
                                ),
                            ])]),
                        ),
                    ]),
                ]),
            ),
        ]);

        let mut resolver = RecordingResolver::new();
        let tree = expect_tree(UiTree::from_host_value(
            &value,
            &UiLimits::default(),
            |name| resolver.resolve(name),
        ));

        assert_eq!(
            resolver.names,
            vec![
                "send".to_owned(),
                "submit".to_owned(),
                "select_model".to_owned(),
                "toggle_stream".to_owned(),
            ]
        );

        let expected = UiTree::new(UiNode::Column {
            key: UiKey::new("root"),
            label: Some("Chat".to_owned()),
            style: UiStyle {
                gap: Some(UiSpacing::Medium),
                padding: Some(UiSpacing::Large),
                align: Some(UiAlign::Center),
                justify: Some(UiJustify::SpaceBetween),
                tone: Some(UiTone::Accent),
                variant: Some(UiVariant::Primary),
                fit: None,
            },
            children: vec![
                UiNode::Row {
                    key: UiKey::new("toolbar"),
                    label: None,
                    style: UiStyle::default(),
                    children: vec![
                        UiNode::Spacer {
                            key: UiKey::new("toolbar.spacer"),
                            style: UiStyle::default(),
                        },
                        UiNode::Divider {
                            key: UiKey::new("toolbar.divider"),
                            style: UiStyle::default(),
                        },
                        UiNode::Text {
                            key: UiKey::new("heading"),
                            text: "Chat".to_owned(),
                            style: UiStyle {
                                tone: Some(UiTone::Muted),
                                ..UiStyle::default()
                            },
                        },
                        UiNode::Button {
                            key: UiKey::new("send"),
                            label: "Send".to_owned(),
                            action: UiActionToken::for_test(1),
                            draft_input: None,
                            style: UiStyle {
                                variant: Some(UiVariant::Primary),
                                ..UiStyle::default()
                            },
                        },
                    ],
                },
                UiNode::Panel {
                    key: UiKey::new("body"),
                    label: Some("Body".to_owned()),
                    style: UiStyle::default(),
                    children: vec![UiNode::Scroll {
                        key: UiKey::new("transcript"),
                        label: Some("Conversation".to_owned()),
                        style: UiStyle::default(),
                        children: vec![
                            UiNode::TextInput {
                                key: UiKey::new("prompt"),
                                label: "Prompt".to_owned(),
                                value: Some("hello".to_owned()),
                                placeholder: Some("Write a message".to_owned()),
                                action: UiActionToken::for_test(2),
                                style: UiStyle::default(),
                            },
                            UiNode::Select {
                                key: UiKey::new("model"),
                                label: "Model".to_owned(),
                                options: vec![
                                    UiOption::new("scripted", "Scripted"),
                                    UiOption::new("other", "Other"),
                                ],
                                selected: Some("scripted".to_owned()),
                                action: UiActionToken::for_test(3),
                                style: UiStyle::default(),
                            },
                            UiNode::Checkbox {
                                key: UiKey::new("stream"),
                                label: "Stream".to_owned(),
                                checked: true,
                                action: UiActionToken::for_test(4),
                                style: UiStyle::default(),
                            },
                        ],
                    }],
                },
            ],
        });
        assert_eq!(tree, expected);
    }

    #[test]
    fn every_closed_style_token_parses() {
        let cases: [(&'static str, &'static str); 26] = [
            ("gap", "small"),
            ("gap", "medium"),
            ("gap", "large"),
            ("padding", "small"),
            ("padding", "medium"),
            ("padding", "large"),
            ("align", "start"),
            ("align", "center"),
            ("align", "end"),
            ("align", "stretch"),
            ("justify", "start"),
            ("justify", "center"),
            ("justify", "end"),
            ("justify", "space_between"),
            ("tone", "neutral"),
            ("tone", "muted"),
            ("tone", "accent"),
            ("tone", "success"),
            ("tone", "warning"),
            ("tone", "danger"),
            ("variant", "primary"),
            ("variant", "secondary"),
            ("variant", "ghost"),
            ("fit", "fit"),
            ("fit", "fill"),
            ("fit", "stretch"),
        ];
        for (field, token) in cases {
            let value = text_with_style(host_map([(field, HostValue::from(token))]));
            let tree = expect_tree(UiTree::from_host_value(
                &value,
                &UiLimits::default(),
                token_resolver,
            ));
            let UiNode::Text { style, .. } = tree.root() else {
                panic!("the styled node must be text");
            };
            match field {
                "gap" => assert_eq!(style.gap.map(UiSpacing::as_str), Some(token)),
                "padding" => assert_eq!(style.padding.map(UiSpacing::as_str), Some(token)),
                "align" => assert_eq!(style.align.map(UiAlign::as_str), Some(token)),
                "justify" => assert_eq!(style.justify.map(UiJustify::as_str), Some(token)),
                "tone" => assert_eq!(style.tone.map(UiTone::as_str), Some(token)),
                "variant" => assert_eq!(style.variant.map(UiVariant::as_str), Some(token)),
                "fit" => assert_eq!(style.fit.map(UiImageFit::as_str), Some(token)),
                _ => panic!("unexpected style field {field}"),
            }
        }
    }

    #[test]
    fn unknown_style_keys_and_tokens_are_rejected() {
        let cases = [
            host_map([("color", HostValue::from("red"))]),
            host_map([("gap", HostValue::from("huge"))]),
            host_map([("padding", HostValue::from("mediumish"))]),
            host_map([("align", HostValue::from("middle"))]),
            host_map([("justify", HostValue::from("space_around"))]),
            host_map([("tone", HostValue::from("primary"))]),
            host_map([("variant", HostValue::from("outline"))]),
            host_map([("gap", HostValue::Integer(1))]),
        ];
        for tokens in cases {
            expect_ui_tree_invalid(&text_with_style(tokens), &UiLimits::default());
        }
    }

    #[test]
    fn unknown_and_malformed_node_types_are_rejected() {
        let limits = UiLimits::default();
        let unknown = host_map([
            ("type", HostValue::from("canvas")),
            ("key", HostValue::from("root")),
        ]);
        expect_ui_tree_invalid(&unknown, &limits);

        let missing = host_map([("key", HostValue::from("root"))]);
        expect_ui_tree_invalid(&missing, &limits);

        let wrong = host_map([
            ("type", HostValue::Integer(1)),
            ("key", HostValue::from("root")),
        ]);
        expect_ui_tree_invalid(&wrong, &limits);

        expect_ui_tree_invalid(&HostValue::from("text"), &limits);
    }

    #[test]
    fn unknown_fields_are_rejected_on_every_node_kind() {
        let cases = [
            host_map([
                ("type", HostValue::from("column")),
                ("key", HostValue::from("root")),
                ("on_click", HostValue::from("x")),
            ]),
            host_map([
                ("type", HostValue::from("row")),
                ("key", HostValue::from("root")),
                ("text", HostValue::from("x")),
            ]),
            host_map([
                ("type", HostValue::from("panel")),
                ("key", HostValue::from("root")),
                ("action", HostValue::from("x")),
            ]),
            host_map([
                ("type", HostValue::from("scroll")),
                ("key", HostValue::from("root")),
                ("checked", HostValue::Bool(true)),
            ]),
            host_map([
                ("type", HostValue::from("spacer")),
                ("key", HostValue::from("root")),
                ("label", HostValue::from("x")),
            ]),
            host_map([
                ("type", HostValue::from("divider")),
                ("key", HostValue::from("root")),
                ("children", HostValue::Array(Vec::new())),
            ]),
            host_map([
                ("type", HostValue::from("text")),
                ("key", HostValue::from("root")),
                ("text", HostValue::from("x")),
                ("action", HostValue::from("x")),
            ]),
            host_map([
                ("type", HostValue::from("button")),
                ("key", HostValue::from("root")),
                ("label", HostValue::from("x")),
                ("action", HostValue::from("x")),
                ("checked", HostValue::Bool(true)),
            ]),
            host_map([
                ("type", HostValue::from("text_input")),
                ("key", HostValue::from("root")),
                ("label", HostValue::from("x")),
                ("action", HostValue::from("x")),
                ("text", HostValue::from("x")),
            ]),
            host_map([
                ("type", HostValue::from("select")),
                ("key", HostValue::from("root")),
                ("label", HostValue::from("x")),
                ("action", HostValue::from("x")),
                ("checked", HostValue::Bool(true)),
            ]),
            host_map([
                ("type", HostValue::from("checkbox")),
                ("key", HostValue::from("root")),
                ("label", HostValue::from("x")),
                ("action", HostValue::from("x")),
                ("placeholder", HostValue::from("x")),
            ]),
        ];
        for case in cases {
            expect_ui_tree_invalid(&case, &UiLimits::default());
        }
    }

    #[test]
    fn interactive_nodes_require_an_action() {
        let limits = UiLimits::default();
        let cases = [
            host_map([
                ("type", HostValue::from("button")),
                ("key", HostValue::from("go")),
                ("label", HostValue::from("Go")),
            ]),
            host_map([
                ("type", HostValue::from("text_input")),
                ("key", HostValue::from("prompt")),
                ("label", HostValue::from("Prompt")),
            ]),
            host_map([
                ("type", HostValue::from("select")),
                ("key", HostValue::from("choice")),
                ("label", HostValue::from("Choice")),
            ]),
            host_map([
                ("type", HostValue::from("checkbox")),
                ("key", HostValue::from("stream")),
                ("label", HostValue::from("Stream")),
                ("checked", HostValue::Bool(false)),
            ]),
        ];
        for case in cases {
            expect_ui_tree_invalid(&case, &limits);
        }
    }

    #[test]
    fn required_fields_are_enforced() {
        let cases = [
            host_map([
                ("type", HostValue::from("text")),
                ("key", HostValue::from("k")),
            ]),
            host_map([
                ("type", HostValue::from("text")),
                ("text", HostValue::from("x")),
            ]),
            host_map([
                ("type", HostValue::from("button")),
                ("key", HostValue::from("k")),
                ("action", HostValue::from("a")),
            ]),
            host_map([
                ("type", HostValue::from("button")),
                ("key", HostValue::from("k")),
                ("label", HostValue::from("L")),
            ]),
            host_map([
                ("type", HostValue::from("text_input")),
                ("key", HostValue::from("k")),
                ("action", HostValue::from("a")),
            ]),
            host_map([
                ("type", HostValue::from("select")),
                ("key", HostValue::from("k")),
                ("action", HostValue::from("a")),
            ]),
            host_map([
                ("type", HostValue::from("checkbox")),
                ("key", HostValue::from("k")),
                ("label", HostValue::from("L")),
                ("action", HostValue::from("a")),
            ]),
            host_map([
                (
                    "options",
                    HostValue::array([host_map([("value", HostValue::from("v"))])]),
                ),
                ("type", HostValue::from("select")),
                ("key", HostValue::from("k")),
                ("label", HostValue::from("L")),
                ("action", HostValue::from("a")),
            ]),
            host_map([
                (
                    "options",
                    HostValue::array([host_map([("label", HostValue::from("V"))])]),
                ),
                ("type", HostValue::from("select")),
                ("key", HostValue::from("k")),
                ("label", HostValue::from("L")),
                ("action", HostValue::from("a")),
            ]),
        ];
        for case in cases {
            expect_ui_tree_invalid(&case, &UiLimits::default());
        }
    }

    #[test]
    fn wrong_host_value_types_are_rejected() {
        let cases = [
            host_map([
                ("type", HostValue::from("text")),
                ("key", HostValue::Integer(7)),
                ("text", HostValue::from("x")),
            ]),
            host_map([
                ("type", HostValue::from("text")),
                ("key", HostValue::from("k")),
                ("text", HostValue::Bool(true)),
            ]),
            host_map([
                ("type", HostValue::from("column")),
                ("key", HostValue::from("root")),
                ("label", HostValue::Bool(true)),
            ]),
            host_map([
                ("type", HostValue::from("column")),
                ("key", HostValue::from("root")),
                ("label", HostValue::Null),
            ]),
            host_map([
                ("type", HostValue::from("column")),
                ("key", HostValue::from("root")),
                ("style", HostValue::from("primary")),
            ]),
            host_map([
                ("type", HostValue::from("column")),
                ("key", HostValue::from("root")),
                ("children", HostValue::from("nope")),
            ]),
            host_map([
                ("type", HostValue::from("column")),
                ("key", HostValue::from("root")),
                ("children", host_map([("x", HostValue::from("y"))])),
            ]),
            host_map([
                ("type", HostValue::from("button")),
                ("key", HostValue::from("k")),
                ("label", HostValue::from("L")),
                ("action", HostValue::Integer(1)),
            ]),
            host_map([
                ("type", HostValue::from("text_input")),
                ("key", HostValue::from("k")),
                ("label", HostValue::from("L")),
                ("action", HostValue::from("a")),
                ("value", HostValue::Bool(false)),
            ]),
            host_map([
                ("type", HostValue::from("text_input")),
                ("key", HostValue::from("k")),
                ("label", HostValue::from("L")),
                ("action", HostValue::from("a")),
                ("placeholder", HostValue::Null),
            ]),
            host_map([
                ("type", HostValue::from("select")),
                ("key", HostValue::from("k")),
                ("label", HostValue::from("L")),
                ("action", HostValue::from("a")),
                ("options", HostValue::from("x")),
            ]),
            host_map([
                ("type", HostValue::from("select")),
                ("key", HostValue::from("k")),
                ("label", HostValue::from("L")),
                ("action", HostValue::from("a")),
                ("selected", HostValue::Bool(true)),
            ]),
            host_map([
                ("type", HostValue::from("select")),
                ("key", HostValue::from("k")),
                ("label", HostValue::from("L")),
                ("action", HostValue::from("a")),
                ("options", HostValue::array([HostValue::from("x")])),
            ]),
            host_map([
                ("type", HostValue::from("checkbox")),
                ("key", HostValue::from("k")),
                ("label", HostValue::from("L")),
                ("action", HostValue::from("a")),
                ("checked", HostValue::from("yes")),
            ]),
        ];
        for case in cases {
            expect_ui_tree_invalid(&case, &UiLimits::default());
        }
    }

    #[test]
    fn optional_fields_default_when_omitted() {
        let tree = expect_tree(UiTree::from_host_value(
            &column_node("root", Vec::new()),
            &UiLimits::default(),
            token_resolver,
        ));
        assert_eq!(
            tree,
            UiTree::new(UiNode::Column {
                key: UiKey::new("root"),
                label: None,
                style: UiStyle::default(),
                children: Vec::new(),
            })
        );

        let input = expect_tree(UiTree::from_host_value(
            &text_input_node("prompt", "Prompt", "submit"),
            &UiLimits::default(),
            token_resolver,
        ));
        assert_eq!(
            input,
            UiTree::new(UiNode::TextInput {
                key: UiKey::new("prompt"),
                label: "Prompt".to_owned(),
                value: None,
                placeholder: None,
                action: UiActionToken::for_test(1),
                style: UiStyle::default(),
            })
        );

        let select = expect_tree(UiTree::from_host_value(
            &select_node(Vec::new(), None),
            &UiLimits::default(),
            token_resolver,
        ));
        assert_eq!(
            select,
            UiTree::new(UiNode::Select {
                key: UiKey::new("choice"),
                label: "Choice".to_owned(),
                options: Vec::new(),
                selected: None,
                action: UiActionToken::for_test(1),
                style: UiStyle::default(),
            })
        );
    }

    #[test]
    fn empty_lua_tables_are_accepted_as_empty_children_and_options() {
        let empty_map = HostValue::Map(BTreeMap::new());
        let column = host_map([
            ("type", HostValue::from("column")),
            ("key", HostValue::from("root")),
            ("children", empty_map.clone()),
        ]);
        let tree = expect_tree(UiTree::from_host_value(
            &column,
            &UiLimits::default(),
            token_resolver,
        ));
        assert_eq!(
            tree,
            UiTree::new(UiNode::Column {
                key: UiKey::new("root"),
                label: None,
                style: UiStyle::default(),
                children: Vec::new(),
            })
        );

        let select = select_node(Vec::new(), None);
        let HostValue::Map(mut fields) = select else {
            panic!("the select node helper must build a map");
        };
        let _previous = fields.insert("options".to_owned(), empty_map);
        let tree = expect_tree(UiTree::from_host_value(
            &HostValue::Map(fields),
            &UiLimits::default(),
            token_resolver,
        ));
        let UiNode::Select { options, .. } = tree.root() else {
            panic!("the select tree root must be a select");
        };
        assert!(options.is_empty());
    }

    #[test]
    fn empty_keys_action_names_and_option_values_are_rejected() {
        let limits = UiLimits::default();
        expect_ui_tree_invalid(&text_node("", "x"), &limits);
        expect_ui_tree_invalid(&button_node("go", "Go", ""), &limits);
        expect_ui_tree_invalid(&select_node(vec![option_value("", "Empty")], None), &limits);
    }

    #[test]
    fn duplicate_node_keys_are_rejected_across_the_tree() {
        let sibling_duplicates = column_node(
            "root",
            vec![text_node("same", "one"), text_node("same", "two")],
        );
        expect_ui_tree_invalid(&sibling_duplicates, &UiLimits::default());

        let nested_duplicate = column_node(
            "root",
            vec![column_node("inner", vec![text_node("root", "shadow")])],
        );
        expect_ui_tree_invalid(&nested_duplicate, &UiLimits::default());
    }

    #[test]
    fn select_options_and_selection_are_validated() {
        let limits = UiLimits::default();
        expect_ui_tree_invalid(
            &select_node(
                vec![option_value("a", "A"), option_value("a", "Again")],
                None,
            ),
            &limits,
        );
        expect_ui_tree_invalid(
            &select_node(vec![option_value("a", "A")], Some("b")),
            &limits,
        );
        expect_ui_tree_invalid(&select_node(Vec::new(), Some("a")), &limits);

        let extra_field = host_map([
            ("value", HostValue::from("a")),
            ("label", HostValue::from("A")),
            ("extra", HostValue::from("x")),
        ]);
        expect_ui_tree_invalid(&select_node(vec![extra_field], None), &limits);

        let valid = select_node(
            vec![option_value("a", "A"), option_value("b", "B")],
            Some("b"),
        );
        let tree = expect_tree(UiTree::from_host_value(&valid, &limits, token_resolver));
        let UiNode::Select {
            options,
            selected,
            action,
            ..
        } = tree.root()
        else {
            panic!("the select tree root must be a select");
        };
        assert_eq!(options, &[UiOption::new("a", "A"), UiOption::new("b", "B")]);
        assert_eq!(selected.as_deref(), Some("b"));
        assert_eq!(*action, UiActionToken::for_test(1));
    }

    #[test]
    fn button_draft_input_must_name_a_text_input_in_the_same_tree() {
        let limits = UiLimits::default();
        let valid = column_node(
            "root",
            vec![
                host_map([
                    ("type", HostValue::from("text_input")),
                    ("key", HostValue::from("prompt")),
                    ("label", HostValue::from("Prompt")),
                    ("action", HostValue::from("compose")),
                ]),
                host_map([
                    ("type", HostValue::from("button")),
                    ("key", HostValue::from("send")),
                    ("label", HostValue::from("Send")),
                    ("action", HostValue::from("send")),
                    ("draft_input", HostValue::from("prompt")),
                ]),
            ],
        );
        let tree = expect_tree(UiTree::from_host_value(&valid, &limits, token_resolver));
        let root = tree.root();
        let UiNode::Column { children, .. } = root else {
            panic!("the valid tree root must be a column");
        };
        let UiNode::Button { draft_input, .. } = &children[1] else {
            panic!("the second child must be the button");
        };
        assert_eq!(draft_input.as_ref().map(|key| key.as_str()), Some("prompt"));

        let empty = host_map([
            ("type", HostValue::from("button")),
            ("key", HostValue::from("send")),
            ("label", HostValue::from("Send")),
            ("action", HostValue::from("send")),
            ("draft_input", HostValue::from("")),
        ]);
        expect_ui_tree_invalid(&empty, &limits);

        let non_string = host_map([
            ("type", HostValue::from("button")),
            ("key", HostValue::from("send")),
            ("label", HostValue::from("Send")),
            ("action", HostValue::from("send")),
            ("draft_input", HostValue::Bool(true)),
        ]);
        expect_ui_tree_invalid(&non_string, &limits);

        let unknown = column_node(
            "root",
            vec![host_map([
                ("type", HostValue::from("button")),
                ("key", HostValue::from("send")),
                ("label", HostValue::from("Send")),
                ("action", HostValue::from("send")),
                ("draft_input", HostValue::from("missing")),
            ])],
        );
        expect_ui_tree_invalid(&unknown, &limits);

        let non_input = column_node(
            "root",
            vec![
                host_map([
                    ("type", HostValue::from("text")),
                    ("key", HostValue::from("body")),
                    ("text", HostValue::from("text")),
                ]),
                host_map([
                    ("type", HostValue::from("button")),
                    ("key", HostValue::from("send")),
                    ("label", HostValue::from("Send")),
                    ("action", HostValue::from("send")),
                    ("draft_input", HostValue::from("body")),
                ]),
            ],
        );
        expect_ui_tree_invalid(&non_input, &limits);
    }

    #[test]
    fn invalid_limits_are_rejected_before_conversion() {
        let limits = UiLimits {
            max_nodes: 0,
            ..UiLimits::default()
        };
        let mut calls = 0;
        let error = match UiTree::from_host_value(&button_node("go", "Go", "run"), &limits, |_| {
            calls += 1;
            Ok(UiActionToken::for_test(1))
        }) {
            Ok(_) => panic!("invalid limits must be rejected"),
            Err(error) => error,
        };
        assert_eq!(error.code(), RuntimeErrorCode::InvalidArgument);
        assert_eq!(calls, 0);
    }

    #[test]
    fn max_depth_counts_the_root_as_depth_zero() {
        let allowed_limits = UiLimits {
            max_depth: 1,
            ..UiLimits::default()
        };
        assert!(
            UiTree::from_host_value(&nested_columns(1), &allowed_limits, token_resolver).is_ok()
        );
        expect_ui_tree_invalid(&nested_columns(2), &allowed_limits);
    }

    #[test]
    fn max_nodes_counts_every_node_including_the_root() {
        let value = column_node("root", vec![text_node("a", "1"), text_node("b", "2")]);
        let allowed = UiLimits {
            max_nodes: 3,
            ..UiLimits::default()
        };
        assert!(UiTree::from_host_value(&value, &allowed, token_resolver).is_ok());
        let exceeded = UiLimits {
            max_nodes: 2,
            ..UiLimits::default()
        };
        expect_ui_tree_invalid(&value, &exceeded);
    }

    #[test]
    fn max_children_is_enforced_per_container() {
        let value = column_node("root", vec![text_node("a", "1"), text_node("b", "2")]);
        let allowed = UiLimits {
            max_children: 2,
            ..UiLimits::default()
        };
        assert!(UiTree::from_host_value(&value, &allowed, token_resolver).is_ok());
        let exceeded = UiLimits {
            max_children: 1,
            ..UiLimits::default()
        };
        expect_ui_tree_invalid(&value, &exceeded);
    }

    #[test]
    fn max_options_is_enforced_per_select() {
        let value = select_node(vec![option_value("a", "A"), option_value("b", "B")], None);
        let allowed = UiLimits {
            max_options: 2,
            ..UiLimits::default()
        };
        assert!(UiTree::from_host_value(&value, &allowed, token_resolver).is_ok());
        let exceeded = UiLimits {
            max_options: 1,
            ..UiLimits::default()
        };
        expect_ui_tree_invalid(&value, &exceeded);
    }

    #[test]
    fn max_actions_bounds_resolved_action_references() {
        let value = column_node(
            "root",
            vec![
                button_node("first", "First", "act_first"),
                checkbox_node("second", "Second", false, "act_second"),
            ],
        );
        let allowed = UiLimits {
            max_actions: 2,
            ..UiLimits::default()
        };
        assert!(UiTree::from_host_value(&value, &allowed, token_resolver).is_ok());

        let exceeded = UiLimits {
            max_actions: 1,
            ..UiLimits::default()
        };
        let mut seen = Vec::new();
        let error = match UiTree::from_host_value(&value, &exceeded, |name| {
            seen.push(name.to_owned());
            Ok(UiActionToken::for_test(1))
        }) {
            Ok(_) => panic!("the action limit must reject a third action reference"),
            Err(error) => error,
        };
        assert_eq!(error.code(), RuntimeErrorCode::UiTreeInvalid);
        assert_eq!(seen, vec!["act_first".to_owned()]);
    }

    #[test]
    fn max_text_bytes_is_enforced_for_every_text_field() {
        let limits = UiLimits {
            max_text_bytes: 4,
            ..UiLimits::default()
        };
        let long = "12345";
        let cases = [
            text_node(long, "x"),
            host_map([
                ("type", HostValue::from("column")),
                ("key", HostValue::from("root")),
                ("label", HostValue::from(long)),
            ]),
            text_node("k", long),
            host_map([
                ("type", HostValue::from("button")),
                ("key", HostValue::from("k")),
                ("label", HostValue::from(long)),
                ("action", HostValue::from("a")),
            ]),
            host_map([
                ("type", HostValue::from("button")),
                ("key", HostValue::from("k")),
                ("label", HostValue::from("L")),
                ("action", HostValue::from(long)),
            ]),
            host_map([
                ("type", HostValue::from("text_input")),
                ("key", HostValue::from("k")),
                ("label", HostValue::from(long)),
                ("action", HostValue::from("a")),
            ]),
            host_map([
                ("type", HostValue::from("text_input")),
                ("key", HostValue::from("k")),
                ("label", HostValue::from("L")),
                ("value", HostValue::from(long)),
                ("action", HostValue::from("a")),
            ]),
            host_map([
                ("type", HostValue::from("text_input")),
                ("key", HostValue::from("k")),
                ("label", HostValue::from("L")),
                ("placeholder", HostValue::from(long)),
                ("action", HostValue::from("a")),
            ]),
            host_map([
                ("type", HostValue::from("select")),
                ("key", HostValue::from("k")),
                ("label", HostValue::from(long)),
                ("action", HostValue::from("a")),
            ]),
            select_node(vec![option_value(long, "L")], None),
            select_node(vec![option_value("v", long)], None),
            select_node(vec![option_value("ok", "OK")], Some(long)),
            checkbox_node("k", long, false, "a"),
        ];
        for case in cases {
            expect_ui_tree_invalid(&case, &limits);
        }
    }

    #[test]
    fn max_text_bytes_counts_utf8_bytes_and_accepts_the_boundary() {
        let boundary = UiLimits {
            max_text_bytes: 4,
            ..UiLimits::default()
        };
        assert!(
            UiTree::from_host_value(&text_node("k", "abcd"), &boundary, token_resolver).is_ok()
        );

        let utf8_limits = UiLimits {
            max_text_bytes: 3,
            ..UiLimits::default()
        };
        assert!(
            UiTree::from_host_value(&text_node("k", "é"), &utf8_limits, token_resolver).is_ok()
        );
        expect_ui_tree_invalid(&text_node("k", "éé"), &utf8_limits);
    }

    #[test]
    fn max_total_text_bytes_bounds_the_whole_tree() {
        let limits = UiLimits {
            max_text_bytes: 8,
            max_total_text_bytes: 20,
            max_nodes: 16,
            ..UiLimits::default()
        };
        // root key 4 + child key 1 + text 8 + child key 1 + text 8 = 22.
        let within = column_node("root", vec![text_node("a", "12345678")]);
        assert!(UiTree::from_host_value(&within, &limits, token_resolver).is_ok());

        let exceeded = column_node(
            "root",
            vec![text_node("a", "12345678"), text_node("b", "12345678")],
        );
        let error = expect_ui_tree_invalid(&exceeded, &limits);
        assert!(
            error.message().contains("text bytes"),
            "the total text budget reason was lost: {}",
            error.message()
        );
    }

    #[test]
    fn action_resolver_errors_propagate_unchanged() {
        let value = column_node(
            "root",
            vec![
                button_node("first", "First", "go_first"),
                button_node("second", "Second", "go_second"),
            ],
        );
        let failure = RuntimeError::new(RuntimeErrorCode::ToolFailed, "handler is not registered");
        let mut seen = Vec::new();
        let error = match UiTree::from_host_value(&value, &UiLimits::default(), |name| {
            seen.push(name.to_owned());
            if name == "go_second" {
                return Err(failure.clone());
            }
            Ok(UiActionToken::for_test(1))
        }) {
            Ok(_) => panic!("the resolver error must abort conversion"),
            Err(error) => error,
        };
        assert_eq!(error, failure);
        assert_eq!(error.code(), RuntimeErrorCode::ToolFailed);
        assert_eq!(seen, vec!["go_first".to_owned(), "go_second".to_owned()]);
    }

    #[test]
    fn invalid_tree_errors_use_the_stable_ui_tree_invalid_code() {
        let error = expect_ui_tree_invalid(&text_node("", "x"), &UiLimits::default());
        assert_eq!(error.code().as_str(), "UI_TREE_INVALID");
        assert_eq!(error.code(), RuntimeErrorCode::UiTreeInvalid);
    }

    fn image_node(key: &str, asset: HostValue) -> HostValue {
        host_map([
            ("type", HostValue::from("image")),
            ("key", HostValue::from(key)),
            ("label", HostValue::from("Logo")),
            ("asset", asset),
            ("style", host_map([("fit", HostValue::from("fill"))])),
        ])
    }

    fn test_asset(raw: u64, width: u32, height: u32, fill: u8) -> UiAsset {
        let rgba = vec![fill; (width * height * 4) as usize];
        let pixels = match UiAssetPixels::from_rgba(width, height, rgba) {
            Ok(pixels) => pixels,
            Err(error) => panic!("test pixels must be valid: {error}"),
        };
        UiAsset::from_pixels(UiAssetId::for_test(raw), pixels)
    }

    #[test]
    fn image_nodes_resolve_opaque_handles_and_store_owned_asset_data() {
        let asset = test_asset(7, 2, 1, 3);
        let value = image_node("logo", HostValue::from("uiasset-good"));
        let mut seen = Vec::new();
        let resolved = test_asset(7, 2, 1, 3);
        let tree = expect_tree(UiTree::from_host_value_with_assets(
            &value,
            &UiLimits::default(),
            token_resolver,
            |handle| {
                seen.push(handle.to_owned());
                if handle == "uiasset-good" {
                    Ok(resolved.clone())
                } else {
                    Err(RuntimeError::new(
                        RuntimeErrorCode::UiTreeInvalid,
                        "unknown asset handle",
                    ))
                }
            },
        ));
        assert_eq!(seen, vec!["uiasset-good".to_owned()]);
        assert_eq!(tree.assets().len(), 1);
        assert_eq!(tree.assets().get(&UiAssetId::for_test(7)), Some(&asset));
        match tree.root() {
            UiNode::Image {
                key,
                label,
                asset: resolved_id,
                style,
            } => {
                assert_eq!(key, &UiKey::new("logo"));
                assert_eq!(label.as_deref(), Some("Logo"));
                assert_eq!(*resolved_id, UiAssetId::for_test(7));
                assert_eq!(style.fit, Some(UiImageFit::Fill));
            }
            other => panic!("expected an image node, got {other:?}"),
        }
    }

    #[test]
    fn image_nodes_without_a_live_asset_resolver_fail_closed() {
        let value = image_node("logo", HostValue::from("uiasset-good"));
        expect_ui_tree_invalid(&value, &UiLimits::default());
    }

    #[test]
    fn image_nodes_reject_missing_malformed_and_non_string_asset_fields() {
        let limits = UiLimits::default();
        let cases = [
            host_map([
                ("type", HostValue::from("image")),
                ("key", HostValue::from("logo")),
            ]),
            image_node("logo", HostValue::from("")),
            image_node("logo", HostValue::Integer(7)),
            image_node("logo", host_map([("0", HostValue::Integer(255))])),
            host_map([
                ("type", HostValue::from("image")),
                ("key", HostValue::from("logo")),
                ("asset", HostValue::from("uiasset-good")),
                ("children", HostValue::Array(Vec::new())),
            ]),
        ];
        for case in cases {
            let error =
                match UiTree::from_host_value_with_assets(&case, &limits, token_resolver, |_| {
                    Ok(test_asset(1, 1, 1, 1))
                }) {
                    Ok(_) => panic!("a malformed image node must be rejected"),
                    Err(error) => error,
                };
            assert_eq!(error.code(), RuntimeErrorCode::UiTreeInvalid);
        }
    }

    #[test]
    fn image_handles_cannot_encode_urls_paths_or_data_uris() {
        let handles = [
            "https://example.com/logo.png",
            "file:///etc/passwd",
            "/etc/passwd",
            "../secret.png",
            "data:image/png;base64,AAAA",
            "AAAA",
        ];
        for handle in handles {
            let value = image_node("logo", HostValue::from(handle));
            let error = match UiTree::from_host_value_with_assets(
                &value,
                &UiLimits::default(),
                token_resolver,
                |candidate| {
                    if candidate == "uiasset-good" {
                        Ok(test_asset(1, 1, 1, 1))
                    } else {
                        Err(RuntimeError::new(
                            RuntimeErrorCode::UiTreeInvalid,
                            "unknown asset handle",
                        ))
                    }
                },
            ) {
                Ok(_) => panic!("`{handle}` must not resolve as an asset handle"),
                Err(error) => error,
            };
            assert_eq!(error.code(), RuntimeErrorCode::UiTreeInvalid);
        }
    }

    #[test]
    fn image_asset_references_are_bounded_per_tree() {
        let first = image_node("first", HostValue::from("uiasset-a"));
        let second = image_node("second", HostValue::from("uiasset-b"));
        let two = column_node("root", vec![first.clone(), second.clone()]);
        let limits = UiLimits {
            max_assets: 1,
            ..UiLimits::default()
        };
        let error =
            match UiTree::from_host_value_with_assets(&two, &limits, token_resolver, |handle| {
                match handle {
                    "uiasset-a" => Ok(test_asset(1, 1, 1, 1)),
                    "uiasset-b" => Ok(test_asset(2, 1, 1, 2)),
                    _ => Err(RuntimeError::new(
                        RuntimeErrorCode::UiTreeInvalid,
                        "unknown asset handle",
                    )),
                }
            }) {
                Ok(_) => panic!("two distinct assets must exceed max_assets of one"),
                Err(error) => error,
            };
        assert_eq!(error.code(), RuntimeErrorCode::UiTreeInvalid);

        let repeated = column_node(
            "root",
            vec![
                image_node("copy-a", HostValue::from("uiasset-a")),
                image_node("copy-b", HostValue::from("uiasset-a")),
                image_node("copy-c", HostValue::from("uiasset-a")),
            ],
        );
        let tree = expect_tree(UiTree::from_host_value_with_assets(
            &repeated,
            &limits,
            token_resolver,
            |handle| {
                if handle == "uiasset-a" {
                    Ok(test_asset(1, 1, 1, 1))
                } else {
                    Err(RuntimeError::new(
                        RuntimeErrorCode::UiTreeInvalid,
                        "unknown asset handle",
                    ))
                }
            },
        ));
        assert_eq!(tree.assets().len(), 1);
    }

    #[test]
    fn conflicting_pixel_data_for_one_asset_identity_is_rejected() {
        let value = column_node(
            "root",
            vec![
                image_node("first", HostValue::from("uiasset-a")),
                image_node("second", HostValue::from("uiasset-b")),
            ],
        );
        let error = match UiTree::from_host_value_with_assets(
            &value,
            &UiLimits::default(),
            token_resolver,
            |handle| match handle {
                "uiasset-a" => Ok(test_asset(3, 1, 1, 1)),
                "uiasset-b" => Ok(test_asset(3, 1, 1, 2)),
                _ => Err(RuntimeError::new(
                    RuntimeErrorCode::UiTreeInvalid,
                    "unknown asset handle",
                )),
            },
        ) {
            Ok(_) => panic!("conflicting pixels for one asset identity must be rejected"),
            Err(error) => error,
        };
        assert_eq!(error.code(), RuntimeErrorCode::UiTreeInvalid);
    }

    #[test]
    fn image_asset_handles_are_bounded_by_max_text_bytes() {
        let limits = UiLimits {
            max_text_bytes: 4,
            ..UiLimits::default()
        };
        let value = image_node("logo", HostValue::from("uiasset-long"));
        let error =
            match UiTree::from_host_value_with_assets(&value, &limits, token_resolver, |_| {
                Ok(test_asset(1, 1, 1, 1))
            }) {
                Ok(_) => panic!("an oversized handle must be rejected"),
                Err(error) => error,
            };
        assert_eq!(error.code(), RuntimeErrorCode::UiTreeInvalid);
    }
}
