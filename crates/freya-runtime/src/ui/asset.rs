//! Bounded host-resolved local UI assets referenced through opaque handles.
//!
//! A local UI asset is pre-decoded RGBA8 pixel data that the host explicitly
//! registers for one live app instance and plugin activation generation. Lua
//! packages never supply paths, URLs, raw bytes or asset identities: they ask
//! [`freya.ui.asset`](crate::ui) for a host-assigned lookup name and receive an
//! opaque handle string minted by the runtime, or `nil` when no asset with that
//! name is registered for the caller's exact live activation.
//!
//! The runtime [`UiAssetStore`] owns every registration, its owner binding
//! (instance, kernel scope, plugin and activation generation) and the issued
//! handles. Handles are opaque, never reused and only exist after a successful
//! capability-checked lookup, so a forged, unissued, foreign, stale or revoked
//! handle can never resolve to pixels during `ui/v1` tree validation. A
//! registration is revoked when the plugin activation ends (unload, reload,
//! stop or abort), when the host unregisters it and when host capability
//! revocation revokes the owning plugin.
//!
//! [`UiAsset`] and [`UiAssetPixels`] are plain owned read-only data. They
//! contain no runtime handle, Lua state, file path, URL or frontend type, and
//! a committed snapshot keeps the owned pixels so revoking or removing an
//! asset never changes an already delivered snapshot.

use std::collections::BTreeMap;
use std::fmt;
use std::sync::atomic::{AtomicU64, Ordering};
use std::sync::{Arc, Mutex, MutexGuard};

use freya_kernel::{Generation, PluginId, ScopeId};

use crate::error::{RuntimeError, RuntimeErrorCode};
use crate::identity::AppInstanceId;

/// Maximum width or height of one local UI asset in pixels.
pub const MAX_UI_ASSET_DIMENSION: u32 = 2048;

/// Maximum decoded RGBA8 byte length of one local UI asset.
pub const MAX_UI_ASSET_RGBA_BYTES: usize =
    MAX_UI_ASSET_DIMENSION as usize * MAX_UI_ASSET_DIMENSION as usize * 4;

/// Maximum number of live local UI assets one app instance may register.
pub const MAX_UI_ASSETS_PER_INSTANCE: usize = 64;

/// Maximum UTF-8 byte length of a local asset lookup name.
pub const MAX_UI_ASSET_NAME_BYTES: usize = 128;

/// Opaque runtime-issued identity of one registered local UI asset.
///
/// Identities are allocated from one monotonic process-wide sequence and are
/// never reused. Only the runtime mints them for a live host registration;
/// adapters and Lua packages receive the value inside validated snapshots but
/// never construct one. A snapshot never carries the Lua-visible handle string.
#[derive(Clone, Copy, Debug, PartialEq, Eq, PartialOrd, Ord, Hash)]
pub struct UiAssetId(u64);

impl UiAssetId {
    fn allocate() -> Self {
        static NEXT_ASSET: AtomicU64 = AtomicU64::new(1);
        Self(NEXT_ASSET.fetch_add(1, Ordering::Relaxed))
    }

    pub(crate) const fn raw(self) -> u64 {
        self.0
    }

    #[cfg(any(test, feature = "test-support"))]
    /// Creates an asset identity value for adapter unit tests.
    ///
    /// This constructor is compiled only for this crate's unit tests or when
    /// the off-by-default `test-support` Cargo feature is enabled by
    /// downstream adapter tests. It is not part of the production contract:
    /// normal builds do not expose it, and the runtime only resolves handles
    /// it minted for a live registration.
    #[doc(hidden)]
    pub const fn for_test(raw: u64) -> Self {
        Self(raw)
    }
}

impl fmt::Display for UiAssetId {
    fn fmt(&self, formatter: &mut fmt::Formatter<'_>) -> fmt::Result {
        write!(formatter, "ui-asset:{}", self.0)
    }
}

/// Host-supplied pre-decoded RGBA8 pixels for one local UI asset.
///
/// Width and height must be non-zero and at most
/// [`MAX_UI_ASSET_DIMENSION`], and `rgba` must contain exactly
/// `width * height * 4` straight-alpha sRGB bytes in row-major order. The data
/// is bounded by [`MAX_UI_ASSET_RGBA_BYTES`] and never comes from Lua: only a
/// host Rust call constructs this value.
#[derive(Clone, PartialEq, Eq)]
pub struct UiAssetPixels {
    width: u32,
    height: u32,
    rgba: Arc<[u8]>,
}

impl fmt::Debug for UiAssetPixels {
    fn fmt(&self, formatter: &mut fmt::Formatter<'_>) -> fmt::Result {
        formatter
            .debug_struct("UiAssetPixels")
            .field("width", &self.width)
            .field("height", &self.height)
            .field("byte_len", &self.rgba.len())
            .finish()
    }
}

impl UiAssetPixels {
    /// Validates and owns one RGBA8 pixel buffer.
    ///
    /// # Errors
    ///
    /// Returns [`RuntimeErrorCode::UiAssetInvalid`] when either dimension is
    /// zero or exceeds [`MAX_UI_ASSET_DIMENSION`], or when `rgba` does not
    /// contain exactly `width * height * 4` bytes.
    pub fn from_rgba(width: u32, height: u32, rgba: Vec<u8>) -> Result<Self, RuntimeError> {
        if width == 0 || height == 0 {
            return Err(asset_invalid(format!(
                "a local UI asset must have non-zero dimensions, got {width}x{height}"
            )));
        }
        if width > MAX_UI_ASSET_DIMENSION || height > MAX_UI_ASSET_DIMENSION {
            return Err(asset_invalid(format!(
                "a local UI asset must not exceed {MAX_UI_ASSET_DIMENSION} pixels per side, got {width}x{height}"
            )));
        }
        let expected = (width as usize)
            .checked_mul(height as usize)
            .and_then(|pixels| pixels.checked_mul(4));
        if expected != Some(rgba.len()) {
            return Err(asset_invalid(format!(
                "a {width}x{height} local UI asset requires exactly {} RGBA8 bytes, got {}",
                expected.unwrap_or(usize::MAX),
                rgba.len()
            )));
        }
        Ok(Self {
            width,
            height,
            rgba: rgba.into(),
        })
    }

    /// Returns the asset width in pixels.
    pub const fn width(&self) -> u32 {
        self.width
    }

    /// Returns the asset height in pixels.
    pub const fn height(&self) -> u32 {
        self.height
    }

    /// Returns the bounded row-major straight-alpha sRGB RGBA8 bytes.
    pub fn rgba(&self) -> &[u8] {
        &self.rgba
    }

    /// Returns a shared handle to the same bounded RGBA8 pixel buffer.
    ///
    /// Cloning the handle is constant-time and never copies pixel data, so a
    /// frontend can map an asset into a GPU/display handle without reallocating
    /// the buffer on every snapshot render.
    pub fn shared_rgba(&self) -> Arc<[u8]> {
        Arc::clone(&self.rgba)
    }

    /// Returns the RGBA8 byte length.
    pub fn byte_len(&self) -> usize {
        self.rgba.len()
    }
}

/// One validated local UI asset carried by an owned snapshot.
///
/// The value joins a runtime-issued [`UiAssetId`] with valid pre-decoded
/// pixels. It is plain owned read-only data: no Lua state, runtime context,
/// file path, URL or frontend object is reachable through it.
#[derive(Clone, Debug, PartialEq, Eq)]
pub struct UiAsset {
    id: UiAssetId,
    pixels: UiAssetPixels,
}

impl UiAsset {
    /// Creates a snapshot asset from a runtime-issued identity and validated pixels.
    pub const fn from_pixels(id: UiAssetId, pixels: UiAssetPixels) -> Self {
        Self { id, pixels }
    }

    /// Returns the opaque runtime identity of the asset.
    pub const fn id(&self) -> UiAssetId {
        self.id
    }

    /// Returns the asset width in pixels.
    pub const fn width(&self) -> u32 {
        self.pixels.width()
    }

    /// Returns the asset height in pixels.
    pub const fn height(&self) -> u32 {
        self.pixels.height()
    }

    /// Returns the bounded row-major straight-alpha sRGB RGBA8 bytes.
    pub fn rgba(&self) -> &[u8] {
        self.pixels.rgba()
    }

    /// Returns a shared handle to this asset's RGBA8 pixel buffer without
    /// copying its bytes.
    pub fn shared_rgba(&self) -> Arc<[u8]> {
        self.pixels.shared_rgba()
    }

    /// Returns the RGBA8 byte length.
    pub fn byte_len(&self) -> usize {
        self.pixels.byte_len()
    }
}

struct AssetEntry {
    instance_id: AppInstanceId,
    scope_id: ScopeId,
    plugin_id: PluginId,
    generation: Generation,
    name: String,
    pixels: UiAssetPixels,
    handle: Option<String>,
}

#[derive(Default)]
struct AssetState {
    entries: BTreeMap<UiAssetId, AssetEntry>,
    issued_handles: BTreeMap<String, UiAssetId>,
}

/// The live local UI assets registered for one app instance.
///
/// Registrations are bound to the exact instance, kernel scope, plugin and
/// activation generation the host addressed. A handle is minted only when a
/// live caller resolves a registered name, and it resolves back to pixels only
/// for the same exact owner binding while the entry is live.
#[derive(Default)]
pub(crate) struct UiAssetStore {
    state: Mutex<AssetState>,
}

impl UiAssetStore {
    /// Creates an empty store with no authority.
    pub(crate) fn new() -> Self {
        Self::default()
    }

    /// Registers one host-supplied asset under a bounded lookup name.
    ///
    /// The owner binding is always derived by the runtime from the live
    /// activation; callers never pass a generation or scope. Registering a
    /// duplicate name for the same activation, exceeding the per-instance
    /// capacity or using an invalid name fails closed.
    pub(crate) fn register(
        &self,
        instance_id: &AppInstanceId,
        scope_id: ScopeId,
        plugin_id: &PluginId,
        generation: Generation,
        name: &str,
        pixels: UiAssetPixels,
    ) -> Result<UiAssetId, RuntimeError> {
        validate_asset_name(name)?;
        let mut state = lock(&self.state);
        if state.entries.values().any(|entry| {
            entry.instance_id == *instance_id
                && entry.plugin_id == *plugin_id
                && entry.generation == generation
                && entry.name == name
        }) {
            return Err(asset_invalid(format!(
                "plugin {plugin_id} already registered a local UI asset named `{name}` in this activation"
            )));
        }
        if state
            .entries
            .values()
            .filter(|entry| entry.instance_id == *instance_id)
            .count()
            >= MAX_UI_ASSETS_PER_INSTANCE
        {
            return Err(asset_invalid(format!(
                "app instance {instance_id} reached the maximum of {MAX_UI_ASSETS_PER_INSTANCE} live local UI assets"
            )));
        }
        let id = UiAssetId::allocate();
        let _previous = state.entries.insert(
            id,
            AssetEntry {
                instance_id: instance_id.clone(),
                scope_id,
                plugin_id: plugin_id.clone(),
                generation,
                name: name.to_owned(),
                pixels,
                handle: None,
            },
        );
        Ok(id)
    }

    /// Removes one named asset registered by the exact live activation.
    ///
    /// Any handle previously issued for the removed asset is revoked. Removing
    /// an unknown name fails closed with [`RuntimeErrorCode::UiAssetInvalid`].
    pub(crate) fn unregister(
        &self,
        instance_id: &AppInstanceId,
        plugin_id: &PluginId,
        generation: Generation,
        name: &str,
    ) -> Result<(), RuntimeError> {
        let mut state = lock(&self.state);
        let Some(id) = state.entries.iter().find_map(|(id, entry)| {
            (entry.instance_id == *instance_id
                && entry.plugin_id == *plugin_id
                && entry.generation == generation
                && entry.name == name)
                .then_some(*id)
        }) else {
            return Err(asset_invalid(format!(
                "plugin {plugin_id} has no live local UI asset named `{name}` in this activation"
            )));
        };
        remove_entries(&mut state, [id]);
        Ok(())
    }

    /// Resolves one host-assigned name for a live caller and returns its handle.
    ///
    /// Only an asset registered for the exact same instance, scope, plugin and
    /// activation generation is visible. The first successful lookup mints one
    /// opaque handle string for the entry and later lookups return that same
    /// handle until the entry is revoked, so rendering the same asset across
    /// ordinary refreshes stays stable.
    pub(crate) fn resolve_name(
        &self,
        instance_id: &AppInstanceId,
        scope_id: ScopeId,
        plugin_id: &PluginId,
        generation: Generation,
        name: &str,
    ) -> Option<String> {
        let mut state = lock(&self.state);
        let id = state.entries.iter().find_map(|(id, entry)| {
            (entry.instance_id == *instance_id
                && entry.scope_id == scope_id
                && entry.plugin_id == *plugin_id
                && entry.generation == generation
                && entry.name == name)
                .then_some(*id)
        })?;
        let entry = state.entries.get_mut(&id)?;
        if let Some(handle) = &entry.handle {
            return Some(handle.clone());
        }
        let handle = format!("uiasset-{:016x}", id.raw());
        entry.handle = Some(handle.clone());
        let _previous = state.issued_handles.insert(handle.clone(), id);
        Some(handle)
    }

    /// Resolves an issued handle back to owned pixels during tree validation.
    ///
    /// A handle is accepted only when the runtime issued it for this exact
    /// instance, scope, plugin and activation generation and the entry is
    /// still live. Unknown, forged, unissued, foreign, stale and revoked
    /// handles fail closed with [`RuntimeErrorCode::UiTreeInvalid`].
    pub(crate) fn resolve_tree_asset(
        &self,
        instance_id: &AppInstanceId,
        scope_id: ScopeId,
        plugin_id: &PluginId,
        generation: Generation,
        handle: &str,
    ) -> Result<UiAsset, RuntimeError> {
        let state = lock(&self.state);
        let Some(id) = state.issued_handles.get(handle) else {
            return Err(unknown_asset_handle());
        };
        let Some(entry) = state.entries.get(id) else {
            return Err(unknown_asset_handle());
        };
        if entry.instance_id != *instance_id
            || entry.scope_id != scope_id
            || entry.plugin_id != *plugin_id
            || entry.generation != generation
        {
            return Err(unknown_asset_handle());
        }
        Ok(UiAsset::from_pixels(*id, entry.pixels.clone()))
    }

    /// Revokes every asset owned by one plugin activation generation.
    pub(crate) fn revoke_plugin_generation(&self, plugin_id: &PluginId, generation: Generation) {
        let mut state = lock(&self.state);
        let ids: Vec<UiAssetId> = state
            .entries
            .iter()
            .filter_map(|(id, entry)| {
                (entry.plugin_id == *plugin_id && entry.generation == generation).then_some(*id)
            })
            .collect();
        remove_entries(&mut state, ids);
    }

    /// Revokes every asset owned by one plugin across its generations.
    pub(crate) fn revoke_plugin(&self, plugin_id: &PluginId) {
        let mut state = lock(&self.state);
        let ids: Vec<UiAssetId> = state
            .entries
            .iter()
            .filter_map(|(id, entry)| (entry.plugin_id == *plugin_id).then_some(*id))
            .collect();
        remove_entries(&mut state, ids);
    }

    /// Revokes every asset in this instance store.
    pub(crate) fn clear(&self) {
        let mut state = lock(&self.state);
        state.entries.clear();
        state.issued_handles.clear();
    }

    #[cfg(test)]
    fn live_count(&self) -> usize {
        lock(&self.state).entries.len()
    }
}

fn remove_entries(state: &mut AssetState, ids: impl IntoIterator<Item = UiAssetId>) {
    for id in ids {
        if let Some(entry) = state.entries.remove(&id) {
            if let Some(handle) = entry.handle {
                let _removed = state.issued_handles.remove(&handle);
            }
        }
    }
}

fn validate_asset_name(name: &str) -> Result<(), RuntimeError> {
    if name.is_empty() || name.len() > MAX_UI_ASSET_NAME_BYTES {
        return Err(asset_invalid(format!(
            "a local UI asset name must contain between one and {MAX_UI_ASSET_NAME_BYTES} bytes"
        )));
    }
    Ok(())
}

fn asset_invalid(message: impl Into<String>) -> RuntimeError {
    RuntimeError::new(RuntimeErrorCode::UiAssetInvalid, message)
}

fn unknown_asset_handle() -> RuntimeError {
    RuntimeError::new(
        RuntimeErrorCode::UiTreeInvalid,
        "the image node asset handle is unknown, unissued, foreign, stale or revoked",
    )
}

fn lock<T>(mutex: &Mutex<T>) -> MutexGuard<'_, T> {
    match mutex.lock() {
        Ok(guard) => guard,
        Err(poisoned) => poisoned.into_inner(),
    }
}

#[cfg(test)]
mod tests {
    use freya_kernel::{KernelName, Scope};

    use super::*;

    fn instance(sequence: u64) -> AppInstanceId {
        AppInstanceId::from_name(KernelName::from_string(format!(
            "freya.instance.{sequence}"
        )))
    }

    fn plugin(name: &str) -> PluginId {
        PluginId::from_string(name.to_owned())
    }

    fn pixels(width: u32, height: u32, fill: u8) -> UiAssetPixels {
        match UiAssetPixels::from_rgba(width, height, vec![fill; (width * height * 4) as usize]) {
            Ok(pixels) => pixels,
            Err(error) => panic!("test pixels must be valid: {error}"),
        }
    }

    fn new_scope() -> ScopeId {
        Scope::new_root().id()
    }

    #[test]
    fn pixel_validation_bounds_dimensions_lengths_and_byte_caps() {
        assert!(UiAssetPixels::from_rgba(0, 1, vec![]).is_err());
        assert!(UiAssetPixels::from_rgba(1, 0, vec![]).is_err());
        assert!(UiAssetPixels::from_rgba(MAX_UI_ASSET_DIMENSION + 1, 1, vec![]).is_err());
        assert!(UiAssetPixels::from_rgba(2, 2, vec![0; 15]).is_err());
        assert!(UiAssetPixels::from_rgba(2, 2, vec![0; 17]).is_err());

        let valid = pixels(2, 2, 7);
        assert_eq!(valid.width(), 2);
        assert_eq!(valid.height(), 2);
        assert_eq!(valid.byte_len(), 16);
        assert_eq!(valid.rgba(), &[7; 16]);
        let shared = valid.shared_rgba();
        assert!(Arc::ptr_eq(&shared, &valid.clone().shared_rgba()));
        let asset = UiAsset::from_pixels(UiAssetId::allocate(), valid);
        assert!(Arc::ptr_eq(&shared, &asset.shared_rgba()));
        assert_eq!(MAX_UI_ASSET_RGBA_BYTES, 16 * 1024 * 1024);
    }

    #[test]
    fn registration_is_owned_by_exact_activation_and_never_visible_to_foreign_callers() {
        let store = UiAssetStore::new();
        let scope = new_scope();
        let app = instance(1);
        let owner = plugin("owner.plugin");
        let foreign = plugin("foreign.plugin");
        let generation = Generation::allocate();
        let id = match store.register(&app, scope, &owner, generation, "logo", pixels(1, 1, 9)) {
            Ok(id) => id,
            Err(error) => panic!("registration must succeed: {error}"),
        };
        assert_eq!(store.live_count(), 1);

        assert!(store
            .resolve_name(&app, scope, &foreign, generation, "logo")
            .is_none());
        assert!(store
            .resolve_name(&app, new_scope(), &owner, generation, "logo")
            .is_none());
        assert!(store
            .resolve_name(&app, scope, &owner, generation, "missing")
            .is_none());
        let handle = match store.resolve_name(&app, scope, &owner, generation, "logo") {
            Some(handle) => handle,
            None => panic!("the owning activation must resolve its asset"),
        };
        assert!(!handle.contains("logo"));
        assert!(!handle.contains('/') && !handle.contains(':'));

        let asset = match store.resolve_tree_asset(&app, scope, &owner, generation, &handle) {
            Ok(asset) => asset,
            Err(error) => panic!("the issued handle must resolve: {error}"),
        };
        assert_eq!(asset.id(), id);
        assert_eq!(asset.width(), 1);
        assert_eq!(asset.rgba(), &[9; 4]);

        let foreign_error =
            match store.resolve_tree_asset(&app, scope, &foreign, generation, &handle) {
                Ok(_) => panic!("a foreign plugin must not resolve another plugin's handle"),
                Err(error) => error,
            };
        assert_eq!(foreign_error.code(), RuntimeErrorCode::UiTreeInvalid);
        let wrong_generation =
            match store.resolve_tree_asset(&app, scope, &owner, Generation::allocate(), &handle) {
                Ok(_) => panic!("a stale generation must not resolve a handle"),
                Err(error) => error,
            };
        assert_eq!(wrong_generation.code(), RuntimeErrorCode::UiTreeInvalid);
        let unissued = match store.resolve_tree_asset(
            &app,
            scope,
            &owner,
            generation,
            "uiasset-0000000000000001",
        ) {
            Ok(_) => panic!("an unissued handle must be rejected"),
            Err(error) => error,
        };
        assert_eq!(unissued.code(), RuntimeErrorCode::UiTreeInvalid);
    }

    #[test]
    fn duplicate_names_invalid_names_and_capacity_fail_closed() {
        let store = UiAssetStore::new();
        let scope = new_scope();
        let app = instance(2);
        let owner = plugin("limits.plugin");
        let generation = Generation::allocate();

        for name in ["", "x".repeat(MAX_UI_ASSET_NAME_BYTES + 1).as_str()] {
            let error = match store.register(&app, scope, &owner, generation, name, pixels(1, 1, 1))
            {
                Ok(_) => panic!("an invalid asset name must be rejected"),
                Err(error) => error,
            };
            assert_eq!(error.code(), RuntimeErrorCode::UiAssetInvalid);
        }

        assert!(store
            .register(&app, scope, &owner, generation, "first", pixels(1, 1, 1))
            .is_ok());
        let duplicate =
            match store.register(&app, scope, &owner, generation, "first", pixels(1, 1, 2)) {
                Ok(_) => panic!("a duplicate name in one activation must be rejected"),
                Err(error) => error,
            };
        assert_eq!(duplicate.code(), RuntimeErrorCode::UiAssetInvalid);

        for index in 1..MAX_UI_ASSETS_PER_INSTANCE {
            let name = format!("asset-{index}");
            assert!(store
                .register(&app, scope, &owner, generation, &name, pixels(1, 1, 1))
                .is_ok());
        }
        let full =
            match store.register(&app, scope, &owner, generation, "overflow", pixels(1, 1, 1)) {
                Ok(_) => panic!("the per-instance asset capacity must be enforced"),
                Err(error) => error,
            };
        assert_eq!(full.code(), RuntimeErrorCode::UiAssetInvalid);
        assert_eq!(store.live_count(), MAX_UI_ASSETS_PER_INSTANCE);

        let other_instance = instance(3);
        assert!(
            store
                .register(
                    &other_instance,
                    scope,
                    &owner,
                    generation,
                    "overflow",
                    pixels(1, 1, 1),
                )
                .is_ok(),
            "capacity applies per app instance"
        );
    }

    #[test]
    fn unregister_revocation_and_generation_rollover_invalidate_issued_handles() {
        let store = UiAssetStore::new();
        let scope = new_scope();
        let app = instance(4);
        let owner = plugin("lifecycle.plugin");
        let generation = Generation::allocate();
        for name in ["a", "b"] {
            assert!(store
                .register(&app, scope, &owner, generation, name, pixels(1, 1, 1))
                .is_ok());
        }
        let a = match store.resolve_name(&app, scope, &owner, generation, "a") {
            Some(handle) => handle,
            None => panic!("asset a must resolve"),
        };
        let b = match store.resolve_name(&app, scope, &owner, generation, "b") {
            Some(handle) => handle,
            None => panic!("asset b must resolve"),
        };
        assert_ne!(a, b);

        assert!(store.unregister(&app, &owner, generation, "a").is_ok());
        assert!(store
            .resolve_tree_asset(&app, scope, &owner, generation, &a)
            .is_err());
        assert!(store
            .resolve_tree_asset(&app, scope, &owner, generation, &b)
            .is_ok());
        let unknown = match store.unregister(&app, &owner, generation, "a") {
            Ok(()) => panic!("unregistering an unknown asset must fail"),
            Err(error) => error,
        };
        assert_eq!(unknown.code(), RuntimeErrorCode::UiAssetInvalid);

        store.revoke_plugin_generation(&owner, generation);
        assert_eq!(store.live_count(), 0);
        assert!(store
            .resolve_tree_asset(&app, scope, &owner, generation, &b)
            .is_err());

        let next = Generation::allocate();
        assert!(store
            .register(&app, scope, &owner, next, "a", pixels(1, 1, 2))
            .is_ok());
        let reissued = match store.resolve_name(&app, scope, &owner, next, "a") {
            Some(handle) => handle,
            None => panic!("asset a must resolve in the new generation"),
        };
        assert_ne!(reissued, a, "a revoked handle must never be reused");
        assert!(store
            .resolve_tree_asset(&app, scope, &owner, next, &a)
            .is_err());
        assert!(store
            .resolve_tree_asset(&app, scope, &owner, next, &reissued)
            .is_ok());

        store.clear();
        assert_eq!(store.live_count(), 0);
        assert!(store
            .resolve_tree_asset(&app, scope, &owner, next, &reissued)
            .is_err());
    }
}
