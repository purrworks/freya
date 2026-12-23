//! Host-issued process capability adapter over a replaceable runner seam.
//!
//! This module implements the host-side process capability adapter as a
//! self-contained, replaceable boundary in `freya-capabilities`. It defines:
//!
//! - [`ProcessBackend`], the replaceable capability port that issues
//!   host-issued authority, revokes it and runs bounded processes;
//! - [`ProcessAdapter`], the default policy adapter with a closed host-owned
//!   [`ProcessPolicy`] and [`ProcessLimits`];
//! - [`ProcessAccess`], a host-issued, non-forgeable authority bound to one
//!   exact app package id, app instance id and approved program-key scope;
//! - [`ProcessRunner`] and [`CommandProcessRunner`], the replaceable
//!   execution seam and its default bounded `std::process::Command`
//!   implementation;
//! - [`ProcessError`] and [`ProcessErrorCode`], stable structured failures.
//!
//! # Enforced boundary and explicit non-guarantees
//!
//! The adapter enforces the granted process authority, a closed host-configured
//! executable allowlist keyed by program name (never a request-supplied path,
//! relative path or ambient `PATH` lookup), a fixed host working directory, a
//! cleared host-owned child environment (requests cannot supply environment
//! variables), literal argument validation and bounds, stdout/stderr byte
//! quotas, a positive deadline, cancellation observation and deterministic
//! direct-child kill plus reap. Spawn, I/O, timeout, cancellation and output
//! quota failures are reported with stable [`ProcessErrorCode`] values.
//!
//! The adapter does **not** enforce OS process, filesystem, network, CPU or
//! memory isolation and cannot contain descendants spawned by a direct child.
//! [`ProcessAdapter::enforced_sandbox`] reports
//! [`ProcessSandbox::HostPolicyOnly`] and
//! [`ProcessAdapter::enforces_os_isolation`] is always `false`; a request that
//! asks for [`ProcessSandbox::OsIsolation`] fails closed with
//! [`ProcessErrorCode::SandboxUnavailable`] before any spawn. A real OS sandbox
//! backend remains a later milestone and no caller may treat this host-policy
//! boundary as an OS sandbox.
//!
//! # Capability authority and lifecycle
//!
//! Capability policy remains host-owned: the adapter defines no Lua binding,
//! no script-reachable token, executable path, policy or runner. The runtime
//! wires this adapter through `Runtime::with_process_backend` and
//! `Runtime::with_capability_backends`: every `freya.process` run checks the
//! host-approved `capability/v1` process grant in the Host Capability Broker
//! and only then asks the backend to issue or reuse an exact program-scoped
//! access with the runtime-resolved app package, instance and program key. The
//! immutable Lua `freya.process` SDK exposes one closed bounded run operation
//! and never receives a token, executable path, working directory, environment
//! or runner. Stopping an instance calls [`ProcessBackend::stop_instance`],
//! permanently revoking its accesses; plugin unload, reload, host revocation
//! and runtime drop cancel active runs and revoke issued accesses through
//! [`ProcessBackend::revoke_access`]. A revoked access rejects every further
//! operation and an in-flight run fails closed when revocation or cancellation
//! is observed. No real OS process sandbox backend is shipped; a request that
//! requires OS isolation fails closed instead of running unconfined.

mod access;
mod adapter;
mod backend;
mod command;
mod error;
mod limits;
mod plan;
mod policy;
mod request;
mod runner;

pub use access::ProcessAccess;
pub use adapter::ProcessAdapter;
pub use backend::ProcessBackend;
pub use command::CommandProcessRunner;
pub use error::{ProcessError, ProcessErrorCode};
pub use limits::ProcessLimits;
pub use plan::ProcessPlan;
pub use policy::ProcessPolicy;
pub(crate) use request::validate_program_name;
pub use request::{ProcessOutput, ProcessRequest, ProcessSandbox};
pub use runner::ProcessRunner;
