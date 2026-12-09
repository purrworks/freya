//! Strong dependency validation, pending reasons and operation diagnostics.
//!
//! The kernel keeps two views of dependencies apart:
//!
//! - the **structural graph** is built from the descriptors the kernel knows,
//!   including the descriptor of an operation that has not been published yet.
//!   It is used for self-dependency and strong-cycle validation only.
//! - the **availability view** is the service registry. A pending candidate's
//!   `provides` list does not satisfy anything until the candidate publishes,
//!   so validation can never be fooled into treating a not yet active provider
//!   as available.
//!
//! Only required declarations form strong edges. An optional declaration is a
//! resolution permission, not an activation requirement, so it never joins a
//! cycle, never keeps a plugin pending and never reacts to a provider change.
//!
//! Everything here is pure data and graph walking. No function in this module
//! performs I/O, calls a plugin, or takes a registry lock.

use std::collections::{BTreeMap, BTreeSet};

use crate::error::KernelError;
use crate::id::{Generation, OperationId, PluginId};
use crate::lifecycle::PluginState;
use crate::plugin::{PluginDescriptor, ServiceDeclaration};

/// One `plugin requires service` step of a dependency path.
///
/// A cycle reported by the kernel starts and ends with the candidate plugin, so
/// reading [`DependencyCycle`](crate::KernelError::DependencyCycle) top to
/// bottom describes the loop without needing the graph.
#[derive(Clone, Copy, Debug, PartialEq, Eq, PartialOrd, Ord, Hash)]
pub struct DependencyStep {
    plugin: PluginId,
    service: &'static str,
}

impl DependencyStep {
    /// Creates one step of a dependency path.
    pub const fn new(plugin: PluginId, service: &'static str) -> Self {
        Self { plugin, service }
    }

    /// Returns the plugin that requires [`DependencyStep::service`].
    pub const fn plugin(self) -> PluginId {
        self.plugin
    }

    /// Returns the stable service name that the plugin requires.
    pub const fn service(self) -> &'static str {
        self.service
    }
}

/// Why a required declaration has no available provider.
///
/// The classification says what the kernel knows, not what a caller should do
/// about it. A declaration that fails for a reason outside this list is not
/// pending at all: a type clash, a provider hidden by scope isolation, a
/// self-dependency and a strong cycle all fail immediately.
#[derive(Clone, Copy, Debug, PartialEq, Eq, PartialOrd, Ord, Hash)]
pub enum PendingReason {
    /// No known plugin declares this service. Only a host registration can
    /// satisfy it.
    ProviderNotMounted,
    /// At least one known plugin declares this service, but none has published
    /// it yet.
    ProviderNotActive,
    /// A provider of this service existed before and was revoked. The waiter is
    /// waiting for a later generation.
    ProviderRevoked,
}

impl PendingReason {
    /// Returns the stable lowercase spelling used in diagnostics.
    pub const fn as_str(self) -> &'static str {
        match self {
            Self::ProviderNotMounted => "provider-not-mounted",
            Self::ProviderNotActive => "provider-not-active",
            Self::ProviderRevoked => "provider-revoked",
        }
    }
}

/// One required declaration that is not currently available.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub struct PendingDependency {
    service: ServiceDeclaration,
    reason: PendingReason,
}

impl PendingDependency {
    /// Creates a missing-dependency record.
    pub const fn new(service: ServiceDeclaration, reason: PendingReason) -> Self {
        Self { service, reason }
    }

    /// Returns the declaration that is not available.
    pub const fn service(&self) -> ServiceDeclaration {
        self.service
    }

    /// Returns why the declaration is not available.
    pub const fn reason(&self) -> PendingReason {
        self.reason
    }
}

/// Which lifecycle operation a pending record is waiting for.
#[derive(Clone, Copy, Debug, PartialEq, Eq, PartialOrd, Ord, Hash)]
pub enum OperationKind {
    /// The first activation of a plugin that had no current activation.
    Mount,
    /// A host-requested replacement of an active generation.
    Reload,
    /// A dependency-driven replacement after a provider change.
    Restart,
}

impl OperationKind {
    /// Returns the stable uppercase spelling used in diagnostics.
    pub const fn as_str(self) -> &'static str {
        match self {
            Self::Mount => "MOUNT",
            Self::Reload => "RELOAD",
            Self::Restart => "RESTART",
        }
    }
}

/// A read-only view of one operation that has not published yet.
///
/// The view is a snapshot: it is built from the kernel record under the commit
/// lock and owns no reference into it, so it can be kept and printed after the
/// operation finished.
#[derive(Clone, Debug, PartialEq, Eq)]
pub struct PendingOperation {
    plugin: PluginId,
    operation: OperationId,
    kind: OperationKind,
    generation: Generation,
    state: PluginState,
    missing: Vec<PendingDependency>,
    revision: u64,
}

impl PendingOperation {
    /// Creates a pending-operation view.
    pub const fn new(
        plugin: PluginId,
        operation: OperationId,
        kind: OperationKind,
        generation: Generation,
        state: PluginState,
        missing: Vec<PendingDependency>,
        revision: u64,
    ) -> Self {
        Self {
            plugin,
            operation,
            kind,
            generation,
            state,
            missing,
            revision,
        }
    }

    /// Returns the plugin the operation belongs to.
    pub const fn plugin(&self) -> PluginId {
        self.plugin
    }

    /// Returns the operation identity.
    pub const fn operation(&self) -> OperationId {
        self.operation
    }

    /// Returns which lifecycle operation is pending.
    pub const fn kind(&self) -> OperationKind {
        self.kind
    }

    /// Returns the generation the operation will publish when it succeeds.
    pub const fn generation(&self) -> Generation {
        self.generation
    }

    /// Returns the operation state: `PENDING` or `LOADING`.
    pub const fn state(&self) -> PluginState {
        self.state
    }

    /// Returns every required declaration that is still missing.
    pub fn missing(&self) -> &[PendingDependency] {
        &self.missing
    }

    /// Returns the scope-tree revision the snapshot was taken at.
    pub const fn revision(&self) -> u64 {
        self.revision
    }
}

/// Validates one candidate descriptor against every descriptor the kernel
/// knows, returning the first impossible declaration.
///
/// `known` maps each plugin identity to its newest descriptor. When it already
/// contains `candidate.id()`, the candidate replaces that entry, because a
/// reload or restart supersedes its own previous declarations.
///
/// A self-dependency is reported as
/// [`KernelErrorCode::SelfDependency`](crate::KernelErrorCode::SelfDependency)
/// and a longer loop as
/// [`KernelErrorCode::DependencyCycle`](crate::KernelErrorCode::DependencyCycle)
/// with the full plugin/service path.
pub(crate) fn validate_strong_graph(
    candidate: &PluginDescriptor,
    known: &BTreeMap<PluginId, PluginDescriptor>,
) -> Result<(), KernelError> {
    let mut graph = known.clone();
    let _previous = graph.insert(candidate.id(), candidate.clone());

    let mut providers: BTreeMap<ServiceDeclaration, Vec<PluginId>> = BTreeMap::new();
    for descriptor in graph.values() {
        for provided in descriptor.provides() {
            let entry = providers.entry(*provided).or_default();
            if !entry.contains(&descriptor.id()) {
                entry.push(descriptor.id());
            }
        }
    }

    for required in candidate.requires() {
        if candidate.provides().contains(required) {
            return Err(KernelError::self_dependency(
                candidate.id(),
                required.name(),
            ));
        }
    }

    let mut path = Vec::new();
    let mut visited = BTreeSet::new();
    if let Some(mut cycle) = find_cycle(
        candidate.id(),
        candidate,
        &graph,
        &providers,
        &mut path,
        &mut visited,
    ) {
        if let Some(first) = cycle.first().copied() {
            cycle.push(first);
        }
        return Err(KernelError::dependency_cycle(candidate.id(), cycle));
    }

    Ok(())
}

fn find_cycle(
    start: PluginId,
    current: &PluginDescriptor,
    graph: &BTreeMap<PluginId, PluginDescriptor>,
    providers: &BTreeMap<ServiceDeclaration, Vec<PluginId>>,
    path: &mut Vec<DependencyStep>,
    visited: &mut BTreeSet<PluginId>,
) -> Option<Vec<DependencyStep>> {
    let required = unique_requires(current);
    for declaration in required {
        let step = DependencyStep::new(current.id(), declaration.name());
        let candidates = match providers.get(&declaration) {
            Some(candidates) => candidates,
            None => continue,
        };
        path.push(step);
        for provider in candidates {
            if *provider == start {
                let cycle = path.clone();
                path.pop();
                return Some(cycle);
            }
            if *provider == current.id() || visited.contains(provider) {
                continue;
            }
            let next = match graph.get(provider) {
                Some(next) => next,
                None => continue,
            };
            visited.insert(*provider);
            if let Some(cycle) = find_cycle(start, next, graph, providers, path, visited) {
                path.pop();
                return Some(cycle);
            }
        }
        path.pop();
    }
    None
}

fn unique_requires(descriptor: &PluginDescriptor) -> Vec<ServiceDeclaration> {
    let mut unique = BTreeSet::new();
    unique.extend(descriptor.requires().iter().copied());
    unique.into_iter().collect()
}
