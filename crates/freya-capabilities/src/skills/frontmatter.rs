//! Closed, bounded frontmatter parsing for Agent Skills `SKILL.md` files.
//!
//! The parser accepts only the documented Agent Skills fields (`name`,
//! `description`, optional `license`, `compatibility` and a single-level
//! scalar `metadata` map), bounded plain, quoted and simple folded/literal
//! block scalars, and a non-empty UTF-8 body. It deliberately uses no YAML
//! parser dependency: unknown fields, nested collections, flow values,
//! unsupported escapes, duplicate keys, control characters and oversized
//! blocks fail closed with stable `SKILL_*` codes.

use std::collections::BTreeMap;

use purr_kit::skill::SkillName;

use super::entry::SkillEntry;
use super::error::{SkillError, SkillErrorCode};
use super::limits::SkillLimits;

const MAX_DESCRIPTION_CHARS: usize = 1024;
const MAX_METADATA_ENTRIES: usize = 32;
const MAX_LICENSE_CHARS: usize = 256;
const MAX_COMPATIBILITY_CHARS: usize = 512;
const MAX_METADATA_KEY_BYTES: usize = 64;
const MAX_METADATA_VALUE_BYTES: usize = 256;

/// One parsed `SKILL.md` file: its validated entry and non-empty body.
pub(crate) struct ParsedSkill {
    pub(crate) entry: SkillEntry,
    pub(crate) body: String,
}

/// Parses one bounded `SKILL.md` source fail-closed.
pub(crate) fn parse_skill_file(
    source: &str,
    limits: &SkillLimits,
) -> Result<ParsedSkill, SkillError> {
    if source.len() > limits.max_skill_file_bytes() {
        return Err(limit_error(format!(
            "the skill file exceeds the {} byte limit",
            limits.max_skill_file_bytes()
        )));
    }
    let content = source.strip_prefix('\u{feff}').unwrap_or(source);
    let lines = split_lines(content);
    let Some((first, _)) = lines.first() else {
        return Err(frontmatter_error(
            "a skill file must begin with a `---` frontmatter fence",
        ));
    };
    if *first != "---" {
        return Err(frontmatter_error(
            "a skill file must begin with a `---` frontmatter fence",
        ));
    }
    let closing = lines
        .iter()
        .enumerate()
        .skip(1)
        .find(|(_, (text, _))| *text == "---")
        .map(|(index, _)| index)
        .ok_or_else(|| frontmatter_error("the skill frontmatter is not closed by `---`"))?;
    let frontmatter_end = if closing > 1 {
        lines[closing - 1].1
    } else {
        lines[0].1
    };
    let frontmatter_bytes = frontmatter_end.saturating_sub(lines[0].1);
    if frontmatter_bytes > limits.max_frontmatter_bytes() {
        return Err(limit_error(format!(
            "the skill frontmatter exceeds the {} byte limit",
            limits.max_frontmatter_bytes()
        )));
    }
    let frontmatter_lines: Vec<&str> = lines[1..closing].iter().map(|(text, _)| *text).collect();
    let fields = parse_frontmatter(&frontmatter_lines)?;
    let body_start = lines[closing].1;
    let body = content[body_start..]
        .trim_start_matches(['\r', '\n'])
        .to_owned();
    if body.trim().is_empty() {
        return Err(SkillError::new(
            SkillErrorCode::InvalidData,
            "a skill file needs a non-empty markdown body after its frontmatter",
        ));
    }
    if body.len() > limits.max_body_bytes() {
        return Err(limit_error(format!(
            "the skill body exceeds the {} byte limit",
            limits.max_body_bytes()
        )));
    }
    if body
        .chars()
        .any(|character| character.is_control() && !matches!(character, '\t' | '\n' | '\r'))
    {
        return Err(SkillError::new(
            SkillErrorCode::InvalidData,
            "the skill body must not contain disallowed control characters",
        ));
    }
    Ok(ParsedSkill {
        entry: SkillEntry::new(
            fields.name,
            fields.description,
            fields.license,
            fields.compatibility,
            fields.metadata,
        ),
        body,
    })
}

struct Fields {
    name: String,
    description: String,
    license: Option<String>,
    compatibility: Option<String>,
    metadata: BTreeMap<String, String>,
}

fn parse_frontmatter(lines: &[&str]) -> Result<Fields, SkillError> {
    let mut name: Option<String> = None;
    let mut description: Option<String> = None;
    let mut license: Option<String> = None;
    let mut compatibility: Option<String> = None;
    let mut metadata: Option<BTreeMap<String, String>> = None;
    let mut in_metadata = false;
    let mut index = 0usize;
    while index < lines.len() {
        let line = lines[index];
        if line.trim().is_empty() {
            in_metadata = false;
            index += 1;
            continue;
        }
        let indented = line.starts_with([' ', '\t']);
        if indented {
            if !in_metadata {
                return Err(frontmatter_error(
                    "an indented line is only allowed inside the `metadata` block",
                ));
            }
            let Some((raw_key, raw_value)) = line.trim_start().split_once(':') else {
                return Err(metadata_error(
                    "a metadata entry must be a `key: value` scalar line",
                ));
            };
            let key = raw_key.trim_end();
            validate_metadata_key(key)?;
            let map = metadata.get_or_insert_with(BTreeMap::new);
            if map.contains_key(key) {
                return Err(metadata_error(format!(
                    "metadata key `{key}` is duplicated"
                )));
            }
            let value = parse_inline_scalar(raw_value).map_err(metadata_error)?;
            validate_metadata_value(&value)?;
            if map.len() >= MAX_METADATA_ENTRIES {
                return Err(limit_error(format!(
                    "a skill may contain at most {MAX_METADATA_ENTRIES} metadata entries"
                )));
            }
            let _previous = map.insert(key.to_owned(), value);
            index += 1;
            continue;
        }
        in_metadata = false;
        let Some((key, raw_value)) = line.split_once(':') else {
            return Err(frontmatter_error(
                "a frontmatter line must be a closed `key: value` field",
            ));
        };
        match key {
            "name" => {
                if name.is_some() {
                    return Err(frontmatter_error("the `name` field is duplicated"));
                }
                let (value, next) =
                    parse_field_value(raw_value, lines, index, SkillErrorCode::InvalidName)?;
                index = next;
                name = Some(validate_skill_name(&value)?);
            }
            "description" => {
                if description.is_some() {
                    return Err(frontmatter_error("the `description` field is duplicated"));
                }
                let (value, next) =
                    parse_field_value(raw_value, lines, index, SkillErrorCode::InvalidDescription)?;
                index = next;
                description = Some(validate_description(&value)?);
            }
            "license" => {
                if license.is_some() {
                    return Err(frontmatter_error("the `license` field is duplicated"));
                }
                let (value, next) =
                    parse_field_value(raw_value, lines, index, SkillErrorCode::InvalidFrontmatter)?;
                index = next;
                license = Some(validate_optional_field(
                    &value,
                    "license",
                    MAX_LICENSE_CHARS,
                )?);
            }
            "compatibility" => {
                if compatibility.is_some() {
                    return Err(frontmatter_error("the `compatibility` field is duplicated"));
                }
                let (value, next) =
                    parse_field_value(raw_value, lines, index, SkillErrorCode::InvalidFrontmatter)?;
                index = next;
                compatibility = Some(validate_optional_field(
                    &value,
                    "compatibility",
                    MAX_COMPATIBILITY_CHARS,
                )?);
            }
            "metadata" => {
                if metadata.is_some() {
                    return Err(frontmatter_error("the `metadata` field is duplicated"));
                }
                if !raw_value.trim().is_empty() {
                    return Err(metadata_error(
                        "the `metadata` field must use indented scalar entries",
                    ));
                }
                metadata = Some(BTreeMap::new());
                in_metadata = true;
                index += 1;
            }
            _ => {
                return Err(frontmatter_error(
                    "the skill frontmatter contains an unknown field",
                ));
            }
        }
    }
    let Some(name) = name else {
        return Err(frontmatter_error(
            "the skill frontmatter is missing the required `name` field",
        ));
    };
    let Some(description) = description else {
        return Err(frontmatter_error(
            "the skill frontmatter is missing the required `description` field",
        ));
    };
    Ok(Fields {
        name,
        description,
        license,
        compatibility,
        metadata: metadata.unwrap_or_default(),
    })
}

fn parse_field_value(
    raw_value: &str,
    lines: &[&str],
    index: usize,
    empty_code: SkillErrorCode,
) -> Result<(String, usize), SkillError> {
    let trimmed = raw_value.trim();
    if trimmed == "|" || trimmed == "|-" || trimmed == ">" || trimmed == ">-" {
        let folded = trimmed.starts_with('>');
        return collect_block_scalar(lines, index, folded);
    }
    if trimmed.is_empty() {
        return Err(SkillError::new(
            empty_code,
            "a skill frontmatter field must not be empty",
        ));
    }
    let scalar = parse_inline_scalar(raw_value).map_err(frontmatter_error)?;
    Ok((scalar, index + 1))
}

fn parse_inline_scalar(raw: &str) -> Result<String, String> {
    let trimmed = raw.trim();
    if trimmed.is_empty() {
        return Err("a frontmatter value must not be empty".to_owned());
    }
    if trimmed.starts_with(['|', '>']) {
        return Err("a block scalar is not allowed here".to_owned());
    }
    if trimmed.starts_with(['[', '{', '&', '*', '!', '%', '@', '`']) {
        return Err("flow and indicator YAML values are not supported".to_owned());
    }
    if let Some(rest) = trimmed.strip_prefix('"') {
        return parse_double_quoted(rest);
    }
    if let Some(rest) = trimmed.strip_prefix('\'') {
        return parse_single_quoted(rest);
    }
    if trimmed.chars().any(char::is_control) {
        return Err("a frontmatter value must not contain control characters".to_owned());
    }
    Ok(trimmed.to_owned())
}

fn parse_double_quoted(body: &str) -> Result<String, String> {
    let mut output = String::new();
    let mut characters = body.chars();
    while let Some(character) = characters.next() {
        match character {
            '"' => {
                if characters.next().is_some() {
                    return Err("unexpected characters after a closing quote".to_owned());
                }
                return Ok(output);
            }
            '\\' => {
                let Some(escaped) = characters.next() else {
                    return Err("an escape at the end of a quoted value is unterminated".to_owned());
                };
                match escaped {
                    '\\' => output.push('\\'),
                    '"' => output.push('"'),
                    'n' => output.push('\n'),
                    't' => output.push('\t'),
                    'r' => output.push('\r'),
                    other => {
                        return Err(format!("unsupported quoted escape `\\{other}`"));
                    }
                }
            }
            other => {
                if other.is_control() && !matches!(other, '\t') {
                    return Err(
                        "a quoted frontmatter value must not contain control characters".to_owned(),
                    );
                }
                output.push(other);
            }
        }
    }
    Err("a quoted frontmatter value is not terminated".to_owned())
}

fn parse_single_quoted(body: &str) -> Result<String, String> {
    let mut output = String::new();
    let mut characters = body.chars().peekable();
    while let Some(character) = characters.next() {
        if character == '\'' {
            if characters.peek() == Some(&'\'') {
                let _second = characters.next();
                output.push('\'');
                continue;
            }
            if characters.next().is_some() {
                return Err("unexpected characters after a closing quote".to_owned());
            }
            return Ok(output);
        }
        if character.is_control() && !matches!(character, '\t') {
            return Err(
                "a quoted frontmatter value must not contain control characters".to_owned(),
            );
        }
        output.push(character);
    }
    Err("a quoted frontmatter value is not terminated".to_owned())
}

fn collect_block_scalar(
    lines: &[&str],
    start: usize,
    folded: bool,
) -> Result<(String, usize), SkillError> {
    let mut raw_lines: Vec<&str> = Vec::new();
    let mut index = start + 1;
    while index < lines.len() {
        let line = lines[index];
        if line.trim().is_empty() {
            raw_lines.push("");
            index += 1;
            continue;
        }
        if !line.starts_with([' ', '\t']) {
            break;
        }
        raw_lines.push(line);
        index += 1;
    }
    while raw_lines.last() == Some(&"") {
        let _popped = raw_lines.pop();
    }
    let base = raw_lines
        .iter()
        .find(|line| !line.trim().is_empty())
        .map(|line| {
            let length = line
                .char_indices()
                .find(|(_, character)| !character.is_whitespace())
                .map_or(line.len(), |(offset, _)| offset);
            &line[..length]
        })
        .unwrap_or("");
    let mut content: Vec<&str> = Vec::new();
    for line in raw_lines {
        if line.is_empty() {
            content.push("");
            continue;
        }
        let Some(stripped) = line.strip_prefix(base) else {
            return Err(frontmatter_error(
                "a block scalar line has inconsistent indentation",
            ));
        };
        content.push(stripped);
    }
    let value = if folded {
        content
            .iter()
            .map(|line| line.trim())
            .filter(|line| !line.is_empty())
            .collect::<Vec<_>>()
            .join(" ")
    } else {
        content.join("\n")
    };
    if value
        .chars()
        .any(|character| character.is_control() && !matches!(character, '\n' | '\t'))
    {
        return Err(frontmatter_error(
            "a block scalar must not contain disallowed control characters",
        ));
    }
    Ok((value, index))
}

fn validate_skill_name(value: &str) -> Result<String, SkillError> {
    let name = SkillName::new(value)
        .map_err(|error| SkillError::new(SkillErrorCode::InvalidName, error.to_string()))?;
    Ok(name.as_str().to_owned())
}

fn validate_description(value: &str) -> Result<String, SkillError> {
    if value.trim().is_empty() {
        return Err(SkillError::new(
            SkillErrorCode::InvalidDescription,
            "a skill needs a non-empty description",
        ));
    }
    if value.chars().count() > MAX_DESCRIPTION_CHARS {
        return Err(SkillError::new(
            SkillErrorCode::InvalidDescription,
            format!("a skill description is at most {MAX_DESCRIPTION_CHARS} characters"),
        ));
    }
    if value
        .chars()
        .any(|character| character.is_control() && !matches!(character, '\n' | '\t'))
    {
        return Err(SkillError::new(
            SkillErrorCode::InvalidDescription,
            "a skill description must not contain disallowed control characters",
        ));
    }
    Ok(value.to_owned())
}

fn validate_optional_field(
    value: &str,
    field: &str,
    max_chars: usize,
) -> Result<String, SkillError> {
    if value.trim().is_empty() {
        return Err(frontmatter_error(format!(
            "the optional `{field}` field must not be empty"
        )));
    }
    if value.chars().count() > max_chars {
        return Err(frontmatter_error(format!(
            "the `{field}` field is at most {max_chars} characters"
        )));
    }
    if value
        .chars()
        .any(|character| character.is_control() && !matches!(character, '\n' | '\t'))
    {
        return Err(frontmatter_error(format!(
            "the `{field}` field must not contain disallowed control characters"
        )));
    }
    Ok(value.to_owned())
}

fn validate_metadata_key(key: &str) -> Result<(), SkillError> {
    if key.is_empty() || key.len() > MAX_METADATA_KEY_BYTES {
        return Err(metadata_error(format!(
            "a metadata key must be 1 to {MAX_METADATA_KEY_BYTES} UTF-8 bytes"
        )));
    }
    let bytes = key.as_bytes();
    let valid_first = bytes[0].is_ascii_alphanumeric();
    let valid_body = bytes
        .iter()
        .all(|&byte| byte.is_ascii_alphanumeric() || matches!(byte, b'_' | b'-' | b'.'));
    if !(valid_first && valid_body) {
        return Err(metadata_error(
            "a metadata key must contain only ASCII letters, digits, `_`, `-` or `.` and start with a letter or digit",
        ));
    }
    Ok(())
}

fn validate_metadata_value(value: &str) -> Result<(), SkillError> {
    if value.is_empty() || value.len() > MAX_METADATA_VALUE_BYTES {
        return Err(metadata_error(format!(
            "a metadata value must be 1 to {MAX_METADATA_VALUE_BYTES} UTF-8 bytes"
        )));
    }
    if value.chars().any(char::is_control) {
        return Err(metadata_error(
            "a metadata value must be a scalar without control characters",
        ));
    }
    Ok(())
}

fn split_lines(content: &str) -> Vec<(&str, usize)> {
    let mut lines = Vec::new();
    let mut offset = 0usize;
    for piece in content.split_inclusive('\n') {
        let without_newline = piece.strip_suffix('\n').unwrap_or(piece);
        let text = without_newline
            .strip_suffix('\r')
            .unwrap_or(without_newline);
        offset += piece.len();
        lines.push((text, offset));
    }
    lines
}

fn frontmatter_error(message: impl Into<String>) -> SkillError {
    SkillError::new(SkillErrorCode::InvalidFrontmatter, message)
}

fn metadata_error(message: impl Into<String>) -> SkillError {
    SkillError::new(SkillErrorCode::InvalidMetadata, message)
}

fn limit_error(message: impl Into<String>) -> SkillError {
    SkillError::new(SkillErrorCode::LimitExceeded, message)
}
