//! Contract tests for the host-issued local skill catalog adapter.
//!
//! These tests drive the public `freya-capabilities` skills API from outside
//! the crate. They assert bounded discovery, dependency-free closed frontmatter
//! parsing, deterministic listing/ranking/paging, root precedence and access
//! isolation, confined body/resource reads, malformed/oversized/duplicate/
//! traversal/symlink rejection, host-issued authority revocation and instance
//! stop, cancellation and concurrent safety.

use std::fmt;
use std::fs;
use std::path::{Path, PathBuf};
use std::sync::atomic::{AtomicU64, Ordering};
use std::sync::{Arc, Barrier};
use std::thread::{self, JoinHandle};

use freya_capabilities::{
    SkillAccess, SkillAdapter, SkillBackend, SkillEntry, SkillError, SkillErrorCode, SkillLimits,
    SkillPolicy, SkillQuery, SkillRoot,
};
use freya_kernel::Cancellation;

static NEXT_TEMP_ROOT: AtomicU64 = AtomicU64::new(1);

fn expect_ok<T, E: fmt::Display>(result: Result<T, E>, context: &str) -> T {
    match result {
        Ok(value) => value,
        Err(error) => panic!("{context}: {error}"),
    }
}

fn expect_err<T, E: fmt::Display>(result: Result<T, E>, context: &str) -> E {
    match result {
        Ok(_) => panic!("{context}: expected an error"),
        Err(error) => error,
    }
}

fn expect_code<T>(
    result: Result<T, SkillError>,
    code: SkillErrorCode,
    context: &str,
) -> SkillError {
    let error = expect_err(result, context);
    assert_eq!(error.code(), code, "{context}: unexpected error code");
    assert!(
        !error.message().is_empty(),
        "{context}: empty error message"
    );
    error
}

fn join<T>(handle: JoinHandle<T>) -> T {
    match handle.join() {
        Ok(value) => value,
        Err(_) => panic!("skill worker thread panicked"),
    }
}

struct TempRoot {
    path: PathBuf,
}

impl TempRoot {
    fn new(label: &str) -> Self {
        let counter = NEXT_TEMP_ROOT.fetch_add(1, Ordering::Relaxed);
        let path = std::env::temp_dir().join(format!(
            "freya-skills-contract-{label}-{}-{counter}",
            std::process::id()
        ));
        let _ = fs::remove_dir_all(&path);
        expect_ok(fs::create_dir_all(&path), "create temporary skill root");
        Self { path }
    }

    fn path(&self) -> &Path {
        &self.path
    }

    fn mkdir(&self, relative: &str) -> PathBuf {
        let path = self.path.join(relative);
        expect_ok(fs::create_dir_all(&path), "create temporary directory");
        path
    }

    fn write(&self, relative: &str, contents: &str) -> PathBuf {
        let path = self.path.join(relative);
        if let Some(parent) = path.parent() {
            expect_ok(fs::create_dir_all(parent), "create temporary parent");
        }
        expect_ok(fs::write(&path, contents), "write temporary file");
        path
    }

    fn write_bytes(&self, relative: &str, contents: &[u8]) -> PathBuf {
        let path = self.path.join(relative);
        if let Some(parent) = path.parent() {
            expect_ok(fs::create_dir_all(parent), "create temporary parent");
        }
        expect_ok(fs::write(&path, contents), "write temporary bytes");
        path
    }
}

impl Drop for TempRoot {
    fn drop(&mut self) {
        let _ = fs::remove_dir_all(&self.path);
    }
}

fn skill_md(name: &str, description: &str) -> String {
    format!("---\nname: {name}\ndescription: {description}\n---\n\n# {name}\n\nBody for {name}.\n")
}

fn skill_md_with(name: &str, description: &str, extra: &str, body: &str) -> String {
    format!("---\nname: {name}\ndescription: {description}\n{extra}---\n\n{body}")
}

fn write_skill(temp: &TempRoot, base: &str, name: &str, description: &str) {
    let path = if base.is_empty() {
        format!("{name}/SKILL.md")
    } else {
        format!("{base}/{name}/SKILL.md")
    };
    let _ = temp.write(&path, &skill_md(name, description));
}

fn skill_root(id: &str, path: impl Into<PathBuf>) -> SkillRoot {
    expect_ok(SkillRoot::new(id, path), "create skill root")
}

fn policy_with(roots: Vec<SkillRoot>, limits: SkillLimits) -> SkillPolicy {
    let mut policy = expect_ok(SkillPolicy::new(limits), "create skill policy");
    for root in roots {
        policy = expect_ok(policy.with_root(root), "add skill root");
    }
    policy
}

fn adapter_with(roots: Vec<SkillRoot>, limits: SkillLimits) -> SkillAdapter {
    expect_ok(
        SkillAdapter::new(policy_with(roots, limits)),
        "create skill adapter",
    )
}

fn issue(adapter: &SkillAdapter, app_id: &str, instance_id: &str, roots: &[&str]) -> SkillAccess {
    expect_ok(
        adapter.issue_access(app_id, instance_id, roots),
        "issue skill access",
    )
}

fn find_entry<'a>(entries: &'a [SkillEntry], name: &str) -> &'a SkillEntry {
    match entries.iter().find(|entry| entry.name() == name) {
        Some(entry) => entry,
        None => panic!("missing expected skill entry `{name}`"),
    }
}

fn adapter_error_for_manifest(label: &str, contents: &str) -> SkillError {
    let temp = TempRoot::new(label);
    let _ = temp.write("review/SKILL.md", contents);
    let root = skill_root("workspace", temp.path());
    let policy = policy_with(vec![root], SkillLimits::default());
    expect_err(SkillAdapter::new(policy), label)
}

#[test]
fn bounded_catalog_discovers_entries_lists_and_reads_body_and_resources() {
    let temp = TempRoot::new("catalog");
    let _ = temp.write("README.md", "not a skill");
    let _ = temp.write(
        "review/SKILL.md",
        &skill_md_with(
            "review",
            "Check a diff",
            "license: MIT\ncompatibility: Requires python3\nmetadata:\n  version: \"2.1\"\n  stable: true\n",
            "# Review\n\nCheck every hunk.\n",
        ),
    );
    let _ = temp.write("review/notes/guide.md", "resource bytes");
    write_skill(&temp, "", "release", "Cut a version");

    let adap = adapter_with(
        vec![skill_root("workspace", temp.path())],
        SkillLimits::default(),
    );
    let access = issue(&adap, "lua.skills.app", "freya.instance.1", &["workspace"]);

    let all = expect_ok(adap.list(&access, None, 0, None), "list skills");
    assert_eq!(all.len(), 2);
    assert_eq!(all[0].name(), "release");
    assert_eq!(all[1].name(), "review");
    assert_eq!(all[1].description(), "Check a diff");
    assert_eq!(all[1].license(), Some("MIT"));
    assert_eq!(all[1].compatibility(), Some("Requires python3"));
    assert_eq!(all[1].metadata_value("version"), Some("2.1"));
    assert_eq!(all[1].metadata_value("stable"), Some("true"));
    assert_eq!(all[1].metadata().len(), 2);

    let page = expect_ok(adap.list(&access, Some(1), 1, None), "list second page");
    assert_eq!(page.len(), 1);
    assert_eq!(page[0].name(), "review");

    let body = expect_ok(adap.read_body(&access, "review", None), "read skill body");
    assert!(body.contains("Check every hunk."));
    let resource = expect_ok(
        adap.read_resource(&access, "review", "notes/guide.md", None),
        "read skill resource",
    );
    assert_eq!(resource, b"resource bytes");
}

#[test]
fn frontmatter_accepts_quotes_blocks_bom_and_crlf_while_staying_closed() {
    let temp = TempRoot::new("frontmatter-valid-forms");
    let _ = temp.write(
        "review/SKILL.md",
        "---\r\nname: review\r\ndescription: \"Review: check a diff\"\r\nlicense: MIT\r\n---\r\n\r\nBody text.\r\n",
    );
    let _ = temp.write(
        "folded/SKILL.md",
        &skill_md_with(
            "folded",
            ">",
            "  Check a diff against the house rules.\n  Use it before a commit.\n",
            "Body text.\n",
        ),
    );
    let bom = format!(
        "\u{feff}{}",
        skill_md("bom-skill", "A byte order mark is accepted")
    );
    let _ = temp.write("bom-skill/SKILL.md", &bom);

    let temp_path = temp.path();
    let adap = adapter_with(
        vec![skill_root("workspace", temp_path)],
        SkillLimits::default(),
    );
    let access = issue(&adap, "lua.skills.app", "freya.instance.1", &["workspace"]);
    let entries = expect_ok(adap.list(&access, None, 0, None), "list parsed skills");
    assert_eq!(entries.len(), 3);
    let review = find_entry(&entries, "review");
    assert_eq!(review.description(), "Review: check a diff");
    let folded = find_entry(&entries, "folded");
    assert_eq!(
        folded.description(),
        "Check a diff against the house rules. Use it before a commit."
    );
    assert!(entries.iter().any(|entry| entry.name() == "bom-skill"));
}

#[test]
fn search_ranks_name_prefix_and_cjk_with_deterministic_paging() {
    let temp = TempRoot::new("search");
    write_skill(&temp, "", "review", "Check a diff");
    write_skill(&temp, "", "review-deep", "Walk a diff hunk by hunk");
    write_skill(&temp, "", "archive", "Keep old review notes");
    write_skill(&temp, "", "tables", "Extract tables 从 PDF 提取表格");

    let adap = adapter_with(
        vec![skill_root("workspace", temp.path())],
        SkillLimits::default(),
    );
    let access = issue(&adap, "lua.skills.app", "freya.instance.1", &["workspace"]);

    let listed: Vec<String> = expect_ok(adap.search(&access, SkillQuery::all(), None), "list")
        .into_iter()
        .map(|entry| entry.name().to_owned())
        .collect();
    assert_eq!(listed, ["archive", "review", "review-deep", "tables"]);

    let ranked: Vec<String> = expect_ok(
        adap.search(&access, SkillQuery::new("review"), None),
        "rank review",
    )
    .into_iter()
    .map(|entry| entry.name().to_owned())
    .collect();
    assert_eq!(ranked[0], "review");
    assert!(ranked.contains(&"review-deep".to_owned()));
    assert!(ranked.contains(&"archive".to_owned()));
    let repeated: Vec<String> = expect_ok(
        adap.search(&access, SkillQuery::new("review"), None),
        "repeat ranked review",
    )
    .into_iter()
    .map(|entry| entry.name().to_owned())
    .collect();
    assert_eq!(ranked, repeated, "ranking must be deterministic");

    let prefix: Vec<String> = expect_ok(
        adap.search(&access, SkillQuery::new("arch"), None),
        "prefix search",
    )
    .into_iter()
    .map(|entry| entry.name().to_owned())
    .collect();
    assert_eq!(prefix, ["archive"]);

    let cjk: Vec<String> = expect_ok(
        adap.search(&access, SkillQuery::new("表格"), None),
        "CJK search",
    )
    .into_iter()
    .map(|entry| entry.name().to_owned())
    .collect();
    assert_eq!(cjk, ["tables"]);

    let page = expect_ok(
        adap.search(&access, SkillQuery::all().limit(1).offset(1), None),
        "page search",
    );
    assert_eq!(page.len(), 1);
    assert_eq!(page[0].name(), "review");
    assert!(expect_ok(
        adap.search(&access, SkillQuery::all().limit(0), None),
        "zero limit",
    )
    .is_empty());
    assert!(expect_ok(
        adap.search(&access, SkillQuery::all().offset(99), None),
        "past end offset",
    )
    .is_empty());
    assert!(expect_ok(
        adap.search(&access, SkillQuery::new("kubernetes"), None),
        "no match",
    )
    .is_empty());
    assert!(
        expect_ok(
            adap.search(&access, SkillQuery::new("   "), None),
            "blank query lists",
        )
        .len()
            == 4
    );
}

#[test]
fn root_precedence_and_access_root_isolation_are_deterministic() {
    let project = TempRoot::new("project-root");
    write_skill(&project, "", "review", "Project review");
    let shared = TempRoot::new("shared-root");
    let _ = shared.write(
        "review/SKILL.md",
        &skill_md_with("review", "Shared review", "", "# Review\n\nShared body.\n"),
    );
    write_skill(&shared, "", "release", "Shared release");

    let adap = adapter_with(
        vec![
            skill_root("project", project.path()),
            skill_root("shared", shared.path()),
        ],
        SkillLimits::default(),
    );

    let both = issue(
        &adap,
        "lua.skills.app",
        "freya.instance.1",
        &["project", "shared"],
    );
    assert_eq!(both.approved_roots(), ["project", "shared"]);
    let entries = expect_ok(adap.list(&both, None, 0, None), "list both roots");
    assert_eq!(entries.len(), 2);
    let review = find_entry(&entries, "review");
    assert_eq!(review.description(), "Project review");

    let shared_only = issue(&adap, "lua.skills.app", "freya.instance.2", &["shared"]);
    let shared_entries = expect_ok(adap.list(&shared_only, None, 0, None), "list shared root");
    assert_eq!(shared_entries.len(), 2);
    let shared_review = find_entry(&shared_entries, "review");
    assert_eq!(shared_review.description(), "Shared review");
    let body = expect_ok(
        adap.read_body(&shared_only, "review", None),
        "read shared review",
    );
    assert!(body.contains("Shared body."));

    let project_only = issue(&adap, "lua.skills.app", "freya.instance.3", &["project"]);
    let project_entries = expect_ok(adap.list(&project_only, None, 0, None), "list project root");
    assert_eq!(project_entries.len(), 1);
    assert_eq!(project_entries[0].name(), "review");
    expect_code(
        adap.read_body(&project_only, "release", None),
        SkillErrorCode::NotFound,
        "skill in another root is not visible",
    );
}

#[test]
fn malformed_frontmatter_is_rejected_with_stable_codes() {
    let missing_fence = adapter_error_for_manifest("missing-fence", "# Just a body\n");
    assert_eq!(missing_fence.code(), SkillErrorCode::InvalidFrontmatter);
    let unterminated = adapter_error_for_manifest(
        "unterminated",
        "---\nname: review\ndescription: Check a diff\n",
    );
    assert_eq!(unterminated.code(), SkillErrorCode::InvalidFrontmatter);
    let missing_name = adapter_error_for_manifest(
        "missing-name",
        "---\ndescription: Check a diff\n---\n\nBody.\n",
    );
    assert_eq!(missing_name.code(), SkillErrorCode::InvalidFrontmatter);
    let missing_description =
        adapter_error_for_manifest("missing-description", "---\nname: review\n---\n\nBody.\n");
    assert_eq!(
        missing_description.code(),
        SkillErrorCode::InvalidFrontmatter
    );
    let unknown_field = adapter_error_for_manifest(
        "unknown-field",
        "---\nname: review\ndescription: Check a diff\nallowed-tools: bash\n---\n\nBody.\n",
    );
    assert_eq!(unknown_field.code(), SkillErrorCode::InvalidFrontmatter);
    let duplicate_name = adapter_error_for_manifest(
        "duplicate-name",
        "---\nname: review\nname: review\ndescription: Check a diff\n---\n\nBody.\n",
    );
    assert_eq!(duplicate_name.code(), SkillErrorCode::InvalidFrontmatter);
    let flow_value = adapter_error_for_manifest(
        "flow-value",
        "---\nname: review\ndescription: [unclosed\n---\n\nBody.\n",
    );
    assert_eq!(flow_value.code(), SkillErrorCode::InvalidFrontmatter);
    let bad_escape = adapter_error_for_manifest(
        "bad-escape",
        "---\nname: review\ndescription: \"bad \\q escape\"\n---\n\nBody.\n",
    );
    assert_eq!(bad_escape.code(), SkillErrorCode::InvalidFrontmatter);
    let control = adapter_error_for_manifest(
        "control",
        "---\nname: review\ndescription: \"bad\u{7}control\"\n---\n\nBody.\n",
    );
    assert_eq!(control.code(), SkillErrorCode::InvalidFrontmatter);

    let invalid_name = adapter_error_for_manifest(
        "invalid-name",
        "---\nname: With Space\ndescription: Check a diff\n---\n\nBody.\n",
    );
    assert_eq!(invalid_name.code(), SkillErrorCode::InvalidName);
    let mismatched_name = adapter_error_for_manifest(
        "mismatched-name",
        "---\nname: other\ndescription: Check a diff\n---\n\nBody.\n",
    );
    assert_eq!(mismatched_name.code(), SkillErrorCode::InvalidName);

    let empty_description = adapter_error_for_manifest(
        "empty-description",
        "---\nname: review\ndescription: ''\n---\n\nBody.\n",
    );
    assert_eq!(empty_description.code(), SkillErrorCode::InvalidDescription);
    let long_description = "x".repeat(1025);
    let long_description = adapter_error_for_manifest(
        "long-description",
        &format!("---\nname: review\ndescription: {long_description}\n---\n\nBody.\n"),
    );
    assert_eq!(long_description.code(), SkillErrorCode::InvalidDescription);

    let nested_metadata = adapter_error_for_manifest(
        "nested-metadata",
        "---\nname: review\ndescription: Check a diff\nmetadata:\n  nested:\n    key: value\n---\n\nBody.\n",
    );
    assert_eq!(nested_metadata.code(), SkillErrorCode::InvalidMetadata);
    let duplicate_metadata = adapter_error_for_manifest(
        "duplicate-metadata",
        "---\nname: review\ndescription: Check a diff\nmetadata:\n  version: 1\n  version: 2\n---\n\nBody.\n",
    );
    assert_eq!(duplicate_metadata.code(), SkillErrorCode::InvalidMetadata);
    let bad_metadata_key = adapter_error_for_manifest(
        "bad-metadata-key",
        "---\nname: review\ndescription: Check a diff\nmetadata:\n  bad key: value\n---\n\nBody.\n",
    );
    assert_eq!(bad_metadata_key.code(), SkillErrorCode::InvalidMetadata);
    let empty_body = adapter_error_for_manifest(
        "empty-body",
        "---\nname: review\ndescription: Check a diff\n---\n\n   \n",
    );
    assert_eq!(empty_body.code(), SkillErrorCode::InvalidData);
}

#[test]
fn oversized_and_malformed_entries_are_rejected_fail_closed() {
    let limits = expect_ok(
        SkillLimits::new(4, 512, 256, 300, 128, 4, 64),
        "custom skill limits",
    );
    let temp = TempRoot::new("oversized-frontmatter");
    let occupied = format!(
        "---\nname: review\ndescription: Check a diff\nmetadata:\n  a: {}\n---\n\nBody.\n",
        "x".repeat(300)
    );
    let _ = temp.write("review/SKILL.md", &occupied);
    let error = expect_err(
        SkillAdapter::new(policy_with(
            vec![skill_root("workspace", temp.path())],
            limits,
        )),
        "oversized frontmatter",
    );
    assert_eq!(error.code(), SkillErrorCode::LimitExceeded);

    let temp = TempRoot::new("oversized-file");
    let mut source = skill_md("review", "Check a diff");
    source.push_str(&"x".repeat(600));
    let _ = temp.write("review/SKILL.md", &source);
    let error = expect_err(
        SkillAdapter::new(policy_with(
            vec![skill_root("workspace", temp.path())],
            limits,
        )),
        "oversized skill file",
    );
    assert_eq!(error.code(), SkillErrorCode::LimitExceeded);

    let temp = TempRoot::new("oversized-body");
    let body = format!("Body.\n{}", "x".repeat(400));
    let _ = temp.write(
        "review/SKILL.md",
        &skill_md_with("review", "Check a diff", "", &body),
    );
    let error = expect_err(
        SkillAdapter::new(policy_with(
            vec![skill_root("workspace", temp.path())],
            limits,
        )),
        "oversized skill body",
    );
    assert_eq!(error.code(), SkillErrorCode::LimitExceeded);

    let temp = TempRoot::new("too-many-metadata");
    let mut metadata = String::new();
    for index in 0..33usize {
        metadata.push_str(&format!("  key{index}: value\n"));
    }
    let _ = temp.write(
        "review/SKILL.md",
        &format!(
            "---\nname: review\ndescription: Check a diff\nmetadata:\n{metadata}---\n\nBody.\n"
        ),
    );
    let error = expect_err(
        SkillAdapter::new(policy_with(
            vec![skill_root("workspace", temp.path())],
            limits,
        )),
        "too many metadata entries",
    );
    assert_eq!(error.code(), SkillErrorCode::LimitExceeded);

    let temp = TempRoot::new("non-utf8");
    let _ = temp.write_bytes("review/SKILL.md", &[0xff_u8, 0xfe, 0x00]);
    let error = expect_err(
        SkillAdapter::new(policy_with(
            vec![skill_root("workspace", temp.path())],
            SkillLimits::default(),
        )),
        "non-UTF-8 skill file",
    );
    assert_eq!(error.code(), SkillErrorCode::InvalidData);

    let temp = TempRoot::new("missing-entry");
    let _ = temp.write("review/notes.txt", "no skill entry");
    let error = expect_err(
        SkillAdapter::new(policy_with(
            vec![skill_root("workspace", temp.path())],
            SkillLimits::default(),
        )),
        "skill directory without SKILL.md",
    );
    assert_eq!(error.code(), SkillErrorCode::NotFound);

    let temp = TempRoot::new("too-many-skills");
    write_skill(&temp, "", "first", "First");
    write_skill(&temp, "", "second", "Second");
    let one_skill = expect_ok(
        SkillLimits::new(1, 64 * 1024, 16 * 1024, 64 * 1024, 1024, 8, 64),
        "one skill limit",
    );
    let error = expect_err(
        SkillAdapter::new(policy_with(
            vec![skill_root("workspace", temp.path())],
            one_skill,
        )),
        "skill count limit",
    );
    assert_eq!(error.code(), SkillErrorCode::LimitExceeded);
}

#[test]
fn resource_paths_reject_traversal_absolute_and_oversized_reads() {
    let temp = TempRoot::new("resources");
    let _ = temp.write(
        "review/SKILL.md",
        &skill_md_with("review", "Check a diff", "", "# Review\n\nBody.\n"),
    );
    let _ = temp.write("review/notes/guide.md", "guide");
    let _ = temp.write("review/nested/other.md", "other");
    let _ = temp.write("review/large.bin", "012345678");
    let _ = temp.write("outside.md", "outside-secret");

    let limits = expect_ok(
        SkillLimits::new(8, 64 * 1024, 16 * 1024, 64 * 1024, 8, 8, 64),
        "small resource limits",
    );
    let adap = adapter_with(vec![skill_root("workspace", temp.path())], limits);
    let access = issue(&adap, "lua.skills.app", "freya.instance.1", &["workspace"]);

    expect_code(
        adap.read_resource(&access, "review", "../outside.md", None),
        SkillErrorCode::PathEscape,
        "parent traversal resource",
    );
    expect_code(
        adap.read_resource(&access, "review", "/etc/passwd", None),
        SkillErrorCode::PathEscape,
        "absolute resource",
    );
    expect_code(
        adap.read_resource(&access, "review", "C:outside.md", None),
        SkillErrorCode::PathEscape,
        "drive prefix resource",
    );
    expect_code(
        adap.read_resource(&access, "review", "notes/../../outside.md", None),
        SkillErrorCode::PathEscape,
        "nested traversal resource",
    );
    expect_code(
        adap.read_resource(&access, "review", "notes\\guide.md", None),
        SkillErrorCode::PathEscape,
        "backslash resource",
    );
    expect_code(
        adap.read_resource(&access, "review", "", None),
        SkillErrorCode::InvalidRequest,
        "empty resource path",
    );
    expect_code(
        adap.read_resource(&access, "review", "notes//guide.md", None),
        SkillErrorCode::InvalidRequest,
        "empty resource segment",
    );
    expect_code(
        adap.read_resource(&access, "review", "notes", None),
        SkillErrorCode::InvalidData,
        "directory as resource",
    );
    expect_code(
        adap.read_resource(&access, "review", "notes/missing.md", None),
        SkillErrorCode::NotFound,
        "missing resource",
    );
    expect_code(
        adap.read_resource(&access, "review", "large.bin", None),
        SkillErrorCode::LimitExceeded,
        "oversized resource",
    );
    assert!(
        expect_ok(adap.read_body(&access, "review", None), "body still reads").contains("Body.")
    );
}

#[cfg(unix)]
#[test]
fn symlinked_skill_entries_and_resources_are_rejected_without_escape_reads() {
    use std::os::unix::fs::symlink;

    let temp = TempRoot::new("symlinks");
    let _ = temp.mkdir("skills");
    let _ = temp.write("outside/secret.md", "top secret");
    let _ = temp.write(
        "skills/review/SKILL.md",
        &skill_md_with("review", "Check a diff", "", "# Review\n\nBody.\n"),
    );
    let _ = temp.write("skills/review/notes/guide.md", "safe");
    expect_ok(
        symlink(
            temp.path().join("outside/secret.md"),
            temp.path().join("skills/review/leak.md"),
        ),
        "plant resource symlink",
    );
    expect_ok(
        symlink(
            temp.path().join("outside"),
            temp.path().join("skills/review/escape-dir"),
        ),
        "plant directory symlink",
    );

    let adap = adapter_with(
        vec![skill_root("workspace", temp.path().join("skills"))],
        SkillLimits::default(),
    );
    let access = issue(&adap, "lua.skills.app", "freya.instance.1", &["workspace"]);
    let leak = expect_code(
        adap.read_resource(&access, "review", "leak.md", None),
        SkillErrorCode::PathEscape,
        "resource symlink escape",
    );
    assert!(!leak.message().contains("top secret"));
    expect_code(
        adap.read_resource(&access, "review", "escape-dir/secret.md", None),
        SkillErrorCode::PathEscape,
        "intermediate directory symlink escape",
    );

    expect_ok(
        symlink(
            temp.path().join("outside"),
            temp.path().join("skills/linked"),
        ),
        "plant skill directory symlink",
    );
    let error = expect_err(
        SkillAdapter::new(policy_with(
            vec![skill_root("workspace", temp.path().join("skills"))],
            SkillLimits::default(),
        )),
        "skill directory symlink",
    );
    assert_eq!(error.code(), SkillErrorCode::PathEscape);

    let temp = TempRoot::new("symlink-entry");
    let _ = temp.write("outside/real.md", "# secret\n");
    let _ = temp.mkdir("skills/review");
    expect_ok(
        symlink(
            temp.path().join("outside/real.md"),
            temp.path().join("skills/review/SKILL.md"),
        ),
        "plant SKILL.md symlink",
    );
    let error = expect_err(
        SkillAdapter::new(policy_with(
            vec![skill_root("workspace", temp.path().join("skills"))],
            SkillLimits::default(),
        )),
        "SKILL.md symlink",
    );
    assert_eq!(error.code(), SkillErrorCode::PathEscape);

    let temp = TempRoot::new("symlink-root");
    let _ = temp.mkdir("real-skills");
    expect_ok(
        symlink(
            temp.path().join("real-skills"),
            temp.path().join("linked-skills"),
        ),
        "plant root symlink",
    );
    let error = expect_err(
        SkillRoot::new("workspace", temp.path().join("linked-skills")),
        "symlinked root",
    );
    assert_eq!(error.code(), SkillErrorCode::PathEscape);
}

#[cfg(target_os = "linux")]
#[test]
fn non_utf8_root_entry_names_are_rejected_fail_closed() {
    use std::ffi::OsStr;
    use std::os::unix::ffi::OsStrExt;

    let temp = TempRoot::new("non-utf8-name");
    let _ = temp.write(
        "review/SKILL.md",
        &skill_md_with("review", "Check a diff", "", "Body.\n"),
    );
    let bad_name = temp.path().join(OsStr::from_bytes(b"bad\xff"));
    expect_ok(fs::write(&bad_name, "x"), "write non-UTF-8 entry");
    let error = expect_err(
        SkillAdapter::new(policy_with(
            vec![skill_root("workspace", temp.path())],
            SkillLimits::default(),
        )),
        "non-UTF-8 root entry name",
    );
    assert_eq!(error.code(), SkillErrorCode::InvalidData);
}

#[test]
fn root_construction_policy_and_issue_access_fail_closed() {
    let temp = TempRoot::new("root-validation");
    let _ = temp.write("file.txt", "not a directory");
    expect_code(
        SkillRoot::new("Bad Id", temp.path()),
        SkillErrorCode::InvalidRoot,
        "invalid root id",
    );
    expect_code(
        SkillRoot::new("workspace", "relative/path"),
        SkillErrorCode::InvalidRoot,
        "relative root path",
    );
    expect_code(
        SkillRoot::new("workspace", temp.path().join("missing")),
        SkillErrorCode::InvalidRoot,
        "missing root path",
    );
    expect_code(
        SkillRoot::new("workspace", temp.path().join("file.txt")),
        SkillErrorCode::InvalidRoot,
        "file root path",
    );
    expect_code(
        SkillRoot::new("workspace", temp.path().join("..").join("elsewhere")),
        SkillErrorCode::PathEscape,
        "traversal root path",
    );

    let root = skill_root("workspace", temp.path());
    let policy = policy_with(vec![root], SkillLimits::default());
    assert_eq!(policy.root_ids(), ["workspace"]);
    expect_code(
        policy.with_root(skill_root("workspace", temp.path())),
        SkillErrorCode::InvalidConfig,
        "duplicate root id in policy",
    );

    let empty_policy = expect_ok(SkillPolicy::new(SkillLimits::default()), "empty policy");
    expect_code(
        SkillAdapter::new(empty_policy),
        SkillErrorCode::InvalidConfig,
        "empty root policy",
    );

    expect_code(
        SkillLimits::new(0, 10, 10, 10, 10, 1, 1),
        SkillErrorCode::InvalidConfig,
        "zero skill limit",
    );
    expect_code(
        SkillLimits::new(4, 10, 20, 10, 10, 1, 1),
        SkillErrorCode::InvalidConfig,
        "frontmatter limit over file limit",
    );

    let adap = adapter_with(
        vec![skill_root("workspace", temp.path())],
        SkillLimits::default(),
    );
    expect_code(
        adap.issue_access("lua.skills.app", "freya.instance.1", &[]),
        SkillErrorCode::InvalidRequest,
        "empty approved roots",
    );
    expect_code(
        adap.issue_access("lua.skills.app", "freya.instance.1", &["missing"]),
        SkillErrorCode::RootDenied,
        "unknown approved root",
    );
    expect_code(
        adap.issue_access(
            "lua.skills.app",
            "freya.instance.1",
            &["workspace", "workspace"],
        ),
        SkillErrorCode::InvalidRequest,
        "duplicate approved root",
    );
    expect_code(
        adap.issue_access("Bad App", "freya.instance.1", &["workspace"]),
        SkillErrorCode::InvalidIdentity,
        "invalid app identity",
    );
}

#[test]
fn authority_revocation_and_instance_stop_are_terminal_and_isolated() {
    let temp = TempRoot::new("authority");
    write_skill(&temp, "", "review", "Check a diff");
    let _ = temp.write("review/notes/guide.md", "guide");
    let root = skill_root("workspace", temp.path());
    let adap = adapter_with(vec![root.clone()], SkillLimits::default());
    let other = adapter_with(vec![root], SkillLimits::default());

    let access = issue(&adap, "lua.skills.app", "freya.instance.1", &["workspace"]);
    let foreign = issue(&adap, "lua.skills.app", "freya.instance.2", &["workspace"]);
    expect_code(
        other.search(&access, SkillQuery::all(), None),
        SkillErrorCode::AccessDenied,
        "foreign adapter search",
    );
    expect_code(
        other.read_body(&access, "review", None),
        SkillErrorCode::AccessDenied,
        "foreign adapter body read",
    );
    assert!(
        !other.revoke_access(&access),
        "foreign revocation returns false"
    );

    let clone = access.clone();
    assert!(adap.revoke_access(&access), "revoke active access");
    assert!(
        !adap.revoke_access(&access),
        "second revoke is idempotent false"
    );
    expect_code(
        adap.search(&clone, SkillQuery::all(), None),
        SkillErrorCode::Revoked,
        "revoked clone search",
    );
    expect_code(
        adap.read_body(&clone, "review", None),
        SkillErrorCode::Revoked,
        "revoked clone body",
    );
    expect_code(
        adap.read_resource(&clone, "review", "notes/guide.md", None),
        SkillErrorCode::Revoked,
        "revoked clone resource",
    );
    let still_valid = expect_ok(
        adap.search(&foreign, SkillQuery::all(), None),
        "other instance stays valid",
    );
    assert_eq!(still_valid.len(), 1);

    let second_same_instance = issue(&adap, "lua.skills.app", "freya.instance.3", &["workspace"]);
    let second_same_instance_clone = second_same_instance.clone();
    assert_eq!(
        expect_ok(
            adap.stop_instance("lua.skills.app", "freya.instance.3"),
            "stop instance",
        ),
        1
    );
    assert_eq!(
        expect_ok(
            adap.stop_instance("lua.skills.app", "freya.instance.3"),
            "repeat stop instance",
        ),
        0
    );
    expect_code(
        adap.search(&second_same_instance_clone, SkillQuery::all(), None),
        SkillErrorCode::Revoked,
        "stopped access revoked",
    );
    expect_code(
        adap.issue_access("lua.skills.app", "freya.instance.3", &["workspace"]),
        SkillErrorCode::Revoked,
        "stopped instance cannot receive new access",
    );
    expect_ok(
        adap.search(&foreign, SkillQuery::all(), None),
        "unrelated instance still authorized",
    );
    expect_code(
        adap.stop_instance("Bad App", "freya.instance.1"),
        SkillErrorCode::InvalidIdentity,
        "invalid stop identity",
    );
}

#[test]
fn cancellation_is_observed_before_search_and_reads() {
    let temp = TempRoot::new("cancellation");
    write_skill(&temp, "", "review", "Check a diff");
    let _ = temp.write("review/notes/guide.md", "guide");
    let adap = adapter_with(
        vec![skill_root("workspace", temp.path())],
        SkillLimits::default(),
    );
    let access = issue(&adap, "lua.skills.app", "freya.instance.1", &["workspace"]);

    let cancellation = Cancellation::new();
    cancellation.cancel();
    expect_code(
        adap.search(&access, SkillQuery::all(), Some(&cancellation)),
        SkillErrorCode::Cancelled,
        "cancelled search",
    );
    expect_code(
        adap.read_body(&access, "review", Some(&cancellation)),
        SkillErrorCode::Cancelled,
        "cancelled body read",
    );
    expect_code(
        adap.read_resource(&access, "review", "notes/guide.md", Some(&cancellation)),
        SkillErrorCode::Cancelled,
        "cancelled resource read",
    );
    let live = Cancellation::new();
    assert_eq!(
        expect_ok(
            adap.search(&access, SkillQuery::all(), Some(&live)),
            "uncancelled search",
        )
        .len(),
        1
    );
}

#[test]
fn concurrent_search_reads_and_revocation_are_safe() {
    let temp = TempRoot::new("concurrent");
    write_skill(&temp, "", "review", "Check a diff");
    write_skill(&temp, "", "release", "Cut a version");
    let _ = temp.write("review/notes/guide.md", "guide");
    let adap = Arc::new(adapter_with(
        vec![skill_root("workspace", temp.path())],
        SkillLimits::default(),
    ));
    let access = issue(&adap, "lua.skills.app", "freya.instance.1", &["workspace"]);

    let barrier = Arc::new(Barrier::new(5));
    let mut handles = Vec::new();
    for _ in 0..4 {
        let adap = Arc::clone(&adap);
        let access = access.clone();
        let barrier = Arc::clone(&barrier);
        handles.push(thread::spawn(move || {
            barrier.wait();
            for _ in 0..32 {
                let entries = expect_ok(
                    adap.search(&access, SkillQuery::new("review"), None),
                    "worker search",
                );
                assert!(!entries.is_empty());
                let body = expect_ok(adap.read_body(&access, "review", None), "worker body");
                assert!(body.contains("Body for review."));
            }
            32usize
        }));
    }
    barrier.wait();
    for handle in handles {
        assert_eq!(join(handle), 32);
    }

    let access_for_revoke = access.clone();
    let adap_for_revoke = Arc::clone(&adap);
    let observed = Arc::new(Barrier::new(2));
    let observed_for_worker = Arc::clone(&observed);
    let worker = {
        let adap = Arc::clone(&adap);
        let access = access.clone();
        thread::spawn(move || {
            observed_for_worker.wait();
            for iteration in 0..200_000u64 {
                if iteration % 64 == 0 {
                    thread::yield_now();
                }
                match adap.search(&access, SkillQuery::all(), None) {
                    Ok(_) => {}
                    Err(error) => return error.code(),
                }
            }
            panic!("worker never observed revocation");
        })
    };
    observed.wait();
    assert!(adap_for_revoke.revoke_access(&access_for_revoke));
    assert_eq!(join(worker), SkillErrorCode::Revoked);
    expect_code(
        adap.search(&access, SkillQuery::all(), None),
        SkillErrorCode::Revoked,
        "post-revocation search",
    );
}
