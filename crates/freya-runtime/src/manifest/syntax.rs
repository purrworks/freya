//! Closed manifest text syntax and source-position diagnostics.
//!
//! This module parses only the documented `app.toml` subset: root key-value
//! pairs before single-level table headers, basic double-quoted strings,
//! decimal integers, booleans, arrays and single-line inline tables. Array and
//! inline-table value nesting is bounded to a closed depth limit with a source
//! position diagnostic, so malformed input cannot overflow the parser stack.
//! It builds a generic [`Document`] without interpreting manifest fields; the
//! parser in [`super::parse`] applies the closed `manifest/v1` schema and
//! reports field-level diagnostics.

use std::collections::BTreeSet;
use std::fmt;

use crate::error::{RuntimeError, RuntimeErrorCode};

/// Maximum nesting depth of arrays and inline tables in one manifest value.
///
/// The root value has depth zero; each enclosing array or inline table adds one
/// level. Bounding the depth keeps parser recursion small even for a manifest
/// within the 64 KiB text limit.
pub(crate) const MAX_VALUE_NESTING: usize = 16;

/// One-based line and column of a manifest token.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub(crate) struct SourcePosition {
    pub(crate) line: usize,
    pub(crate) column: usize,
}

/// Builds a structured manifest error carrying a one-based source position.
pub(crate) fn error_at(
    code: RuntimeErrorCode,
    position: SourcePosition,
    message: impl fmt::Display,
) -> RuntimeError {
    RuntimeError::new(
        code,
        format!(
            "manifest line {}, column {}: {message}",
            position.line, position.column
        ),
    )
}

fn invalid(position: SourcePosition, message: impl fmt::Display) -> RuntimeError {
    error_at(RuntimeErrorCode::ManifestInvalid, position, message)
}

/// Parsed closed-subset manifest text with tables and fields in source order.
#[derive(Debug)]
pub(crate) struct Document {
    pub(crate) tables: Vec<TableHeader>,
    pub(crate) fields: Vec<Field>,
}

/// One single-level table header in the manifest text.
#[derive(Debug)]
pub(crate) struct TableHeader {
    pub(crate) name: String,
    pub(crate) position: SourcePosition,
}

/// The table a key-value field belongs to.
#[derive(Clone, Debug)]
pub(crate) struct Section {
    pub(crate) name: String,
}

/// One key-value field with its key and value source positions.
#[derive(Debug)]
pub(crate) struct Field {
    pub(crate) section: Option<Section>,
    pub(crate) key: String,
    pub(crate) key_position: SourcePosition,
    pub(crate) value: SpannedValue,
}

/// One syntax-only value and the position where it starts.
#[derive(Debug)]
pub(crate) struct SpannedValue {
    pub(crate) kind: ValueKind,
    pub(crate) position: SourcePosition,
}

/// Closed-subset text value shapes.
#[derive(Debug)]
pub(crate) enum ValueKind {
    String(String),
    Integer(i64),
    Bool(bool),
    Array(Vec<SpannedValue>),
    InlineTable(Vec<Field>),
}

struct Scanner {
    chars: Vec<char>,
    index: usize,
    line: usize,
    column: usize,
}

impl Scanner {
    fn new(source: &str) -> Self {
        Self {
            chars: source.chars().collect(),
            index: 0,
            line: 1,
            column: 1,
        }
    }

    fn position(&self) -> SourcePosition {
        SourcePosition {
            line: self.line,
            column: self.column,
        }
    }

    fn peek(&self) -> Option<char> {
        self.chars.get(self.index).copied()
    }

    fn peek_next(&self) -> Option<char> {
        self.chars.get(self.index + 1).copied()
    }

    fn bump(&mut self) {
        let Some(current) = self.peek() else {
            return;
        };
        self.index += 1;
        if current == '\r' {
            if self.peek() == Some('\n') {
                self.index += 1;
            }
            self.line += 1;
            self.column = 1;
        } else if current == '\n' {
            self.line += 1;
            self.column = 1;
        } else {
            self.column += 1;
        }
    }
}

/// Parses the closed manifest text subset into a positioned document.
pub(crate) fn parse_document(source: &str) -> Result<Document, RuntimeError> {
    let mut scanner = Scanner::new(source);
    let mut document = Document {
        tables: Vec::new(),
        fields: Vec::new(),
    };
    let mut current_section: Option<Section> = None;
    let mut table_names: BTreeSet<String> = BTreeSet::new();
    let mut keys: BTreeSet<(Option<String>, String)> = BTreeSet::new();

    loop {
        skip_trivia(&mut scanner)?;
        if scanner.peek().is_none() {
            break;
        }
        if scanner.peek() == Some('[') {
            let position = scanner.position();
            scanner.bump();
            if scanner.peek() == Some('[') {
                return Err(invalid(
                    position,
                    "array-of-tables headers are not supported; use a single-level `[table]` header",
                ));
            }
            skip_horizontal_ws(&mut scanner);
            let (name, _) = parse_key(&mut scanner)?;
            skip_horizontal_ws(&mut scanner);
            expect_char(&mut scanner, ']', "expected `]` to close the table header")?;
            expect_line_end(&mut scanner)?;
            if !table_names.insert(name.clone()) {
                return Err(invalid(position, format!("duplicate table `{name}`")));
            }
            let section = Section { name: name.clone() };
            document.tables.push(TableHeader { name, position });
            current_section = Some(section);
        } else {
            let (key, key_position) = parse_key(&mut scanner)?;
            skip_horizontal_ws(&mut scanner);
            expect_char(&mut scanner, '=', "expected `=` after a key")?;
            skip_horizontal_ws(&mut scanner);
            let value = parse_value(&mut scanner, 0)?;
            expect_line_end(&mut scanner)?;
            let section_name = current_section.as_ref().map(|section| section.name.clone());
            if !keys.insert((section_name, key.clone())) {
                return Err(invalid(key_position, format!("duplicate key `{key}`")));
            }
            document.fields.push(Field {
                section: current_section.clone(),
                key,
                key_position,
                value,
            });
        }
    }

    Ok(document)
}

fn skip_horizontal_ws(scanner: &mut Scanner) {
    while matches!(scanner.peek(), Some(' ') | Some('\t')) {
        scanner.bump();
    }
}

fn skip_comment(scanner: &mut Scanner) {
    while let Some(current) = scanner.peek() {
        if current == '\n' || current == '\r' {
            break;
        }
        scanner.bump();
    }
}

fn skip_newline(scanner: &mut Scanner) -> Result<bool, RuntimeError> {
    match scanner.peek() {
        Some('\n') => {
            scanner.bump();
            Ok(true)
        }
        Some('\r') => {
            if scanner.peek_next() == Some('\n') {
                scanner.bump();
                Ok(true)
            } else {
                Err(invalid(
                    scanner.position(),
                    "bare carriage return is not allowed; use a newline",
                ))
            }
        }
        _ => Ok(false),
    }
}

fn skip_trivia(scanner: &mut Scanner) -> Result<(), RuntimeError> {
    loop {
        skip_horizontal_ws(scanner);
        match scanner.peek() {
            Some('\n') | Some('\r') => {
                skip_newline(scanner)?;
            }
            Some('#') => skip_comment(scanner),
            _ => return Ok(()),
        }
    }
}

fn parse_key(scanner: &mut Scanner) -> Result<(String, SourcePosition), RuntimeError> {
    let position = scanner.position();
    let mut key = String::new();
    match scanner.peek() {
        Some(current) if current.is_ascii_lowercase() => {
            key.push(current);
            scanner.bump();
        }
        Some(current) => {
            return Err(invalid(
                position,
                format!(
                    "invalid key start `{current}`; keys use lowercase ASCII letters, digits and `_`"
                ),
            ));
        }
        None => return Err(invalid(position, "expected a key")),
    }
    while let Some(current) = scanner.peek() {
        if current.is_ascii_lowercase() || current.is_ascii_digit() || current == '_' {
            key.push(current);
            scanner.bump();
        } else {
            break;
        }
    }
    Ok((key, position))
}

fn expect_char(scanner: &mut Scanner, expected: char, message: &str) -> Result<(), RuntimeError> {
    if scanner.peek() == Some(expected) {
        scanner.bump();
        Ok(())
    } else {
        Err(invalid(scanner.position(), message))
    }
}

fn expect_line_end(scanner: &mut Scanner) -> Result<(), RuntimeError> {
    skip_horizontal_ws(scanner);
    if scanner.peek() == Some('#') {
        skip_comment(scanner);
    }
    match scanner.peek() {
        None => Ok(()),
        Some('\n') | Some('\r') => {
            skip_newline(scanner)?;
            Ok(())
        }
        Some(current) => Err(invalid(
            scanner.position(),
            format!("unexpected trailing character `{current}`"),
        )),
    }
}

fn parse_value(scanner: &mut Scanner, depth: usize) -> Result<SpannedValue, RuntimeError> {
    let position = scanner.position();
    match scanner.peek() {
        Some('"') => parse_string(scanner),
        Some('-') | Some('0'..='9') => parse_integer(scanner),
        Some('t') | Some('f') => parse_boolean(scanner),
        Some('[') => {
            if depth >= MAX_VALUE_NESTING {
                return Err(invalid(
                    position,
                    format!("value nesting exceeded {MAX_VALUE_NESTING} levels"),
                ));
            }
            parse_array(scanner, depth + 1)
        }
        Some('{') => {
            if depth >= MAX_VALUE_NESTING {
                return Err(invalid(
                    position,
                    format!("value nesting exceeded {MAX_VALUE_NESTING} levels"),
                ));
            }
            parse_inline_table(scanner, depth + 1)
        }
        Some('\'') => Err(invalid(
            position,
            "literal strings are not supported; use a double-quoted basic string",
        )),
        Some(current) => Err(invalid(
            position,
            format!(
                "expected a string, integer, boolean, array or inline table, found `{current}`"
            ),
        )),
        None => Err(invalid(position, "expected a value")),
    }
}

fn parse_string(scanner: &mut Scanner) -> Result<SpannedValue, RuntimeError> {
    let position = scanner.position();
    scanner.bump();
    if scanner.peek() == Some('"') && scanner.peek_next() == Some('"') {
        return Err(invalid(position, "multiline strings are not supported"));
    }
    let mut value = String::new();
    loop {
        let current = match scanner.peek() {
            Some(current) => current,
            None => return Err(invalid(position, "unterminated string")),
        };
        match current {
            '"' => {
                scanner.bump();
                return Ok(SpannedValue {
                    kind: ValueKind::String(value),
                    position,
                });
            }
            '\\' => {
                let escape_position = scanner.position();
                scanner.bump();
                let escaped = match scanner.peek() {
                    Some(escaped) => escaped,
                    None => return Err(invalid(position, "unterminated string escape")),
                };
                let replacement = match escaped {
                    '"' => '"',
                    '\\' => '\\',
                    'n' => '\n',
                    'r' => '\r',
                    't' => '\t',
                    _ => {
                        return Err(invalid(
                            escape_position,
                            format!(
                                "unsupported string escape `\\{escaped}`; supported escapes are `\\\"`, `\\\\`, `\\n`, `\\r` and `\\t`"
                            ),
                        ));
                    }
                };
                value.push(replacement);
                scanner.bump();
            }
            '\n' | '\r' => return Err(invalid(position, "unterminated string")),
            current if current.is_ascii_control() => {
                return Err(invalid(
                    scanner.position(),
                    "control characters are not allowed in strings; use an escape sequence",
                ));
            }
            current => {
                value.push(current);
                scanner.bump();
            }
        }
    }
}

fn parse_integer(scanner: &mut Scanner) -> Result<SpannedValue, RuntimeError> {
    let position = scanner.position();
    let negative = if scanner.peek() == Some('-') {
        scanner.bump();
        true
    } else {
        false
    };
    let digits_position = scanner.position();
    let first = match scanner.peek() {
        Some(digit) if digit.is_ascii_digit() => digit,
        _ => return Err(invalid(position, "expected a decimal integer")),
    };
    if first == '0' && matches!(scanner.peek_next(), Some(next) if next.is_ascii_digit()) {
        return Err(invalid(
            digits_position,
            "leading zeros are not allowed in integers",
        ));
    }
    let mut value: i64 = 0;
    while let Some(current) = scanner.peek() {
        if !current.is_ascii_digit() {
            break;
        }
        let digit = match current.to_digit(10) {
            Some(digit) => i64::from(digit),
            None => break,
        };
        value = value
            .checked_mul(10)
            .and_then(|value| value.checked_add(digit))
            .ok_or_else(|| invalid(position, "integer is out of range"))?;
        scanner.bump();
    }
    if matches!(scanner.peek(), Some('.') | Some('e') | Some('E')) {
        return Err(invalid(
            scanner.position(),
            "floating point values are not supported",
        ));
    }
    if negative {
        value = -value;
    }
    Ok(SpannedValue {
        kind: ValueKind::Integer(value),
        position,
    })
}

fn parse_boolean(scanner: &mut Scanner) -> Result<SpannedValue, RuntimeError> {
    let position = scanner.position();
    let mut word = String::new();
    while let Some(current) = scanner.peek() {
        if current.is_ascii_alphanumeric() || current == '_' {
            word.push(current);
            scanner.bump();
        } else {
            break;
        }
    }
    match word.as_str() {
        "true" => Ok(SpannedValue {
            kind: ValueKind::Bool(true),
            position,
        }),
        "false" => Ok(SpannedValue {
            kind: ValueKind::Bool(false),
            position,
        }),
        other => Err(invalid(
            position,
            format!("expected a boolean `true` or `false`, found `{other}`"),
        )),
    }
}

fn parse_array(scanner: &mut Scanner, depth: usize) -> Result<SpannedValue, RuntimeError> {
    let position = scanner.position();
    scanner.bump();
    let mut values = Vec::new();
    loop {
        skip_trivia(scanner)?;
        match scanner.peek() {
            None => return Err(invalid(position, "unterminated array")),
            Some(']') => {
                scanner.bump();
                return Ok(SpannedValue {
                    kind: ValueKind::Array(values),
                    position,
                });
            }
            Some(_) => {}
        }
        values.push(parse_value(scanner, depth)?);
        skip_trivia(scanner)?;
        match scanner.peek() {
            Some(',') => scanner.bump(),
            Some(']') => {
                scanner.bump();
                return Ok(SpannedValue {
                    kind: ValueKind::Array(values),
                    position,
                });
            }
            None => return Err(invalid(position, "unterminated array")),
            Some(current) => {
                return Err(invalid(
                    scanner.position(),
                    format!("expected `,` or `]` in array, found `{current}`"),
                ));
            }
        }
    }
}

fn parse_inline_table(scanner: &mut Scanner, depth: usize) -> Result<SpannedValue, RuntimeError> {
    let position = scanner.position();
    let start_line = scanner.line;
    scanner.bump();
    let mut entries: Vec<Field> = Vec::new();
    let mut keys: BTreeSet<String> = BTreeSet::new();
    skip_horizontal_ws(scanner);
    if scanner.peek() == Some('}') {
        scanner.bump();
        return Ok(SpannedValue {
            kind: ValueKind::InlineTable(entries),
            position,
        });
    }
    loop {
        skip_horizontal_ws(scanner);
        match scanner.peek() {
            None => return Err(invalid(position, "unterminated inline table")),
            Some('\n') | Some('\r') => {
                return Err(invalid(
                    scanner.position(),
                    "inline tables must stay on one line",
                ));
            }
            Some(_) => {}
        }
        let (key, key_position) = parse_key(scanner)?;
        skip_horizontal_ws(scanner);
        expect_char(scanner, '=', "expected `=` after a key")?;
        skip_horizontal_ws(scanner);
        let value = parse_value(scanner, depth)?;
        if scanner.line != start_line {
            return Err(invalid(position, "inline tables must stay on one line"));
        }
        if !keys.insert(key.clone()) {
            return Err(invalid(
                key_position,
                format!("duplicate key `{key}` in inline table"),
            ));
        }
        entries.push(Field {
            section: None,
            key,
            key_position,
            value,
        });
        skip_horizontal_ws(scanner);
        match scanner.peek() {
            Some(',') => {
                scanner.bump();
                skip_horizontal_ws(scanner);
                if scanner.peek() == Some('}') {
                    return Err(invalid(
                        scanner.position(),
                        "trailing comma is not allowed in an inline table",
                    ));
                }
            }
            Some('}') => {
                scanner.bump();
                return Ok(SpannedValue {
                    kind: ValueKind::InlineTable(entries),
                    position,
                });
            }
            Some('\n') | Some('\r') | None => {
                return Err(invalid(scanner.position(), "unterminated inline table"));
            }
            Some(current) => {
                return Err(invalid(
                    scanner.position(),
                    format!("expected `,` or `}}` in inline table, found `{current}`"),
                ));
            }
        }
    }
}
