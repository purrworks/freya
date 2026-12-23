//! Confined skill path inspection, bounded reads and resource path grammar.

use std::fs::{self, File};
use std::io::{ErrorKind, Read};
use std::path::Path;

use purr_kit::skill::SkillName;

use super::error::{SkillError, SkillErrorCode};

const MAX_RESOURCE_PATH_BYTES: usize = 1024;
const MAX_RESOURCE_SEGMENTS: usize = 16;
const MAX_RESOURCE_SEGMENT_BYTES: usize = 64;

/// The inspected state of one skill path component without following symbolic
/// links.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub(crate) enum PathState {
    Missing,
    Dir,
    File,
    Other,
}

/// Validates one skill directory name against the published Agent Skills name
/// rules.
pub(crate) fn validate_directory_name(name: &str) -> Result<(), SkillError> {
    SkillName::new(name)
        .map(|_| ())
        .map_err(|error| SkillError::new(SkillErrorCode::InvalidName, error.to_string()))
}

/// Validates one skill name argument used for lookup or body reads.
pub(crate) fn validate_skill_name(name: &str) -> Result<(), SkillError> {
    SkillName::new(name)
        .map(|_| ())
        .map_err(|error| SkillError::new(SkillErrorCode::InvalidName, error.to_string()))
}

/// Validates a relative resource path confined inside one skill directory.
///
/// The grammar is a closed relative POSIX-style path of 1 to 16 segments, each
/// 1 to 64 ASCII bytes using letters, digits, `_`, `-` and non-edge `.`, and
/// must not name a Windows reserved device. Absolute paths, drive prefixes,
/// backslashes and `.` or `..` segments are path escapes.
pub(crate) fn validate_resource_path(relative: &str) -> Result<Vec<&str>, SkillError> {
    if relative.is_empty() {
        return Err(invalid_request("a skill resource path must not be empty"));
    }
    if relative.len() > MAX_RESOURCE_PATH_BYTES {
        return Err(invalid_request(format!(
            "a skill resource path must be at most {MAX_RESOURCE_PATH_BYTES} UTF-8 bytes"
        )));
    }
    if relative.chars().any(char::is_control) {
        return Err(invalid_request(
            "a skill resource path must not contain control characters",
        ));
    }
    if relative.starts_with('/') || relative.starts_with('\\') {
        return Err(path_escape(
            "a skill resource path must be relative to its skill directory",
        ));
    }
    let bytes = relative.as_bytes();
    if bytes.len() >= 2 && bytes[0].is_ascii_alphabetic() && bytes[1] == b':' {
        return Err(path_escape(
            "a skill resource path must not carry a drive prefix",
        ));
    }
    if relative.contains('\\') {
        return Err(path_escape(
            "a skill resource path must use `/` separators only",
        ));
    }
    if relative.ends_with('/') {
        return Err(invalid_request(
            "a skill resource path must not end with a separator",
        ));
    }
    let segments: Vec<&str> = relative.split('/').collect();
    if segments.len() > MAX_RESOURCE_SEGMENTS {
        return Err(invalid_request(format!(
            "a skill resource path must have at most {MAX_RESOURCE_SEGMENTS} segments"
        )));
    }
    for segment in &segments {
        validate_resource_segment(segment)?;
    }
    Ok(segments)
}

fn validate_resource_segment(segment: &str) -> Result<(), SkillError> {
    if segment.is_empty() {
        return Err(invalid_request(
            "a skill resource path must not contain empty segments",
        ));
    }
    if segment == "." || segment == ".." {
        return Err(path_escape(
            "a skill resource path must not contain `.` or `..` segments",
        ));
    }
    if segment.len() > MAX_RESOURCE_SEGMENT_BYTES {
        return Err(invalid_request(format!(
            "one skill resource segment must be at most {MAX_RESOURCE_SEGMENT_BYTES} UTF-8 bytes"
        )));
    }
    let bytes = segment.as_bytes();
    let first = bytes[0];
    let last = bytes[bytes.len() - 1];
    let valid_edge = first.is_ascii_alphanumeric() && last.is_ascii_alphanumeric();
    let valid_body = bytes
        .iter()
        .all(|&byte| byte.is_ascii_alphanumeric() || matches!(byte, b'_' | b'-' | b'.'));
    if !(valid_edge && valid_body) {
        return Err(invalid_request(
            "a skill resource segment must contain ASCII letters, digits, `_`, `-` or `.` and start and end with a letter or digit",
        ));
    }
    if is_windows_reserved(segment) {
        return Err(invalid_request(
            "a skill resource segment must not name a reserved device",
        ));
    }
    Ok(())
}

fn is_windows_reserved(segment: &str) -> bool {
    let base = segment
        .split('.')
        .next()
        .map_or_else(String::new, |part| part.to_ascii_uppercase());
    if matches!(base.as_str(), "CON" | "PRN" | "AUX" | "NUL") {
        return true;
    }
    let bytes = base.as_bytes();
    bytes.len() == 4
        && (bytes.starts_with(b"COM") || bytes.starts_with(b"LPT"))
        && (b'1'..=b'9').contains(&bytes[3])
}

/// Inspects one path component without following symbolic links.
pub(crate) fn inspect_path(path: &Path) -> Result<PathState, SkillError> {
    match fs::symlink_metadata(path) {
        Ok(metadata) if metadata.file_type().is_symlink() => Err(path_escape(
            "a skill path component is a symbolic link and escapes its confined root",
        )),
        Ok(metadata) if metadata.is_dir() => Ok(PathState::Dir),
        Ok(metadata) if metadata.is_file() => Ok(PathState::File),
        Ok(_) => Ok(PathState::Other),
        Err(error) if error.kind() == ErrorKind::NotFound => Ok(PathState::Missing),
        Err(_) => Err(unavailable("cannot inspect a skill path component")),
    }
}

/// Reads one regular file confined under `base` with a byte bound.
///
/// Every path component from `base` to the file is inspected without following
/// symbolic links before the file is opened. A symbolic link component fails
/// with [`SkillErrorCode::PathEscape`], a missing component with
/// [`SkillErrorCode::NotFound`], a directory or unsupported entry with
/// [`SkillErrorCode::InvalidData`], an oversized file with
/// [`SkillErrorCode::LimitExceeded`] and an I/O failure with
/// [`SkillErrorCode::Unavailable`].
pub(crate) fn read_confined_file(
    base: &Path,
    segments: &[&str],
    max_bytes: usize,
) -> Result<Vec<u8>, SkillError> {
    if segments.is_empty() {
        return Err(invalid_request(
            "a confined skill file read needs at least one path segment",
        ));
    }
    match inspect_path(base)? {
        PathState::Dir => {}
        PathState::Missing => {
            return Err(SkillError::new(
                SkillErrorCode::NotFound,
                "the configured skill root no longer exists",
            ));
        }
        PathState::File | PathState::Other => {
            return Err(unavailable(
                "the configured skill root is no longer a confined directory",
            ));
        }
    }
    let Some((last, parents)) = segments.split_last() else {
        return Err(invalid_request(
            "a confined skill file read needs at least one path segment",
        ));
    };
    let mut current = base.to_path_buf();
    for segment in parents {
        current = current.join(segment);
        match inspect_path(&current)? {
            PathState::Dir => {}
            PathState::Missing => {
                return Err(SkillError::new(
                    SkillErrorCode::NotFound,
                    "a confined skill path component does not exist",
                ));
            }
            PathState::File | PathState::Other => {
                return Err(invalid_data(
                    "a skill path component expected a directory but found another entry",
                ));
            }
        }
    }
    let target = current.join(last);
    match inspect_path(&target)? {
        PathState::File => {}
        PathState::Missing => {
            return Err(SkillError::new(
                SkillErrorCode::NotFound,
                "the requested confined skill file does not exist",
            ));
        }
        PathState::Dir | PathState::Other => {
            return Err(invalid_data(
                "the requested skill path is not a regular file",
            ));
        }
    }
    let file = File::open(&target).map_err(|_| unavailable("cannot open a confined skill file"))?;
    let metadata = file
        .metadata()
        .map_err(|_| unavailable("cannot inspect a confined skill file"))?;
    if !metadata.is_file() {
        return Err(invalid_data(
            "the requested skill path is not a regular file",
        ));
    }
    let max_u64 = u64::try_from(max_bytes).unwrap_or(u64::MAX);
    if metadata.len() > max_u64 {
        return Err(limit_exceeded(format!(
            "the confined skill file exceeds the {max_bytes} byte limit"
        )));
    }
    let mut bytes = Vec::new();
    let mut bounded = file.take(max_u64.saturating_add(1));
    bounded
        .read_to_end(&mut bytes)
        .map_err(|_| unavailable("cannot read a confined skill file"))?;
    if bytes.len() > max_bytes {
        return Err(limit_exceeded(format!(
            "the confined skill file exceeds the {max_bytes} byte limit"
        )));
    }
    Ok(bytes)
}

fn invalid_request(message: impl Into<String>) -> SkillError {
    SkillError::new(SkillErrorCode::InvalidRequest, message)
}

fn invalid_data(message: impl Into<String>) -> SkillError {
    SkillError::new(SkillErrorCode::InvalidData, message)
}

fn path_escape(message: impl Into<String>) -> SkillError {
    SkillError::new(SkillErrorCode::PathEscape, message)
}

fn limit_exceeded(message: impl Into<String>) -> SkillError {
    SkillError::new(SkillErrorCode::LimitExceeded, message)
}

fn unavailable(message: impl Into<String>) -> SkillError {
    SkillError::new(SkillErrorCode::Unavailable, message)
}
