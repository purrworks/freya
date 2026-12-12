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
//! staged for the target provider scope must match a `provides` declaration by
//! service name and Rust type, or the activation fails with
//! [`KernelErrorCode::ProvideNotDeclared`](crate::KernelErrorCode::ProvideNotDeclared).
//! Private registrations use the activation's private child scope and do not
//! need a `provides` declaration.
//!
//! # Instances and dependencies
//!
//! A [`Plugin`] is one activation instance. It is created by a
//! [`PluginFactory`], which is retained for the lifetime of the plugin record
//! so every retry, reload and restart gets a fresh instance instead of
//! loading an instance a second time. Both halves are needed because a plugin
//! that had to wait for a dependency, or whose dependency changed while it
//! was loading, must be loaded again from new state.
//!
//! A required injection that no visible provider satisfies keeps the plugin
//! `PENDING`; it is not an immediate failure unless the declaration itself is
//! impossible, for example a self-dependency, a strong cycle, a type clash or
//! a provider that exists outside the plugin's scope. Those cases are
//! rejected with a stable error code before any plugin instance is created.

use std::any::TypeId;
use std::fmt;
use std::future::Future;
use std::pin::Pin;
use std::sync::Arc;

use crate::context::PluginContext;
use crate::error::KernelError;
use crate::id::{KernelName, PluginId};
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
/// and compatibility policy belong to the host that ships the plugin. A
/// dynamically loaded package creates its version from runtime text with
/// [`PluginVersion::from_name`] instead of requiring a `'static` literal.
#[derive(Clone, Debug, PartialEq, Eq, PartialOrd, Ord, Hash)]
pub struct PluginVersion(KernelName);

impl PluginVersion {
    /// Creates a version from a `'static` textual form without allocating.
    pub const fn new(version: &'static str) -> Self {
        Self(KernelName::new(version))
    }

    /// Creates a version from any name representation.
    pub fn from_name(version: impl Into<KernelName>) -> Self {
        Self(version.into())
    }

    /// Creates a version from dynamically produced text.
    pub fn from_string(version: String) -> Self {
        Self(KernelName::from_string(version))
    }

    /// Creates a version from shared dynamic text.
    pub fn from_arc(version: Arc<str>) -> Self {
        Self(KernelName::from_arc(version))
    }

    /// Returns the textual form.
    pub fn as_str(&self) -> &str {
        self.0.as_str()
    }
}

impl From<&str> for PluginVersion {
    fn from(version: &str) -> Self {
        Self::from_name(version)
    }
}

impl From<String> for PluginVersion {
    fn from(version: String) -> Self {
        Self::from_string(version)
    }
}

impl From<Arc<str>> for PluginVersion {
    fn from(version: Arc<str>) -> Self {
        Self::from_arc(version)
    }
}

impl fmt::Display for PluginVersion {
    fn fmt(&self, formatter: &mut fmt::Formatter<'_>) -> fmt::Result {
        formatter.write_str(self.as_str())
    }
}

/// What a dependent plugin does when a required provider is replaced by a
/// compatible new generation.
///
/// A replacement is compatible when the service keeps its name and Rust type,
/// so no dependent loses its resolution. The policy belongs to the dependent's
/// descriptor, not to the provider.
#[derive(Clone, Copy, Debug, Default, PartialEq, Eq, PartialOrd, Ord, Hash)]
pub enum ProviderReplacePolicy {
    /// Keep the dependent running. Its existing handles and leases continue to
    /// use the replaced generation, while new resolutions observe the new one.
    ///
    /// This is the default because a compatible replacement does not create an
    /// unavailable window.
    #[default]
    Keep,
    /// Restart the dependent against the new provider generation.
    ///
    /// Several replacements that arrive before the restart runs collapse into
    /// one restart that targets the newest state.
    Restart,
}

impl ProviderReplacePolicy {
    /// Returns the stable lowercase spelling used in diagnostics.
    pub const fn as_str(self) -> &'static str {
        match self {
            Self::Keep => "keep",
            Self::Restart => "restart",
        }
    }
}

impl fmt::Display for ProviderReplacePolicy {
    fn fmt(&self, formatter: &mut fmt::Formatter<'_>) -> fmt::Result {
        formatter.write_str(self.as_str())
    }
}

/// What a dependent plugin does when a required provider disappears.
///
/// Absence is not a compatible replacement: no resolution can succeed, so the
/// dependent either waits for a new generation or stops until a host intervenes.
#[derive(Clone, Copy, Debug, Default, PartialEq, Eq, PartialOrd, Ord, Hash)]
pub enum ProviderUnavailablePolicy {
    /// Revoke the dependent's public registrations and subscriptions, drain its
    /// activation and wait for the dependency to return. A later provider
    /// activation restarts the dependent with a new instance.
    #[default]
    Pending,
    /// Revoke, drain and mark the dependent `FAILED`. It does not recover
    /// automatically; a host must unload and mount it again.
    Deactivate,
}

impl ProviderUnavailablePolicy {
    /// Returns the stable lowercase spelling used in diagnostics.
    pub const fn as_str(self) -> &'static str {
        match self {
            Self::Pending => "pending",
            Self::Deactivate => "deactivate",
        }
    }
}

impl fmt::Display for ProviderUnavailablePolicy {
    fn fmt(&self, formatter: &mut fmt::Formatter<'_>) -> fmt::Result {
        formatter.write_str(self.as_str())
    }
}

/// A service name and Rust type declared by a plugin descriptor.
///
/// Declarations are type-erased at the descriptor boundary because one
/// descriptor can list services with different Rust types. A
/// [`PluginContext`](crate::PluginContext) still resolves with a typed
/// [`ServiceKey`](crate::ServiceKey); this declaration is the kernel-side
/// description used for dependency checks and diagnostics. Its name uses the
/// same [`KernelName`] representation as the registry, so a runtime-created
/// service and a built-in static service compare by text.
#[derive(Clone, Debug, PartialEq, Eq, PartialOrd, Ord, Hash)]
pub struct ServiceDeclaration {
    name: KernelName,
    type_id: TypeId,
    type_name: &'static str,
}

impl ServiceDeclaration {
    /// Creates a declaration from a typed service key.
    pub fn of<T: ?Sized + Send + Sync + 'static>(key: ServiceKey<T>) -> Self {
        let type_name = key.type_name();
        Self {
            name: key.into_name(),
            type_id: TypeId::of::<T>(),
            type_name,
        }
    }

    pub(crate) const fn new(name: KernelName, type_id: TypeId, type_name: &'static str) -> Self {
        Self {
            name,
            type_id,
            type_name,
        }
    }

    /// Returns the stable service name.
    pub fn name(&self) -> &str {
        self.name.as_str()
    }

    pub(crate) fn name_value(&self) -> &KernelName {
        &self.name
    }

    /// Returns the Rust type identity of the declared value.
    pub const fn type_id(&self) -> TypeId {
        self.type_id
    }

    /// Returns the Rust type name used in diagnostics.
    pub const fn type_name(&self) -> &'static str {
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
    on_provider_replace: ProviderReplacePolicy,
    on_provider_unavailable: ProviderUnavailablePolicy,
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
            on_provider_replace: ProviderReplacePolicy::default(),
            on_provider_unavailable: ProviderUnavailablePolicy::default(),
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
    /// A missing optional service neither prevents activation nor takes part
    /// in the activation gate. An optional declaration also forms no strong
    /// dependency edge, so it cannot create a cycle, and a change to the
    /// optional provider never restarts or deactivates this plugin.
    pub fn optional_require<T: ?Sized + Send + Sync + 'static>(
        mut self,
        key: ServiceKey<T>,
    ) -> Self {
        self.optional_requires.push(ServiceDeclaration::of(key));
        self
    }

    /// Selects what happens when a required provider is replaced by a new
    /// generation with the same name and type.
    pub fn on_provider_replace(mut self, policy: ProviderReplacePolicy) -> Self {
        self.on_provider_replace = policy;
        self
    }

    /// Selects what happens when a required provider disappears.
    pub fn on_provider_unavailable(mut self, policy: ProviderUnavailablePolicy) -> Self {
        self.on_provider_unavailable = policy;
        self
    }

    /// Returns the stable plugin identity.
    pub fn id(&self) -> PluginId {
        self.id.clone()
    }

    /// Returns the plugin version.
    pub fn version(&self) -> PluginVersion {
        self.version.clone()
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

    /// Returns the policy applied when a required provider is replaced.
    pub const fn provider_replace_policy(&self) -> ProviderReplacePolicy {
        self.on_provider_replace
    }

    /// Returns the policy applied when a required provider disappears.
    pub const fn provider_unavailable_policy(&self) -> ProviderUnavailablePolicy {
        self.on_provider_unavailable
    }

    /// Returns every required or optional injection.
    ///
    /// A [`PluginContext`](crate::PluginContext) uses this set to reject
    /// resolution of services that the descriptor did not declare.
    pub fn injections(&self) -> impl Iterator<Item = ServiceDeclaration> + '_ {
        self.requires
            .iter()
            .chain(self.optional_requires.iter())
            .cloned()
    }
}

/// One loadable plugin instance.
///
/// The trait is object safe: [`PluginFactory::create`] returns
/// `Box<dyn Plugin>`. Each activation receives a fresh instance and a fresh
/// generation; the kernel never reuses a `&mut self` across generations.
///
/// # Loading
///
/// [`Plugin::load`] receives a [`PluginContext`] bound to the activation's
/// plugin identity, owner, private scope, target provider scope, generation
/// and effect group. Every service registration made through that context is
/// recorded as a reversible effect and staged, not published. Declared
/// providers go to the target provider scope; private registrations stay in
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

/// The constructor of plugin instances for one stable plugin identity.
///
/// A factory is required because a plugin instance is not reusable: the
/// kernel may have to activate the same plugin more than once, for example
/// after a dependency appeared, after the dependency vanished during load,
/// after a reload, or after a provider change triggered a restart. Each of
/// those paths calls [`PluginFactory::create`] again and loads the new
/// instance from scratch.
///
/// The descriptor returned by [`PluginFactory::descriptor`] must be stable for
/// the lifetime of the factory. The kernel validates it before creating any
/// instance, so a rejected declaration never runs plugin code.
pub trait PluginFactory: Send + Sync {
    /// Returns the stable declaration of the plugin this factory creates.
    fn descriptor(&self) -> &PluginDescriptor;

    /// Creates a fresh, not yet loaded plugin instance.
    ///
    /// A failure fails the current operation without calling
    /// [`Plugin::load`] and without leaving any registration behind.
    fn create(&self) -> Result<Box<dyn Plugin>, KernelError>;
}

/// A [`PluginFactory`] backed by a descriptor and a constructor closure.
///
/// Hosts and tests use this when the plugin type itself carries no factory
/// state. The closure is called once per activation, so it must return a new
/// instance each time it succeeds.
pub struct PluginFactoryFn {
    descriptor: PluginDescriptor,
    create: Box<dyn Fn() -> Result<Box<dyn Plugin>, KernelError> + Send + Sync>,
}

impl PluginFactoryFn {
    /// Creates a factory from a descriptor and a plugin constructor.
    pub fn new<F>(descriptor: PluginDescriptor, create: F) -> Self
    where
        F: Fn() -> Result<Box<dyn Plugin>, KernelError> + Send + Sync + 'static,
    {
        Self {
            descriptor,
            create: Box::new(create),
        }
    }
}

impl PluginFactory for PluginFactoryFn {
    fn descriptor(&self) -> &PluginDescriptor {
        &self.descriptor
    }

    fn create(&self) -> Result<Box<dyn Plugin>, KernelError> {
        (self.create)()
    }
}

impl fmt::Debug for PluginFactoryFn {
    fn fmt(&self, formatter: &mut fmt::Formatter<'_>) -> fmt::Result {
        formatter
            .debug_struct("PluginFactoryFn")
            .field("descriptor", &self.descriptor)
            .finish_non_exhaustive()
    }
}
