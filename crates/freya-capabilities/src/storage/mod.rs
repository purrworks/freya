//! App-private persistent and ephemeral storage capability adapter.
//!
//! This module implements the host-side storage capability adapter as a
//! self-contained, replaceable boundary in `freya-capabilities`. It defines:
//!
//! - [`StorageBackend`], the synchronous replaceable storage port;
//! - [`FileStorageBackend`], the default file-backed adapter opened with an
//!   explicit root and [`StorageLimits`];
//! - [`StorageAccess`] and [`StorageScope`], a host-issued, non-forgeable
//!   authority bound to one exact app package id, app instance id and `app` or
//!   `instance` scope;
//! - [`StorageError`] and [`StorageErrorCode`], stable structured failures.
//!
//! # Namespace, quota and integrity rules
//!
//! App scope maps to a persistent namespace keyed by app package id that
//! survives backend reopen. Instance scope maps to an ephemeral namespace keyed
//! by app package id and app instance id that is isolated from every other
//! instance and from app scope, cleared when the instance stops and cleared
//! wholesale when the backend reopens. Keys are confined relative POSIX-style
//! paths; absolute paths, drive prefixes, `..`/`.` segments, symlinks and
//! foreign namespace links fail closed. Writes are bounded, atomic
//! temporary-file plus `sync_all` plus rename replacements that leave a
//! previous value intact on failure. Per-namespace byte, value, key and list
//! quotas reject with [`StorageErrorCode::QuotaExceeded`]. Persisted records
//! carry a version magic, exact lengths, the full key and an integrity
//! checksum, and malformed data fails closed with
//! [`StorageErrorCode::InvalidData`] rather than being returned or skipped.
//!
//! # Capability authority and lifecycle
//!
//! Capability policy remains host-owned: the adapter never decodes Lua values,
//! executes callbacks, reads a model provider or consults a frontend. A future
//! runtime declares and approves `capability/v1` storage requests in the Host
//! Capability Broker and only then calls [`StorageBackend::issue_access`] with
//! the runtime-resolved app package, instance and approved scope. App and
//! instance grants match exactly and never widen across scopes or apps.
//! Stopping an instance calls [`StorageBackend::stop_instance`], which
//! permanently revokes every access for that app and instance and clears its
//! ephemeral namespace while leaving persistent app data readable by a fresh
//! instance that receives a new access. Plugin unload or reload revokes just
//! that activation's access through [`StorageBackend::revoke_access`].
//!
//! The runtime wraps this adapter in its storage authority and exposes the
//! immutable Lua `freya.storage` SDK; this crate itself exposes no Lua binding
//! and no script-reachable namespace, root, access token or filesystem path.

mod access;
mod backend;
mod error;
mod file;
mod limits;
mod path;
mod record;

#[cfg(test)]
mod tests;

pub use access::{StorageAccess, StorageScope};
pub use backend::{StorageBackend, StorageEntry};
pub use error::{StorageError, StorageErrorCode};
pub use file::FileStorageBackend;
pub use limits::StorageLimits;
