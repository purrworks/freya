//! Presentation mapping from validated `ui/v1` snapshots to Rune elements.
//!
//! This module owns only presentation: it turns owned, read-only
//! [`UiSnapshot`], [`UiViewSnapshot`] and [`UiNode`] values into Rune [`El`]
//! trees without calling Lua, the runtime, a window, a GPU or any blocking
//! operation. Frontend shell composition (windows, slot layout, menus and
//! navigation) belongs to the desktop composition root.
//!
//! # Nodes, keys and accessibility
//!
//! Every `ui/v1` node maps to one Rune element tree:
//!
//! | `ui/v1` node | Rune element | Accessible role | Label |
//! | --- | --- | --- | --- |
//! | `column` | `col()` | `group` when labeled | optional container label |
//! | `row` | `row()` | `group` when labeled | optional container label |
//! | `panel` | `col()` card surface | `region` | optional region label |
//! | `scroll` | `col().scroll(ScrollSpec::default())` | `region` | optional region label |
//! | `spacer` | `spacer()` | default group | none |
//! | `divider` | `rule(1.0, ..)` | `separator` | none |
//! | `text` | `text(..)` | Rune `text` | text content |
//! | `image` | `el()` with `Pixels::from_rgba` | `image` | optional image label |
//! | `button` | `el()` with visible label | `button` | button label |
//! | `text_input` | `el()` textbox (stateless) / `rune::text_input` (controlled) | `textbox` | input label |
//! | `select` | `el()` combobox | `combobox` with listbox popup | select label |
//! | `checkbox` | `row()` with indicator and label | `checkbox` with checked state | checkbox label |
//!
//! Stable [`UiKey`] values are preserved as Rune keys with a deterministic
//! per-contribution scope: `freya:<escaped contribution id>:<node key>`. The
//! contribution id escapes `%` as `%25` and `:` as `%3A`, so the first colon
//! after `freya:` always ends the contribution scope and keys from two views of
//! one composed snapshot cannot collide. Internal presentation children (a
//! button's visible label, a checkbox indicator) carry no keys because they are
//! not semantic nodes; semantic child nodes are mapped recursively with their
//! own scoped keys. Mapped containers and scroll viewports use `min_h(0.0)` and
//! `shrink()` so a scroll region inside a bounded host slot shrinks to its
//! viewport and scrolls instead of expanding to content height; the host slot
//! and view wrapper continue that bounded chain.
//!
//! # Style tokens
//!
//! [`UiStyle`] tokens map only through the closed Rune design tokens in
//! `presentation::theme`: `gap` and `padding` use `rune::tok::space`, `align`
//! and `justify` use Rune flex alignment, `tone` maps to `rune::tok::theme` or
//! `rune::tok::accent` colors and `variant` selects Primary, Secondary or Ghost
//! surfaces for buttons and fields. No raw color, CSS string, URL or file path
//! can enter a mapped tree. `gap`, `align` and `justify` apply to layout
//! containers; `padding` also applies to text and interactive controls; `tone`
//! applies to text, dividers, container borders, panels and interactive
//! controls; `variant` applies to buttons and fields; `fit` selects Rune's
//! `SurfaceFit` for `image` nodes and `padding` also applies to images. Omitted
//! tokens leave the node's default presentation untouched.
//!
//! # Local image assets
//!
//! An `image` node carries an opaque runtime [`UiAssetId`]; its bounded
//! pre-decoded RGBA8 pixels are owned read-only data inside the validated
//! snapshot tree. The mapper builds a Rune `Pixels` value from that owned data
//! on the UI thread, sizes the element from the validated asset dimensions and
//! never calls the runtime or Lua. A missing asset entry at the mapper boundary
//! maps to a deterministic neutral host placeholder element with the same
//! scoped key and optional label instead of panicking.
//!
//! # Action seam and controlled input
//!
//! Interactive nodes capture their opaque [`UiActionToken`] and attach a Rune
//! handler that calls the injected [`UiActionSink`] with one
//! [`UiActionRequest`]. The sink is owned by the caller; it runs on the UI
//! thread, must stay non-blocking and must not call the runtime or Lua
//! directly. Forwarding requests to `RuntimeHandle::dispatch_ui_action` is the
//! command task's responsibility.
//!
//! Action payloads are closed maps of frontend input values:
//!
//! - `button`: empty map.
//! - `text_input`: `{"value": <current local draft>}`.
//! - `select`: `{"selected": <selected option value or empty string>}`.
//! - `checkbox`: `{"checked": <next boolean>}` because a press requests the
//!   next state; the runtime owns whether the snapshot accepts it.
//!
//! [`map_snapshot`] and [`map_view`] are the stateless presentation mapper from
//! milestone #19. They attach a semantic textbox with a press handler and need
//! no app state, which is useful for previews and callers that never edit.
//! [`map_snapshot_with_state`] and [`map_view_with_state`] map `text_input` to
//! Rune's real `text_input` element bound to a long-lived [`TextEdit`] in
//! [`PresentationState`] via an `on_edit_opt` lens. Local edits update the draft,
//! caret, selection and IME composition without dispatching per keystroke;
//! Return emits the action with the current draft. Stable contribution-scoped
//! keys keep Rune's retained focus, caret and scroll offsets across snapshot
//! refreshes, and [`PresentationState::reconcile`] reconciles semantic values
//! without clobbering active composition or an unsubmitted draft. Every press
//! is validated against the current revision's action token and claimed once,
//! so stale handlers cannot dispatch after a snapshot changes and repeated
//! presses do not double-dispatch.
//!
//! `select` resolves its selected option label for display and submits its
//! selected option value on press; the option popup and list navigation stay in
//! the trusted shell. `scroll` maps to a Rune scroll viewport whose scroll offset
//! remains Rune-retained frontend state keyed by the scoped node key.
//!
//! [`TextEdit`]: rune::TextEdit

mod state;
pub(crate) mod theme;

pub use state::{PresentationState, PresentationStateHost, TextInputState};

use std::collections::BTreeMap;
use std::rc::Rc;

use freya_runtime::{
    AppInstanceId, HostValue, UiActionRequest, UiActionToken, UiAlign, UiAsset, UiAssetId,
    UiContributionId, UiImageFit, UiJustify, UiKey, UiNode, UiProtocolVersion, UiSlot, UiSnapshot,
    UiStyle, UiTree, UiViewSnapshot,
};
use rune::tok;
use rune::{
    col, el, row, rule, spacer, text, text_input as rune_text_input, El, HasPopup, Pixels,
    ScrollSpec, SurfaceFit, Tx, TxHandler,
};
use theme::{PresentationTheme, BORDER_WIDTH, CHECKBOX_SIZE};

/// Fixed neutral box used when an image node's asset is absent from its tree.
const MISSING_IMAGE_SIZE: f32 = 96.0;

/// Appearance used to resolve Rune design tokens for mapped elements.
#[derive(Clone, Copy, Debug, Default, PartialEq, Eq)]
pub enum UiAppearance {
    /// Light surfaces with dark text tokens.
    #[default]
    Light,
    /// Dark surfaces with light text tokens.
    Dark,
}

/// Non-blocking hand-off point for user intents produced by mapped elements.
///
/// A mapped interactive element captures the opaque [`UiActionToken`] from the
/// published snapshot and calls [`UiActionSink::submit`] with one
/// [`UiActionRequest`] when the user acts on it. The implementation is owned by
/// the frontend composition root: it enqueues the request for a background
/// command task to forward to `RuntimeHandle::dispatch_ui_action`. `submit`
/// runs on the UI thread inside a Rune event handler, so it must never block,
/// await, call Lua or touch the runtime directly.
pub trait UiActionSink {
    /// Accepts one action request produced by a mapped presentation element.
    fn submit(&self, request: UiActionRequest);

    /// Submits one action request and reports whether the sink accepted it.
    ///
    /// A bounded or closed sink can reject a request without blocking. The
    /// default implementation delegates to [`UiActionSink::submit`] and reports
    /// acceptance; the shell's bounded queue overrides it so a rejected press
    /// releases its pending interaction guard and can be retried.
    fn submit_accepted(&self, request: UiActionRequest) -> bool {
        self.submit(request);
        true
    }
}

/// One committed view mapped to its Rune element tree and routing metadata.
///
/// The presentation data keeps the contribution identity, authorized slot,
/// optional title and mapped tree together so the trusted shell can compose
/// slots without re-reading the runtime snapshot.
pub struct MappedView {
    contribution_id: UiContributionId,
    slot: UiSlot,
    title: Option<String>,
    tree: El,
}

impl MappedView {
    /// Returns the contribution identity of the mapped view.
    pub fn contribution_id(&self) -> &UiContributionId {
        &self.contribution_id
    }

    /// Returns the authorized slot the view is presented in.
    pub const fn slot(&self) -> UiSlot {
        self.slot
    }

    /// Returns the optional view title.
    pub fn title(&self) -> Option<&str> {
        self.title.as_deref()
    }

    /// Returns the mapped Rune element tree.
    pub fn tree(&self) -> &El {
        &self.tree
    }

    /// Consumes the mapped view and returns its Rune element tree.
    pub fn into_tree(self) -> El {
        self.tree
    }
}

/// One committed snapshot mapped to presentation views in display order.
///
/// The snapshot carries the runtime routing metadata and one [`MappedView`] per
/// committed view in the same order as [`UiSnapshot::views`]. It is plain
/// owned presentation data: no plugin context, Lua state, window handle or
/// runtime lock is held.
pub struct MappedSnapshot {
    protocol_version: UiProtocolVersion,
    instance_id: AppInstanceId,
    revision: u64,
    views: Vec<MappedView>,
}

impl MappedSnapshot {
    /// Returns the protocol version carried by the mapped snapshot.
    pub const fn protocol_version(&self) -> UiProtocolVersion {
        self.protocol_version
    }

    /// Returns the app instance that owns the mapped snapshot.
    pub fn instance_id(&self) -> &AppInstanceId {
        &self.instance_id
    }

    /// Returns the monotonic revision of the mapped snapshot.
    pub const fn revision(&self) -> u64 {
        self.revision
    }

    /// Returns every mapped view in snapshot display order.
    pub fn views(&self) -> &[MappedView] {
        &self.views
    }

    /// Iterates mapped views authorized for `slot` in snapshot display order.
    pub fn views_in_slot(&self, slot: UiSlot) -> impl Iterator<Item = &MappedView> + '_ {
        self.views.iter().filter(move |view| view.slot == slot)
    }

    /// Consumes the mapped snapshot and returns its mapped views.
    pub fn into_views(self) -> Vec<MappedView> {
        self.views
    }
}

/// Maps one committed snapshot to presentation views for every slot.
///
/// Views keep their snapshot order, contribution ids, authorized slots and
/// optional titles. This stateless mapper is pure and non-blocking: it builds
/// Rune elements and press handlers that only capture the injected sink, cloned
/// opaque action tokens and closed input payloads. Text inputs are rendered as
/// labeled semantic textboxes that submit their semantic value on press; use
/// [`map_snapshot_with_state`] for controlled Rune text editing, IME and
/// per-node interaction guards.
pub fn map_snapshot<S>(
    snapshot: &UiSnapshot,
    actions: &Rc<S>,
    appearance: UiAppearance,
) -> MappedSnapshot
where
    S: UiActionSink + ?Sized + 'static,
{
    map_snapshot_with_interactions(snapshot, actions, appearance, &Stateless)
}

/// Maps one committed snapshot with controlled text inputs, focus and transient
/// interaction state.
///
/// The caller owns the Rune app state implementing [`PresentationStateHost`]
/// and supplies it from the view function. Its [`PresentationState`] must be
/// reconciled with the snapshot before mapping (`BridgePresentation` does this
/// when it accepts a snapshot); `text_input` nodes are then mapped to Rune's
/// real `text_input` element bound to the state's long-lived `TextEdit`.
/// Controlled handlers validate their captured token against the current
/// snapshot revision and claim one action per node before enqueueing, so an
/// unreconciled state renders text inputs as the stateless fallback and rejects
/// controlled actions until reconciled. Handlers reject stale tokens after a
/// revision change and prevent duplicate dispatch from one press.
pub fn map_snapshot_with_state<State, S>(
    snapshot: &UiSnapshot,
    actions: &Rc<S>,
    appearance: UiAppearance,
    state: &State,
) -> MappedSnapshot
where
    State: PresentationStateHost,
    S: UiActionSink + ?Sized + 'static,
{
    let interactions = Controlled { state };
    map_snapshot_with_interactions(snapshot, actions, appearance, &interactions)
}

/// Maps one committed view snapshot to its Rune presentation.
///
/// Stable node keys are scoped by the view's contribution id so composing
/// multiple views into one Rune tree cannot produce duplicate keys.
pub fn map_view<S>(view: &UiViewSnapshot, actions: &Rc<S>, appearance: UiAppearance) -> MappedView
where
    S: UiActionSink + ?Sized + 'static,
{
    map_view_with_interactions(view, actions, appearance, &Stateless)
}

/// Maps one committed view snapshot with controlled text inputs and per-node
/// interaction state.
///
/// This is the single-view counterpart of [`map_snapshot_with_state`].
/// Stable node keys are scoped by the view's contribution id.
pub fn map_view_with_state<State, S>(
    view: &UiViewSnapshot,
    actions: &Rc<S>,
    appearance: UiAppearance,
    state: &State,
) -> MappedView
where
    State: PresentationStateHost,
    S: UiActionSink + ?Sized + 'static,
{
    let interactions = Controlled { state };
    map_view_with_interactions(view, actions, appearance, &interactions)
}

fn map_snapshot_with_interactions<S, I>(
    snapshot: &UiSnapshot,
    actions: &Rc<S>,
    appearance: UiAppearance,
    interactions: &I,
) -> MappedSnapshot
where
    S: UiActionSink + ?Sized + 'static,
    I: Interactions<S>,
{
    let context = MapContext {
        actions,
        theme: PresentationTheme::new(appearance),
    };
    let views = snapshot
        .views()
        .iter()
        .map(|view| map_view_in(&context, view, interactions))
        .collect();
    MappedSnapshot {
        protocol_version: snapshot.protocol_version(),
        instance_id: snapshot.instance_id().clone(),
        revision: snapshot.revision(),
        views,
    }
}

fn map_view_with_interactions<S, I>(
    view: &UiViewSnapshot,
    actions: &Rc<S>,
    appearance: UiAppearance,
    interactions: &I,
) -> MappedView
where
    S: UiActionSink + ?Sized + 'static,
    I: Interactions<S>,
{
    let context = MapContext {
        actions,
        theme: PresentationTheme::new(appearance),
    };
    map_view_in(&context, view, interactions)
}

struct MapContext<'a, S: UiActionSink + ?Sized + 'static> {
    actions: &'a Rc<S>,
    theme: PresentationTheme,
}

struct TextInputFields<'a> {
    label: &'a str,
    value: &'a Option<String>,
    placeholder: &'a Option<String>,
    action: UiActionToken,
    style: UiStyle,
}

trait Interactions<S: UiActionSink + ?Sized + 'static> {
    fn button(
        &self,
        context: &MapContext<'_, S>,
        scoped_key: String,
        action: UiActionToken,
        node_el: El,
    ) -> El;

    fn text_input(
        &self,
        context: &MapContext<'_, S>,
        scoped_key: String,
        fields: TextInputFields<'_>,
    ) -> El;

    fn select(
        &self,
        context: &MapContext<'_, S>,
        scoped_key: String,
        selected: &Option<String>,
        action: UiActionToken,
        node_el: El,
    ) -> El;

    fn checkbox_checked(&self, scoped_key: &str, checked: bool) -> bool;

    fn checkbox(
        &self,
        context: &MapContext<'_, S>,
        scoped_key: String,
        displayed_checked: bool,
        action: UiActionToken,
        node_el: El,
    ) -> El;
}

struct Stateless;

impl<S: UiActionSink + ?Sized + 'static> Interactions<S> for Stateless {
    fn button(
        &self,
        context: &MapContext<'_, S>,
        _scoped_key: String,
        action: UiActionToken,
        node_el: El,
    ) -> El {
        node_el.on_press(press_handler(context, action, empty_payload()))
    }

    fn text_input(
        &self,
        context: &MapContext<'_, S>,
        scoped_key: String,
        fields: TextInputFields<'_>,
    ) -> El {
        stateless_text_input(context, scoped_key, fields)
    }

    fn select(
        &self,
        context: &MapContext<'_, S>,
        _scoped_key: String,
        selected: &Option<String>,
        action: UiActionToken,
        node_el: El,
    ) -> El {
        node_el.on_press(press_handler(context, action, select_payload(selected)))
    }

    fn checkbox_checked(&self, _scoped_key: &str, checked: bool) -> bool {
        checked
    }

    fn checkbox(
        &self,
        context: &MapContext<'_, S>,
        _scoped_key: String,
        displayed_checked: bool,
        action: UiActionToken,
        node_el: El,
    ) -> El {
        node_el.on_press(press_handler(
            context,
            action,
            checkbox_payload(displayed_checked),
        ))
    }
}

struct Controlled<'a, State: PresentationStateHost> {
    state: &'a State,
}

impl<State, S> Interactions<S> for Controlled<'_, State>
where
    State: PresentationStateHost,
    S: UiActionSink + ?Sized + 'static,
{
    fn button(
        &self,
        context: &MapContext<'_, S>,
        scoped_key: String,
        action: UiActionToken,
        node_el: El,
    ) -> El {
        let actions = Rc::clone(context.actions);
        node_el.on_press(TxHandler::new(move |state: &mut State, _tx: &mut Tx| {
            if !state
                .presentation_state_mut()
                .claim_action(&scoped_key, action)
            {
                return;
            }
            let accepted = actions.submit_accepted(UiActionRequest::new(action, empty_payload()));
            if !accepted {
                state
                    .presentation_state_mut()
                    .release_action(&scoped_key, action);
            }
        }))
    }

    fn text_input(
        &self,
        context: &MapContext<'_, S>,
        scoped_key: String,
        fields: TextInputFields<'_>,
    ) -> El {
        let presentation = self.state.presentation_state();
        let Some(edit) = presentation.text_edit(&scoped_key) else {
            return stateless_text_input(context, scoped_key, fields);
        };
        let palette = context.theme.field_palette(fields.style);
        let edit_key = scoped_key.clone();
        let submit_key = scoped_key.clone();
        let actions = Rc::clone(context.actions);
        let action = fields.action;
        let mut field = rune_text_input(edit, tok::type_::BODY)
            .key(scoped_key)
            .label(fields.label.to_owned())
            .single_line()
            .focusable(true)
            .color(palette.text)
            .on_edit_opt(rune::edit_access_opt(move |state: &mut State| {
                state.presentation_state_mut().text_edit_mut(&edit_key)
            }))
            .on_submit(move |state: &mut State, _tx: &mut Tx| {
                let draft = match state.presentation_state().text_input(&submit_key) {
                    Some(input) => input.text().to_owned(),
                    None => return,
                };
                if !state
                    .presentation_state_mut()
                    .claim_action(&submit_key, action)
                {
                    return;
                }
                let accepted = actions.submit_accepted(UiActionRequest::new(
                    action,
                    text_input_payload_text(&draft),
                ));
                if !accepted {
                    state
                        .presentation_state_mut()
                        .release_action(&submit_key, action);
                }
            });
        if let Some(placeholder) = fields.placeholder {
            field = field.placeholder(placeholder.clone(), context.theme.muted_text_color());
        }
        field = apply_surface(field, &palette, tok::radius::SM);
        apply_control_padding(field, fields.style)
    }

    fn select(
        &self,
        context: &MapContext<'_, S>,
        scoped_key: String,
        selected: &Option<String>,
        action: UiActionToken,
        node_el: El,
    ) -> El {
        let actions = Rc::clone(context.actions);
        let payload = select_payload(selected);
        node_el.on_press(TxHandler::new(move |state: &mut State, _tx: &mut Tx| {
            if !state
                .presentation_state_mut()
                .claim_action(&scoped_key, action)
            {
                return;
            }
            let accepted = actions.submit_accepted(UiActionRequest::new(action, payload.clone()));
            if !accepted {
                state
                    .presentation_state_mut()
                    .release_action(&scoped_key, action);
            }
        }))
    }

    fn checkbox_checked(&self, scoped_key: &str, checked: bool) -> bool {
        self.state
            .presentation_state()
            .checkbox_checked(scoped_key, checked)
    }

    fn checkbox(
        &self,
        context: &MapContext<'_, S>,
        scoped_key: String,
        displayed_checked: bool,
        action: UiActionToken,
        node_el: El,
    ) -> El {
        let actions = Rc::clone(context.actions);
        let payload = checkbox_payload(displayed_checked);
        let next_checked = !displayed_checked;
        node_el.on_press(TxHandler::new(move |state: &mut State, _tx: &mut Tx| {
            if !state.presentation_state_mut().claim_checkbox_toggle(
                &scoped_key,
                action,
                next_checked,
            ) {
                return;
            }
            let accepted = actions.submit_accepted(UiActionRequest::new(action, payload.clone()));
            if !accepted {
                state
                    .presentation_state_mut()
                    .release_action(&scoped_key, action);
            }
        }))
    }
}

fn stateless_text_input<S>(
    context: &MapContext<'_, S>,
    scoped_key: String,
    fields: TextInputFields<'_>,
) -> El
where
    S: UiActionSink + ?Sized + 'static,
{
    let palette = context.theme.field_palette(fields.style);
    let mut node_el = el()
        .key(scoped_key)
        .role("textbox")
        .label(fields.label.to_owned())
        .focusable(true);
    node_el = apply_surface(node_el, &palette, tok::radius::SM);
    node_el = apply_control_padding(node_el, fields.style);
    if let Some(value) = fields.value {
        node_el = node_el
            .a11y_value(value.clone())
            .child(text(value.clone()).color(palette.text));
    } else if let Some(placeholder) = fields.placeholder {
        node_el = node_el.child(text(placeholder.clone()).color(context.theme.muted_text_color()));
    }
    node_el.on_press(press_handler(
        context,
        fields.action,
        text_input_payload(fields.value),
    ))
}

fn map_view_in<S, I>(
    context: &MapContext<'_, S>,
    view: &UiViewSnapshot,
    interactions: &I,
) -> MappedView
where
    S: UiActionSink + ?Sized + 'static,
    I: Interactions<S>,
{
    let scope = escape_scope(view.contribution_id());
    MappedView {
        contribution_id: view.contribution_id().clone(),
        slot: view.slot(),
        title: view.title().map(str::to_owned),
        tree: map_tree(view.tree(), &scope, context, interactions),
    }
}

fn map_tree<S, I>(tree: &UiTree, scope: &str, context: &MapContext<'_, S>, interactions: &I) -> El
where
    S: UiActionSink + ?Sized + 'static,
    I: Interactions<S>,
{
    map_node(tree.root(), scope, tree.assets(), context, interactions)
}

fn map_node<S, I>(
    node: &UiNode,
    scope: &str,
    assets: &BTreeMap<UiAssetId, UiAsset>,
    context: &MapContext<'_, S>,
    interactions: &I,
) -> El
where
    S: UiActionSink + ?Sized + 'static,
    I: Interactions<S>,
{
    match node {
        UiNode::Column {
            key,
            label,
            style,
            children,
        } => {
            let mut node_el = col().key(scoped_key(scope, key)).min_h(0.0).shrink();
            if let Some(label) = label {
                node_el = node_el.role("group").label(label.clone());
            }
            let node_el = apply_container_style(node_el, *style, &context.theme);
            node_el.children(map_children(children, scope, assets, context, interactions))
        }
        UiNode::Row {
            key,
            label,
            style,
            children,
        } => {
            let mut node_el = row().key(scoped_key(scope, key)).min_h(0.0).shrink();
            if let Some(label) = label {
                node_el = node_el.role("group").label(label.clone());
            }
            let node_el = apply_container_style(node_el, *style, &context.theme);
            node_el.children(map_children(children, scope, assets, context, interactions))
        }
        UiNode::Panel {
            key,
            label,
            style,
            children,
        } => {
            let mut node_el = col()
                .key(scoped_key(scope, key))
                .role("region")
                .min_h(0.0)
                .shrink();
            if let Some(label) = label {
                node_el = node_el.label(label.clone());
            }
            let border = match style.tone {
                Some(tone) => context.theme.accent_color(tone),
                None => context.theme.card_border(),
            };
            let node_el = apply_container_style(node_el, *style, &context.theme)
                .fill(context.theme.card())
                .border(BORDER_WIDTH, border)
                .radius(tok::radius::MD);
            node_el.children(map_children(children, scope, assets, context, interactions))
        }
        UiNode::Scroll {
            key,
            label,
            style,
            children,
        } => {
            let mut node_el = col()
                .key(scoped_key(scope, key))
                .role("region")
                .min_h(0.0)
                .shrink()
                .scroll(ScrollSpec::default());
            if let Some(label) = label {
                node_el = node_el.label(label.clone());
            }
            let node_el = apply_container_style(node_el, *style, &context.theme);
            node_el.children(map_children(children, scope, assets, context, interactions))
        }
        UiNode::Spacer { key, .. } => spacer().key(scoped_key(scope, key)),
        UiNode::Divider { key, style } => rule(BORDER_WIDTH, context.theme.divider_color(*style))
            .key(scoped_key(scope, key))
            .role("separator"),
        UiNode::Text {
            key,
            text: content,
            style,
        } => {
            let node_el = text(content.clone())
                .key(scoped_key(scope, key))
                .color(context.theme.text_color(*style));
            apply_padding(node_el, *style)
        }
        UiNode::Image {
            key,
            label,
            asset,
            style,
        } => {
            let scoped = scoped_key(scope, key);
            match assets.get(asset) {
                Some(asset) => map_image(&scoped, label.as_deref(), asset, *style, &context.theme),
                None => map_missing_image(&scoped, label.as_deref(), &context.theme),
            }
        }
        UiNode::Button {
            key,
            label,
            action,
            style,
        } => {
            let palette = context.theme.button_palette(*style);
            let mut node_el = el()
                .key(scoped_key(scope, key))
                .role("button")
                .label(label.clone())
                .focusable(true);
            node_el = apply_surface(node_el, &palette, tok::radius::SM);
            node_el = apply_control_padding(node_el, *style);
            let node_el = node_el.child(
                text(label.clone())
                    .font(tok::type_::LABEL)
                    .color(palette.text),
            );
            interactions.button(context, scoped_key(scope, key), *action, node_el)
        }
        UiNode::TextInput {
            key,
            label,
            value,
            placeholder,
            action,
            style,
        } => interactions.text_input(
            context,
            scoped_key(scope, key),
            TextInputFields {
                label,
                value,
                placeholder,
                action: *action,
                style: *style,
            },
        ),
        UiNode::Select {
            key,
            label,
            options,
            selected,
            action,
            style,
        } => {
            let palette = context.theme.field_palette(*style);
            let mut node_el = el()
                .key(scoped_key(scope, key))
                .role("combobox")
                .label(label.clone())
                .has_popup(HasPopup::Listbox)
                .focusable(true);
            node_el = apply_surface(node_el, &palette, tok::radius::SM);
            node_el = apply_control_padding(node_el, *style);
            if let Some(selected) = selected {
                let selected_label = options
                    .iter()
                    .find(|option| option.value == *selected)
                    .map(|option| option.label.clone())
                    .unwrap_or_else(|| selected.clone());
                node_el = node_el
                    .a11y_value(selected_label.clone())
                    .child(text(selected_label).color(palette.text));
            }
            interactions.select(context, scoped_key(scope, key), selected, *action, node_el)
        }
        UiNode::Checkbox {
            key,
            label,
            checked,
            action,
            style,
        } => {
            let scoped = scoped_key(scope, key);
            let displayed_checked = interactions.checkbox_checked(&scoped, *checked);
            let (indicator_fill, indicator_border) =
                context.theme.checkbox_indicator(*style, displayed_checked);
            let mut node_el = row()
                .key(scoped)
                .role("checkbox")
                .label(label.clone())
                .checked(displayed_checked)
                .focusable(true)
                .gap(tok::space::S1);
            if let Some(padding) = style.padding {
                node_el = node_el.padding(PresentationTheme::spacing(padding));
            }
            let indicator = el()
                .size(CHECKBOX_SIZE, CHECKBOX_SIZE)
                .radius(tok::radius::SM)
                .fill(indicator_fill)
                .border(BORDER_WIDTH, indicator_border);
            let node_el = node_el
                .child(indicator)
                .child(text(label.clone()).color(context.theme.control_text_color()));
            interactions.checkbox(
                context,
                scoped_key(scope, key),
                displayed_checked,
                *action,
                node_el,
            )
        }
    }
}

fn map_children<S, I>(
    children: &[UiNode],
    scope: &str,
    assets: &BTreeMap<UiAssetId, UiAsset>,
    context: &MapContext<'_, S>,
    interactions: &I,
) -> Vec<El>
where
    S: UiActionSink + ?Sized + 'static,
    I: Interactions<S>,
{
    children
        .iter()
        .map(|child| map_node(child, scope, assets, context, interactions))
        .collect()
}

fn map_image(
    scoped_key: &str,
    label: Option<&str>,
    asset: &UiAsset,
    style: UiStyle,
    theme: &PresentationTheme,
) -> El {
    let pixels = asset_pixels(asset);
    let fit = surface_fit(style.fit.unwrap_or(UiImageFit::Fit));
    let mut node_el = el()
        .key(scoped_key.to_owned())
        .role("image")
        .size(asset.width() as f32, asset.height() as f32)
        .pixels_fit(&pixels, fit);
    if let Some(label) = label {
        node_el = node_el.label(label.to_owned());
    }
    if let Some(tone) = style.tone {
        node_el = node_el.border(BORDER_WIDTH, theme.accent_color(tone));
    }
    apply_padding(node_el, style)
}

fn asset_pixels(asset: &UiAsset) -> Pixels {
    Pixels::from_rgba(asset.width(), asset.height(), asset.rgba().to_vec())
}

fn surface_fit(fit: UiImageFit) -> SurfaceFit {
    match fit {
        UiImageFit::Fit => SurfaceFit::Fit,
        UiImageFit::Fill => SurfaceFit::Fill,
        UiImageFit::Stretch => SurfaceFit::Stretch,
    }
}

fn map_missing_image(scoped_key: &str, label: Option<&str>, theme: &PresentationTheme) -> El {
    let mut node_el = el()
        .key(scoped_key.to_owned())
        .role("image")
        .size(MISSING_IMAGE_SIZE, MISSING_IMAGE_SIZE)
        .fill(theme.card())
        .border(BORDER_WIDTH, theme.card_border())
        .radius(tok::radius::SM);
    if let Some(label) = label {
        node_el = node_el.label(label.to_owned());
    }
    node_el
}

fn apply_container_style(mut node_el: El, style: UiStyle, theme: &PresentationTheme) -> El {
    if let Some(gap) = style.gap {
        node_el = node_el.gap(PresentationTheme::spacing(gap));
    }
    if let Some(padding) = style.padding {
        node_el = node_el.padding(PresentationTheme::spacing(padding));
    }
    if let Some(align) = style.align {
        node_el = match align {
            UiAlign::Start => node_el.items_start(),
            UiAlign::Center => node_el.items_center(),
            UiAlign::End => node_el.items_end(),
            UiAlign::Stretch => node_el.items_stretch(),
        };
    }
    if let Some(justify) = style.justify {
        node_el = match justify {
            UiJustify::Start => node_el.justify_start(),
            UiJustify::Center => node_el.justify_center(),
            UiJustify::End => node_el.justify_end(),
            UiJustify::SpaceBetween => node_el.justify_between(),
        };
    }
    if let Some(tone) = style.tone {
        node_el = node_el.border(BORDER_WIDTH, theme.accent_color(tone));
    }
    node_el
}

fn apply_padding(node_el: El, style: UiStyle) -> El {
    match style.padding {
        Some(padding) => node_el.padding(PresentationTheme::spacing(padding)),
        None => node_el,
    }
}

fn apply_control_padding(node_el: El, style: UiStyle) -> El {
    match style.padding {
        Some(padding) => node_el.padding(PresentationTheme::spacing(padding)),
        None => node_el.px(tok::space::S2).py(tok::space::S1),
    }
}

fn apply_surface(mut node_el: El, palette: &theme::SurfacePalette, radius: f32) -> El {
    if let Some(fill) = palette.fill {
        node_el = node_el.fill(fill);
    }
    if let Some(border) = palette.border {
        node_el = node_el.border(BORDER_WIDTH, border);
    }
    node_el.radius(radius)
}

fn press_handler<S>(
    context: &MapContext<'_, S>,
    action: UiActionToken,
    payload: HostValue,
) -> TxHandler
where
    S: UiActionSink + ?Sized + 'static,
{
    let actions = Rc::clone(context.actions);
    TxHandler::any(move |_tx| {
        actions.submit(UiActionRequest::new(action, payload.clone()));
    })
}

fn empty_payload() -> HostValue {
    HostValue::map(std::iter::empty::<(String, HostValue)>())
}

fn text_input_payload(value: &Option<String>) -> HostValue {
    let value = match value {
        Some(value) => value.as_str(),
        None => "",
    };
    text_input_payload_text(value)
}

fn text_input_payload_text(value: &str) -> HostValue {
    HostValue::map([("value".to_owned(), HostValue::String(value.to_owned()))])
}

fn select_payload(selected: &Option<String>) -> HostValue {
    let selected = match selected {
        Some(selected) => selected.clone(),
        None => String::new(),
    };
    HostValue::map([("selected".to_owned(), HostValue::String(selected))])
}

fn checkbox_payload(checked: bool) -> HostValue {
    HostValue::map([("checked".to_owned(), HostValue::Bool(!checked))])
}

/// Builds the Rune element key for one semantic node in a contribution.
///
/// The result is `freya:<escaped contribution id>:<node key>`, where the
/// contribution id escapes `%` as `%25` and `:` as `%3A`. Presentation state
/// keyed by this value stays isolated when views from different contributions
/// are composed into one Rune tree.
pub fn scoped_node_key(contribution_id: &UiContributionId, node_key: &str) -> String {
    format!("freya:{}:{node_key}", escape_scope(contribution_id))
}

pub(crate) fn escape_key_component(value: &str) -> String {
    let mut escaped = String::with_capacity(value.len());
    for character in value.chars() {
        match character {
            '%' => escaped.push_str("%25"),
            ':' => escaped.push_str("%3A"),
            other => escaped.push(other),
        }
    }
    escaped
}

pub(super) fn escape_scope(contribution_id: &UiContributionId) -> String {
    escape_key_component(contribution_id.as_str())
}

pub(super) fn scoped_key(scope: &str, key: &UiKey) -> String {
    format!("freya:{scope}:{}", key.as_str())
}

#[cfg(test)]
mod tests;
