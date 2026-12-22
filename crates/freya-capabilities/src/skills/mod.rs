//! Host-issued local skill catalog adapter.
//!
//! This module implements the self-contained local skill catalog capability
//! adapter for Agent Skills-layout directories. It defines:
//!
//! - [`SkillBackend`], the replaceable capability port that issues host
//!   authority, revokes it and performs bounded search, listing, body reads and
//!   resource reads;
//! - [`SkillAdapter`], the default local adapter over host-configured ordered
//!   [`SkillRoot`]s, a closed [`SkillPolicy`] and bounded [`SkillLimits`];
//! - [`SkillAccess`], a host-issued, non-forgeable authority bound to one
//!   exact app package id, app instance id and exact approved root ids;
//! - [`SkillEntry`] and [`SkillQuery`], bounded owned catalog metadata and
//!   deterministic ranked or listed queries;
//! - [`SkillError`] and [`SkillErrorCode`], stable structured failures.
//!
//! # Discovery, frontmatter and confinement rules
//!
//! Each configured root is canonicalized and confined once at policy
//! construction. Discovery walks direct child directories (`<root>/*/SKILL.md`)
//! in sorted order, requires a non-empty `SKILL.md` entry point and rejects
//! symbolic links, unsupported entries, non-UTF-8 names, missing entry points,
//! malformed or oversized files and invalid names. Frontmatter is parsed by a
//! closed bounded parser with no YAML dependency: only `name`, `description`,
//! optional `license`, `compatibility` and single-level scalar `metadata` are
//! accepted, with bounded lengths, no control characters and no flow or nested
//! collections. The directory name must equal the validated Agent Skills
//! name. When several roots are configured, every root is validated fail-closed
//! and a skill name offered by more than one approved root resolves to the
//! first root in policy order.
//!
//! Search and listing use purr-kit's core `search::Query`/`Document`/`Bm25`
//! semantics without enabling any purr-kit feature: a blank query lists the
//! authorized catalog in name order, a non-empty query ranks the name at three
//! times the description weight, exact terms outrank prefixes, CJK characters
//! and adjacent pairs are indexed, equal scores keep catalogue (name) order,
//! and pagination applies to that deterministic order. Entries carry only
//! bounded owned metadata and never a host root path or skill directory path.
//! Body and resource reads re-inspect every path component without following
//! symbolic links and revalidate authority after reading. Relative resources
//! use a closed relative grammar; absolute paths, drive prefixes, traversal and
//! symlinks fail closed with stable `SKILL_*` codes.
//!
//! # Capability authority and lifecycle
//!
//! Capability policy remains host-owned: the adapter defines no Lua binding,
//! no script-reachable token, root id, host path, resource path or script
//! runner. A future runtime wiring approves the applicable host policy or
//! grants and only then calls [`SkillBackend::issue_access`] with the exact
//! resolved app package id, app instance id and approved root ids. Stopping an
//! instance calls [`SkillBackend::stop_instance`], permanently revoking every
//! access for that app and instance; plugin unload or reload can revoke one
//! access through [`SkillBackend::revoke_access`]. A revoked access rejects
//! every further operation and an in-flight operation revalidates authority
//! before returning. Runtime Host Capability Broker wiring, capability grant
//! vocabulary changes, the Lua skill SDK and the package skill runtime remain
//! later milestones; repository skill packages under `skills/` stay
//! discoverable metadata only.

mod access;
mod adapter;
mod backend;
mod entry;
mod error;
mod frontmatter;
mod limits;
mod path;
mod root;

pub use access::SkillAccess;
pub use adapter::SkillAdapter;
pub use backend::SkillBackend;
pub use entry::{SkillEntry, SkillQuery};
pub use error::{SkillError, SkillErrorCode};
pub use limits::SkillLimits;
pub use root::{SkillPolicy, SkillRoot};
