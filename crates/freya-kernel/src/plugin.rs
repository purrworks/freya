//! Plugin descriptors, declared service injections and the object-safe plugin
//! loading contract.
//!
//! A plugin declares what it provides and what it needs before it is loaded.
//! The descriptor is the kernel's input for dependency checks, publication
//! validation and diagnostics; the plugin's [`Plugin::load`] implementation
//! performs the actual registrations through a
//! [`PluginContext`](crate::PluginContext).
//!
//! Service publication is declaration-checked. A context registration that is
//! staged for the shared provider scope must match a `provides` declaration by
//! service name and Rust type, or the activation fails with
//! [`KernelErrorCode::ProvideNotDeclared`](crate::KernelErrorCode::ProvideNotDeclared).
//! Private registrations use the activation's private child scope and do not
//! need a `provides` declaration.
//!
//! This slice does not schedule pending plugins. A missing optional injection
//! is allowed to stay missing, and a missing required injection fails the
//! mount with
//! [`KernelErrorCode::DependencyUnavailable`](crate::KernelErrorCode::DependencyUnavailable).
//! Waiting for a service to appear, waking waiters and retry scheduling belong
//! to the dependency stage that follows this one.

use std::any::TypeId;
use std::fmt;
use std::future::Future;
use std::pin::Pin;

use crate::context::PluginContext;
use crate::error::KernelError;
use crate::id::PluginId;
use crate::service::ServiceKey;

/// A boxed plugin lifecycle future.
///
/// The kernel does not depend on an async executor. A host drives these
/// futures, so they are boxed and `Send` rather than expressed with an async
/// trait dependency.
pub type PluginFuture<'a> = Pin<Box<dyn Future<Output = Result<(), KernelError>> + Send + 'a>>;

/// The version string of one plugin implementation.
///
/// The kernel only compares plugin versions for diagnostics; config migration
/// and compatibility policy belong to the host that ships the plugin.
#[derive(Clone, Copy, Debug, PartialEq, Eq, PartialOrd, Ord, Hash)]
pub struct PluginVersion(&'static str);

impl PluginVersion {
    /// Creates a version from its stable textual form.
    pub const fn new(version: &'static str) -> Self {
        Self(version)
    }

    /// Returns the stable textual form.
    pub const fn as_str(self) -> &'static str {
        self.0
    }
}

impl fmt::Display for PluginVersion {
    fn fmt(&self, formatter: &mut fmt::Formatter<'_>) -> fmt::Result {
        formatter.write_str(self.0)
    }
}

/// A service name and Rust type declared by a plugin descriptor.
///
/// Declarations are type-erased at the descriptor boundary because one
/// descriptor can list services with different Rust types. A
/// [`PluginContext`](crate::PluginContext) still resolves with a typed
/// [`ServiceKey`](crate::ServiceKey); this declaration is the kernel-side
/// description used for dependency checks and diagnostics.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub struct ServiceDeclaration {
    name: &'static str,
    type_id: TypeId,
    type_name: &'static str,
}

impl ServiceDeclaration {
    /// Creates a declaration from a typed service key.
    pub fn of<T: ?Sized + Send + Sync + 'static>(key: ServiceKey<T>) -> Self {
        Self {
            name: key.name(),
            type_id: TypeId::of::<T>(),
            type_name: key.type_name(),
        }
    }

    /// Returns the stable service name.
    pub const fn name(self) -> &'static str {
        self.name
    }

    /// Returns the Rust type identity of the declared value.
    pub const fn type_id(self) -> TypeId {
        self.type_id
    }

    /// Returns the Rust type name used in diagnostics.
    pub const fn type_name(self) -> &'static str {
        self.type_name
    }
}

/// The declarative half of a plugin.
///
/// The descriptor lists the services the plugin provides and the injections
/// its context may resolve. A declaration does not register anything; it only
/// permits the matching operation. Duplicate names within one category are
/// preserved and treated as one requirement by the kernel.
///
/// The `provides` list is enforced at publication time: a service registered
/// through [`PluginContext::register`](crate::PluginContext::register) must
/// match one declaration by name and Rust type. Registration through
/// [`PluginContext::register_private`](crate::PluginContext::register_private)
/// stays in the activation's private scope and needs no `provides` entry.
#[derive(Clone, Debug, PartialEq, Eq)]
pub struct PluginDescriptor {
    id: PluginId,
    version: PluginVersion,
    provides: Vec<ServiceDeclaration>,
    requires: Vec<ServiceDeclaration>,
    optional_requires: Vec<ServiceDeclaration>,
}

impl PluginDescriptor {
    /// Creates an empty descriptor for `id` at `version`.
    pub fn new(id: PluginId, version: PluginVersion) -> Self {
        Self {
            id,
            version,
            provides: Vec::new(),
            requires: Vec::new(),
            optional_requires: Vec::new(),
        }
    }

    /// Declares that the plugin provides `key`.
    pub fn provide<T: ?Sized + Send + Sync + 'static>(mut self, key: ServiceKey<T>) -> Self {
        self.provides.push(ServiceDeclaration::of(key));
        self
    }

    /// Declares that the plugin requires `key` before it can become active.
    pub fn require<T: ?Sized + Send + Sync + 'static>(mut self, key: ServiceKey<T>) -> Self {
        self.requires.push(ServiceDeclaration::of(key));
        self
    }

    /// Declares that the plugin can optionally resolve `key`.
    ///
    /// A missing optional service does not prevent activation. If it appears
    /// later, this slice does not wake or reload the plugin; that scheduling
    /// belongs to the dependency stage.
    pub fn optional_require<T: ?Sized + Send + Sync + 'static>(
        mut self,
        key: ServiceKey<T>,
    ) -> Self {
        self.optional_requires.push(ServiceDeclaration::of(key));
        self
    }

    /// Returns the stable plugin identity.
    pub const fn id(&self) -> PluginId {
        self.id
    }

    /// Returns the plugin version.
    pub const fn version(&self) -> PluginVersion {
        self.version
    }

    /// Returns the declared provided services.
    pub fn provides(&self) -> &[ServiceDeclaration] {
        &self.provides
    }

    /// Returns the required injections.
    pub fn requires(&self) -> &[ServiceDeclaration] {
        &self.requires
    }

    /// Returns the optional injections.
    pub fn optional_requires(&self) -> &[ServiceDeclaration] {
        &self.optional_requires
    }

    /// Returns every required or optional injection.
    ///
    /// A [`PluginContext`](crate::PluginContext) uses this set to reject
    /// resolution of services that the descriptor did not declare.
    pub fn injections(&self) -> impl Iterator<Item = ServiceDeclaration> + '_ {
        self.requires
            .iter()
            .chain(self.optional_requires.iter())
            .copied()
    }
}

/// One loadable plugin instance.
///
/// The trait is object safe: [`Kernel::mount`](crate::Kernel::mount) and
/// [`Kernel::reload`](crate::Kernel::reload) accept `Box<dyn Plugin>`. Each
/// activation receives a fresh instance and a fresh generation; the kernel
/// never reuses a `&mut self` across generations.
///
/// # Loading
///
/// [`Plugin::load`] receives a [`PluginContext`] bound to the activation's
/// plugin identity, owner, private scope, shared provider scope, generation
/// and effect group. Every service registration made through that context is
/// recorded as a reversible effect and staged, not published. Declared
/// providers go to the shared provider scope; private registrations stay in
/// the activation's child scope. The kernel publishes both staged sets
/// atomically only after this future resolves with `Ok(())`. If it resolves
/// with an error, or any later activation step fails, the kernel revokes and
/// drains the staged effects, closes the private scope and leaves no public
/// registration behind.
///
/// # Stopping
///
/// [`Plugin::stop`] is an optional hook. The kernel calls it after revoking
/// the activation's effects, before draining them. Effect cleanup, not the
/// stop hook, is the authoritative way to remove registrations; a plugin that
/// implements `stop` still does not need a manual unregistration list.
pub trait Plugin: Send + Sync {
    /// Returns this instance's descriptor.
    ///
    /// The kernel clones the descriptor before loading. The descriptor must
    /// not change identity for the lifetime of the instance.
    fn descriptor(&self) -> &PluginDescriptor;

    /// Loads the plugin into `context`.
    ///
    /// The returned future may borrow both the plugin and the context. All
    /// context registrations are staged until the future succeeds. A plugin
    /// must not rely on its own staged services being visible to other
    /// plugins before activation.
    fn load<'a>(&'a mut self, context: PluginContext) -> PluginFuture<'a>;

    /// Runs the optional stop hook before effect drain.
    ///
    /// The default implementation succeeds immediately. The stop hook is
    /// called after synchronous revoke, so new resolutions no longer observe
    /// the plugin's services. It does not replace effect cleanup.
    fn stop<'a>(&'a mut self) -> PluginFuture<'a> {
        Box::pin(async { Ok(()) })
    }
}
