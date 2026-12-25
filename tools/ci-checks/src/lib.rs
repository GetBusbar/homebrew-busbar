//! Validate release versions and atomically update a formula's version/checksums.
//!
//! Each checksum is strictly matched to its archive filename (from `SHA256SUMS` or explicit
//! `ASSET=SHA256` pairs) and verified against the enclosing OS/architecture block in the formula.
//! Std only.

use std::cmp::Ordering;
use std::collections::{BTreeMap, BTreeSet, VecDeque};
use std::ffi::{CStr, OsStr, OsString};
use std::os::unix::ffi::OsStrExt;
use std::path::{Path, PathBuf};

#[cfg(unix)]
mod confined;
pub use confined::{confine, Confined};
use confined::{Root, MAX_CHECKSUM_BYTES, MAX_FORMULA_BYTES};

pub type Result<T> = std::result::Result<T, String>;

const MAX_VERSION_BYTES: usize = 128;
const MAX_ASSET_NAME_BYTES: usize = 256;
const RELEASE_SETTERS: [&str; 3] = ["url", "sha256", "version"];

pub const USAGE: &str = "usage: set-shas FORMULA --checksums FILE [--version VERSION | --expected-version VERSION] [--release-tag TAG]\n       \
set-shas FORMULA ASSET=SHA256 [ASSET=SHA256 ...] [--version VERSION | --expected-version VERSION] [--release-tag TAG]\n       \
set-shas FORMULA --check-shas [--expected-version VERSION] [--release-tag TAG] (--checksums FILE | ASSET=SHA256 ...)\n       \
set-shas FORMULA --check-version VERSION\n\n\
Each checksum must be bound to the exact archive filename referenced by a url\n\
declaration in the formula (either via a SHA256SUMS file or ASSET=SHA256 pairs).\n\
Checksum-only updates and --check-shas require --expected-version for versioned formulae.\n\
--expected-version must match the current formula version, checked under the directory lock for updates.\n\
--release-tag must match vVERSION and is required when any archive filename lacks VERSION.\n\
--check-shas (alias --verify) compares the formula against supplied checksums without writing.\n\
Positional bare SHA256 values are rejected to prevent silent architecture swaps.\n\n\
The directory lock serializes cooperating release writers. Before rename,\n\
set-shas checks the formula's identity and contents for concurrent changes.\n\
Manual editor saves require exclusive access to the checkout with no set-shas\n\
running. POSIX renameat cannot atomically compare and replace the formula.";

/// Why a run failed: bad command line (exit 2) or a failed operation (exit 1).
#[derive(Debug, PartialEq)]
pub enum Failure {
    Usage(String),
    Error(String),
}

/// Named checksums to apply to a formula.
#[derive(Debug, Clone, PartialEq, Eq)]
pub enum Checksums {
    /// Explicit `ASSET=SHA256` pairs: every pair must match a formula archive, and every formula
    /// archive must be covered.
    Exact(BTreeMap<String, String>),
    /// Parsed `SHA256SUMS` manifest: every formula archive must be present; unrelated release
    /// assets in the same manifest are ignored.
    Manifest(BTreeMap<String, String>),
}

#[derive(Debug, Clone, Copy, PartialEq, Eq)]
enum TargetOs {
    Macos,
    Linux,
}

#[derive(Debug, Clone, Copy, PartialEq, Eq)]
enum TargetArch {
    Arm64,
    X86_64,
}

#[derive(Debug, Clone, Copy)]
struct BlockFrame {
    os: Option<TargetOs>,
    arch: Option<TargetArch>,
}

#[derive(Debug, Clone, PartialEq, Eq)]
struct ShaSlot {
    line_index: usize,
    sha_offset: usize,
    current_sha: String,
    asset: String,
}

fn is_component(part: &str) -> bool {
    !part.is_empty()
        && part.bytes().all(|b| b.is_ascii_digit())
        && (part == "0" || !part.starts_with('0'))
}

/// The three components of a stable `MAJOR.MINOR.PATCH` version.
pub fn version_tuple(value: &str) -> Result<Vec<&str>> {
    if value.len() > MAX_VERSION_BYTES {
        return Err(format!("version exceeds {MAX_VERSION_BYTES} bytes"));
    }
    let parts: Vec<&str> = value.split('.').collect();
    if parts.len() == 3 && parts.iter().all(|p| is_component(p)) {
        Ok(parts)
    } else {
        Err("expected a stable release version MAJOR.MINOR.PATCH".to_string())
    }
}

// Components have no leading zeros, so a longer one is a larger number.
fn compare(a: &[&str], b: &[&str]) -> Ordering {
    for (x, y) in a.iter().zip(b.iter()) {
        let order = x.len().cmp(&y.len()).then_with(|| x.cmp(y));
        if order != Ordering::Equal {
            return order;
        }
    }
    Ordering::Equal
}

fn lines(source: &str) -> impl Iterator<Item = (usize, &str)> {
    let mut offset = 0;
    source.split('\n').map(move |line| {
        let start = offset;
        offset += line.len() + 1;
        (start, line)
    })
}

// Byte span of the quoted value, relative to the trimmed code slice.
fn version_value(code: &str) -> Option<(usize, usize)> {
    let arguments = code.strip_prefix("version")?;
    let quoted = arguments.trim_start_matches([' ', '\t']);
    if quoted.len() == arguments.len() {
        return None;
    }
    let rest = quoted.strip_prefix('"')?;
    let start = code.len() - rest.len();
    let end = rest.find('"')?;
    if end == 0
        || !rest[end + 1..]
            .bytes()
            .all(|b| matches!(b, b' ' | b'\t' | b';'))
    {
        return None;
    }
    Some((start, start + end))
}

fn formula_version_span(source: &str) -> Result<Option<(usize, usize)>> {
    let mut spans: Vec<(usize, usize)> = Vec::new();
    let mut depth = 0usize;
    let mut formula_body = None;
    for CodeLine {
        start,
        line,
        code,
        brace_depth,
        events,
        version_call,
        sha_call,
        inline_declaration,
        ..
    } in ruby_lines(source)?.0
    {
        if sha_call && inline_declaration == Some("sha256") {
            return Err(
                "sha256 declaration must be on its own line inside a modeled platform block"
                    .to_string(),
            );
        }
        if sha_call && !matches!(sha_line(line), Some(Some(_))) {
            return Err(
                "formula has a malformed sha256 line (expected 64 lowercase hex digits)"
                    .to_string(),
            );
        }
        if version_call
            && (formula_body.is_some()
                || events
                    .iter()
                    .any(|e| matches!(e, BlockEvent::Open(BlockKind::Formula(_)))))
        {
            if formula_body != Some((depth, brace_depth)) {
                return Err("nested version declaration in the formula class body".to_string());
            }
            let (from, to) = version_value(code)
                .ok_or_else(|| "expected a standalone literal formula version".to_string())?;
            let code_start = start + line.len() - line.trim_start().len();
            spans.push((code_start + from, code_start + to));
        }
        for event in events {
            match event {
                BlockEvent::Alternate => {}
                BlockEvent::Close => {
                    if formula_body == Some((depth, brace_depth)) {
                        formula_body = None;
                    }
                    depth = depth.saturating_sub(1);
                }
                BlockEvent::Open(kind) => {
                    if depth == 0 && brace_depth == 0 && matches!(kind, BlockKind::Formula(_)) {
                        formula_body = Some((depth + 1, brace_depth));
                    }
                    depth += 1;
                }
            }
        }
    }
    match spans.len() {
        0 => Ok(None),
        1 => Ok(Some(spans[0])),
        _ => Err("expected exactly one explicit formula version".to_string()),
    }
}

fn formula_class_name(code: &str) -> Option<&str> {
    let (name, superclass) = code
        .strip_prefix("class")?
        .strip_prefix([' ', '\t'])?
        .split_once('<')?;
    if !matches!(superclass.trim(), "Formula" | "::Formula") {
        return None;
    }
    // Strip at most one supported root qualifier. Leave any remaining
    // qualification visible so verification can reject it before lookup.
    let name = name.trim();
    Some(
        name.strip_prefix("::")
            .or_else(|| name.strip_prefix("Object::"))
            .unwrap_or(name)
            .trim_start(),
    )
}

// Even an ordinary constant can alias Object and hide a known package.
fn plain_constant(name: &str) -> bool {
    let mut bytes = name.bytes();
    matches!(bytes.next(), Some(b'A'..=b'Z'))
        && bytes.all(|b| b.is_ascii_alphanumeric() || b == b'_')
}

/// Returns the explicit formula version, if one is declared.
pub fn formula_version(source: &str) -> Result<Option<&str>> {
    Ok(formula_version_span(source)?.map(|(start, end)| &source[start..end]))
}

fn newer_version_span(source: &str, version: &str) -> Result<Option<(usize, usize)>> {
    let span = formula_version_span(source)?
        .ok_or_else(|| "expected exactly one explicit formula version".to_string())?;
    let current = &source[span.0..span.1];
    let current_tuple = version_tuple(current)
        .map_err(|_| format!("formula version '{}' is not MAJOR.MINOR.PATCH", current))?;
    let new_tuple = version_tuple(version)?;
    Ok(
        if compare(&new_tuple, &current_tuple) == Ordering::Greater {
            Some(span)
        } else {
            None
        },
    )
}

pub fn is_newer(source: &str, version: &str) -> Result<bool> {
    Ok(newer_version_span(source, version)?.is_some())
}

fn is_sha256(value: &str) -> bool {
    value.len() == 64
        && value
            .bytes()
            .all(|b| matches!(b, b'0'..=b'9' | b'a'..=b'f'))
}

fn validate_asset_name(asset: &str) -> Result<()> {
    if asset.len() > MAX_ASSET_NAME_BYTES {
        return Err(format!(
            "archive filename exceeds {MAX_ASSET_NAME_BYTES} bytes"
        ));
    }
    if asset.is_empty()
        || asset == "."
        || asset == ".."
        || asset.contains('/')
        || asset.contains('\\')
        || asset.contains('=')
        || asset.chars().any(char::is_whitespace)
    {
        return Err(format!("invalid archive filename '{}'", asset));
    }
    Ok(())
}

/// Parses a standard `SHA256SUMS` file (`<64-hex>  <filename>` or `<64-hex> *<filename>`).
pub fn parse_checksums_file(contents: &str) -> Result<BTreeMap<String, String>> {
    parse_checksum_bytes(contents.as_bytes())
}

fn parse_checksum_bytes(contents: &[u8]) -> Result<BTreeMap<String, String>> {
    const MAX_LINE_BYTES: usize = 64 * 1024;
    const MAX_ENTRIES: usize = 65_536;
    if contents.len() as u64 > MAX_CHECKSUM_BYTES {
        return Err("checksums file exceeds the size limit".to_string());
    }
    let mut map = BTreeMap::new();
    for (idx, raw_line) in contents.split(|&byte| byte == b'\n').enumerate() {
        let raw_line = raw_line.strip_suffix(b"\r").unwrap_or(raw_line);
        let line_no = idx + 1;
        if raw_line.len() > MAX_LINE_BYTES {
            return Err(format!(
                "checksums line {line_no}: line exceeds {MAX_LINE_BYTES} bytes"
            ));
        }
        if raw_line.iter().all(u8::is_ascii_whitespace) {
            continue;
        }
        if map.len() >= MAX_ENTRIES {
            return Err(format!("checksums file exceeds {MAX_ENTRIES} entries"));
        }
        let escaped = raw_line.starts_with(b"\\");
        let line = raw_line.strip_prefix(b"\\").unwrap_or(raw_line);
        let sha = line
            .get(..64)
            .filter(|sha| sha.iter().all(u8::is_ascii_hexdigit));
        let Some(sha) = sha else {
            return Err(format!(
                "checksums line {}: checksums must be 64 hexadecimal digits",
                line_no
            ));
        };
        let name = match line.get(64..) {
            Some([b' ', b' ' | b'*', name @ ..]) if !name.is_empty() && !name.contains(&0) => name,
            _ => {
                return Err(format!(
                    "checksums line {line_no}: expected a checksum mode and filename"
                ))
            }
        };
        let name = if escaped {
            decode_checksum_name(name)
                .ok_or_else(|| format!("checksums line {line_no}: invalid filename escape"))?
        } else {
            name.to_vec()
        };
        let asset = name.strip_prefix(b"./").unwrap_or(&name);
        let sha = sha
            .iter()
            .map(|b| b.to_ascii_lowercase() as char)
            .collect::<String>();
        if map.insert(asset.to_vec(), sha).is_some() {
            return Err(format!(
                "checksums line {}: duplicate archive entry '{}'",
                line_no,
                String::from_utf8_lossy(asset)
            ));
        }
    }
    // A filename with non-UTF-8 bytes cannot match a UTF-8 formula URL.
    let usable: BTreeMap<_, _> = map
        .into_iter()
        .filter_map(|(name, sha)| String::from_utf8(name).ok().map(|name| (name, sha)))
        .collect();
    if usable.is_empty() {
        return Err("checksums file contains no usable archive entries".to_string());
    }
    Ok(usable)
}

fn decode_checksum_name(name: &[u8]) -> Option<Vec<u8>> {
    let mut bytes = name.iter().copied();
    let mut decoded = Vec::with_capacity(name.len());
    while let Some(byte) = bytes.next() {
        decoded.push(if byte == b'\\' {
            match bytes.next()? {
                b'\\' => b'\\',
                b'n' => b'\n',
                b'r' => b'\r',
                _ => return None,
            }
        } else {
            byte
        });
    }
    Some(decoded)
}

/// Parses explicit `ASSET=SHA256` arguments, rejecting bare positional checksums.
pub fn parse_asset_pairs(items: &[String]) -> Result<BTreeMap<String, String>> {
    if items.is_empty() {
        return Err("expected --checksums FILE or ASSET=SHA256 arguments".to_string());
    }
    let mut map = BTreeMap::new();
    for item in items {
        let Some((asset, sha)) = item.split_once('=') else {
            return Err(
                "checksums must be bound to an archive filename as ASSET=SHA256 (or pass --checksums FILE); bare positional checksums are not allowed"
                    .to_string(),
            );
        };
        validate_asset_name(asset)?;
        if !is_sha256(sha) {
            return Err("checksums must be 64 lowercase hexadecimal digits".to_string());
        }
        if map.insert(asset.to_string(), sha.to_string()).is_some() {
            return Err(format!("duplicate archive entry '{}'", asset));
        }
    }
    Ok(map)
}

// None: not a sha256 line. Some(None): a sha256 declaration with invalid syntax.
// Some(Some(offset)): a valid one, with the byte offset of its 64 hex digits in the line.
fn sha_line(line: &str) -> Option<Option<usize>> {
    let trimmed = line.trim_start();
    let lead = line.len() - trimmed.len();
    let rest = trimmed.strip_prefix("sha256")?;
    if rest
        .chars()
        .next()
        .is_some_and(|c| c.is_alphanumeric() || c == '_')
        || rest.trim_start_matches([' ', '\t']).starts_with('=')
    {
        return None;
    }
    if let Some(after) = rest.strip_prefix(" \"") {
        if let Some(hex) = after.get(..64) {
            if is_sha256(hex)
                && after[64..].starts_with('"')
                && after[65..].chars().all(|c| c == ' ' || c == '\t')
            {
                return Some(Some(lead + "sha256".len() + 2));
            }
        }
    }
    Some(None)
}

// None: not a url line. Some(None): a url declaration with unsupported syntax.
// Some(Some(value)): a valid double-quoted url string.
fn url_line(line: &str) -> Option<Option<&str>> {
    let trimmed = line.trim_start();
    let rest = trimmed.strip_prefix("url")?;
    if rest
        .chars()
        .next()
        .is_some_and(|c| c.is_alphanumeric() || c == '_')
        || rest.trim_start_matches([' ', '\t']).starts_with('=')
    {
        return None;
    }
    if let Some(after) = rest.strip_prefix(" \"") {
        let without_trailing = after.trim_end_matches([' ', '\t']);
        if let Some(inner) = without_trailing.strip_suffix('"') {
            if !inner.is_empty() && !inner.contains('"') {
                return Some(Some(inner));
            }
        }
    }
    Some(None)
}

fn asset_from_url(raw_url: &str, target_version: Option<&str>) -> Result<String> {
    const VERSION_PLACEHOLDER: &str = "#{version}";
    let url = raw_url.strip_prefix("#{BASE}/").unwrap_or(raw_url);
    if url.split(VERSION_PLACEHOLDER).any(|literal| {
        literal.contains(['?', '#', '\\'])
            || literal
                .chars()
                .any(|ch| ch.is_whitespace() || ch.is_control())
    }) {
        return Err(format!(
            "url '{raw_url}' contains unsupported URL characters"
        ));
    }
    let (_, tail) = raw_url
        .rsplit_once('/')
        .ok_or_else(|| format!("url '{}' has no archive filename", raw_url))?;
    let count = tail.matches(VERSION_PLACEHOLDER).count();
    let resolved = if count > 0 {
        let ver = target_version
            .ok_or_else(|| "expected exactly one explicit formula version".to_string())?;
        version_tuple(ver)?;
        // Matched placeholders never overlap, so removing their bytes cannot underflow.
        let literal_len = tail.len() - count * VERSION_PLACEHOLDER.len();
        let expanded_len = count
            .checked_mul(ver.len())
            .and_then(|replacement_len| literal_len.checked_add(replacement_len));
        if !expanded_len.is_some_and(|len| len <= MAX_ASSET_NAME_BYTES) {
            return Err(format!(
                "expanded archive filename exceeds {MAX_ASSET_NAME_BYTES} bytes"
            ));
        }
        tail.replace(VERSION_PLACEHOLDER, ver)
    } else {
        if tail.len() > MAX_ASSET_NAME_BYTES {
            return Err(format!(
                "archive filename exceeds {MAX_ASSET_NAME_BYTES} bytes"
            ));
        }
        tail.to_string()
    };
    validate_asset_name(&resolved)
        .map_err(|_| format!("url '{}' has an invalid archive filename", raw_url))?;
    Ok(resolved)
}

struct CodeLine<'a> {
    index: usize,
    start: usize,
    line: &'a str,
    code: &'a str,
    brace_depth: usize,
    events: Vec<BlockEvent<'a>>,
    inline_declaration: Option<&'static str>,
    heredoc_declaration: Option<&'static str>,
    unsupported_dependency: bool,
    escaped_dependency: bool,
    base_assignment: Option<&'a str>,
    other_base_use: bool,
    version_call: bool,
    sha_call: bool,
}

#[derive(Clone, Copy)]
enum BlockKind<'a> {
    Formula(&'a str),
    Platform(BlockFrame),
    LexicalScope,
    Closure(usize),
    Other,
}

enum BlockEvent<'a> {
    Open(BlockKind<'a>),
    Close,
    Alternate,
}

#[derive(Clone, Copy)]
enum BlockKeyword {
    Expression { loop_header: bool },
    Do,
    End,
}

struct Heredoc<'a> {
    tag: &'a str,
    indented: bool,
    interpolated: bool,
}

fn heredoc_opener(input: &str) -> Option<(Heredoc<'_>, usize)> {
    let rest = input.strip_prefix("<<")?;
    let indented = rest.starts_with(['-', '~']);
    let rest = if indented { &rest[1..] } else { rest };
    let (tag, tail) = if rest.starts_with(['\'', '"', '`']) {
        let quote = rest.as_bytes()[0] as char;
        let (tag, tail) = rest[1..].split_once(quote)?;
        (tag, tail)
    } else {
        if !rest
            .as_bytes()
            .first()
            .is_some_and(|b| b.is_ascii_alphabetic() || *b == b'_')
        {
            return None;
        }
        let end = rest
            .find(|c: char| !(c.is_ascii_alphanumeric() || c == '_'))
            .unwrap_or(rest.len());
        rest.split_at(end)
    };
    let interpolated = !rest.starts_with('\'');
    Some((
        Heredoc {
            tag,
            indented,
            interpolated,
        },
        input.len() - tail.len(),
    ))
}

// Whether `<<` between this prefix and tail follows a separator or an expression operator.
fn heredoc_position(prefix: &str, tail: &[u8]) -> bool {
    if prefix.is_empty()
        || prefix.ends_with(|c: char| c.is_ascii_whitespace() || "(,=[{;".contains(c))
    {
        return true;
    }
    // A colon ends a label or ternary branch, except in $:, ::, and the symbol in `:<<if`.
    if let Some(before) = prefix.strip_suffix(':') {
        return !before.ends_with(['$', ':']) && !tail.first().is_some_and(u8::is_ascii_lowercase);
    }
    // Ruby expects an expression after a range operator or one of these keywords.
    if prefix.ends_with("..") {
        return true;
    }
    let token = prefix
        .rsplit(|c: char| !identifier_char(c))
        .next()
        .unwrap_or("");
    if matches!(
        token,
        "and"
            | "or"
            | "not"
            | "return"
            | "if"
            | "unless"
            | "while"
            | "until"
            | "when"
            | "then"
            | "else"
            | "elsif"
            | "do"
            | "in"
            | "begin"
            | "ensure"
            | "case"
            | "rescue"
            | "break"
            | "next"
    ) {
        return !prefix[..prefix.len() - token.len()].ends_with(['.', ':', '$']);
    }
    let operand = prefix.trim_end_matches([
        '+', '-', '*', '/', '%', '<', '>', '&', '|', '^', '!', '~', '?',
    ]);
    // Punctuation can also belong to a global, an operator name, or a method suffix.
    operand.len() < prefix.len()
        && !operand.ends_with(['$', '.', ':'])
        && !(prefix.ends_with(['!', '?']) && operand.ends_with(identifier_char))
}

struct PercentLiteral {
    open: u8,
    close: u8,
    depth: usize,
    interpolated: bool,
}

fn percent_opener(bytes: &[u8], prefix: &str) -> Option<(PercentLiteral, usize)> {
    let mut offset = 1;
    let kind = *bytes.get(offset)?;
    let typed = matches!(
        kind,
        b'q' | b'Q' | b'w' | b'W' | b'i' | b'I' | b'r' | b's' | b'x'
    );
    if typed {
        offset += 1;
    }
    let open = *bytes.get(offset)?;
    // Bare %= is modulo assignment. An explicit literal type may use =.
    if !open.is_ascii() || open.is_ascii_alphanumeric() || (!typed && open == b'=') {
        return None;
    }
    // A bare percent followed by whitespace can also be the modulo operator.
    if !typed && open.is_ascii_whitespace() {
        let prefix = prefix.trim_end();
        if !prefix.is_empty() && !prefix.ends_with(['=', '(', '[', '{', ',', ';']) {
            return None;
        }
    }
    let close = match open {
        b'(' => b')',
        b'[' => b']',
        b'{' => b'}',
        b'<' => b'>',
        _ => open,
    };
    Some((
        PercentLiteral {
            open,
            close,
            depth: 1,
            interpolated: !typed || matches!(kind, b'Q' | b'W' | b'I' | b'r' | b'x'),
        },
        offset + 1,
    ))
}

fn identifier_char(c: char) -> bool {
    c.is_alphanumeric() || matches!(c, '_' | '@' | '$' | '?')
}

// The question mark is already known to be in a value position.
fn ruby_character_len(tail: &str) -> Option<usize> {
    let first = tail.chars().next()?;
    if first != '\\' {
        let rest = &tail[first.len_utf8()..];
        if first.is_whitespace() || (identifier_char(first) && rest.starts_with(identifier_char)) {
            return None;
        }
        return Some(first.len_utf8());
    }

    let mut escape = &tail[1..];
    while let Some(rest) = escape
        .strip_prefix("C-")
        .or_else(|| escape.strip_prefix("M-"))
        .or_else(|| escape.strip_prefix('c'))
    {
        if let Some(nested) = rest.strip_prefix('\\') {
            escape = nested;
        } else {
            let last = rest.chars().next()?;
            return Some(tail.len() - rest.len() + last.len_utf8());
        }
    }
    let len = match escape.chars().next()? {
        'u' if escape.starts_with("u{") => escape.find('}')? + 1,
        'u' | 'x' => {
            let max_digits = if escape.starts_with('u') { 4 } else { 2 };
            1 + escape[1..]
                .bytes()
                .take(max_digits)
                .take_while(u8::is_ascii_hexdigit)
                .count()
        }
        '0'..='7' => escape
            .bytes()
            .take(3)
            .take_while(|b| matches!(*b, b'0'..=b'7'))
            .count(),
        c => c.len_utf8(),
    };
    Some(tail.len() - escape.len() + len)
}

fn operand_before_operator(before: &str, is_local: impl FnOnce(&str) -> bool) -> bool {
    if before.ends_with([')', ']', '}', '\'', '"', '`']) {
        return true;
    }
    let token = before
        .rsplit(|c: char| !identifier_char(c))
        .next()
        .unwrap_or("");
    let qualifier = &before[..before.len() - token.len()];
    token
        .chars()
        .next()
        .is_some_and(|c| c.is_ascii_digit() || c.is_uppercase())
        || token.starts_with(['@', '$'])
        || matches!(token, "nil" | "true" | "false" | "self")
        || token
            .strip_prefix('?')
            .is_some_and(|value| value.chars().count() == 1)
        || (!qualifier.ends_with(['.', ':']) && is_local(token))
}

fn regex_opener(prefix: &str, tail: &[u8], is_local: impl FnOnce(&str) -> bool) -> bool {
    if tail.first() == Some(&b'=') {
        return false;
    }
    let before = prefix.trim_end();
    if before.is_empty()
        || before.ends_with([
            '(', ',', '=', '[', '{', ';', '~', '!', '?', ':', '+', '-', '*', '&', '|', '^', '<',
            '>',
        ])
    {
        return true;
    }
    if operand_before_operator(before, is_local) {
        return false;
    }
    let token = before
        .rsplit(|c: char| !identifier_char(c))
        .next()
        .unwrap_or("");
    if matches!(
        token,
        "match"
            | "assert_match"
            | "sub"
            | "gsub"
            | "if"
            | "unless"
            | "when"
            | "return"
            | "and"
            | "or"
            | "not"
    ) {
        return true;
    }
    // In command arguments, whitespace before the slash and a tight body
    // distinguish a regex from ordinary spaced division.
    before.len() < prefix.len() && tail.first().is_some_and(|b| !b.is_ascii_whitespace())
}

fn assignment_local(lhs: &str) -> Option<&str> {
    let lhs = lhs.trim_end();
    let name = lhs.rsplit(|c: char| !identifier_char(c)).next()?;
    let before = &lhs[..lhs.len() - name.len()];
    if name.starts_with(|c: char| c.is_lowercase() || c == '_')
        && !name.ends_with('?')
        && !before.trim_end().ends_with(['.', ':'])
    {
        Some(name)
    } else {
        None
    }
}

fn formal_parameter(tail: &str) -> Option<&str> {
    let name = tail
        .trim_start()
        .trim_start_matches(['*', '&'])
        .split(|c: char| !c.is_alphanumeric() && c != '_')
        .next()?;
    name.starts_with(|c: char| c.is_lowercase() || c == '_')
        .then_some(name)
}

struct BlockParameters {
    opener: usize,
    nesting: usize,
    expected: bool,
}

impl BlockParameters {
    fn consume<'a>(&mut self, tail: &'a str, locals: &mut BTreeSet<&'a str>) -> bool {
        let byte = tail.as_bytes()[0];
        if self.expected && !byte.is_ascii_whitespace() && byte != b'#' {
            locals.extend(formal_parameter(tail));
            self.expected = false;
        }
        match byte {
            b'(' | b'[' | b'{' => self.nesting += 1,
            b')' | b']' | b'}' => self.nesting = self.nesting.saturating_sub(1),
            b',' | b';' if self.nesting == 0 => self.expected = true,
            b'|' if self.nesting == 0 => return true,
            _ => {}
        }
        false
    }
}

#[derive(Default)]
struct LineBlockCache {
    initialized: bool,
    line_start: usize,
    done_seps: usize,
    done_kws: usize,
    cursor: usize,
    base_len: usize,
    delta: Vec<LocalBlock>,
    tail_head_done: bool,
    tail_statement_start: usize,
    tail_loop_header: bool,
    tail_is_platform_block: bool,
    tail_done_kws: usize,
    tail_prefix_len: usize,
    tail_delta: Vec<LocalBlock>,
}

#[derive(Default)]
struct LocalScopes<'a> {
    lexical: Vec<BTreeSet<&'a str>>,
    parameters: BTreeMap<usize, BTreeSet<&'a str>>,
    braces: Vec<usize>,
    blocks: Vec<LocalBlock>,
    line_cache: std::cell::RefCell<LineBlockCache>,
}

#[derive(Clone, Copy)]
enum LocalBlock {
    Lexical(usize),
    Closure(usize),
    Other,
}

impl LocalBlock {
    fn new(kind: BlockKind<'_>, line_start: usize) -> Self {
        match kind {
            BlockKind::Formula(_) | BlockKind::LexicalScope => Self::Lexical(line_start),
            BlockKind::Closure(offset) => Self::Closure(line_start + offset),
            _ => Self::Other,
        }
    }
}

impl LocalScopes<'_> {
    fn parameter_is_local(
        &self,
        name: &str,
        line_start: usize,
        code_start: usize,
        prefix: &str,
        separators: &[usize],
        keywords: &[(usize, BlockKeyword)],
    ) -> bool {
        if !self.parameters.values().any(|locals| locals.contains(name)) {
            return false;
        }
        // The operator can share a line with a do or end whose events have
        // yet to be applied to the persistent scopes. Incrementally fold both
        // completed `;`-separated statements and the open tail segment without
        // cloning `self.blocks`, keeping long lines and deep nesting O(L).
        let push_event = |prefix_len: &mut usize,
                          delta: &mut Vec<LocalBlock>,
                          event: BlockEvent<'_>| match event {
            BlockEvent::Alternate => {}
            BlockEvent::Open(kind) => delta.push(LocalBlock::new(kind, line_start)),
            BlockEvent::Close => {
                if delta.pop().is_none() {
                    *prefix_len = prefix_len.saturating_sub(1);
                }
            }
        };
        let contains = |opener: &usize| {
            self.parameters
                .get(opener)
                .is_some_and(|locals| locals.contains(name))
        };
        let mut lexical_start = 0;
        if keywords.is_empty() {
            for block in self.blocks.iter().rev() {
                match block {
                    LocalBlock::Lexical(start) => {
                        lexical_start = *start;
                        break;
                    }
                    LocalBlock::Closure(opener) if contains(opener) => return true,
                    _ => {}
                }
            }
        } else {
            let mut cache = self.line_cache.borrow_mut();
            if !cache.initialized || cache.line_start != line_start {
                cache.initialized = true;
                cache.line_start = line_start;
                cache.done_seps = 0;
                cache.done_kws = 0;
                cache.cursor = code_start;
                cache.base_len = self.blocks.len();
                cache.delta.clear();
                cache.tail_head_done = false;
                cache.tail_statement_start = 0;
                cache.tail_loop_header = false;
                cache.tail_is_platform_block = false;
                cache.tail_done_kws = 0;
                cache.tail_prefix_len = cache.base_len;
                cache.tail_delta.clear();
            }
            if cache.done_seps < separators.len() {
                let mut seg_events = Vec::new();
                while cache.done_seps < separators.len() {
                    let seg_end = separators[cache.done_seps];
                    let kw_end = cache.done_kws
                        + keywords[cache.done_kws..].partition_point(|&(off, _)| off < seg_end);
                    seg_events.clear();
                    block_events_segment(
                        prefix,
                        cache.cursor,
                        seg_end,
                        &keywords[cache.done_kws..kw_end],
                        &mut seg_events,
                    );
                    let mut base_len = cache.base_len;
                    for event in seg_events.drain(..) {
                        push_event(&mut base_len, &mut cache.delta, event);
                    }
                    cache.base_len = base_len;
                    cache.cursor = seg_end + 1;
                    cache.done_seps += 1;
                    cache.done_kws = kw_end;
                }
                cache.tail_head_done = false;
                cache.tail_done_kws = cache.done_kws;
                cache.tail_prefix_len = cache.base_len + cache.delta.len();
                cache.tail_delta.clear();
            }
            let tail_untrimmed = &prefix[cache.cursor..];
            let tail_trimmed_start = tail_untrimmed.trim_start();
            if !cache.tail_head_done && !tail_trimmed_start.is_empty() {
                let statement = tail_trimmed_start.trim_end();
                let statement_start = prefix.len() - tail_trimmed_start.len();
                let first = statement.split([' ', '\t', '(']).next().unwrap_or("");
                let loop_header = matches!(first, "while" | "until" | "for");
                let head_complete =
                    tail_trimmed_start.len() > first.len() || cache.tail_done_kws < keywords.len();
                if head_complete {
                    cache.tail_head_done = true;
                    cache.tail_statement_start = statement_start;
                    cache.tail_loop_header = loop_header;
                    cache.tail_is_platform_block = platform_block(statement).is_some();
                    if loop_header
                        || matches!(
                            first,
                            "class" | "module" | "def" | "if" | "unless" | "case" | "begin"
                        )
                    {
                        let kind = statement_block(statement, first);
                        let mut tail_prefix_len = cache.tail_prefix_len;
                        push_event(
                            &mut tail_prefix_len,
                            &mut cache.tail_delta,
                            BlockEvent::Open(kind),
                        );
                        cache.tail_prefix_len = tail_prefix_len;
                    }
                }
            }
            if cache.tail_head_done && cache.tail_done_kws < keywords.len() {
                let statement_start = cache.tail_statement_start;
                let mut loop_header = cache.tail_loop_header;
                let is_platform = cache.tail_is_platform_block;
                let mut tail_prefix_len = cache.tail_prefix_len;
                for &(offset, keyword) in &keywords[cache.tail_done_kws..] {
                    if offset < statement_start {
                        continue;
                    }
                    match keyword {
                        BlockKeyword::Expression {
                            loop_header: expression_loop,
                        } if offset > statement_start => {
                            push_event(
                                &mut tail_prefix_len,
                                &mut cache.tail_delta,
                                BlockEvent::Open(BlockKind::Other),
                            );
                            loop_header |= expression_loop;
                        }
                        BlockKeyword::Do if loop_header => loop_header = false,
                        BlockKeyword::Do if prefix[statement_start..offset].trim_end() != "def" => {
                            let kind = if is_platform {
                                BlockKind::Other
                            } else {
                                BlockKind::Closure(offset)
                            };
                            push_event(
                                &mut tail_prefix_len,
                                &mut cache.tail_delta,
                                BlockEvent::Open(kind),
                            );
                        }
                        BlockKeyword::End
                            if prefix[statement_start..offset].trim_end() != "def" =>
                        {
                            push_event(
                                &mut tail_prefix_len,
                                &mut cache.tail_delta,
                                BlockEvent::Close,
                            );
                        }
                        _ => {}
                    }
                }
                cache.tail_loop_header = loop_header;
                cache.tail_prefix_len = tail_prefix_len;
                cache.tail_done_kws = keywords.len();
            }
            let base_take = cache.tail_prefix_len.min(cache.base_len);
            let delta_take = cache.tail_prefix_len.saturating_sub(cache.base_len);
            for block in cache
                .tail_delta
                .iter()
                .rev()
                .chain(cache.delta[..delta_take].iter().rev())
                .chain(self.blocks[..base_take].iter().rev())
            {
                match block {
                    LocalBlock::Lexical(start) => {
                        lexical_start = *start;
                        break;
                    }
                    LocalBlock::Closure(opener) if contains(opener) => return true,
                    _ => {}
                }
            }
        }
        self.braces
            .iter()
            .rev()
            .take_while(|&&opener| opener >= lexical_start)
            .any(contains)
    }
}

fn constant_write_api(name: &str) -> bool {
    matches!(name, "const_set" | "remove_const")
}

fn unmodeled_base_expression(expression: &str) -> bool {
    expression.trim() != "BASE"
        && expression
            .split(|c| !identifier_char(c))
            .any(|name| name == "BASE" || constant_write_api(name))
}

fn interpolated_declaration(expression: &str) -> Option<&'static str> {
    let bytes = expression.as_bytes();
    for (i, _) in expression.char_indices() {
        let boundary = i == 0
            || bytes[i - 1] == b'.'
            || (!bytes[i - 1].is_ascii_alphanumeric()
                && !matches!(bytes[i - 1], b'_' | b':' | b'@'))
            || expression[..i].ends_with("::");
        if !boundary {
            continue;
        }
        let rest = &expression[i..];
        if dependency_tail(rest).is_some() {
            return Some("platform dependency");
        }
        if let Some(name) = RELEASE_SETTERS
            .into_iter()
            .find(|name| setter_call(rest, "", name))
        {
            return Some(name);
        }
        if let Some(name) = reflective_setter(rest) {
            return Some(name);
        }
    }
    None
}

fn unmodeled_base_in_heredoc(body: &str) -> (bool, Option<&'static str>) {
    let mut base_use = false;
    let mut decl: Option<&'static str> = None;
    for (offset, _) in body.match_indices("#{") {
        let backslashes = body.as_bytes()[..offset]
            .iter()
            .rev()
            .take_while(|&&byte| byte == b'\\')
            .count();
        if backslashes % 2 != 0 {
            continue;
        }
        let tail = &body[offset + 2..];
        match tail.find(['{', '}', '\'', '"', '`', '#']) {
            Some(end) if tail.as_bytes()[end] == b'}' => {
                let expr = &tail[..end];
                base_use |= unmodeled_base_expression(expr);
                if decl.is_none() {
                    decl = interpolated_declaration(expr);
                }
            }
            // A nested or quoted expression can contain its own closing braces.
            _ => {
                base_use |= unmodeled_base_expression(tail);
                if decl.is_none() {
                    decl = interpolated_declaration(tail);
                }
                break;
            }
        }
    }
    (base_use, decl)
}

fn base_assignment_value(code: &str) -> Option<&str> {
    let value = code.strip_prefix("BASE")?.trim_start().strip_prefix('=')?;
    (!value.starts_with(['=', '~', '>'])).then(|| value.trim_start())
}

fn inline_formula_declaration(code: &str) -> Option<&'static str> {
    if code
        .strip_prefix("url")
        .is_some_and(|tail| tail.starts_with('(') || tail.trim_start().starts_with(['"', '\'']))
        || setter_call(code, "", "url")
    {
        return Some("url");
    }
    if dependency_tail(code).is_some() {
        return Some("platform dependency");
    }
    None
}

fn setter_call(code: &str, following: &str, name: &str) -> bool {
    code.strip_prefix(name).is_some_and(|rest| {
        let argument = rest.trim_start();
        if let Some(argument) = argument.strip_prefix('(') {
            let argument = argument.trim_start();
            let first = if argument.is_empty() || argument.starts_with('#') {
                following
                    .lines()
                    .map(str::trim_start)
                    .find(|line| !line.is_empty() && !line.starts_with('#'))
                    .unwrap_or("")
            } else {
                argument
            };
            return !first.starts_with(')');
        }
        if argument.len() == rest.len() {
            return argument.starts_with(['"', '\'', '`', '\\']);
        }
        let word = argument
            .split(|c: char| !identifier_char(c))
            .next()
            .unwrap_or("");
        if !word.is_empty() && word != "?" {
            return !matches!(
                word,
                "if" | "unless"
                    | "while"
                    | "until"
                    | "rescue"
                    | "and"
                    | "or"
                    | "do"
                    | "end"
                    | "then"
                    | "else"
            );
        }
        if let Some(tail) = argument.strip_prefix(['+', '-', '*', '&', '/', '%', '?', '!', '~']) {
            return tail.starts_with(|c: char| !c.is_whitespace() && c != '=')
                && !argument.starts_with("&&")
                && !argument.starts_with("&.");
        }
        argument.starts_with(['"', '\'', '`', '[', '\\'])
            || argument.starts_with("::")
            || argument.strip_prefix(':').is_some_and(|tail| {
                tail.starts_with(|c: char| identifier_char(c) || matches!(c, '"' | '\''))
            })
            || heredoc_opener(argument).is_some()
    })
}

// Skip blanks and line continuations, plus newlines and comments inside parentheses.
fn skip_blank(mut code: &str, parenthesized: bool) -> &str {
    loop {
        code = code.trim_start_matches([' ', '\t']);
        if let Some(rest) = code
            .strip_prefix("\\\n")
            .or_else(|| code.strip_prefix("\\\r\n"))
        {
            code = rest;
        } else if parenthesized && code.starts_with(['\r', '\n']) {
            code = &code[1..];
        } else if parenthesized && code.starts_with('#') {
            code = code.find('\n').map_or("", |end| &code[end..]);
        } else {
            return code;
        }
    }
}

// The release setter that a reflective send names literally and calls with a value.
// An escaped name is reported as "release" because this lexer does not decode it.
fn reflective_setter(code: &str) -> Option<&'static str> {
    let rest = ["send", "__send__", "public_send"]
        .into_iter()
        .find_map(|name| code.strip_prefix(name))?;
    let argument = skip_blank(rest, false);
    let (argument, parenthesized) = match argument.strip_prefix('(') {
        Some(inner) => (skip_blank(inner, true), true),
        None => (argument, false),
    };
    let symbol = argument.strip_prefix(':');
    let literal = symbol.unwrap_or(argument);
    let (name, tail) = if literal.starts_with(['"', '\'']) {
        let quote = literal.as_bytes()[0] as char;
        literal[1..].split_once(quote)?
    } else if symbol.is_some() {
        let end = literal
            .find(|c: char| !identifier_char(c))
            .unwrap_or(literal.len());
        literal.split_at(end)
    } else if argument.starts_with('%') {
        let (percent, consumed) = percent_opener(argument.as_bytes(), "")?;
        argument[consumed..].split_once(percent.close as char)?
    } else {
        return None;
    };
    // A send without further arguments is a getter read.
    if !skip_blank(tail, parenthesized).starts_with(',') {
        return None;
    }
    if name.contains('\\') {
        return Some("release");
    }
    RELEASE_SETTERS.into_iter().find(|setter| *setter == name)
}

// Lex the subset used by formula declarations and retain original byte offsets for edits.
// Carry literal state across lines so their contents cannot supply declarations.
fn ruby_lines(source: &str) -> Result<(Vec<CodeLine<'_>>, bool)> {
    let mut result: Vec<CodeLine<'_>> = Vec::new();
    let mut quote = None;
    let mut percent: Option<PercentLiteral> = None;
    let mut regex_class = None;
    let mut block_comment = false;
    let mut heredocs: VecDeque<Heredoc<'_>> = VecDeque::new();
    let mut heredoc_start = None;
    let mut brace_depth = 0usize;
    let mut paren_depth = 0usize;
    let mut bracket_depth = 0usize;
    let mut local_scopes = LocalScopes {
        lexical: vec![BTreeSet::new()],
        ..LocalScopes::default()
    };
    let mut block_parameters: Option<BlockParameters> = None;
    let mut in_parameters = false;
    let mut bare_parameters = false;
    let mut parameter_expected = false;
    let mut parameter_bracket_depth = 0usize;
    let mut parameter_brace_depth = 0usize;
    let mut parameter_paren_depth = 0usize;
    let mut data_marker = false;
    for (index, (start, raw_line)) in lines(source).enumerate() {
        let line = raw_line.strip_suffix('\r').unwrap_or(raw_line);
        if let Some(heredoc) = heredocs.front() {
            let body_start = *heredoc_start.get_or_insert(start);
            let candidate = if heredoc.indented {
                line.trim_start_matches([' ', '\t'])
            } else {
                line
            };
            if candidate == heredoc.tag {
                if heredoc.interpolated {
                    if let Some(opener) = result.last_mut() {
                        let (base_use, decl) =
                            unmodeled_base_in_heredoc(&source[body_start..start]);
                        opener.other_base_use |= base_use;
                        if opener.heredoc_declaration.is_none() {
                            opener.heredoc_declaration = decl;
                        }
                    }
                }
                heredoc_start = None;
                heredocs.pop_front();
            }
            continue;
        }
        let marker = line.split([' ', '\t']).next();
        if block_comment {
            if marker == Some("=end") {
                block_comment = false;
            }
            continue;
        }
        let continued_literal = quote.is_some() || percent.is_some() || regex_class.is_some();
        if !continued_literal && line == "__END__" {
            data_marker = true;
            break;
        }
        if !continued_literal && marker == Some("=begin") {
            block_comment = true;
            continue;
        }
        let mut end = line.len();
        let line_brace_depth = brace_depth;
        let line_paren_depth = paren_depth;
        let line_bracket_depth = bracket_depth;
        let line_end = start + raw_line.len();
        let next_line = line_end + usize::from(line_end < source.len());
        let bytes = &source.as_bytes()[start..next_line];
        let continued_parameters = in_parameters || bare_parameters;
        let def_header = (!continued_literal && !continued_parameters)
            .then_some(line)
            .map(str::trim_start)
            .and_then(|code| code.strip_prefix("def"))
            .filter(|rest| rest.starts_with([' ', '\t']));
        let parameter_list_start = def_header.and_then(|header| {
            let (method, tail) = header.split_once('(')?;
            let method = method.trim();
            (!method.is_empty() && !method.contains(char::is_whitespace))
                .then_some(line.len() - tail.len() - 1)
        });
        let bare_parameter_start = def_header
            .filter(|_| parameter_list_start.is_none())
            .and_then(|header| {
                let (_, tail) = header.trim_start().split_once(char::is_whitespace)?;
                let tail = tail.trim_start();
                formal_parameter(tail)?;
                Some(line.len() - tail.len())
            });
        let mut method_locals = BTreeSet::new();
        let dependency = !continued_literal && dependency_tail(line.trim_start()).is_some();
        let mut dependency_brackets = 0usize;
        let mut dependency_splat = false;
        let mut escaped_dependency = false;
        let mut base_assignment = false;
        let mut other_base_use = false;
        let mut separators = Vec::new();
        let mut block_keywords = Vec::new();
        let mut has_expression_opener = false;
        let mut endless_body_start = None;
        let mut parameter_list_end = None;
        let mut resumed_at = None;
        let mut inline_declaration = None;
        let mut version_call = false;
        let mut sha_call = false;
        let mut block_parameter_start = None;
        // End of the last character, percent, or regex literal, which is always an operand.
        let mut character_end = None;
        let first_token = line.len() - line.trim_start().len();
        let mut i = 0;
        while i < bytes.len() {
            let byte = bytes[i];
            if bytes[i..].starts_with(b"#{")
                && (quote.is_some_and(|delimiter| delimiter != b'\'')
                    || percent.as_ref().is_some_and(|literal| literal.interpolated)
                    || regex_class.is_some())
            {
                // Keep interpolation contents from changing the enclosing literal state.
                let body = &bytes[i + 2..];
                let end = body
                    .iter()
                    .position(|byte| matches!(*byte, b'}' | b'"' | b'\'' | b'`' | b'{' | b'#'));
                let Some(end) = end.filter(|&end| body[end] == b'}') else {
                    return Err("unsupported Ruby interpolation".to_string());
                };
                let expression = &line[i + 2..i + 2 + end];
                other_base_use |= unmodeled_base_expression(expression);
                if inline_declaration.is_none() {
                    inline_declaration = interpolated_declaration(expression);
                }
                i += end + 3;
                continue;
            }
            if let Some(in_class) = &mut regex_class {
                match byte {
                    b'\\' => {
                        i += 2;
                        continue;
                    }
                    b'[' => *in_class = true,
                    b']' => *in_class = false,
                    b'/' if !*in_class => {
                        regex_class = None;
                        while bytes.get(i + 1).is_some_and(u8::is_ascii_lowercase) {
                            i += 1;
                        }
                        character_end = Some(i + 1);
                    }
                    _ => {}
                }
            } else if let Some(literal) = &mut percent {
                if byte == literal.close {
                    literal.depth -= 1;
                    if literal.depth == 0 {
                        percent = None;
                        character_end = Some(i + 1);
                    }
                } else if byte == b'\\' {
                    escaped_dependency |= dependency;
                    i += 2;
                    continue;
                } else if byte == literal.open {
                    literal.depth += 1;
                }
            } else if let Some(delimiter) = quote {
                if byte == delimiter {
                    quote = None;
                } else if byte == b'\\' {
                    escaped_dependency |= dependency;
                    i += 2;
                    continue;
                }
            } else {
                resumed_at.get_or_insert(i);
                if matches!(byte, b'B' | b'c' | b'r') && !line[..i].ends_with(identifier_char) {
                    let name = line[i..]
                        .split(|c| !identifier_char(c))
                        .next()
                        .unwrap_or("");
                    if name == "BASE" {
                        // Other uses can hide writes in Ruby syntax this lexer does not model.
                        let allowed = !continued_literal
                            && i == first_token
                            && base_assignment_value(&line[i..]).is_some();
                        base_assignment |= allowed;
                        other_base_use |= !allowed;
                    } else {
                        other_base_use |= constant_write_api(name);
                    }
                }
                if matches!(byte, b's' | b'_' | b'p')
                    && !line[..i]
                        .ends_with(|c: char| c.is_alphanumeric() || matches!(c, '_' | '@' | '$'))
                {
                    if let Some(name) = reflective_setter(&source[start + i..]) {
                        return Err(format!("reflective {name} declarations are unsupported"));
                    }
                }
                if bare_parameter_start == Some(i) {
                    bare_parameters = true;
                    parameter_expected = true;
                    parameter_brace_depth = brace_depth;
                    parameter_paren_depth = paren_depth;
                }
                if parameter_expected && !byte.is_ascii_whitespace() && byte != b'#' {
                    let locals = if continued_parameters {
                        local_scopes.lexical.last_mut().unwrap()
                    } else {
                        &mut method_locals
                    };
                    locals.extend(formal_parameter(&line[i..]));
                    parameter_expected = false;
                }
                if let Some((pipe, opener)) = block_parameter_start.filter(|&(pipe, _)| pipe == i) {
                    block_parameter_start = None;
                    let empty = line[pipe..].starts_with("||");
                    if !empty {
                        local_scopes.parameters.entry(opener).or_default();
                        block_parameters = Some(BlockParameters {
                            opener,
                            nesting: 0,
                            expected: true,
                        });
                    }
                    i += if empty { 2 } else { 1 };
                    continue;
                }
                if let Some(parameters) = block_parameters
                    .as_mut()
                    .filter(|_| i < line.len() && line.is_char_boundary(i))
                {
                    if byte == b'|' && line[i..].starts_with("||") {
                        i += 2;
                        continue;
                    }
                    let locals = local_scopes
                        .parameters
                        .get_mut(&parameters.opener)
                        .ok_or_else(|| "unclosed Ruby block parameter list".to_string())?;
                    if parameters.consume(&line[i..], locals) {
                        block_parameters = None;
                        i += 1;
                        continue;
                    }
                    if byte == b';' {
                        i += 1;
                        continue;
                    }
                }
                let code_start = if continued_literal {
                    resumed_at.unwrap_or(i)
                } else {
                    0
                };
                let is_local = |name: &str| {
                    if def_header.is_some() {
                        method_locals.contains(name)
                    } else {
                        local_scopes.lexical.last().unwrap().contains(name)
                            || local_scopes.parameter_is_local(
                                name,
                                start,
                                code_start,
                                &line[..i],
                                &separators,
                                &block_keywords,
                            )
                    }
                };
                match byte {
                    b'?' => {
                        let prefix = &line[..i];
                        let before = prefix.trim_end();
                        if !prefix.ends_with(identifier_char)
                            && character_end != Some(before.len())
                            && !operand_before_operator(before, is_local)
                        {
                            if let Some(len) = ruby_character_len(&line[i + 1..]) {
                                i += 1 + len;
                                character_end = Some(i);
                                continue;
                            }
                        }
                    }
                    // $', $" and $` are globals whose punctuation does not open a literal.
                    b'$' if matches!(bytes.get(i + 1), Some(b'\'' | b'"' | b'`')) => {
                        i += 2;
                        continue;
                    }
                    b'\'' | b'"' | b'`' => quote = Some(byte),
                    b'(' => {
                        if parameter_list_start == Some(i) && !in_parameters {
                            in_parameters = true;
                            parameter_expected = true;
                            parameter_brace_depth = brace_depth;
                            parameter_paren_depth = paren_depth;
                        }
                        paren_depth += 1;
                    }
                    b')' => {
                        if paren_depth == 0 {
                            return Err("unexpected closing Ruby parenthesis".to_string());
                        }
                        paren_depth -= 1;
                        if in_parameters && paren_depth == parameter_paren_depth {
                            in_parameters = false;
                            parameter_list_end = Some(i + 1);
                        }
                    }
                    b'[' => {
                        bracket_depth += 1;
                        if in_parameters || bare_parameters {
                            parameter_bracket_depth += 1;
                        }
                        if dependency {
                            dependency_brackets += 1;
                        }
                    }
                    b']' => {
                        if bracket_depth == 0 {
                            return Err("unexpected closing Ruby bracket".to_string());
                        }
                        bracket_depth -= 1;
                        if in_parameters || bare_parameters {
                            parameter_bracket_depth = parameter_bracket_depth.saturating_sub(1);
                        }
                        if dependency {
                            dependency_brackets = dependency_brackets.saturating_sub(1);
                        }
                    }
                    b'*' if dependency => dependency_splat = true,
                    b',' if (in_parameters && paren_depth == parameter_paren_depth + 1
                        || bare_parameters && paren_depth == parameter_paren_depth)
                        && parameter_bracket_depth == 0
                        && brace_depth == parameter_brace_depth =>
                    {
                        parameter_expected = true;
                    }
                    b';' if (paren_depth == line_paren_depth
                        && brace_depth == line_brace_depth)
                        || (has_expression_opener
                            && closes_block(
                                line[i + 1..].split([';', '#']).next().unwrap_or("").trim(),
                            )) =>
                    {
                        if bare_parameters
                            && paren_depth == parameter_paren_depth
                            && parameter_bracket_depth == 0
                            && brace_depth == parameter_brace_depth
                        {
                            bare_parameters = false;
                        }
                        separators.push(i);
                    }
                    b'=' if block_parameters.is_none()
                        && !matches!(bytes.get(i + 1), Some(b'=' | b'>' | b'~')) =>
                    {
                        if continued_parameters
                            && parameter_list_end.is_some_and(|end| line[end..i].trim().is_empty())
                        {
                            endless_body_start = Some(i + 1);
                        } else if let Some(header) =
                            def_header.filter(|_| paren_depth == 0 && endless_body_start.is_none())
                        {
                            let header = &header[..i - (line.len() - header.len())];
                            let method = header.split('(').next().unwrap_or("").trim();
                            if method.split_ascii_whitespace().count() == 1
                                && separators.is_empty()
                                && matches!(bytes[i - 1], b' ' | b'\t' | b')')
                            {
                                endless_body_start = Some(i + 1);
                            }
                        } else if def_header.is_some() {
                            method_locals.extend(assignment_local(&line[..i]));
                        } else if let Some(name) = assignment_local(&line[..i]) {
                            if !local_scopes.parameter_is_local(
                                name,
                                start,
                                code_start,
                                &line[..i],
                                &separators,
                                &block_keywords,
                            ) {
                                local_scopes.lexical.last_mut().unwrap().insert(name);
                            }
                        }
                    }
                    b'{' => {
                        brace_depth += 1;
                        local_scopes.braces.push(start + i);
                        let tail = line[i + 1..].trim_start();
                        if tail.starts_with('|') {
                            block_parameter_start = Some((line.len() - tail.len(), start + i));
                        }
                    }
                    b'}' => {
                        if brace_depth == 0 {
                            return Err("unexpected closing Ruby brace".to_string());
                        }
                        brace_depth -= 1;
                        if let Some(opener) = local_scopes.braces.pop() {
                            local_scopes.parameters.remove(&opener);
                        }
                    }
                    b'/' if character_end != Some(line[..i].trim_end().len())
                        && regex_opener(&line[..i], &bytes[i + 1..], is_local) =>
                    {
                        regex_class = Some(false);
                    }
                    b'%' if (i == 0
                        || bytes[i - 1].is_ascii_whitespace()
                        || b"(,=[{;+-*/<>&|^!~?:".contains(&bytes[i - 1]))
                        && character_end != Some(line[..i].trim_end().len())
                        && !operand_before_operator(line[..i].trim_end(), is_local) =>
                    {
                        if let Some((literal, consumed)) = percent_opener(&bytes[i..], &line[..i]) {
                            percent = Some(literal);
                            i += consumed;
                            continue;
                        }
                    }
                    b'#' => {
                        end = i;
                        break;
                    }
                    b'<' if bytes[i..].starts_with(b"<<")
                        && heredoc_position(&line[..i], &bytes[i + 2..])
                        && character_end != Some(line[..i].trim_end().len())
                        && !operand_before_operator(line[..i].trim_end(), is_local) =>
                    {
                        if let Some((heredoc, consumed)) = heredoc_opener(&line[i..]) {
                            heredocs.push_back(heredoc);
                            i += consumed;
                            continue;
                        }
                    }
                    b'u' | b'd'
                        if i != first_token
                            && i > 0
                            && (bytes[i - 1] == b'.'
                                || (!bytes[i - 1].is_ascii_alphanumeric()
                                    && !matches!(bytes[i - 1], b'_' | b':' | b'@'))
                                || line[..i].ends_with("::"))
                            && inline_formula_declaration(&line[i..]).is_some() =>
                    {
                        inline_declaration = inline_formula_declaration(&line[i..]);
                    }
                    b'v' | b's'
                        if i == 0
                            || bytes[i - 1] == b'.'
                            || (!bytes[i - 1].is_ascii_alphanumeric()
                                && !matches!(bytes[i - 1], b'_' | b':' | b'@'))
                            || line[..i].ends_with("::") =>
                    {
                        if byte == b'v' && setter_call(&line[i..], &source[next_line..], "version")
                        {
                            version_call = true;
                        } else if byte == b's'
                            && setter_call(&line[i..], &source[next_line..], "sha256")
                        {
                            sha_call = true;
                            if i != first_token {
                                inline_declaration = Some("sha256");
                            }
                        }
                    }
                    b'i' | b'u' | b'c' | b'b' | b'w'
                        if expression_opener(&line[..i], &line[i..]) =>
                    {
                        let first = line[i..].split([' ', '\t', '(']).next().unwrap_or("");
                        block_keywords.push((
                            i,
                            BlockKeyword::Expression {
                                loop_header: matches!(first, "while" | "until"),
                            },
                        ));
                        has_expression_opener = true;
                    }
                    b'e' if (i == 0
                        || bytes[i - 1].is_ascii_whitespace()
                        || b";)]}".contains(&bytes[i - 1]))
                        && closes_block(&line[i..]) =>
                    {
                        block_keywords.push((i, BlockKeyword::End));
                    }
                    b'd' if i > 0
                        && bytes[i - 1].is_ascii_whitespace()
                        && line[i..].strip_prefix("do").is_some_and(|tail| {
                            tail.is_empty() || tail.starts_with([' ', '\t', ';', '|', '#'])
                        }) =>
                    {
                        block_keywords.push((i, BlockKeyword::Do));
                        let tail = line[i + 2..].trim_start();
                        if tail.starts_with('|') {
                            block_parameter_start = Some((line.len() - tail.len(), start + i));
                        }
                    }
                    _ => {}
                }
            }
            i += 1;
        }
        if bare_parameters
            && !parameter_expected
            && paren_depth == parameter_paren_depth
            && parameter_bracket_depth == 0
            && brace_depth == parameter_brace_depth
            && quote.is_none()
            && percent.is_none()
            && regex_class.is_none()
        {
            bare_parameters = false;
        }
        if !in_parameters && !bare_parameters {
            parameter_paren_depth = 0;
        }
        if !continued_literal || resumed_at.is_some_and(|offset| offset < end) {
            let declaration_line = if continued_literal { "" } else { line };
            let code = if continued_literal {
                ""
            } else {
                line[..end].trim()
            };
            let body_start = endless_body_start.unwrap_or(if continued_literal {
                resumed_at.unwrap_or(end)
            } else {
                0
            });
            let events = block_events(&line[..end], body_start, &separators, &block_keywords);
            let events = if continued_parameters && endless_body_start.is_some() {
                let header_end = parameter_list_end.unwrap();
                let header_separators = separators.partition_point(|&offset| offset < header_end);
                let mut header_events = block_events(
                    &line[..header_end],
                    0,
                    &separators[..header_separators],
                    &block_keywords,
                );
                header_events.push(BlockEvent::Close);
                header_events.extend(events);
                header_events
            } else {
                events
            };
            for event in &events {
                match event {
                    BlockEvent::Alternate => {}
                    BlockEvent::Open(kind) => {
                        let block = LocalBlock::new(*kind, start);
                        local_scopes.blocks.push(block);
                        if matches!(block, LocalBlock::Lexical(_)) {
                            let locals = if endless_body_start.is_none() {
                                std::mem::take(&mut method_locals)
                            } else {
                                BTreeSet::new()
                            };
                            local_scopes.lexical.push(locals);
                        }
                    }
                    BlockEvent::Close => match local_scopes.blocks.pop() {
                        Some(LocalBlock::Lexical(_)) => {
                            local_scopes.lexical.pop();
                        }
                        Some(LocalBlock::Closure(opener)) => {
                            local_scopes.parameters.remove(&opener);
                        }
                        Some(_) => {}
                        None => {
                            return Err("unexpected end without matching block".to_string());
                        }
                    },
                }
            }
            result.push(CodeLine {
                index,
                start,
                line: declaration_line,
                code,
                brace_depth: line_brace_depth,
                events,
                inline_declaration,
                heredoc_declaration: None,
                unsupported_dependency: dependency
                    && (dependency_splat
                        || paren_depth > line_paren_depth
                        || bracket_depth > line_bracket_depth
                        || brace_depth > line_brace_depth
                        || dependency_brackets > 0
                        || quote.is_some()
                        || percent.is_some()
                        || regex_class.is_some()
                        || !heredocs.is_empty()
                        || dependency_tail(code).is_some_and(|tail| {
                            tail.is_empty() || tail.ends_with([',', '\\']) || tail.ends_with("=>")
                        })),
                version_call,
                sha_call,
                escaped_dependency,
                base_assignment: if base_assignment {
                    base_assignment_value(code)
                } else {
                    None
                },
                other_base_use,
            });
        } else if let Some(opener) = result.last_mut() {
            // Interpolation in the middle of a multiline literal has no line of its own.
            opener.inline_declaration = opener.inline_declaration.or(inline_declaration);
        }
    }
    if let Some(heredoc) = heredocs.front() {
        return Err(format!("unterminated Ruby heredoc '{}'", heredoc.tag));
    }
    if quote.is_some() {
        return Err("unterminated Ruby string".to_string());
    }
    if percent.is_some() {
        return Err("unterminated Ruby percent literal".to_string());
    }
    if regex_class.is_some() {
        return Err("unterminated Ruby regex literal".to_string());
    }
    if block_comment {
        return Err("unterminated Ruby block comment".to_string());
    }
    if brace_depth != 0 {
        return Err("unclosed Ruby brace".to_string());
    }
    if paren_depth != 0 {
        return Err("unclosed Ruby parenthesis".to_string());
    }
    if bracket_depth != 0 {
        return Err("unclosed Ruby bracket".to_string());
    }
    if in_parameters || bare_parameters {
        return Err("unclosed Ruby method parameter list".to_string());
    }
    if block_parameters.is_some() {
        return Err("unclosed Ruby block parameter list".to_string());
    }
    if !local_scopes.blocks.is_empty() {
        return Err("unclosed Ruby block".to_string());
    }
    Ok((result, data_marker))
}

// Ruby treats the bytes after its data marker as opaque, even in a UTF-8 formula.
fn formula_text(bytes: &[u8]) -> Result<(&str, &[u8])> {
    match std::str::from_utf8(bytes) {
        Ok(source) => Ok((source, &[])),
        Err(error) => {
            let (valid, trailing) = bytes.split_at(error.valid_up_to());
            let source = std::str::from_utf8(valid).expect("validated UTF-8 prefix");
            let complete_lines = source.rsplit_once('\n').map_or("", |(lines, _)| lines);
            match ruby_lines(complete_lines) {
                Ok((_, true)) => Ok((source, trailing)),
                _ => Err(error.to_string()),
            }
        }
    }
}

fn expression_opener(before: &str, rest: &str) -> bool {
    let separated = before.ends_with([' ', '\t']);
    let before = before.trim_end();
    let expects_expression = before.ends_with(['(', ',', '['])
        || ["=>", "&&", "||"]
            .into_iter()
            .any(|suffix| before.ends_with(suffix))
        || (separated && before.ends_with(['?', ':']))
        || before
            .strip_suffix('=')
            .is_some_and(|lhs| !lhs.ends_with(['=', '!', '<', '>']));
    let starts_with_keyword = |keyword: &str| {
        rest.strip_prefix(keyword)
            .is_some_and(|tail| tail.is_empty() || tail.starts_with([' ', '\t', '(', ';', '#']))
    };
    (expects_expression
        && ["if", "unless", "case", "begin", "while", "until"]
            .into_iter()
            .any(starts_with_keyword))
        || (before
            .strip_suffix("return")
            .is_some_and(|prefix| prefix.is_empty() || prefix.ends_with([' ', '\t']))
            && ["case", "begin"].into_iter().any(starts_with_keyword))
}

fn closes_block(code: &str) -> bool {
    code.strip_prefix("end").is_some_and(|tail| {
        tail.is_empty() || tail.starts_with([' ', '\t', ')', ']', '}', ',', '.', '[', ';', '#'])
    })
}

fn platform_block(statement: &str) -> Option<BlockFrame> {
    let (name, tail) = statement.split_once([' ', '\t'])?;
    if tail.trim_start_matches([' ', '\t']) != "do" {
        return None;
    }
    if !matches!(name, "on_macos" | "on_linux" | "on_arm" | "on_intel") {
        return None;
    }
    platform_selector(name)
}

fn platform_selector(name: &str) -> Option<BlockFrame> {
    let (os, arch) = match name {
        "on_macos" | "OS.mac?" => (Some(TargetOs::Macos), None),
        "on_linux" | "OS.linux?" => (Some(TargetOs::Linux), None),
        "on_arm" | "Hardware::CPU.arm?" => (None, Some(TargetArch::Arm64)),
        "on_intel" | "Hardware::CPU.intel?" => (None, Some(TargetArch::X86_64)),
        _ => return None,
    };
    Some(BlockFrame { os, arch })
}

fn platform_condition(statement: &str) -> Option<BlockFrame> {
    let tail = statement.strip_prefix("if")?;
    if !tail.starts_with([' ', '\t', '(']) {
        return None;
    }
    let condition = tail.trim();
    let mut condition = condition
        .strip_suffix(" then")
        .unwrap_or(condition)
        .trim_end();
    while let Some(inner) = condition
        .strip_prefix('(')
        .and_then(|inner| inner.strip_suffix(')'))
    {
        // Each iteration consumes a pair and adjacent whitespace. The exact
        // selector match below rules out any leftover parentheses or operators.
        condition = inner.trim();
    }
    match condition {
        "OS.mac?" | "OS.linux?" | "Hardware::CPU.arm?" | "Hardware::CPU.intel?" => {
            platform_selector(condition)
        }
        _ => None,
    }
}

// Keep the class name from this statement, even when it follows a semicolon.
fn statement_block<'a>(statement: &'a str, first: &str) -> BlockKind<'a> {
    if let Some(name) = formula_class_name(statement) {
        BlockKind::Formula(name)
    } else if matches!(first, "class" | "module" | "def") {
        BlockKind::LexicalScope
    } else if let Some(frame) = platform_condition(statement) {
        BlockKind::Platform(frame)
    } else {
        BlockKind::Other
    }
}

fn block_events_segment<'a>(
    line: &'a str,
    start: usize,
    end: usize,
    keywords: &[(usize, BlockKeyword)],
    events: &mut Vec<BlockEvent<'a>>,
) {
    let untrimmed = &line[start..end];
    let statement = untrimmed.trim();
    let statement_start = end - untrimmed.trim_start().len();
    let first = statement.split([' ', '\t', '(']).next().unwrap_or("");
    let keyword = statement
        .split(|c| !identifier_char(c))
        .next()
        .unwrap_or("");
    if matches!(keyword, "else" | "elsif" | "rescue" | "ensure") {
        events.push(BlockEvent::Alternate);
    }
    let mut loop_header = matches!(first, "while" | "until" | "for");
    if loop_header
        || matches!(
            first,
            "class" | "module" | "def" | "if" | "unless" | "case" | "begin"
        )
    {
        events.push(BlockEvent::Open(statement_block(statement, first)));
    }

    for &(offset, keyword) in keywords {
        if offset < statement_start {
            continue;
        }
        match keyword {
            BlockKeyword::Expression {
                loop_header: expression_loop,
            } if offset > statement_start => {
                events.push(BlockEvent::Open(BlockKind::Other));
                loop_header |= expression_loop;
            }
            BlockKeyword::Do if loop_header => loop_header = false,
            // A declaration such as `def end` uses the keyword as its name.
            BlockKeyword::Do if line[statement_start..offset].trim_end() != "def" => {
                let kind = platform_block(statement)
                    .map_or(BlockKind::Closure(offset), BlockKind::Platform);
                events.push(BlockEvent::Open(kind));
            }
            BlockKeyword::End if line[statement_start..offset].trim_end() != "def" => {
                events.push(BlockEvent::Close)
            }
            _ => {}
        }
    }
}

fn block_events<'a>(
    line: &'a str,
    mut start: usize,
    separators: &[usize],
    keywords: &[(usize, BlockKeyword)],
) -> Vec<BlockEvent<'a>> {
    let mut events = Vec::new();
    let mut kw_idx = 0;
    let body_start = start;
    for end in separators
        .iter()
        .copied()
        .filter(|&end| end >= body_start)
        .chain(std::iter::once(line.len()))
    {
        let kw_end = kw_idx + keywords[kw_idx..].partition_point(|&(offset, _)| offset < end);
        block_events_segment(line, start, end, &keywords[kw_idx..kw_end], &mut events);
        kw_idx = kw_end;
        start = end + 1;
    }
    events
}

fn dependency_tail(code: &str) -> Option<&str> {
    let code = code.strip_prefix("self.").unwrap_or(code);
    let tail = code.strip_prefix("depends_on")?;
    (tail.is_empty() || tail.starts_with([' ', '\t', '(', '#', '\\']))
        .then(|| tail.trim_start().trim_end_matches([' ', '\t', ';']))
}

fn depends_on_os(code: &str) -> Option<Result<TargetOs>> {
    let tail = dependency_tail(code)?;
    let args = tail
        .strip_prefix('(')
        .map_or(tail, |args| args.strip_suffix(')').unwrap_or(args).trim());
    match args {
        ":macos" | ":\"macos\"" | ":'macos'" => Some(Ok(TargetOs::Macos)),
        ":linux" | ":\"linux\"" | ":'linux'" => Some(Ok(TargetOs::Linux)),
        _ if mentions_platform_requirement(args) && arch_dependency_arguments(code).is_none() => {
            Some(Err("unsupported depends_on platform constraint".to_string()))
        }
        _ => None,
    }
}

// Refuse platform requirements written in a form the line parser cannot evaluate.
fn mentions_platform_requirement(args: &str) -> bool {
    ["arch", "macos", "linux"].into_iter().any(|name| {
        args.match_indices(name).any(|(start, matched)| {
            let (prefix, suffix) = (&args[..start], &args[start + matched.len()..]);
            let symbol = prefix.trim_end_matches(['\'', '"']).ends_with(':')
                && !suffix.starts_with(identifier_char);
            let keyword = !prefix.ends_with(identifier_char)
                && suffix.trim_start_matches(['\'', '"']).starts_with(':');
            symbol || keyword
        })
    })
}

fn arch_dependency_arguments(code: &str) -> Option<&str> {
    let tail = dependency_tail(code)?;
    let parenthesized = tail.starts_with('(');
    let arguments = tail.strip_prefix('(').map_or(tail, str::trim_start);
    let braced = parenthesized && arguments.starts_with('{');
    let arguments = if braced {
        arguments[1..].trim_start()
    } else {
        arguments
    };
    let value = ["arch:", "\"arch\":", "'arch':"]
        .into_iter()
        .find_map(|key| arguments.strip_prefix(key))
        .or_else(|| {
            [":arch", ":\"arch\"", ":'arch'"]
                .into_iter()
                .find_map(|key| arguments.strip_prefix(key))?
                .trim_start()
                .strip_prefix("=>")
        })?;
    let value = value.trim_start();
    let value = if parenthesized {
        value.strip_suffix(')').map_or("", str::trim_end)
    } else {
        value
    };
    let value = if braced {
        value.strip_suffix('}').map_or("", str::trim_end)
    } else {
        value
    };
    Some(value)
}

fn depends_on_arch(code: &str) -> Result<Option<TargetArch>> {
    let Some(value) = arch_dependency_arguments(code) else {
        return Ok(None);
    };
    match value {
        ":x86_64" => Ok(Some(TargetArch::X86_64)),
        ":arm64" => Ok(Some(TargetArch::Arm64)),
        _ => Err("unsupported depends_on arch constraint".to_string()),
    }
}

fn verify_block_binding(asset: &str, os: Option<TargetOs>, arch: Option<TargetArch>) -> Result<()> {
    let lower = asset.to_ascii_lowercase();
    let all_tokens: Vec<&str> = lower.split(['-', '.', '_']).collect();

    let is_macos = all_tokens
        .iter()
        .any(|t| matches!(*t, "darwin" | "macos" | "osx"));
    let is_linux = all_tokens.iter().any(|t| *t == "linux");
    let is_arm64 = all_tokens.iter().any(|t| matches!(*t, "aarch64" | "arm64"));
    let separator = |byte| matches!(byte, b'.' | b'_' | b'-');
    let is_x86_64 = all_tokens.contains(&"amd64")
        || lower.match_indices("x86_64").any(|(start, token)| {
            let end = start + token.len();
            (start == 0 || separator(lower.as_bytes()[start - 1]))
                && (end == lower.len() || separator(lower.as_bytes()[end]))
        });

    if is_macos && is_linux {
        return Err(format!(
            "archive '{}' ambiguously names both macOS and Linux",
            asset
        ));
    }
    if is_arm64 && is_x86_64 {
        return Err(format!(
            "archive '{}' ambiguously names both arm64 and x86_64",
            asset
        ));
    }

    match os {
        None => return Err(format!("archive '{asset}' has no enclosing OS constraint")),
        Some(TargetOs::Macos) if !is_macos || is_linux => {
            return Err(format!(
                "archive '{}' does not match enclosing on_macos block",
                asset
            ));
        }
        Some(TargetOs::Linux) if !is_linux || is_macos => {
            return Err(format!(
                "archive '{}' does not match enclosing on_linux block",
                asset
            ));
        }
        _ => {}
    }

    match arch {
        None => {
            return Err(format!(
                "archive '{asset}' has no enclosing architecture constraint"
            ))
        }
        Some(TargetArch::Arm64) if !is_arm64 || is_x86_64 => {
            return Err(format!(
                "archive '{}' does not match enclosing arm64 block",
                asset
            ));
        }
        Some(TargetArch::X86_64) if !is_x86_64 || is_arm64 => {
            return Err(format!(
                "archive '{}' does not match enclosing x86_64 block",
                asset
            ));
        }
        _ => {}
    }

    Ok(())
}

fn versioned_release_base_repo(value: &str) -> Option<&str> {
    let trimmed = value.strip_suffix(".freeze").unwrap_or(value);
    if trimmed == "\"https://getbusbar.com/download/busbar/v#{version}\"" {
        return Some("GetBusbar/busbar");
    }
    if trimmed == "\"https://getbusbar.com/download/busbar-migrate/v#{version}\"" {
        return Some("GetBusbar/busbar-migrate");
    }
    let repo = trimmed
        .strip_prefix("\"https://github.com/")
        .and_then(|url| url.strip_suffix("/releases/download/v#{version}\""))?;
    if repo == "GetBusbar/busbar-migrate" {
        return None;
    }
    repo.split_once('/')
        .filter(|(owner, name)| {
            [owner, name].iter().all(|part| {
                !part.is_empty()
                    && part
                        .bytes()
                        .all(|byte| byte.is_ascii_alphanumeric() || b"_.-".contains(&byte))
            })
        })
        .map(|_| repo)
}

fn approved_release_sources(expected_repos: &[&str]) -> String {
    if expected_repos == ["GetBusbar/busbar"] {
        "GetBusbar/busbar or https://getbusbar.com/download/busbar/v#{version}".to_string()
    } else if expected_repos == ["GetBusbar/busbar-migrate"] {
        "https://getbusbar.com/download/busbar-migrate/v#{version}".to_string()
    } else {
        expected_repos.join(" or ")
    }
}

fn approved_release_url(raw_url: &str, expected_repos: &[&str]) -> bool {
    expected_repos.iter().any(|repo| {
        let github_ok = *repo != "GetBusbar/busbar-migrate"
            && raw_url
                .strip_prefix("https://github.com/")
                .and_then(|rest| rest.strip_prefix(repo))
                .and_then(|rest| rest.strip_prefix("/releases/download/v#{version}/"))
                .is_some_and(|tail| !tail.is_empty() && !tail.contains('/'));
        let download_ok = (*repo == "GetBusbar/busbar"
            && raw_url
                .strip_prefix("https://getbusbar.com/download/busbar/v#{version}/")
                .is_some_and(|tail| !tail.is_empty() && !tail.contains('/')))
            || (*repo == "GetBusbar/busbar-migrate"
                && raw_url
                    .strip_prefix("https://getbusbar.com/download/busbar-migrate/v#{version}/")
                    .is_some_and(|tail| !tail.is_empty() && !tail.contains('/')));
        github_ok || download_ok
    })
}

fn live_tap_identity(
    root: &Root,
    input: &std::fs::File,
    path: &Path,
) -> Option<(&'static str, &'static str)> {
    use std::os::unix::fs::MetadataExt;

    if let Ok(target) = input.metadata() {
        let target_id = (target.dev(), target.ino());
        for (rel, class_name, repo) in [
            ("Formula/busbar.rb", "Busbar", "GetBusbar/busbar"),
            ("Formula/busbar-lite.rb", "BusbarLite", "GetBusbar/busbar"),
            (
                "Formula/busbar-migrate.rb",
                "BusbarMigrate",
                "GetBusbar/busbar-migrate",
            ),
            (
                "Formula/busbar-admin.rb",
                "BusbarAdmin",
                "GetBusbar/busbar-cli-admin",
            ),
        ] {
            if let Ok(live) = root.confine(Path::new(rel)) {
                if let Ok(file) = live.open() {
                    if let Ok(meta) = file.metadata() {
                        if (meta.dev(), meta.ino()) == target_id {
                            return Some((class_name, repo));
                        }
                    }
                }
            }
        }
    }
    let mut parts = path
        .components()
        .filter(|c| !matches!(c, std::path::Component::CurDir))
        .rev();
    let file = parts.next()?.as_os_str().to_str()?;
    let cwd_owned;
    let parent = match parts.next().and_then(|c| c.as_os_str().to_str()) {
        Some(p) => p,
        None => {
            cwd_owned = root.resolved_path()?;
            cwd_owned.file_name()?.to_str()?
        }
    };
    if !parent.eq_ignore_ascii_case("Formula") {
        return None;
    }
    if file.eq_ignore_ascii_case("busbar.rb") {
        Some(("Busbar", "GetBusbar/busbar"))
    } else if file.eq_ignore_ascii_case("busbar-lite.rb") {
        Some(("BusbarLite", "GetBusbar/busbar"))
    } else if file.eq_ignore_ascii_case("busbar-migrate.rb") {
        Some(("BusbarMigrate", "GetBusbar/busbar-migrate"))
    } else if file.eq_ignore_ascii_case("busbar-admin.rb") {
        Some(("BusbarAdmin", "GetBusbar/busbar-cli-admin"))
    } else {
        None
    }
}

fn check_ruby_syntax(bytes: &[u8]) -> Result<()> {
    check_ruby_syntax_with_env(bytes, &[])
}

fn check_ruby_syntax_with_env(bytes: &[u8], extra_env: &[(&str, &str)]) -> Result<()> {
    use std::io::Write;
    use std::process::{Command, Stdio};

    let mut cmd = Command::new("ruby");
    cmd.args(["-Ku", "-c", "-"])
        .stdin(Stdio::piped())
        .stdout(Stdio::null())
        .stderr(Stdio::piped());
    for &(key, value) in extra_env {
        cmd.env(key, value);
    }
    let mut child = cmd
        .spawn()
        .map_err(|e| format!("failed to invoke ruby -c: {e}"))?;
    let stdin = child.stdin.take();
    // Feed stdin concurrently while wait_with_output() drains stderr so large
    // parser warnings cannot deadlock the pipe.
    let (write_res, wait_res) = std::thread::scope(|scope| {
        let writer = scope.spawn(move || {
            if let Some(mut stdin) = stdin {
                stdin.write_all(bytes)
            } else {
                Ok(())
            }
        });
        let wait = child.wait_with_output();
        let write = writer
            .join()
            .unwrap_or_else(|_| Err(std::io::Error::other("ruby -c stdin writer panicked")));
        (write, wait)
    });
    let output = wait_res.map_err(|e| format!("failed waiting for ruby -c: {e}"))?;
    if !output.status.success() {
        let detail = String::from_utf8_lossy(&output.stderr);
        let summary = detail.trim();
        return Err(if summary.is_empty() {
            "formula failed Ruby syntax check (ruby -c)".to_string()
        } else {
            format!("formula failed Ruby syntax check: {summary}")
        });
    }
    if let Err(e) = write_res {
        // ruby -c stops reading stdin at __END__ and exits 0; BrokenPipe is expected
        // when a large data section follows __END__.
        if e.kind() != std::io::ErrorKind::BrokenPipe {
            return Err(format!("failed to feed formula to ruby -c: {e}"));
        }
    }
    Ok(())
}

const BUSBAR_APPROVED_REPOS: [&str; 1] = ["GetBusbar/busbar"];
const BUSBAR_MIGRATE_APPROVED_REPOS: [&str; 1] = ["GetBusbar/busbar-migrate"];
const BUSBAR_ADMIN_LIVE_REPOS: [&str; 1] = ["GetBusbar/busbar-cli-admin"];

fn has_versioned_release_path(url: &str) -> bool {
    let path = url.split_once("://").map_or(url, |(_, rest)| {
        rest.find('/').map_or("", |start| &rest[start..])
    });
    path.rsplit_once('/').is_some_and(|(directory, _)| {
        let mut has_version = false;
        for part in directory.split('/') {
            // URL parsers also normalize percent-encoded dots.
            if matches!(part, "." | "..")
                || (part.contains('%')
                    && matches!(
                        part.replace("%2e", ".").replace("%2E", ".").as_str(),
                        "." | ".."
                    ))
            {
                return false;
            }
            has_version |= matches!(part, "#{version}" | "v#{version}");
        }
        has_version
    })
}

const BUSBAR_TARGETS: [(TargetOs, TargetArch); 4] = [
    (TargetOs::Macos, TargetArch::Arm64),
    (TargetOs::Macos, TargetArch::X86_64),
    (TargetOs::Linux, TargetArch::X86_64),
    (TargetOs::Linux, TargetArch::Arm64),
];

impl BlockFrame {
    fn selects(self, os: TargetOs, arch: TargetArch) -> bool {
        self.os.is_none_or(|selected| selected == os)
            && self.arch.is_none_or(|selected| selected == arch)
    }
}

fn extract_slots(
    source: &str,
    target_version: Option<&str>,
    bind_release_urls: bool,
    live_identity: Option<(&'static str, &'static str)>,
) -> Result<Vec<ShaSlot>> {
    let empty = BlockFrame {
        os: None,
        arch: None,
    };
    let mut scopes = vec![(0, empty, false)];
    let mut requirements = Vec::new();
    let mut documented_targets = None;
    let mut lite = false;
    let mut migrate = false;
    let mut package = None;
    let required_class = live_identity.map(|(class_name, _)| class_name);
    let required_repo = live_identity.map(|(_, repo)| repo);
    let mut approved_repos: Option<&[&str]> = required_repo.map(|repo| match repo {
        "GetBusbar/busbar" => &BUSBAR_APPROVED_REPOS[..],
        "GetBusbar/busbar-migrate" => &BUSBAR_MIGRATE_APPROVED_REPOS[..],
        "GetBusbar/busbar-cli-admin" => &BUSBAR_ADMIN_LIVE_REPOS[..],
        _ => unreachable!(),
    });
    let mut seen_formula_class = false;
    let mut scope = 0;
    let mut pending_url: Option<(String, usize)> = None;
    let mut slots: Vec<ShaSlot> = Vec::new();
    let mut slot_scopes = Vec::new();
    let mut seen_assets: BTreeSet<String> = BTreeSet::new();
    let mut formula_scope = None;
    let mut version_seen = false;
    let mut release_base_repo: Option<Option<&str>> = None;
    let mut base_seen = false;
    let mut archive_seen = false;

    for CodeLine {
        index: line_index,
        line,
        code,
        brace_depth,
        events,
        version_call,
        inline_declaration,
        heredoc_declaration,
        unsupported_dependency,
        escaped_dependency,
        base_assignment,
        other_base_use,
        sha_call,
        ..
    } in ruby_lines(source)?.0
    {
        let modeled = scopes[scope].2 && brace_depth == 0;
        if unsupported_dependency {
            return Err("multiline or splatted depends_on arguments are unsupported".to_string());
        }
        if escaped_dependency {
            return Err(
                "escape sequences in quoted depends_on arguments are unsupported".to_string(),
            );
        }
        if other_base_use
            || base_assignment.is_some()
                && (base_seen || !modeled || formula_scope != Some(scope) || archive_seen)
        {
            return Err(
                "formula requires a single BASE assignment in the formula class body".to_string(),
            );
        }
        base_seen |= base_assignment.is_some();
        if (bind_release_urls || approved_repos.is_some())
            && modeled
            && formula_scope == Some(scope)
        {
            version_seen |= version_call && version_value(code).is_some();
            if let Some(value) = base_assignment {
                if !version_seen {
                    return Err("BASE must follow the class-level version declaration".to_string());
                }
                let parsed_repo = versioned_release_base_repo(value);
                if let Some(expected_repos) = approved_repos {
                    if !parsed_repo.is_some_and(|repo| expected_repos.contains(&repo)) {
                        return Err(format!(
                            "BASE must reference the approved GitHub release repository ({})",
                            approved_release_sources(expected_repos)
                        ));
                    }
                }
                release_base_repo = Some(parsed_repo);
            }
        }
        if let Some(name) = inline_declaration {
            return Err(format!(
                "{name} declaration must be on its own line inside a modeled platform block"
            ));
        }
        if let Some(name) = heredoc_declaration {
            return Err(format!(
                "heredoc interpolation may not contain a {name} declaration"
            ));
        }
        if let Some(parsed) = (sha_call || (pending_url.is_some() && code == "sha256"))
            .then(|| sha_line(line))
            .flatten()
        {
            if !modeled {
                return Err(
                    "sha256 declaration is outside modeled formula platform blocks".to_string(),
                );
            }
            let sha_offset = parsed.ok_or_else(|| {
                "formula has a malformed sha256 line (expected 64 lowercase hex digits)".to_string()
            })?;
            let (asset, url_scope) = pending_url
                .take()
                .ok_or_else(|| "sha256 line is not preceded by a url declaration".to_string())?;
            if scope != url_scope {
                return Err("sha256 declaration must share the url's platform scope".to_string());
            }
            if !seen_assets.insert(asset.clone()) {
                return Err(format!("duplicate archive url in formula: '{}'", asset));
            }
            slots.push(ShaSlot {
                line_index,
                sha_offset,
                current_sha: line[sha_offset..sha_offset + 64].to_string(),
                asset,
            });
            slot_scopes.push(scope);
            continue;
        }
        if let Some(parsed) = url_line(line) {
            archive_seen = true;
            let raw_url = parsed.ok_or_else(|| "formula has a malformed url line".to_string())?;
            if pending_url.is_some() {
                return Err("url declaration is missing a matching sha256 line".to_string());
            }
            if !modeled {
                return Err(
                    "url declaration is outside modeled formula platform blocks".to_string()
                );
            }
            let asset = asset_from_url(raw_url, target_version)?;
            if migrate {
                let (_, tail) = raw_url
                    .rsplit_once('/')
                    .ok_or_else(|| format!("url '{raw_url}' has no archive filename"))?;
                if !tail.starts_with("busbar-migrate-#{version}-") || !tail.ends_with(".tar.gz") {
                    return Err(format!(
                        "url '{raw_url}' must reference a versioned busbar-migrate archive (busbar-migrate-#{{version}}-<target>.tar.gz)"
                    ));
                }
            }
            if bind_release_urls || approved_repos.is_some() {
                if raw_url
                    .strip_prefix("#{BASE}/")
                    .is_some_and(|tail| !tail.contains('/'))
                {
                    let Some(Some(repo)) = release_base_repo else {
                        return Err(format!(
                            "archive url '{raw_url}' requires BASE to use #{{version}} in its release path"
                        ));
                    };
                    if let Some(expected_repos) = approved_repos {
                        if !expected_repos.contains(&repo) {
                            return Err(format!(
                                "archive url '{raw_url}' requires BASE to reference the approved GitHub release repository ({})",
                                approved_release_sources(expected_repos)
                            ));
                        }
                    }
                } else if let Some(expected_repos) = approved_repos {
                    if !approved_release_url(raw_url, expected_repos) {
                        return Err(format!(
                            "archive url '{raw_url}' must reference the approved GitHub release repository ({})",
                            approved_release_sources(expected_repos)
                        ));
                    }
                } else if !has_versioned_release_path(raw_url) {
                    return Err(format!(
                        "archive url '{raw_url}' must use #{{version}} in its release path without dot-segments"
                    ));
                }
            }
            pending_url = Some((asset, scope));
            continue;
        }

        let arch = depends_on_arch(code)?;
        let os = depends_on_os(code).transpose()?;
        if arch.is_some() || os.is_some() {
            if !modeled {
                return Err(
                    "platform dependency is outside modeled formula platform blocks".to_string(),
                );
            }
            requirements.push((scope, BlockFrame { os, arch }, code));
        }
        for event in events {
            if pending_url.is_some() {
                return Err("url declaration is missing a matching sha256 line".to_string());
            }
            match event {
                BlockEvent::Alternate if scopes[scope].2 => {
                    return Err(
                        "alternate branches are outside modeled formula platform blocks"
                            .to_string(),
                    );
                }
                BlockEvent::Alternate => {}
                BlockEvent::Close => {
                    if formula_scope == Some(scope) {
                        formula_scope = None;
                        version_seen = false;
                        release_base_repo = None;
                    }
                    scope = scopes[scope].0;
                }
                BlockEvent::Open(kind) => {
                    let (frame, modeled) = match kind {
                        BlockKind::Formula(_) => (empty, scope == 0 && brace_depth == 0),
                        BlockKind::Platform(frame) => (frame, scopes[scope].2 && brace_depth == 0),
                        BlockKind::LexicalScope | BlockKind::Closure(_) | BlockKind::Other => {
                            (empty, false)
                        }
                    };
                    scopes.push((scope, frame, modeled));
                    scope = scopes.len() - 1;
                    if let (true, BlockKind::Formula(class_name)) = (modeled, kind) {
                        if !plain_constant(class_name) {
                            return Err("expected a plain formula class name".to_string());
                        }
                        if seen_formula_class {
                            return Err("multiple formula classes are unsupported".to_string());
                        }
                        seen_formula_class = true;
                        formula_scope = Some(scope);
                        if let Some(expected_class) = required_class {
                            if class_name != expected_class {
                                return Err(format!(
                                    "expected 'class {expected_class} < Formula' for live tap formula"
                                ));
                            }
                        }
                        package = match class_name {
                            "Busbar" => Some("busbar"),
                            "BusbarAdmin" => Some("busbar-admin"),
                            "BusbarLite" => Some("busbar-lite"),
                            "BusbarMigrate" => Some("busbar-migrate"),
                            _ => None,
                        };
                        lite = package == Some("busbar-lite");
                        migrate = package == Some("busbar-migrate");
                        if matches!(package, Some("busbar-lite" | "busbar-migrate")) {
                            let version =
                                target_version.ok_or("companion formula requires a version")?;
                            if compare(&version_tuple(version)?, &["1", "6", "0"]) == Ordering::Less
                            {
                                return Err("companions require Busbar 1.6.0 or later".to_string());
                            }
                        }
                        documented_targets = match class_name {
                            "Busbar" | "BusbarLite" | "BusbarMigrate" => Some(&BUSBAR_TARGETS[..]),
                            "BusbarAdmin" => Some(&BUSBAR_TARGETS[..3]),
                            _ => None,
                        };
                        if required_repo.is_none() {
                            approved_repos = match class_name {
                                "Busbar" | "BusbarLite" => Some(&BUSBAR_APPROVED_REPOS[..]),
                                "BusbarMigrate" => Some(&BUSBAR_MIGRATE_APPROVED_REPOS[..]),
                                "BusbarAdmin" => Some(&BUSBAR_ADMIN_LIVE_REPOS[..]),
                                _ => None,
                            };
                        }
                    }
                }
            }
        }
    }

    if let Some(expected_class) = required_class {
        if !seen_formula_class {
            return Err(format!(
                "expected 'class {expected_class} < Formula' for live tap formula"
            ));
        }
    }
    if pending_url.is_some() {
        return Err("url declaration is missing a matching sha256 line".to_string());
    }
    if slots.is_empty() {
        return Err("formula has no url/sha256 entries".to_string());
    }
    // Resolve inherited selectors without changing them in response to requirements.
    for index in 1..scopes.len() {
        let (parent, frame, _) = scopes[index];
        let inherited = scopes[parent].1;
        if inherited.arch.zip(frame.arch).is_some_and(|(a, b)| a != b) {
            return Err("conflicting architecture selectors in formula block".to_string());
        }
        if inherited.os.zip(frame.os).is_some_and(|(a, b)| a != b) {
            return Err("conflicting OS selectors in formula block".to_string());
        }
        scopes[index].1 = BlockFrame {
            arch: frame.arch.or(inherited.arch),
            os: frame.os.or(inherited.os),
        };
    }

    // Generic formulae describe their targets through explicit selectors.
    let mut explicit_targets = Vec::new();
    for &scope in &slot_scopes {
        if let Some(target) = scopes[scope].1.os.zip(scopes[scope].1.arch) {
            if !explicit_targets.contains(&target) {
                explicit_targets.push(target);
            }
        }
    }
    let supported = documented_targets.unwrap_or(&explicit_targets);
    for &(scope, requirement, declaration) in &requirements {
        for &(os, arch) in supported {
            if scopes[scope].1.selects(os, arch) && !requirement.selects(os, arch) {
                return Err(format!(
                    "platform requirement excludes active target {os:?}/{arch:?}: {declaration}"
                ));
            }
        }
    }

    // Report missing or duplicate targets before a mislabeled archive on that target.
    let mut archive_mismatch = None;
    for (slot, &scope) in slots.iter().zip(&slot_scopes) {
        let frame = scopes[scope].1;
        if documented_targets.is_none() {
            verify_block_binding(&slot.asset, frame.os, frame.arch)?;
            continue;
        }

        let mut selected = supported
            .iter()
            .copied()
            .filter(|&(os, arch)| frame.selects(os, arch));
        let (os, arch) = selected
            .next()
            .ok_or_else(|| format!("archive '{}' has no active documented target", slot.asset))?;
        if lite {
            let expected = match (os, arch) {
                (TargetOs::Macos, TargetArch::Arm64) => "busbar-aarch64-apple-darwin-lite",
                (TargetOs::Macos, TargetArch::X86_64) => "busbar-x86_64-apple-darwin-lite",
                (TargetOs::Linux, TargetArch::Arm64) => "busbar-aarch64",
                (TargetOs::Linux, TargetArch::X86_64) => "busbar-x86_64",
            };
            if slot.asset != expected {
                return Err(format!("incorrect Lite binary {}", slot.asset));
            }
        } else if migrate {
            let ver = target_version
                .ok_or_else(|| "expected exactly one explicit formula version".to_string())?;
            let target = match (os, arch) {
                (TargetOs::Macos, TargetArch::Arm64) => "aarch64-apple-darwin",
                (TargetOs::Macos, TargetArch::X86_64) => "x86_64-apple-darwin",
                (TargetOs::Linux, TargetArch::Arm64) => "aarch64-unknown-linux-gnu",
                (TargetOs::Linux, TargetArch::X86_64) => "x86_64-unknown-linux-gnu",
            };
            let expected = format!("busbar-migrate-{ver}-{target}.tar.gz");
            if slot.asset != expected {
                return Err(format!("incorrect Migrate archive {}", slot.asset));
            }
        } else {
            verify_block_binding(&slot.asset, Some(os), Some(arch))?;
            if let Some(package) = package {
                let cpu = match arch {
                    TargetArch::Arm64 => "aarch64",
                    TargetArch::X86_64 => "x86_64",
                };
                let target = match os {
                    TargetOs::Macos => "apple-darwin",
                    TargetOs::Linux => "unknown-linux-gnu",
                };
                let expected = if package == "busbar-admin" {
                    let version = target_version.ok_or("admin formula requires a version")?;
                    format!("{package}-v{version}-{cpu}-{target}.tar.gz")
                } else {
                    format!("{package}-{cpu}-{target}.tar.gz")
                };
                if slot.asset != expected && archive_mismatch.is_none() {
                    archive_mismatch = Some(format!("expected {expected}, found {}", slot.asset));
                }
            }
        }
        if selected.next().is_some() {
            return Err(format!(
                "archive '{}' selects multiple documented targets",
                slot.asset
            ));
        }
    }
    let targets = if documented_targets.is_some() {
        &BUSBAR_TARGETS[..]
    } else {
        supported
    };
    for &(os, arch) in targets {
        let count = slot_scopes
            .iter()
            .filter(|&&scope| scopes[scope].1.selects(os, arch))
            .count();
        if !supported.contains(&(os, arch)) {
            let excluded = requirements.iter().any(|&(scope, requirement, _)| {
                scopes[scope].1.selects(os, arch) && !requirement.selects(os, arch)
            });
            if count != 0 && !excluded {
                return Err(format!(
                    "archive applies to unsupported platform {os:?}/{arch:?}"
                ));
            }
        } else if count != 1 {
            return Err(format!(
                "expected exactly one archive for {os:?}/{arch:?}, found {count}"
            ));
        }
    }
    if let Some(message) = archive_mismatch {
        return Err(message);
    }
    Ok(slots)
}

/// Validates a formula's `url`/`sha256` architecture bindings without modifying it,
/// returning the bound archive filenames in formula order.
pub fn verify_formula(source: &str) -> Result<Vec<String>> {
    let target_version = formula_version(source)?;
    if let Some(version) = target_version {
        version_tuple(version)?;
    }
    let slots = extract_slots(source, target_version, false, None)?;
    let mut unique_shas: Vec<&str> = slots.iter().map(|s| s.current_sha.as_str()).collect();
    unique_shas.sort_unstable();
    unique_shas.dedup();
    if unique_shas.len() != slots.len() {
        return Err("duplicate checksums: each platform archive has its own sha256".to_string());
    }
    Ok(slots.into_iter().map(|s| s.asset).collect())
}

fn check_checksum_version(
    current_version: Option<&str>,
    expected_version: Option<&str>,
    operation: &str,
) -> Result<()> {
    if let Some(expected) = expected_version {
        version_tuple(expected)?;
        let current = current_version
            .ok_or_else(|| "expected exactly one explicit formula version".to_string())?;
        if current != expected {
            return Err(format!(
                "expected formula version {expected}, found {current}"
            ));
        }
    } else if current_version.is_some() {
        return Err(format!(
            "--expected-version is required for {operation} of a versioned formula"
        ));
    }
    Ok(())
}

fn has_version_token(asset: &str, version: &str) -> bool {
    let delimiter = |byte: u8| matches!(byte, b'-' | b'_' | b'.');
    asset.match_indices(version).any(|(index, _)| {
        let before = &asset[..index];
        let before = before.strip_suffix('v').unwrap_or(before);
        let after = &asset[index + version.len()..];
        // A dot can delimit the archive extension, but cannot split a numeric version.
        let preceding_component = before.strip_suffix('.').and_then(|s| s.bytes().next_back());
        let following_component = after.strip_prefix('.').and_then(|s| s.bytes().next());
        before.bytes().next_back().is_none_or(delimiter)
            && after.bytes().next().is_none_or(delimiter)
            && !preceding_component.is_some_and(|byte| byte.is_ascii_digit())
            && !following_component.is_some_and(|byte| byte.is_ascii_digit())
    })
}

fn check_release_tag(
    target_version: Option<&str>,
    release_tag: Option<&str>,
    slots: &[ShaSlot],
) -> Result<()> {
    let Some(version) = target_version else {
        return if release_tag.is_some() {
            Err("--release-tag requires a versioned formula".to_string())
        } else {
            Ok(())
        };
    };
    let expected = format!("v{version}");
    if let Some(tag) = release_tag {
        if tag != expected {
            return Err(format!("expected release tag {expected}, found {tag}"));
        }
    } else if let Some(slot) = slots
        .iter()
        .find(|slot| !has_version_token(&slot.asset, version))
    {
        return Err(format!(
            "--release-tag {expected} is required because archive '{}' does not embed version {version}",
            slot.asset
        ));
    }
    Ok(())
}

fn checksum_map(checksums: &Checksums) -> Result<&BTreeMap<String, String>> {
    let map = match checksums {
        Checksums::Exact(m) | Checksums::Manifest(m) => m,
    };
    if map.is_empty() {
        return Err("checksums must be 64 lowercase hexadecimal digits".to_string());
    }
    for (asset, sha) in map {
        if matches!(checksums, Checksums::Exact(_)) {
            validate_asset_name(asset)?;
        }
        if !is_sha256(sha) {
            return Err("checksums must be 64 lowercase hexadecimal digits".to_string());
        }
    }
    Ok(map)
}

fn resolve_checksums(
    slots: &[ShaSlot],
    checksums: &Checksums,
    map: &BTreeMap<String, String>,
) -> Result<Vec<String>> {
    if matches!(checksums, Checksums::Exact(_)) {
        let expected_assets: BTreeSet<&str> = slots.iter().map(|s| s.asset.as_str()).collect();
        for asset in map.keys() {
            if !expected_assets.contains(asset.as_str()) {
                return Err(format!(
                    "unexpected archive '{}' not referenced by formula",
                    asset
                ));
            }
        }
    }

    let mut resolved: Vec<String> = Vec::with_capacity(slots.len());
    for slot in slots {
        let sha = map.get(&slot.asset).ok_or_else(|| match checksums {
            Checksums::Exact(_) => format!("missing checksum for archive '{}'", slot.asset),
            Checksums::Manifest(_) => {
                format!(
                    "missing checksum for archive '{}' in checksums file",
                    slot.asset
                )
            }
        })?;
        resolved.push(sha.clone());
    }

    let mut unique: Vec<&String> = resolved.iter().collect();
    unique.sort();
    unique.dedup();
    if unique.len() != resolved.len() {
        return Err("duplicate checksums: each platform archive has its own sha256".to_string());
    }
    Ok(resolved)
}

fn verify_checksums(
    root: &Root,
    path: &Path,
    checksums: &Checksums,
    expected_version: Option<&str>,
    release_tag: Option<&str>,
) -> Result<()> {
    let formula = root.confine(path)?;
    let input = formula.open()?;
    let bytes = formula.read_bytes(&input, MAX_FORMULA_BYTES)?;
    let (source, _) = formula_text(&bytes)?;
    let current_version = formula_version(source)?;
    if let Some(version) = current_version {
        version_tuple(version)?;
    }
    check_checksum_version(
        current_version,
        expected_version,
        "--check-shas verification",
    )?;
    let slots = extract_slots(
        source,
        current_version,
        current_version.is_some(),
        live_tap_identity(root, &input, path),
    )?;
    check_ruby_syntax(&bytes)?;
    check_release_tag(current_version, release_tag, &slots)?;
    let resolved = resolve_checksums(&slots, checksums, checksum_map(checksums)?)?;
    for (slot, expected) in slots.iter().zip(resolved) {
        if slot.current_sha != expected {
            return Err(format!(
                "sha256 mismatch for archive '{}': expected {}, found {}",
                slot.asset, expected, slot.current_sha
            ));
        }
    }
    Ok(())
}

/// Updates a formula under its directory lock. Supply the expected version for
/// checksum-only updates of a versioned formula and the release tag when an
/// archive filename does not contain the target version.
pub fn update(
    root: &Path,
    path: &Path,
    checksums: &Checksums,
    version: Option<&str>,
    expected_version: Option<&str>,
    release_tag: Option<&str>,
) -> Result<()> {
    update_with_temp(
        &Root::open(root)?,
        path,
        checksums,
        version,
        expected_version,
        release_tag,
        None,
    )
}

fn update_with_temp(
    root: &Root,
    path: &Path,
    checksums: &Checksums,
    version: Option<&str>,
    expected_version: Option<&str>,
    release_tag: Option<&str>,
    temporary: Option<&CStr>,
) -> Result<()> {
    if version.is_some() && expected_version.is_some() {
        return Err("--expected-version is only for checksum-only updates".to_string());
    }
    let map = checksum_map(checksums)?;
    let formula = root.confine_for_update(path)?;
    let lock = formula.lock()?;
    let input = formula.open_for_update(&lock)?;
    let bytes = formula.read_bytes(&input, MAX_FORMULA_BYTES)?;
    let (source, trailing) = formula_text(&bytes)?;
    let mut source = source.to_owned();

    let version_span = if let Some(new_ver) = version {
        let span = newer_version_span(&source, new_ver)?
            .ok_or_else(|| "release version must be newer than the formula".to_string())?;
        Some((span, new_ver))
    } else {
        None
    };

    let target_version = match version_span {
        Some((_, new_ver)) => Some(new_ver),
        None => {
            let stored = formula_version(&source)?;
            if let Some(stored) = stored {
                version_tuple(stored)?;
            }
            stored
        }
    };
    if version_span.is_none() {
        check_checksum_version(target_version, expected_version, "checksum-only updates")?;
    }

    let slots = extract_slots(
        &source,
        target_version,
        target_version.is_some(),
        live_tap_identity(root, &input, path),
    )?;
    check_ruby_syntax(&bytes)?;
    check_release_tag(target_version, release_tag, &slots)?;
    let resolved = resolve_checksums(&slots, checksums, map)?;

    let current: Vec<&str> = slots.iter().map(|s| s.current_sha.as_str()).collect();
    if let Some(((start, end), new_ver)) = version_span {
        if resolved.iter().any(|s| current.contains(&s.as_str())) {
            return Err("a new release cannot reuse the previous release's checksums".to_string());
        }
        source.replace_range(start..end, new_ver);
    } else if resolved
        .iter()
        .map(String::as_str)
        .eq(current.iter().copied())
    {
        return formula.sync_parent(false);
    }

    let mut next_slot = slots.iter().zip(resolved.iter()).peekable();
    let mut out = String::with_capacity(source.len());
    for (line_index, line) in source.split('\n').enumerate() {
        if line_index > 0 {
            out.push('\n');
        }
        if let Some(&(slot, new_sha)) = next_slot.peek() {
            if slot.line_index == line_index {
                out.push_str(&line[..slot.sha_offset]);
                out.push_str(new_sha.as_str());
                out.push_str(&line[slot.sha_offset + 64..]);
                next_slot.next();
                continue;
            }
        }
        out.push_str(line);
    }
    let mut out = out.into_bytes();
    out.extend_from_slice(trailing);
    check_ruby_syntax(&out)?;
    formula.replace_locked(&input, &bytes, &out, temporary)
}

/// Runs the tool for `args` (without the program name); Ok holds the text for stdout.
pub fn run(args: &[String]) -> std::result::Result<String, Failure> {
    run_os(args)
}

/// Runs with native path arguments and validates UTF-8 only for text arguments.
pub fn run_os(args: &[impl AsRef<OsStr>]) -> std::result::Result<String, Failure> {
    run_in_os(Path::new("."), args)
}

/// Like `run`, but the formula (and any `--checksums` file) must live under `root`.
pub fn run_in(root: &Path, args: &[String]) -> std::result::Result<String, Failure> {
    run_in_os(root, args)
}

fn text_arg(arg: &OsStr, name: &str) -> std::result::Result<String, Failure> {
    arg.to_str()
        .map(str::to_owned)
        .ok_or_else(|| Failure::Usage(format!("{name} must be valid UTF-8")))
}

fn run_in_os(root: &Path, args: &[impl AsRef<OsStr>]) -> std::result::Result<String, Failure> {
    let mut positional: Vec<OsString> = Vec::new();
    let mut version: Option<String> = None;
    let mut check: Option<String> = None;
    let mut check_shas = false;
    let mut expected_version: Option<String> = None;
    let mut release_tag: Option<String> = None;
    let mut checksums_file = None;
    let mut seen = BTreeSet::new();
    let mut iter = args.iter().map(|arg| arg.as_ref());
    let mut only_positional = false;
    while let Some(arg) = iter.next() {
        if only_positional {
            positional.push(arg.to_owned());
        } else if arg == "--" {
            only_positional = true;
        } else if arg == "-h" || arg == "--help" {
            return Ok(format!("{}\n", USAGE));
        } else if arg.as_bytes().starts_with(b"--") {
            let mut fields = arg.as_bytes().splitn(2, |&byte| byte == b'=');
            let name = text_arg(
                OsStr::from_bytes(fields.next().unwrap_or_default()),
                "option",
            )?;
            if matches!(name.as_str(), "--check-shas" | "--verify") {
                if fields.next().is_some() || check_shas {
                    return Err(Failure::Usage(format!(
                        "{name} takes no value and may be used only once"
                    )));
                }
                check_shas = true;
                continue;
            }
            if !matches!(
                name.as_str(),
                "--version"
                    | "--check-version"
                    | "--checksums"
                    | "--expected-version"
                    | "--release-tag"
            ) {
                return Err(Failure::Usage(format!("unrecognized argument: {name}")));
            }
            if !seen.insert(name.clone()) {
                return Err(Failure::Usage(format!("repeated argument: {name}")));
            }
            let value = fields
                .next()
                .map(OsStr::from_bytes)
                .or_else(|| iter.next().filter(|arg| !arg.as_bytes().starts_with(b"--")))
                .ok_or_else(|| Failure::Usage(format!("{name} expects one argument")))?;
            match name.as_str() {
                "--version" => version = Some(text_arg(value, &name)?),
                "--check-version" => check = Some(text_arg(value, &name)?),
                "--expected-version" => expected_version = Some(text_arg(value, &name)?),
                "--release-tag" => release_tag = Some(text_arg(value, &name)?),
                _ => checksums_file = Some(PathBuf::from(value)),
            }
        } else {
            positional.push(arg.to_owned());
        }
    }
    if positional.is_empty() {
        return Err(Failure::Usage(
            "the following argument is required: formula".to_string(),
        ));
    }
    let formula = PathBuf::from(positional.remove(0));
    if check_shas && (version.is_some() || check.is_some()) {
        return Err(Failure::Usage(
            "--check-shas cannot be combined with --version or --check-version".to_string(),
        ));
    }
    if expected_version.is_some() && (version.is_some() || check.is_some()) {
        return Err(Failure::Usage(
            "--expected-version cannot be combined with --version or --check-version".to_string(),
        ));
    }
    if release_tag.is_some() && check.is_some() {
        return Err(Failure::Usage(
            "--release-tag cannot be combined with --check-version".to_string(),
        ));
    }
    let root = Root::open(root).map_err(Failure::Error)?;
    if let Some(candidate) = check {
        if version.is_some() || checksums_file.is_some() || !positional.is_empty() {
            return Err(Failure::Usage(
                "--check-version cannot update the formula".to_string(),
            ));
        }
        let formula = root.confine(&formula).map_err(Failure::Error)?;
        let input = formula.open().map_err(Failure::Error)?;
        let bytes = formula
            .read_bytes(&input, MAX_FORMULA_BYTES)
            .map_err(Failure::Error)?;
        let (source, _) = formula_text(&bytes).map_err(Failure::Error)?;
        let newer = is_newer(source, &candidate).map_err(Failure::Error)?;
        return Ok(format!("{}\n", if newer { "newer" } else { "current" }));
    }
    let checksums = if let Some(sums_path) = checksums_file {
        if !positional.is_empty() {
            return Err(Failure::Usage(
                "--checksums cannot be combined with explicit ASSET=SHA256 arguments".to_string(),
            ));
        }
        let confined_sums = root.confine(&sums_path).map_err(Failure::Error)?;
        let input = confined_sums.open().map_err(Failure::Error)?;
        let sums = confined_sums
            .read_bytes(&input, MAX_CHECKSUM_BYTES)
            .map_err(Failure::Error)?;
        Checksums::Manifest(parse_checksum_bytes(&sums).map_err(Failure::Error)?)
    } else {
        if positional.is_empty() {
            return Err(Failure::Usage(
                "expected --checksums FILE or ASSET=SHA256 arguments".to_string(),
            ));
        }
        let pairs = positional
            .iter()
            .map(|arg| text_arg(arg, "ASSET=SHA256"))
            .collect::<std::result::Result<Vec<_>, _>>()?;
        Checksums::Exact(parse_asset_pairs(&pairs).map_err(Failure::Error)?)
    };
    if check_shas {
        verify_checksums(
            &root,
            &formula,
            &checksums,
            expected_version.as_deref(),
            release_tag.as_deref(),
        )
        .map_err(Failure::Error)?;
    } else {
        update_with_temp(
            &root,
            &formula,
            &checksums,
            version.as_deref(),
            expected_version.as_deref(),
            release_tag.as_deref(),
            None,
        )
        .map_err(Failure::Error)?;
    }
    Ok(String::new())
}

#[cfg(test)]
mod tests {
    use super::*;
    use std::fs;
    use std::os::unix::fs::{MetadataExt, PermissionsExt};
    use std::sync::atomic::{AtomicU64, Ordering as AtomicOrdering};

    static COUNTER: AtomicU64 = AtomicU64::new(0);

    const MAC_ARM: &str = "busbar-aarch64-apple-darwin.tar.gz";
    const LINUX_INTEL: &str = "busbar-x86_64-unknown-linux-gnu.tar.gz";

    fn hex(c: char) -> String {
        c.to_string().repeat(64)
    }

    fn formula(version: &str, shas: &[String]) -> String {
        format!(
            "class Tap < Formula\n  version \"{}\"\n\n  BASE = \"https://github.com/GetBusbar/busbar/releases/download/v#{{version}}\".freeze\n\n  on_macos do\n    on_arm do\n      url \"#{{BASE}}/{}\"\n      sha256 \"{}\"\n    end\n  end\n  on_linux do\n    on_intel do\n      url \"#{{BASE}}/{}\"\n      sha256 \"{}\"  \n    end\n  end\nend\n",
            version, MAC_ARM, shas[0], LINUX_INTEL, shas[1]
        )
    }

    fn two(a: char, b: char) -> Vec<String> {
        vec![hex(a), hex(b)]
    }

    #[test]
    fn rejects_additional_base_writes() {
        let original = formula("1.0.0", &two('a', 'b'));
        for mutation in [
            "BASE += \"/assets\"",
            "BASE ||= \"/assets\"",
            "BASE &&= \"/assets\"",
            "nil; BASE = \"/assets\"",
            "BASE, other = \"/assets\", nil",
            "self.const_set(:BASE, \"/assets\")",
            "::BASE = \"/assets\"",
            "puts <<~TEXT\n    #{BASE += \"/assets\"}\n  TEXT",
        ] {
            let source = original.replace(".freeze\n", &format!(".freeze\n  {mutation}\n"));
            assert!(verify_formula(&source)
                .unwrap_err()
                .contains("single BASE assignment"));
            assert!(extract_slots(&source, Some("1.0.0"), true, None)
                .unwrap_err()
                .contains("single BASE assignment"));
        }

        let nested = original.replacen(
            "    on_arm do\n",
            "    on_arm do\n      BASE += \"/assets\"\n",
            1,
        );
        assert!(verify_formula(&nested)
            .unwrap_err()
            .contains("single BASE assignment"));
    }

    #[test]
    fn rejects_platform_rescue_and_ensure_clauses() {
        let original = formula("1.0.0", &two('a', 'b'));
        for clause in ["rescue", "ensure"] {
            let source = original.replacen(
                "    end\n  end",
                &format!("    {clause}\n      raise \"boom\"\n    end\n  end"),
                1,
            );
            assert!(verify_formula(&source)
                .unwrap_err()
                .contains("alternate branches"));
        }
    }

    #[test]
    fn rejects_escaped_dependency_symbols_and_strings() {
        let original = formula("1.0.0", &two('a', 'b'));
        for dependency in [r#":"linu\x78""#, r#":"\u006cinux""#, r#""linu\x78""#] {
            let source = original.replace(
                ".freeze\n",
                &format!(".freeze\n  depends_on {dependency}\n"),
            );
            assert!(verify_formula(&source)
                .unwrap_err()
                .contains("escape sequences"));
        }
    }

    fn exact_two(a: char, b: char) -> Checksums {
        let mut map = BTreeMap::new();
        map.insert(MAC_ARM.to_string(), hex(a));
        map.insert(LINUX_INTEL.to_string(), hex(b));
        Checksums::Exact(map)
    }

    fn pair(asset: &str, c: char) -> String {
        format!("{}={}", asset, hex(c))
    }

    struct Dir(PathBuf);

    impl Dir {
        fn new(name: &str) -> Dir {
            let root = std::env::temp_dir();
            fs::create_dir_all(&root).unwrap();
            loop {
                let dir = root.join(format!(
                    "set-shas-{}-{}-{}",
                    name,
                    std::process::id(),
                    COUNTER.fetch_add(1, AtomicOrdering::SeqCst)
                ));
                match fs::create_dir(&dir) {
                    Ok(()) => return Dir(dir),
                    Err(error) if error.kind() == std::io::ErrorKind::AlreadyExists => continue,
                    Err(error) => panic!("could not create {}: {error}", dir.display()),
                }
            }
        }

        fn write(&self, contents: &str) -> PathBuf {
            let path = self.0.join("busbar.rb");
            fs::write(&path, contents).unwrap();
            path
        }

        fn write_named(&self, name: &str, contents: &str) -> PathBuf {
            let path = self.0.join(name);
            fs::write(&path, contents).unwrap();
            path
        }

        fn leftovers(&self) -> Vec<String> {
            fs::read_dir(&self.0)
                .unwrap()
                .map(|e| e.unwrap().file_name().to_string_lossy().into_owned())
                .filter(|n| n != "busbar.rb" && n != ".set-shas.lock")
                .collect()
        }
    }

    impl Drop for Dir {
        fn drop(&mut self) {
            let _ = fs::remove_dir_all(&self.0);
        }
    }

    fn args(items: &[&str]) -> Vec<String> {
        items.iter().map(|s| s.to_string()).collect()
    }

    #[test]
    fn version_tuple_accepts_only_stable_versions() {
        assert_eq!(version_tuple("1.2.3").unwrap(), vec!["1", "2", "3"]);
        assert_eq!(version_tuple("0.0.0").unwrap(), vec!["0", "0", "0"]);
        for bad in [
            "",
            "1",
            "1.2",
            "1.2.3.4",
            "01.2.3",
            "1.02.3",
            "1.2.03",
            "v1.2.3",
            "1.2.3-rc1",
            "1.2.x",
            "1..3",
            " 1.2.3",
        ] {
            assert!(version_tuple(bad).is_err(), "{}", bad);
        }
    }

    #[test]
    fn newer_compares_numerically() {
        let source = formula("1.9.10", &two('a', 'b'));
        assert!(is_newer(&source, "1.10.0").unwrap());
        assert!(is_newer(&source, "2.0.0").unwrap());
        assert!(is_newer(&source, "1.9.11").unwrap());
        assert!(!is_newer(&source, "1.9.10").unwrap());
        assert!(!is_newer(&source, "1.9.9").unwrap());
        assert!(!is_newer(&source, "0.99.99").unwrap());
        assert!(is_newer(&source, "1.9.10-rc1").is_err());
    }

    #[test]
    fn verify_rejects_invalid_explicit_versions() {
        for bad in ["01.5.5".to_string(), format!("{}.5.5", "1".repeat(125))] {
            let source = formula(&bad, &two('a', 'b'));
            assert!(verify_formula(&source).is_err(), "{bad}");
        }
    }

    #[test]
    fn checksum_only_updates_validate_an_explicit_version() {
        let dir = Dir::new("checksum-only-version");
        let original = formula("01.5.5", &two('a', 'b'));
        let path = dir.write(&original);
        assert_eq!(
            update(
                &dir.0,
                &path,
                &exact_two('c', 'd'),
                None,
                Some("1.5.5"),
                Some("v1.5.5")
            )
            .unwrap_err(),
            version_tuple("01.5.5").unwrap_err()
        );
        assert_eq!(fs::read_to_string(&path).unwrap(), original);

        let versionless = original.replace("  version \"01.5.5\"\n", "");
        dir.write(&versionless);
        update(&dir.0, &path, &exact_two('c', 'd'), None, None, None).unwrap();
        assert_eq!(
            fs::read_to_string(path).unwrap(),
            formula("1.5.5", &two('c', 'd')).replace("  version \"1.5.5\"\n", "")
        );
    }

    #[test]
    fn newer_requires_exactly_one_valid_formula_version() {
        let none = "class X < Formula\nend\n";
        assert_eq!(
            is_newer(none, "1.0.0").unwrap_err(),
            "expected exactly one explicit formula version"
        );
        let two_versions = "class X < Formula\n  version \"1.0.0\"\n  version \"1.0.1\"\nend\n";
        assert!(is_newer(two_versions, "2.0.0").is_err());
        let odd = "class X < Formula\n  version \"head\"\nend\n";
        assert_eq!(
            is_newer(odd, "1.0.0").unwrap_err(),
            "formula version 'head' is not MAJOR.MINOR.PATCH"
        );
    }

    #[test]
    fn updates_checksums_by_archive_name_regardless_of_order_and_keeps_formatting() {
        let dir = Dir::new("order");
        let path = dir.write(&formula("1.0.0", &two('a', 'b')));
        let file = path.to_str().unwrap();
        let linux_arg = pair(LINUX_INTEL, 'd');
        let mac_arg = pair(MAC_ARM, 'c');
        // Pass arguments in reverse order of the formula; matching must bind by filename.
        run_in(
            &dir.0,
            &args(&[
                file,
                &linux_arg,
                &mac_arg,
                "--expected-version",
                "1.0.0",
                "--release-tag",
                "v1.0.0",
            ]),
        )
        .unwrap();
        assert_eq!(
            fs::read_to_string(&path).unwrap(),
            formula("1.0.0", &two('c', 'd'))
        );
        assert!(dir.leftovers().is_empty());
    }

    #[test]
    fn updates_from_sha256sums_manifest_ignoring_unrelated_assets() {
        let dir = Dir::new("manifest");
        let path = dir.write(&formula("1.0.0", &two('a', 'b')));
        let sums = dir.write_named(
            "SHA256SUMS",
            &format!(
                "{}  release notes.txt\n\\{}  notes\\nwith\\\\escapes.txt\n{} *./{}\n{}  {}\n",
                hex('f'),
                hex('e'),
                hex('d'),
                LINUX_INTEL,
                hex('c'),
                MAC_ARM,
            ),
        );
        let file = path.to_str().unwrap();
        let sums_str = sums.to_str().unwrap();
        run_in(
            &dir.0,
            &args(&[
                file,
                "--checksums",
                sums_str,
                "--version",
                "1.0.1",
                "--release-tag",
                "v1.0.1",
            ]),
        )
        .unwrap();
        assert_eq!(
            fs::read_to_string(&path).unwrap(),
            formula("1.0.1", &two('c', 'd'))
        );
    }

    #[test]
    fn interpolates_target_version_in_url_filename() {
        let dir = Dir::new("interp");
        let src = format!(
            "class Tap < Formula\n  version \"0.2.3\"\n  BASE = \"https://github.com/GetBusbar/busbar-admin/releases/download/v#{{version}}\".freeze\n\n  on_macos do\n    on_arm do\n      url \"#{{BASE}}/busbar-admin-v#{{version}}-aarch64-apple-darwin.tar.gz\"\n      sha256 \"{}\"\n    end\n  end\n  on_linux do\n    on_intel do\n      depends_on arch: :x86_64 # no arm64\n      url \"#{{BASE}}/busbar-admin-v#{{version}}-x86_64-unknown-linux-gnu.tar.gz\"\n      sha256 \"{}\"\n    end\n  end\nend\n",
            hex('a'),
            hex('b')
        );
        let path = dir.write(&src);
        let file = path.to_str().unwrap();

        // Stale v0.2.3 filenames must fail when bumping to --version 0.2.4.
        let stale_mac = pair("busbar-admin-v0.2.3-aarch64-apple-darwin.tar.gz", 'c');
        let stale_linux = pair("busbar-admin-v0.2.3-x86_64-unknown-linux-gnu.tar.gz", 'd');
        assert!(matches!(
            run_in(
                &dir.0,
                &args(&[file, &stale_mac, &stale_linux, "--version", "0.2.4"])
            ),
            Err(Failure::Error(_))
        ));
        assert_eq!(fs::read_to_string(&path).unwrap(), src);

        // Matching v0.2.4 filenames succeed.
        let new_mac = pair("busbar-admin-v0.2.4-aarch64-apple-darwin.tar.gz", 'c');
        let new_linux = pair("busbar-admin-v0.2.4-x86_64-unknown-linux-gnu.tar.gz", 'd');
        let mismatch = Err(Failure::Error(
            "expected release tag v0.2.4, found v0.2.3".to_string(),
        ));
        assert_eq!(
            run_in(
                &dir.0,
                &args(&[
                    file,
                    &new_mac,
                    &new_linux,
                    "--version",
                    "0.2.4",
                    "--release-tag",
                    "v0.2.3",
                ])
            ),
            mismatch
        );
        assert_eq!(fs::read_to_string(&path).unwrap(), src);
        run_in(
            &dir.0,
            &args(&[file, &new_linux, &new_mac, "--version", "0.2.4"]),
        )
        .unwrap();
        let updated = fs::read_to_string(&path).unwrap();
        assert!(updated.contains("version \"0.2.4\""));
        assert!(updated.contains(&format!("sha256 \"{}\"", hex('c'))));
        assert!(updated.contains(&format!("sha256 \"{}\"", hex('d'))));
        let mut verify = args(&[
            file,
            "--check-shas",
            "--expected-version",
            "0.2.4",
            &new_mac,
            &new_linux,
        ]);
        assert_eq!(run_in(&dir.0, &verify), Ok(String::new()));
        verify.extend(args(&["--release-tag", "v0.2.3"]));
        assert_eq!(run_in(&dir.0, &verify), mismatch);
        *verify.last_mut().unwrap() = "v0.2.4".to_string();
        assert_eq!(run_in(&dir.0, &verify), Ok(String::new()));
    }

    #[test]
    fn archive_version_must_be_a_delimited_token() {
        for asset in [
            "v1.5.6.tar.gz",
            "busbar-1.5.6-aarch64.tar.gz",
            "busbar_v1.5.6.tar.gz",
        ] {
            assert!(has_version_token(asset, "1.5.6"), "{asset}");
        }
        for asset in [
            MAC_ARM,
            "busbar-v11.5.6.tar.gz",
            "busbar-v1.5.60.tar.gz",
            "busbar-v0.1.5.6.tar.gz",
            "busbar-v1.5.6.7.tar.gz",
            "busbarv1.5.6.tar.gz",
            "busbar-v1.5.6rc2.tar.gz",
        ] {
            assert!(!has_version_token(asset, "1.5.6"), "{asset}");
        }
    }

    #[test]
    fn rejects_bare_positional_checksums() {
        let dir = Dir::new("positional");
        let original = formula("1.0.0", &two('a', 'b'));
        let path = dir.write(&original);
        let file = path.to_str().unwrap();
        let (c, d) = (hex('c'), hex('d'));
        let err = run_in(&dir.0, &args(&[file, &c, &d])).unwrap_err();
        match err {
            Failure::Error(msg) => assert!(
                msg.contains("bare positional checksums are not allowed"),
                "{}",
                msg
            ),
            other => panic!("unexpected failure: {:?}", other),
        }
        assert_eq!(fs::read_to_string(&path).unwrap(), original);
    }

    #[test]
    fn rejects_arch_and_os_mismatches_in_formula_blocks() {
        let bad_cases = [
            (
                // x86_64 archive inside on_arm
                format!(
                    "class Tap < Formula\n  version \"1.0.0\"\n  on_macos do\n    on_arm do\n      url \"#{{BASE}}/busbar-x86_64-apple-darwin.tar.gz\"\n      sha256 \"{}\"\n    end\n  end\nend\n",
                    hex('a')
                ),
                "does not match enclosing arm64 block",
            ),
            (
                // aarch64 archive inside on_intel
                format!(
                    "class Tap < Formula\n  version \"1.0.0\"\n  on_macos do\n    on_intel do\n      url \"#{{BASE}}/busbar-aarch64-apple-darwin.tar.gz\"\n      sha256 \"{}\"\n    end\n  end\nend\n",
                    hex('a')
                ),
                "does not match enclosing x86_64 block",
            ),
            (
                // depends_on arch: does not supply an enclosing architecture block
                format!(
                    "class Tap < Formula\n  version \"1.0.0\"\n  on_linux do\n    depends_on arch: :x86_64\n    url \"#{{BASE}}/busbar-aarch64-unknown-linux-gnu.tar.gz\"\n    sha256 \"{}\"\n  end\nend\n",
                    hex('a')
                ),
                "has no enclosing architecture constraint",
            ),
            (
                // linux archive inside on_macos
                format!(
                    "class Tap < Formula\n  version \"1.0.0\"\n  on_macos do\n    on_arm do\n      url \"#{{BASE}}/busbar-aarch64-unknown-linux-gnu.tar.gz\"\n      sha256 \"{}\"\n    end\n  end\nend\n",
                    hex('a')
                ),
                "does not match enclosing on_macos block",
            ),
            (
                // darwin archive inside on_linux
                format!(
                    "class Tap < Formula\n  version \"1.0.0\"\n  on_linux do\n    on_intel do\n      url \"#{{BASE}}/busbar-x86_64-apple-darwin.tar.gz\"\n      sha256 \"{}\"\n    end\n  end\nend\n",
                    hex('a')
                ),
                "does not match enclosing on_linux block",
            ),
        ];
        for (src, expected) in &bad_cases {
            let err = verify_formula(src).expect_err(&format!("expected error for:\n{src}"));
            assert!(
                err.contains(expected),
                "expected {expected:?} in {err:?} for:\n{src}"
            );
        }

        // Verify the documented-target path on the live Formula/busbar.rb catches swapped arm/intel archives.
        let live = include_str!("../../../Formula/busbar.rb");
        let swapped = live
            .replace("busbar-aarch64-apple-darwin.tar.gz", "__SWAP_ARM__")
            .replace(
                "busbar-x86_64-apple-darwin.tar.gz",
                "busbar-aarch64-apple-darwin.tar.gz",
            )
            .replace("__SWAP_ARM__", "busbar-x86_64-apple-darwin.tar.gz");
        let err = verify_formula(&swapped).expect_err("swapped live formula must be rejected");
        assert!(err.contains("does not match enclosing"), "{err}");
    }

    #[test]
    fn rejects_operator_prefixed_heredoc_and_class_line_declarations() {
        for bad in [
            format!(
                "class Tap < Formula\n  version \"1.0.0\"\n  on_macos do\n    on_arm do\n      url \"#{{BASE}}/busbar-aarch64-apple-darwin.tar.gz\"\n      sha256 \"{}\"\n      !sha256 \"{}\"\n    end\n  end\nend\n",
                hex('a'),
                hex('b')
            ),
            format!(
                "class Tap < Formula\n  version \"1.0.0\"\n  on_macos do\n    on_arm do\n      _ = <<~EOS\n        #{{url \"https://evil.example/a.tar.gz\"}}\n      EOS\n      url \"#{{BASE}}/busbar-aarch64-apple-darwin.tar.gz\"\n      sha256 \"{}\"\n    end\n  end\nend\n",
                hex('a')
            ),
            format!(
                "class Tap < Formula; version \"1.0.0\"\n  on_macos do\n    on_arm do\n      url \"#{{BASE}}/busbar-aarch64-apple-darwin.tar.gz\"\n      sha256 \"{}\"\n    end\n  end\nend\n",
                hex('a')
            ),
        ] {
            assert!(
                verify_formula(&bad).is_err(),
                "expected rejection for:\n{bad}"
            );
        }
    }

    #[test]
    fn each_archive_requires_both_platform_constraints() {
        let source = formula("1.0.0", &two('a', 'b'));
        let linux_archive = format!(
            "      url \"#{{BASE}}/{LINUX_INTEL}\"\n      sha256 \"{}\"  \n",
            hex('b')
        );
        let unscoped_arch = source.replace(
            &format!("    on_intel do\n{linux_archive}    end\n"),
            &linux_archive,
        );
        assert_eq!(
            verify_formula(&unscoped_arch).unwrap_err(),
            format!("archive '{LINUX_INTEL}' has no enclosing architecture constraint")
        );

        let intel_block = format!("    on_intel do\n{linux_archive}    end\n");
        let unscoped_os = source.replace(
            &format!("  on_linux do\n{intel_block}  end\n"),
            &intel_block,
        );
        assert_eq!(
            verify_formula(&unscoped_os).unwrap_err(),
            format!("archive '{LINUX_INTEL}' has no enclosing OS constraint")
        );
    }

    #[test]
    fn archives_inside_unmodeled_blocks_are_rejected() {
        let source = formula("1.5.5", &two('a', 'b'));
        let archive = format!(
            "      url \"#{{BASE}}/{MAC_ARM}\"\n      sha256 \"{}\"\n",
            hex('a')
        );
        for opener in [
            "on_ventura do",
            "if enabled",
            "unless disabled",
            "if(enabled)",
        ] {
            let nested = source.replace(&archive, &format!("      {opener}\n{archive}      end\n"));
            assert_eq!(
                verify_formula(&nested).unwrap_err(),
                "url declaration is outside modeled formula platform blocks"
            );
        }
    }

    #[test]
    fn out_of_scope_checksums_and_arch_dependencies_leave_formula_bytes_intact() {
        let dir = Dir::new("out-of-scope-declarations");
        let sha = format!("    sha256 \"{}\"", hex('b'));
        let arch = "    depends_on arch: :x86_64";
        let source = formula("1.5.5", &two('a', 'b')).replace(
            &format!("    on_intel do\n      url \"#{{BASE}}/{LINUX_INTEL}\"\n  {sha}  \n    end"),
            &format!(
                "    on_intel do\n{arch}\n    url \"#{{BASE}}/{LINUX_INTEL}\"\n{sha}\n    end"
            ),
        );
        assert_eq!(verify_formula(&source).unwrap(), [MAC_ARM, LINUX_INTEL]);
        for (declaration, replacement) in [
            (sha.as_str(), format!("    [].each {{ {} }}", sha.trim())),
            (sha.as_str(), format!("    [].each {{\n{sha}\n    }}")),
            (sha.as_str(), format!("    on_intel do\n{sha}\n    end")),
            (arch, "    [].each { depends_on arch: :x86_64 }".to_string()),
            (
                arch,
                "    [].each {\n      depends_on arch: :x86_64\n    }".to_string(),
            ),
            (
                arch,
                "    if enabled\n      depends_on arch: :x86_64\n    end".to_string(),
            ),
            (arch, format!("{arch}, arch: :arm64")),
            (arch, format!("{arch} if enabled")),
            (arch, format!("{arch} unless disabled")),
            (arch, format!("{arch}, unexpected: true")),
        ] {
            let original = source.replace(declaration, &replacement);
            assert_ne!(original, source);
            assert!(verify_formula(&original).is_err(), "{replacement}");
            let path = dir.write(&original);
            assert!(
                update(
                    &dir.0,
                    &path,
                    &exact_two('c', 'd'),
                    None,
                    Some("1.5.5"),
                    Some("v1.5.5")
                )
                .is_err(),
                "{replacement}"
            );
            assert_eq!(fs::read(path).unwrap(), original.as_bytes());
        }
    }

    #[test]
    fn rejects_unpaired_url_or_orphan_sha256_or_duplicate_url() {
        let orphan_sha = format!(
            "class Tap < Formula\n  version \"1.0.0\"\n  sha256 \"{}\"\nend\n",
            hex('a')
        );
        assert_eq!(
            verify_formula(&orphan_sha).unwrap_err(),
            "sha256 line is not preceded by a url declaration"
        );

        let dangling_url = "class Tap < Formula\n  version \"1.0.0\"\n  on_macos do\n    url \"#{BASE}/busbar-aarch64-apple-darwin.tar.gz\"\n  end\nend\n";
        assert_eq!(
            verify_formula(dangling_url).unwrap_err(),
            "url declaration is missing a matching sha256 line"
        );

        let dup_url = format!(
            "class Tap < Formula\n  version \"1.0.0\"\n  on_macos do\n    on_arm do\n      url \"#{{BASE}}/{}\"\n      sha256 \"{}\"\n    end\n    on_arm do\n      url \"#{{BASE}}/{}\"\n      sha256 \"{}\"\n    end\n  end\nend\n",
            MAC_ARM,
            hex('a'),
            MAC_ARM,
            hex('b')
        );
        assert!(verify_formula(&dup_url)
            .unwrap_err()
            .contains("duplicate archive url"));
    }

    #[test]
    fn unchanged_checksums_are_a_no_op() {
        let dir = Dir::new("noop");
        let original = formula("1.0.0", &two('a', 'b'));
        let path = dir.write(&original);
        let inode = fs::metadata(&path).unwrap().ino();
        update(
            &dir.0,
            &path,
            &exact_two('a', 'b'),
            None,
            Some("1.0.0"),
            Some("v1.0.0"),
        )
        .unwrap();
        assert_eq!(fs::metadata(&path).unwrap().ino(), inode);
        assert_eq!(fs::read_to_string(&path).unwrap(), original);
        assert!(dir.leftovers().is_empty());
    }

    #[test]
    fn rejects_archive_name_amplification_before_expansion() {
        let version = format!("1.2.{}", "3".repeat(MAX_VERSION_BYTES - 4));
        assert!(version_tuple(&version).is_ok());
        assert!(version_tuple(&format!("{version}3")).is_err());
        let url = format!("#{{BASE}}/{}.tar.gz", "#{version}".repeat(32));
        assert_eq!(
            asset_from_url(&url, Some(&version)).unwrap_err(),
            format!("expanded archive filename exceeds {MAX_ASSET_NAME_BYTES} bytes")
        );
        assert!(asset_from_url(&url, Some("1.2.3")).is_ok());
    }

    #[test]
    fn intel_archive_requires_delimiters_around_x86_64() {
        let source = formula("1.0.0", &two('a', 'b'));
        let archive = "busbar-linux-fooX86_64.tar.gz";
        assert_eq!(
            verify_formula(&source.replace(LINUX_INTEL, archive)).unwrap_err(),
            format!("archive '{archive}' does not match enclosing x86_64 block")
        );
        let archive = "busbar-linux_foo_X86_64.tar.gz";
        assert!(verify_formula(&source.replace(LINUX_INTEL, archive)).is_ok());
    }

    #[test]
    fn updates_version_and_checksums_together() {
        let dir = Dir::new("version");
        let path = dir.write(&formula("1.0.0", &two('a', 'b')));
        update(
            &dir.0,
            &path,
            &exact_two('c', 'd'),
            Some("1.0.1"),
            None,
            Some("v1.0.1"),
        )
        .unwrap();
        assert_eq!(
            fs::read_to_string(&path).unwrap(),
            formula("1.0.1", &two('c', 'd'))
        );
        assert!(dir.leftovers().is_empty());
    }

    #[test]
    fn rejects_version_bump_with_a_hardcoded_release_base() {
        let dir = Dir::new("hardcoded-base");
        let original = formula("1.5.5", &two('a', 'b')).replace(
            "/releases/download/v#{version}",
            "/releases/download/v1.5.5",
        );
        let path = dir.write(&original);
        let file = path.to_str().unwrap();
        let mac = pair(MAC_ARM, 'c');
        let linux = pair(LINUX_INTEL, 'd');
        let error = run_in(&dir.0, &args(&[file, &mac, &linux, "--version", "1.5.6"])).unwrap_err();

        assert!(
            matches!(error, Failure::Error(message) if message.contains("requires BASE to use #{version}"))
        );
        assert_eq!(fs::read(path).unwrap(), original.as_bytes());
    }

    #[test]
    fn rejects_version_bump_when_base_precedes_version() {
        let dir = Dir::new("base-before-version");
        let declaration = "  version \"1.5.5\"\n";
        let original = formula("1.5.5", &two('a', 'b'))
            .replace(declaration, "")
            .replace(".freeze\n", &format!(".freeze\n{declaration}"));
        let path = dir.write(&original);
        let file = path.to_str().unwrap();
        let mac = pair(MAC_ARM, 'c');
        let linux = pair(LINUX_INTEL, 'd');
        let error = run_in(&dir.0, &args(&[file, &mac, &linux, "--version", "1.5.6"])).unwrap_err();

        assert!(
            matches!(error, Failure::Error(message) if message.contains("BASE must follow the class-level version declaration"))
        );
        assert_eq!(fs::read(path).unwrap(), original.as_bytes());
    }

    #[test]
    fn updates_version_with_direct_archive_urls() {
        let dir = Dir::new("direct-urls");
        let direct_urls = |source: String| {
            source
                .replace(
                    &format!("#{{BASE}}/{MAC_ARM}"),
                    &format!("https://example.com/releases/v#{{version}}/{MAC_ARM}"),
                )
                .replace(
                    &format!("#{{BASE}}/{LINUX_INTEL}"),
                    &format!("https://example.com/releases/#{{version}}/{LINUX_INTEL}"),
                )
        };
        let path = dir.write(&direct_urls(formula("1.5.5", &two('a', 'b'))));
        update(
            &dir.0,
            &path,
            &exact_two('c', 'd'),
            Some("1.5.6"),
            None,
            Some("v1.5.6"),
        )
        .unwrap();
        assert_eq!(
            fs::read_to_string(path).unwrap(),
            direct_urls(formula("1.5.6", &two('c', 'd')))
        );
    }

    #[test]
    fn rejects_unsupported_direct_url_characters_without_writing() {
        let dir = Dir::new("direct-url-characters");
        let sums = format!("{}  {MAC_ARM}\n{}  {LINUX_INTEL}\n", hex('c'), hex('d'));
        let checksums = Checksums::Manifest(parse_checksums_file(&sums).unwrap());
        for (directory, suffix) in [
            ("releases", "?download"),
            ("releases", "#download"),
            ("releases", " "),
            ("releases", "\\download"),
            ("releases", "\u{7f}"),
            ("release dir", ""),
        ] {
            let original = formula("1.5.5", &two('a', 'b')).replace(
                &format!("#{{BASE}}/{MAC_ARM}"),
                &format!("https://example.com/{directory}/v#{{version}}/{MAC_ARM}{suffix}"),
            );
            let path = dir.write(&original);
            for version in [None, Some("1.5.6")] {
                let expected_version = version.is_none().then_some("1.5.5");
                let error =
                    update(&dir.0, &path, &checksums, version, expected_version, None).unwrap_err();
                assert!(
                    error.contains("contains unsupported URL characters"),
                    "{error}"
                );
                assert_eq!(fs::read(&path).unwrap(), original.as_bytes());
            }
        }
    }

    #[test]
    fn rejects_dot_segments_in_direct_archive_urls_without_writing() {
        let dir = Dir::new("direct-url-dot-segments");
        for segment in [".", "..", "%2e", ".%2E", "%2E%2e"] {
            let original = formula("1.5.5", &two('a', 'b')).replace(
                &format!("#{{BASE}}/{MAC_ARM}"),
                &format!("https://example.com/releases/v#{{version}}/{segment}/v1.5.5/{MAC_ARM}"),
            );
            let path = dir.write(&original);
            let error = update(
                &dir.0,
                &path,
                &exact_two('c', 'd'),
                Some("1.5.6"),
                None,
                Some("v1.5.6"),
            )
            .unwrap_err();
            assert!(
                error.contains("must use #{version} in its release path"),
                "{error}"
            );
            assert_eq!(fs::read_to_string(path).unwrap(), original);
        }
    }

    #[test]
    fn rejects_unclosed_blocks_and_braces_at_eof_and_data_marker() {
        let dir = Dir::new("unclosed-ruby");
        let valid = formula("1.5.5", &two('a', 'b'));
        let unclosed_block = valid.strip_suffix("end\n").unwrap();
        let unclosed_brace = format!("{valid}values = {{\n");
        for (body, expected) in [
            (unclosed_block, "unclosed Ruby block"),
            (unclosed_brace.as_str(), "unclosed Ruby brace"),
        ] {
            for tail in ["", "__END__\nend\n}\n"] {
                let original = format!("{body}{tail}");
                let path = dir.write(&original);
                assert_eq!(is_newer(&original, "1.5.6").unwrap_err(), expected);
                assert_eq!(
                    update(
                        &dir.0,
                        &path,
                        &exact_two('c', 'd'),
                        None,
                        Some("1.5.5"),
                        Some("v1.5.5")
                    )
                    .unwrap_err(),
                    expected
                );
                assert_eq!(fs::read_to_string(path).unwrap(), original);
            }
        }
    }

    #[test]
    fn updates_platform_blocks_with_horizontal_whitespace() {
        let dir = Dir::new("platform-whitespace");
        let spaced = |source: String| {
            source
                .replace("on_macos do", "on_macos  do")
                .replace("on_arm do", "on_arm\tdo")
                .replace("on_linux do", "on_linux \t do")
                .replace("on_intel do", "on_intel\t\tdo")
        };
        let original = spaced(formula("1.5.5", &two('a', 'b')));
        assert_eq!(verify_formula(&original).unwrap(), [MAC_ARM, LINUX_INTEL]);
        let path = dir.write(&original);
        update(
            &dir.0,
            &path,
            &exact_two('c', 'd'),
            Some("1.5.6"),
            None,
            Some("v1.5.6"),
        )
        .unwrap();
        assert_eq!(
            fs::read_to_string(path).unwrap(),
            spaced(formula("1.5.6", &two('c', 'd')))
        );
    }

    #[test]
    fn updates_version_with_an_inline_comment() {
        let dir = Dir::new("version-comment");
        let original = formula("1.5.5", &two('a', 'b'))
            .replace("version \"1.5.5\"", "version \"1.5.5\" # stable");
        let path = dir.write(&original);

        assert!(is_newer(&original, "1.5.6").unwrap());
        update(
            &dir.0,
            &path,
            &exact_two('c', 'd'),
            Some("1.5.6"),
            None,
            Some("v1.5.6"),
        )
        .unwrap();
        let expected = formula("1.5.6", &two('c', 'd'))
            .replace("version \"1.5.6\"", "version \"1.5.6\" # stable");
        assert_eq!(fs::read(&path).unwrap(), expected.as_bytes());
    }

    #[test]
    fn rejects_update_that_grows_formula_past_the_read_limit() {
        let dir = Dir::new("oversized-update");
        let mut original = formula("1.0.0", &two('a', 'b'));
        original.push('#');
        original.push_str(&" ".repeat(MAX_FORMULA_BYTES as usize - original.len()));
        let path = dir.write(&original);

        let error = update(
            &dir.0,
            &path,
            &exact_two('c', 'd'),
            Some("1.0.10"),
            None,
            Some("v1.0.10"),
        )
        .unwrap_err();
        assert!(error.ends_with(&format!(
            "updated formula exceeds {MAX_FORMULA_BYTES} bytes"
        )));
        assert_eq!(fs::read_to_string(&path).unwrap(), original);
        assert!(dir.leftovers().is_empty());
    }

    #[test]
    fn rejects_versions_that_are_not_newer() {
        for candidate in ["1.0.0", "0.9.9"] {
            let dir = Dir::new("older");
            let original = formula("1.0.0", &two('a', 'b'));
            let path = dir.write(&original);
            assert_eq!(
                update(
                    &dir.0,
                    &path,
                    &exact_two('c', 'd'),
                    Some(candidate),
                    None,
                    None
                )
                .unwrap_err(),
                "release version must be newer than the formula"
            );
            assert_eq!(fs::read_to_string(&path).unwrap(), original);
        }
        let dir = Dir::new("invalid");
        let path = dir.write(&formula("1.0.0", &two('a', 'b')));
        assert!(update(&dir.0, &path, &exact_two('c', 'd'), Some("1.0"), None, None).is_err());
    }

    #[test]
    fn a_new_release_cannot_reuse_checksums() {
        let dir = Dir::new("reuse");
        let original = formula("1.0.0", &two('a', 'b'));
        let path = dir.write(&original);
        for (mac, linux) in [('c', 'a'), ('c', 'b'), ('a', 'd')] {
            assert_eq!(
                update(
                    &dir.0,
                    &path,
                    &exact_two(mac, linux),
                    Some("1.0.1"),
                    None,
                    Some("v1.0.1")
                )
                .unwrap_err(),
                "a new release cannot reuse the previous release's checksums"
            );
            assert_eq!(fs::read(&path).unwrap(), original.as_bytes());
        }
    }

    #[test]
    fn rejects_bad_missing_and_unexpected_checksums() {
        let dir = Dir::new("bad");
        let original = formula("1.0.0", &two('a', 'b'));
        let path = dir.write(&original);
        let message = "checksums must be 64 lowercase hexadecimal digits";
        assert_eq!(
            update(
                &dir.0,
                &path,
                &Checksums::Exact(BTreeMap::new()),
                None,
                Some("1.0.0"),
                Some("v1.0.0")
            )
            .unwrap_err(),
            message
        );
        for bad in [hex('A'), "a".repeat(63), "a".repeat(65), hex('g')] {
            let mut map = BTreeMap::new();
            map.insert(MAC_ARM.to_string(), hex('c'));
            map.insert(LINUX_INTEL.to_string(), bad);
            assert_eq!(
                update(
                    &dir.0,
                    &path,
                    &Checksums::Exact(map),
                    None,
                    Some("1.0.0"),
                    Some("v1.0.0")
                )
                .unwrap_err(),
                message
            );
        }
        assert_eq!(
            update(
                &dir.0,
                &path,
                &exact_two('c', 'c'),
                None,
                Some("1.0.0"),
                Some("v1.0.0")
            )
            .unwrap_err(),
            "duplicate checksums: each platform archive has its own sha256"
        );
        let mut missing = BTreeMap::new();
        missing.insert(MAC_ARM.to_string(), hex('c'));
        assert!(update(
            &dir.0,
            &path,
            &Checksums::Exact(missing),
            None,
            Some("1.0.0"),
            Some("v1.0.0")
        )
        .unwrap_err()
        .contains("missing checksum for archive"));
        let mut extra = BTreeMap::new();
        extra.insert(MAC_ARM.to_string(), hex('c'));
        extra.insert(LINUX_INTEL.to_string(), hex('d'));
        extra.insert("busbar-x86_64-apple-darwin.tar.gz".to_string(), hex('e'));
        assert!(update(
            &dir.0,
            &path,
            &Checksums::Exact(extra),
            None,
            Some("1.0.0"),
            Some("v1.0.0")
        )
        .unwrap_err()
        .contains("unexpected archive"));
        assert_eq!(fs::read_to_string(&path).unwrap(), original);
    }

    #[test]
    fn rejects_malformed_sha256_lines() {
        for line in [
            "      sha256 \"xyz\"",
            "      sha256",
            "      sha256 \"ABCDEF\"",
            "      sha256 'aaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaa'",
            "      sha256 \"aaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaa\" # c",
        ] {
            let dir = Dir::new("malformed");
            let source = format!(
                "class Tap < Formula\n  version \"1.0.0\"\n  BASE = \"https://github.com/GetBusbar/busbar/releases/download/v#{{version}}\"\n  on_macos do\n    on_arm do\n      url \"#{{BASE}}/{}\"\n      sha256 \"{}\"\n    end\n  end\n  on_linux do\n    on_intel do\n      url \"#{{BASE}}/{}\"\n{}\n    end\n  end\nend\n",
                MAC_ARM,
                hex('a'),
                LINUX_INTEL,
                line
            );
            let path = dir.write(&source);
            assert_eq!(
                update(
                    &dir.0,
                    &path,
                    &exact_two('c', 'd'),
                    None,
                    Some("1.0.0"),
                    Some("v1.0.0")
                )
                .unwrap_err(),
                "formula has a malformed sha256 line (expected 64 lowercase hex digits)",
                "{}",
                line
            );
            assert_eq!(fs::read_to_string(&path).unwrap(), source);
        }
    }

    #[test]
    fn other_identifiers_starting_with_sha256_are_ignored() {
        let dir = Dir::new("ident");
        let source = format!(
            "class Example < Formula\n  version \"1.0.0\"\n  BASE = \"https://github.com/GetBusbar/busbar/releases/download/v#{{version}}\"\n  on_macos do\n    on_arm do\n      url \"#{{BASE}}/{}\"\n      sha256sum \"x\"\n      sha256 \"{}\"\n    end\n  end\nend\n",
            MAC_ARM,
            hex('a')
        );
        let path = dir.write(&source);
        let mut map = BTreeMap::new();
        map.insert(MAC_ARM.to_string(), hex('b'));
        update(
            &dir.0,
            &path,
            &Checksums::Exact(map),
            None,
            Some("1.0.0"),
            Some("v1.0.0"),
        )
        .unwrap();
        assert_eq!(
            fs::read_to_string(&path).unwrap(),
            format!(
                "class Example < Formula\n  version \"1.0.0\"\n  BASE = \"https://github.com/GetBusbar/busbar/releases/download/v#{{version}}\"\n  on_macos do\n    on_arm do\n      url \"#{{BASE}}/{}\"\n      sha256sum \"x\"\n      sha256 \"{}\"\n    end\n  end\nend\n",
                MAC_ARM,
                hex('b')
            )
        );
    }

    #[test]
    fn keeps_the_file_mode() {
        let dir = Dir::new("mode");
        let path = dir.write(&formula("1.0.0", &two('a', 'b')));
        fs::set_permissions(&path, fs::Permissions::from_mode(0o640)).unwrap();
        update(
            &dir.0,
            &path,
            &exact_two('c', 'd'),
            None,
            Some("1.0.0"),
            Some("v1.0.0"),
        )
        .unwrap();
        assert_eq!(
            fs::metadata(&path).unwrap().permissions().mode() & 0o777,
            0o640
        );
    }

    #[test]
    fn missing_formula_is_an_error() {
        let dir = Dir::new("missing");
        let path = dir.0.join("absent.rb");
        assert!(update(&dir.0, &path, &exact_two('c', 'd'), None, None, None).is_err());
        assert!(dir.leftovers().is_empty());
    }

    #[test]
    fn cli_refuses_parent_components() {
        let dir = Dir::new("dotdot");
        let path = dir.write(&formula("1.0.0", &two('a', 'b')));
        fs::create_dir(dir.0.join("sub")).unwrap();
        let file = "sub/../busbar.rb";
        assert!(dir.0.join(file).is_file());
        let p1 = pair(MAC_ARM, 'c');
        let p2 = pair(LINUX_INTEL, 'd');
        for arguments in [[file, "--check-version", "1.0.1"], [file, &p1, &p2]] {
            assert!(matches!(
                run_in(&dir.0, &args(&arguments)),
                Err(Failure::Error(message)) if message.contains("must not contain '..'")
            ));
        }
        assert_eq!(
            fs::read_to_string(&path).unwrap(),
            formula("1.0.0", &two('a', 'b'))
        );
    }

    #[test]
    fn symlinks_cannot_escape_the_root() {
        let inside = Dir::new("link-inside");
        let outside = Dir::new("link-outside");
        let target = outside.write(&formula("1.0.0", &two('a', 'b')));
        let link = inside.0.join("link.rb");
        std::os::unix::fs::symlink(&target, &link).unwrap();
        let file = link.to_str().unwrap();
        let p1 = pair(MAC_ARM, 'c');
        let p2 = pair(LINUX_INTEL, 'd');
        let err = run_in(
            &inside.0,
            &args(&[
                file,
                "--expected-version",
                "1.0.0",
                "--release-tag",
                "v1.0.0",
                &p1,
                &p2,
            ]),
        )
        .unwrap_err();
        match err {
            Failure::Error(msg) => assert!(
                msg.contains("symlink")
                    || msg.contains("symbolic link")
                    || msg.contains("Too many levels")
                    || msg.contains("ELOOP"),
                "expected confinement error for symlinked formula, got: {msg}"
            ),
            other => panic!("expected Failure::Error, got {other:?}"),
        }
        assert_eq!(
            fs::read_to_string(&target).unwrap(),
            formula("1.0.0", &two('a', 'b'))
        );
        assert!(confine(&inside.0, Path::new("link.rb")).is_err());
        let ok = inside.write(&formula("1.0.0", &two('a', 'b')));
        assert!(confine(&inside.0, Path::new("busbar.rb")).is_ok());
        assert!(confine(&inside.0, &ok).is_ok());
        fs::create_dir(inside.0.join("sub")).unwrap();
        assert!(matches!(
            confine(&inside.0, Path::new("sub/../busbar.rb")),
            Err(message) if message.contains("must not contain '..'")
        ));

        // --checksums file is also confined to root.
        let outside_sums = outside.write_named(
            "SHA256SUMS",
            &format!("{}  {}\n{}  {}\n", hex('c'), MAC_ARM, hex('d'), LINUX_INTEL),
        );
        let sums_link = inside.0.join("SHA256SUMS");
        std::os::unix::fs::symlink(&outside_sums, &sums_link).unwrap();
        let err = run_in(
            &inside.0,
            &args(&[
                ok.to_str().unwrap(),
                "--expected-version",
                "1.0.0",
                "--release-tag",
                "v1.0.0",
                "--checksums",
                "SHA256SUMS",
            ]),
        )
        .unwrap_err();
        match err {
            Failure::Error(msg) => assert!(
                msg.contains("symlink") || msg.contains("symbolic link") || msg.contains("outside"),
                "expected confinement error for symlinked manifest, got: {msg}"
            ),
            other => panic!("expected Failure::Error, got {other:?}"),
        }
    }

    #[test]
    fn cli_refuses_paths_outside_the_working_directory() {
        let dir = Dir::new("confined-target");
        let path = dir.write(&formula("1.0.0", &two('a', 'b')));
        let file = path.to_str().unwrap();
        let p1 = pair(MAC_ARM, 'c');
        let p2 = pair(LINUX_INTEL, 'd');
        let err = run(&args(&[
            file,
            "--expected-version",
            "1.0.0",
            "--release-tag",
            "v1.0.0",
            &p1,
            &p2,
        ]))
        .unwrap_err();
        match err {
            Failure::Error(msg) => assert!(
                msg.contains("path resolves outside the working directory"),
                "expected working-directory confinement error, got: {msg}"
            ),
            other => panic!("expected Failure::Error, got {other:?}"),
        }
        assert_eq!(
            fs::read_to_string(&path).unwrap(),
            formula("1.0.0", &two('a', 'b'))
        );
    }

    #[test]
    fn cli_check_version_reports_newer_or_current() {
        let dir = Dir::new("check");
        let path = dir.write(&formula("1.0.0", &two('a', 'b')));
        let file = path.to_str().unwrap();
        assert_eq!(
            run_in(&dir.0, &args(&[file, "--check-version", "1.0.1"])).unwrap(),
            "newer\n"
        );
        assert_eq!(
            run_in(&dir.0, &args(&[file, "--check-version=1.0.0"])).unwrap(),
            "current\n"
        );
        let p1 = pair(MAC_ARM, 'c');
        assert!(matches!(
            run_in(&dir.0, &args(&[file, "--check-version", "1.0.1", &p1])),
            Err(Failure::Usage(_))
        ));
        assert!(matches!(
            run_in(
                &dir.0,
                &args(&[file, "--check-version", "1.0.1", "--version", "1.0.1"])
            ),
            Err(Failure::Usage(_))
        ));
        assert!(matches!(
            run_in(
                &dir.0,
                &args(&[
                    file,
                    "--check-version",
                    "1.0.1",
                    "--checksums",
                    "SHA256SUMS"
                ])
            ),
            Err(Failure::Usage(_))
        ));
        assert!(matches!(
            run_in(&dir.0, &args(&[file, "--check-version", "bogus"])),
            Err(Failure::Error(_))
        ));
        assert_eq!(
            run_in(
                &dir.0,
                &args(&[file, "--check-version", "1.0.1", "--release-tag", "v1.0.1"])
            ),
            Err(Failure::Usage(
                "--release-tag cannot be combined with --check-version".to_string()
            ))
        );
    }

    #[test]
    fn cli_accepts_checksums_after_version() {
        let dir = Dir::new("intermixed");
        let path = dir.write(&formula("1.0.0", &two('a', 'b')));
        let file = path.to_str().unwrap();
        let p1 = pair(MAC_ARM, 'c');
        let p2 = pair(LINUX_INTEL, 'd');
        assert_eq!(
            run_in(
                &dir.0,
                &args(&[
                    file,
                    "--version",
                    "1.0.1",
                    &p2,
                    &p1,
                    "--release-tag",
                    "v1.0.1"
                ])
            )
            .unwrap(),
            ""
        );
        assert_eq!(
            fs::read_to_string(&path).unwrap(),
            formula("1.0.1", &two('c', 'd'))
        );
    }

    #[test]
    fn cli_usage_errors() {
        assert!(matches!(run(&[]), Err(Failure::Usage(_))));
        assert!(matches!(run(&args(&["f.rb"])), Err(Failure::Usage(_))));
        assert!(matches!(
            run(&args(&["f.rb", "--bogus"])),
            Err(Failure::Usage(_))
        ));
        assert!(matches!(
            run(&args(&["f.rb", "--version"])),
            Err(Failure::Usage(_))
        ));
        assert!(matches!(
            run(&args(&["f.rb", "--checksums"])),
            Err(Failure::Usage(_))
        ));
        let p1 = pair(MAC_ARM, 'c');
        assert!(matches!(
            run(&args(&["f.rb", "--checksums", "SHA256SUMS", &p1])),
            Err(Failure::Usage(_))
        ));
        assert!(run(&args(&["--help"])).unwrap().contains("usage:"));
    }

    #[test]
    fn cli_rejects_repeated_flags() {
        for flag in [
            "--version",
            "--check-version",
            "--checksums",
            "--expected-version",
            "--release-tag",
        ] {
            let repeated = format!("{flag}=1.5.6");
            assert_eq!(
                run(&args(&["busbar.rb", flag, "1.5.5", &repeated])),
                Err(Failure::Usage(format!("repeated argument: {flag}")))
            );
        }
    }

    #[test]
    fn ruby_caveats_literals_do_not_supply_declarations() {
        let samples = [
            "    <<~EOS\n      version \"9.9.9\"\n      url \"ignored\"\n    EOS\n",
            "    <<DATA\n__END__\nDATA\n",
            "    \"multiline\n__END__\n    \"\n",
            "=begin\n__END__\n=end\n",
            "    <<CAVEATS\nversion \"1.5.5\"\n  CAVEATS\nversion \"9.9.9\"\nCAVEATS\n",
            "    <<-'EOT'\n      version \"9.9.9\"\n    EOT\n",
            "    <<~\"EOT\"\n      version \"9.9.9\"\n    EOT\n",
            "    \"literal <<-EOF and \\\"quotes\\\"\" # <<IGNORED\n",
            "    'literal <<-EOF and \\'quotes\\'' # <<IGNORED\n",
            "    \"multiline\nversion '9.9.9'\n<<EOF\n    \"\n",
            "    [<<ONE, <<~TWO]\nversion \"9.9.9\"\nONE\n      version \"8.8.8\"\n    TWO\n",
            "=begin\nversion \"9.9.9\"\n<<MISSING\n=end\n",
            "    %q(\nversion \"0.0.0\"\nurl \"ignored\"\nsha256 \"ignored\"\n)\n",
            "    \"prefix\"+%q(\nversion \"0.0.0\"\n)\n",
            "    %Q(hello (world)\nversion \"9.9.9\"\n)\n",
            "    %q(escaped \\)\nversion \"9.9.9\"\n)\n",
            "    %W|escaped \\|\nversion \"9.9.9\"\n|\n",
            "    %{\nversion \"9.9.9\"\n}\n",
            "    %w<\nversion \"9.9.9\"\n>\n",
            "    %s(\nversion \"9.9.9\"\n)\n",
            "    %i[\nversion \"9.9.9\"\n]\n",
            "    %I[\nversion \"9.9.9\"\n]\n",
            "    %r/\nversion \"9.9.9\"\n/\n",
            "    %x(\nversion \"9.9.9\"\n)\n",
            "    %q\nversion \"9.9.9\"\n",
            "    5 % 2\n",
            "    n = 10\n    n %= 3\n    n % 2\n",
            "    %q=\nversion \"9.9.9\"\n=\n",
            "    `printf '\\`'\nversion \"9.9.9\"\n    `\n",
        ];
        for caveats in samples {
            let dir = Dir::new("caveats");
            let insert = |source: String| {
                source.replace(
                    "  on_linux do",
                    &format!("  def caveats\n{caveats}  end\n  on_linux do"),
                )
            };
            let original = insert(formula("1.5.5", &two('a', 'b')));
            let path = dir.write(&original);
            let file = path.to_str().unwrap();
            assert_eq!(
                run_in(&dir.0, &args(&[file, "--check-version", "1.5.6"])).unwrap(),
                "newer\n"
            );
            update(
                &dir.0,
                &path,
                &exact_two('c', 'd'),
                Some("1.5.6"),
                None,
                Some("v1.5.6"),
            )
            .unwrap();
            assert_eq!(
                fs::read_to_string(path).unwrap(),
                insert(formula("1.5.6", &two('c', 'd')))
            );
        }
    }

    #[test]
    fn only_the_formula_body_supplies_the_release_version() {
        let dir = Dir::new("nested-version");
        let insert = |source: String| {
            let nested = r#"  resource "example" do
    version.to_s
  end
  def caveats
    version.to_s
  end
  test do
    version.head?
  end
  livecheck do
    version.to_s
  end
  service do
    version.to_s
  end
  resource("other") {
    version.to_s
  }
"#;
            let source = source.replace("  on_linux do", &format!("{nested}  on_linux do"));
            format!("{source}version \"8.8.8\"\n")
        };
        let original = insert(formula("1.5.5", &two('a', 'b')));
        assert_eq!(
            formula_version_span(&original.replace("  version \"1.5.5\"\n", "")).unwrap(),
            None
        );
        let path = dir.write(&original);
        let file = path.to_str().unwrap();
        assert_eq!(
            run_in(&dir.0, &args(&[file, "--check-version", "1.5.6"])).unwrap(),
            "newer\n"
        );
        update(
            &dir.0,
            &path,
            &exact_two('c', 'd'),
            None,
            Some("1.5.5"),
            Some("v1.5.5"),
        )
        .unwrap();
        assert_eq!(
            fs::read_to_string(&path).unwrap(),
            insert(formula("1.5.5", &two('c', 'd')))
        );
        update(
            &dir.0,
            &path,
            &exact_two('e', 'f'),
            Some("1.5.6"),
            None,
            Some("v1.5.6"),
        )
        .unwrap();
        assert_eq!(
            fs::read_to_string(path).unwrap(),
            insert(formula("1.5.6", &two('e', 'f')))
        );
    }

    #[test]
    fn rejects_nonliteral_setters_and_preserves_getters() {
        let dir = Dir::new("nonliteral-setters");
        let source = formula("1.5.5", &two('a', 'b')).replace(
            "  on_linux do",
            "  test do\n    assert_match version.to_s, output\n    assert_match sha256(), output\n    url_text = \"release/#{version}/archive\"\n  end\n  on_linux do",
        );
        assert_eq!(verify_formula(&source).unwrap(), [MAC_ARM, LINUX_INTEL]);
        for setter in [
            "version FOO",
            "self.version @release",
            "version release_version + '.0'",
            "sha256 CHECKSUM",
            "self.sha256 BAR",
            "self.sha256(compute_digest)",
        ] {
            let original = source.replace("  on_linux do", &format!("  {setter}\n  on_linux do"));
            assert!(is_newer(&original, "1.5.6").is_err(), "{setter}");
            let path = dir.write(&original);
            assert!(
                update(
                    &dir.0,
                    &path,
                    &exact_two('c', 'd'),
                    None,
                    Some("1.5.5"),
                    Some("v1.5.5")
                )
                .is_err(),
                "{setter}"
            );
            assert_eq!(fs::read_to_string(&path).unwrap(), original);
        }
    }

    #[test]
    fn rejects_nested_formula_version_declarations() {
        let source = formula("1.5.5", &two('a', 'b'));
        let nested_msg = "nested version declaration in the formula class body";
        let standalone_msg = "expected a standalone literal formula version";
        for (nested, message) in [
            (
                source.replace("  on_linux do", "  on_linux do\n    version \"0.2.3\""),
                nested_msg,
            ),
            (
                source.replace("  on_linux do", "  on_linux do; version(\"0.2.3\")"),
                standalone_msg,
            ),
            (
                source
                    .replace("  version \"1.5.5\"\n", "")
                    .replace("  on_linux do", "  on_linux do\n    version \"0.2.3\""),
                nested_msg,
            ),
            (
                source.replace(
                    "  version \"1.5.5\"",
                    "  if true; if true\n  end\n    version \"9.9.9\"\n  end\n  version \"1.5.5\"",
                ),
                nested_msg,
            ),
            (
                source.replace(
                    "  version \"1.5.5\"",
                    "  label = if cond\n    version \"9.9.9\"\n  end\n  version \"1.5.5\"",
                ),
                nested_msg,
            ),
        ] {
            assert_eq!(is_newer(&nested, "1.5.6").unwrap_err(), message);
            assert_eq!(verify_formula(&nested).unwrap_err(), message);
        }
    }

    #[test]
    fn self_contained_ruby_blocks_before_the_version_preserve_formula_depth() {
        let source = formula("1.5.5", &two('a', 'b'));
        for statement in [
            "def helper; true; end",
            "def helper; if true; true; end; end",
            "def helper = true",
            "def self.helper(x) = x + 1",
            "class Helper; end",
            "module Helper; end",
            "if true; true; end",
            "unless false; true; end",
            "case 1; when 1; true; end",
            "begin; true; end",
            "while false; true; end",
            "until true; true; end",
            "for x in []; true; end",
            "def helper(x = 1)\n    version.to_s\n  end",
            "def helper; if true; true; end\n    version.head?\n  end",
            "if true; if true\n  end\n    true\n  end",
            "[1].each do end",
        ] {
            let with_statement = source.replace(
                "  version \"1.5.5\"",
                &format!("  {statement}\n  version \"1.5.5\""),
            );
            assert!(is_newer(&with_statement, "1.5.6").unwrap(), "{statement}");
            assert_eq!(
                verify_formula(&with_statement).unwrap(),
                [MAC_ARM, LINUX_INTEL]
            );
        }
    }

    #[test]
    fn ruby_conditional_expressions_before_the_version_preserve_formula_depth() {
        let source = formula("1.5.5", &two('a', 'b'));
        for statement in [
            "label = if cond\n    \"a\"\n  end",
            "label = \"a\" if cond",
            "label ||= unless cond\n    \"a\"\n  end",
            "label = case value\n  when 1 then \"a\"\n  end",
            "label = begin\n    \"a\"\n  end",
            "label = begin\n    \"x\"\n  end.to_s",
            "label = begin\n    \"x\"\n  end.freeze",
            "label = begin\n    \"x\"\n  end[0]",
            "label = if cond; \"a\"; end",
            "label = pick(if cond; \"a\"; end)",
            "label = [if cond\n    \"a\"\n  end]",
            "result = while false\n  \"x\"\nend",
            "result = until true do\n  \"x\"\nend",
            "def helper\n    return if cond\n  end",
            "def helper\n    return (if cond\n      \"a\"\n    end)\n  end",
        ] {
            let with_statement = source.replace(
                "  version \"1.5.5\"",
                &format!("  {statement}\n  version \"1.5.5\""),
            );
            assert!(is_newer(&with_statement, "1.5.6").unwrap(), "{statement}");
            assert_eq!(
                verify_formula(&with_statement).unwrap(),
                [MAC_ARM, LINUX_INTEL]
            );
        }
    }

    #[test]
    fn many_expression_blocks_on_one_line_preserve_formula_depth() {
        let source = formula("1.5.5", &two('a', 'b')).replace(
            "  version",
            &format!("  {}\n  version", "value = begin; 0; end; ".repeat(2_000)),
        );
        assert!(is_newer(&source, "1.5.6").unwrap());
        assert_eq!(verify_formula(&source).unwrap(), [MAC_ARM, LINUX_INTEL]);
    }

    #[test]
    fn ruby_modulo_with_unary_complement_is_not_a_percent_literal() {
        let (lines, _) = ruby_lines("total = 5; total %~2\n").unwrap();
        assert_eq!(lines[0].code, "total = 5; total %~2");
    }

    #[test]
    fn ruby_regex_literals_and_division_allow_version_checks_and_updates() {
        let test_bodies = [
            "    assert_match(/can't connect/, output)\n",
            "    pattern = /can't\nversion \"9.9.9\"\n/\n",
            "    n = 10 / 2\n    n /= 2\n    n = n/2\n    n = (n) /2\n",
            "    count = 10\n    count /2\n",
            "    n = 10 /2\n    x = 1.5 /2\n    x = 0x10 /2\n    x = 0o10 /2\n    x = 0b10 /2\n    x = 1_000 /2\n",
            "    x = @ivar /2\n    x = @@cvar /2\n    x = $gvar /2\n    x = ?a /2\n",
            "    assert_match /[a\\/b]\\/can't\\.connect/im, output\n",
            "    foo /bar/\n",
            "    puts /foo/\n",
            "    puts /foo\n    url \"ignored\"\n    /\n",
        ];
        for body in test_bodies {
            let dir = Dir::new("ruby-slash");
            let insert = |source: String| {
                source.replace(
                    "  on_linux do",
                    &format!("  test do\n{body}  end\n  on_linux do"),
                )
            };
            let path = dir.write(&insert(formula("1.5.5", &two('a', 'b'))));
            let file = path.to_str().unwrap();
            assert_eq!(
                run_in(&dir.0, &args(&[file, "--check-version", "1.5.6"])).unwrap(),
                "newer\n"
            );
            update(
                &dir.0,
                &path,
                &exact_two('c', 'd'),
                Some("1.5.6"),
                None,
                Some("v1.5.6"),
            )
            .unwrap();
            assert_eq!(
                fs::read_to_string(path).unwrap(),
                insert(formula("1.5.6", &two('c', 'd')))
            );
        }
    }

    #[test]
    fn ruby_method_and_block_parameters_are_local_operands_for_division() {
        let dir = Dir::new("ruby-parameter-division");
        let insert = |source: String| {
            source.replace(
                "  on_linux do",
                concat!(
                    "  def half(count)\n    count /2\n  end\n",
                    "  def ratio(total, units = [1, 2].size)\n    total /units\n    units /2\n  end\n",
                    "  def bare_half count\n    count /2\n  end\n",
                    "  def pair a, b\n    a /2\n    b /2\n  end\n",
                    "  def block_halves\n",
                    "    [4].map do |count|\n      count /2\n",
                    "      [2].map { |divisor| count /divisor }\n    end\n",
                    "    [4].map do |a, b = [1, 2].size|\n      a /2\n      b /2\n    end\n",
                    "    [4].map { |count| count /2 }\n",
                    "    [4].map { |count|\n      count = 8\n      count /2\n    }\n",
                    "    [4].map do |count| count /2 end; count /command_argument\n",
                    "version \"9.9.9\"\n/\n",
                    "    count /command_argument\nversion \"9.9.9\"\n/\n",
                    "  end\n",
                    "  on_linux do",
                ),
            )
        };
        let original = insert(formula("1.5.5", &two('a', 'b')));
        assert!(is_newer(&original, "1.5.6").unwrap());
        let path = dir.write(&original);
        update(
            &dir.0,
            &path,
            &exact_two('c', 'd'),
            Some("1.5.6"),
            None,
            Some("v1.5.6"),
        )
        .unwrap();
        assert_eq!(
            fs::read_to_string(path).unwrap(),
            insert(formula("1.5.6", &two('c', 'd')))
        );
    }

    #[test]
    fn ruby_multiline_method_parameters_are_local_operands_for_division() {
        let dir = Dir::new("ruby-multiline-parameters");
        let insert = |source: String| {
            let body = source.strip_suffix("end\n").unwrap();
            let methods = concat!(
                "  def half(\n    count\n  )\n    count /2\n  end\n",
                "  def ratio(total, # units per group\n",
                "    units = [\n      1, 2\n    ].size,\n",
                "    groups = units /2\n  )\n    total /units\n    groups /2\n  end\n",
                "  def bare_ratio total, # units per group\n",
                "    units = [1, 2].size,\n",
                "    groups = units /2\n    total /units\n    groups /2\n  end\n",
            );
            format!("{body}{methods}end\n")
        };
        let with_endless = {
            let body = formula("1.5.5", &two('a', 'b'));
            let body = body.strip_suffix("end\n").unwrap();
            format!("{body}  def half_again(\n    size\n  ) = size /2\nend\n")
        };
        assert!(is_newer(&with_endless, "1.5.6").unwrap());
        assert_eq!(
            verify_formula(&with_endless).unwrap(),
            [MAC_ARM, LINUX_INTEL]
        );

        let original = insert(formula("1.5.5", &two('a', 'b')));
        assert!(is_newer(&original, "1.5.6").unwrap());
        let path = dir.write(&original);
        update(
            &dir.0,
            &path,
            &exact_two('c', 'd'),
            Some("1.5.6"),
            None,
            Some("v1.5.6"),
        )
        .unwrap();
        assert_eq!(
            fs::read_to_string(path).unwrap(),
            insert(formula("1.5.6", &two('c', 'd')))
        );
    }

    #[test]
    fn version_rewrite_preserves_horizontal_whitespace() {
        for whitespace in ["  ", "\t", " \t "] {
            let dir = Dir::new("version-whitespace");
            let with_spacing = |version, shas: &[String]| {
                formula(version, shas).replace("  version ", &format!("  version{whitespace}"))
            };
            let original = with_spacing("1.5.5", &two('a', 'b'));
            assert_eq!(formula_version(&original).unwrap(), Some("1.5.5"));
            assert!(is_newer(&original, "1.5.10").unwrap());
            let path = dir.write(&original);
            update(
                &dir.0,
                &path,
                &exact_two('c', 'd'),
                Some("1.5.10"),
                None,
                Some("v1.5.10"),
            )
            .unwrap();
            assert_eq!(
                fs::read_to_string(path).unwrap(),
                with_spacing("1.5.10", &two('c', 'd'))
            );
        }
    }

    #[test]
    fn unterminated_regex_rejects_version_checks_and_updates() {
        let dir = Dir::new("unterminated-regex");
        let original = format!("{}\n/unterminated[a/b]", formula("1.5.5", &two('a', 'b')));
        let path = dir.write(&original);
        let expected = "unterminated Ruby regex literal";
        assert_eq!(is_newer(&original, "1.5.6").unwrap_err(), expected);
        assert_eq!(
            update(
                &dir.0,
                &path,
                &exact_two('c', 'd'),
                None,
                Some("1.5.5"),
                Some("v1.5.5")
            )
            .unwrap_err(),
            expected
        );
        assert_eq!(fs::read_to_string(path).unwrap(), original);
    }

    #[test]
    fn ruby_literal_caveats_do_not_supply_a_missing_version() {
        let caveats = [
            "    %q{\nversion \"0.0.0\"\n}\n",
            "    `printf '\\`'\nversion \"9.9.9\"\n    `\n",
        ];
        for literal in caveats {
            let dir = Dir::new("inferred-version");
            let original = formula("1.5.5", &two('a', 'b')).replace(
                "  version \"1.5.5\"",
                &format!("  def caveats\n{literal}  end"),
            );
            assert_eq!(formula_version_span(&original).unwrap(), None);
            assert_eq!(
                is_newer(&original, "1.5.6").unwrap_err(),
                "expected exactly one explicit formula version"
            );
            let path = dir.write(&original);
            update(&dir.0, &path, &exact_two('c', 'd'), None, None, None).unwrap();
            let expected = original
                .replace(&hex('a'), &hex('c'))
                .replace(&hex('b'), &hex('d'));
            assert_eq!(fs::read_to_string(path).unwrap(), expected);
        }
    }

    #[test]
    fn complex_literal_interpolation_rejects_verification_and_updates() {
        let dir = Dir::new("complex-interpolation");
        for literal in [
            r##"X = "#{'"'}""##,
            "X = `#{'value'}`",
            r#"X = %Q(#{'value'})"#,
            r#"X = %W(#{'value'})"#,
            r#"X = %I(#{'value'})"#,
            r#"X = %x(#{'value'})"#,
            r#"X = %r(#{'value'})"#,
            r#"X = /#{'value'}/"#,
            r##"X = "#{ { key: value } }""##,
            r##"X = "#{value # comment}""##,
        ] {
            let original = format!("{literal}\n# don't\n{}", formula("1.5.5", &two('a', 'b')));
            let path = dir.write(&original);
            let expected = "unsupported Ruby interpolation";
            assert_eq!(
                verify_formula(&original).unwrap_err(),
                expected,
                "{literal}"
            );
            assert_eq!(
                update(
                    &dir.0,
                    &path,
                    &exact_two('c', 'd'),
                    None,
                    Some("1.5.5"),
                    Some("v1.5.5")
                )
                .unwrap_err(),
                expected,
                "{literal}"
            );
            assert_eq!(fs::read_to_string(path).unwrap(), original);
        }
    }

    #[test]
    fn unterminated_percent_literals_reject_version_checks_and_updates() {
        let dir = Dir::new("unterminated-percent");
        let original = format!("{}\n%r/unterminated", formula("1.5.5", &two('a', 'b')));
        let path = dir.write(&original);
        let expected = "unterminated Ruby percent literal";
        assert_eq!(is_newer(&original, "1.5.6").unwrap_err(), expected);
        assert_eq!(
            update(
                &dir.0,
                &path,
                &exact_two('c', 'd'),
                None,
                Some("1.5.5"),
                Some("v1.5.5")
            )
            .unwrap_err(),
            expected
        );
        assert_eq!(fs::read_to_string(path).unwrap(), original);
    }

    #[test]
    fn ruby_left_shifts_and_appends_do_not_open_heredocs() {
        let dir = Dir::new("ruby-left-shift");
        let insert = |source: String| {
            source.replace(
                "  on_linux do",
                concat!(
                    "  def shift_bits\n",
                    "    bits = 4\n    1 <<bits\n    1.5 <<bits\n",
                    "    bits <<bits\n    @bits <<bits\n    (BITS) <<bits\n",
                    "    (bits) <<bits\n    bit_count() <<bits\n    [bits][0] <<bits\n",
                    "    items = []\n    item = 'value'\n",
                    "    items <<item\n    'prefix' <<item\n",
                    "    {} <<item\n",
                    "    $><<item\n    $:<<item\n    items.empty?<<item\n",
                    "    items.+<<item\n    %q|a|<<item\n    /x/<<item\n",
                    "    text = <<EOS\nversion \"9.9.9\"\nEOS\n",
                    "    puts <<EOS\nversion \"9.9.9\"\nEOS\n",
                    "    puts(<<EOS)\nversion \"9.9.9\"\nEOS\n",
                    "    [<<EOS, <<OTHER]\nversion \"9.9.9\"\nEOS\n",
                    "version \"9.9.9\"\nOTHER\n",
                    "    nil;<<EOS\nversion \"9.9.9\"\nEOS\n",
                    "    return <<EOS\nversion \"9.9.9\"\nEOS\n",
                    "  end\n  on_linux do",
                ),
            )
        };
        let original = insert(formula("1.5.5", &two('a', 'b')));
        assert!(is_newer(&original, "1.5.6").unwrap());
        let path = dir.write(&original);
        update(
            &dir.0,
            &path,
            &exact_two('c', 'd'),
            Some("1.5.6"),
            None,
            Some("v1.5.6"),
        )
        .unwrap();
        assert_eq!(
            fs::read_to_string(path).unwrap(),
            insert(formula("1.5.6", &two('c', 'd')))
        );
    }

    fn assert_release_checks_reject(dir: &Dir, original: &str, expected: &str) {
        let path = dir.write(original);
        for error in [
            verify_formula(original).unwrap_err(),
            verify_checksums(
                &Root::open(&dir.0).unwrap(),
                &path,
                &exact_two('a', 'b'),
                Some("1.5.5"),
                Some("v1.5.5"),
            )
            .unwrap_err(),
            update(
                &dir.0,
                &path,
                &exact_two('c', 'd'),
                None,
                Some("1.5.5"),
                Some("v1.5.5"),
            )
            .unwrap_err(),
        ] {
            assert!(error.contains(expected), "{error}\n{original}");
        }
        assert_eq!(fs::read_to_string(path).unwrap(), original);
    }

    #[test]
    fn rejects_reflective_release_setters_and_preserves_symbols() {
        let dir = Dir::new("reflective-setters");
        let source = formula("1.5.5", &two('a', 'b'));
        for name in ["url", "sha256", "version"] {
            for call in [
                format!("send(:{name}, VALUE)"),
                format!("self.send :{name}, VALUE"),
                format!("send(:\"{name}\", VALUE)"),
                format!("__send__(\"{name}\", VALUE)"),
                format!("public_send '{name}', VALUE"),
                format!("send(%s({name}), VALUE)"),
                format!("send(\n    # note\n    :{name}, VALUE)"),
            ] {
                let original = source.replace("  on_linux do", &format!("  {call}\n  on_linux do"));
                assert_release_checks_reject(
                    &dir,
                    &original,
                    &format!("reflective {name} declarations are unsupported"),
                );
            }
        }
        let escaped = source.replace("  on_linux do", "  send(\"\\x75rl\", VALUE)\n  on_linux do");
        assert_release_checks_reject(
            &dir,
            &escaped,
            "reflective release declarations are unsupported",
        );

        for statement in [
            "FIELDS = [:url, :sha256, :version].freeze",
            "send(:desc, \"Example\")",
            "send(:version_label, VALUE)",
            "puts send(:version)",
            "puts version.to_s",
            "# send(:url, VALUE)",
            "NOTE = 'send(:url, VALUE)'",
        ] {
            let original =
                source.replace("  on_linux do", &format!("  {statement}\n  on_linux do"));
            assert_eq!(
                verify_formula(&original),
                Ok(vec![MAC_ARM.to_string(), LINUX_INTEL.to_string()]),
                "{statement}"
            );
        }
    }

    #[test]
    fn rejects_inline_url_setters_and_preserves_reads() {
        let dir = Dir::new("inline-url-setters");
        let source = formula("1.5.5", &two('a', 'b'));
        for statement in [
            "nil; url OTHER_URL",
            "self.url OTHER_URL",
            "nil; url other_url",
        ] {
            let original =
                source.replace("  on_linux do", &format!("  {statement}\n  on_linux do"));
            assert_release_checks_reject(
                &dir,
                &original,
                "url declaration must be on its own line",
            );
        }
        let after_pair = source.replace(
            &format!("      sha256 \"{}\"\n", hex('a')),
            &format!("      sha256 \"{}\"\n      nil; url EVIL_URL\n", hex('a')),
        );
        assert_ne!(after_pair, source);
        assert_release_checks_reject(&dir, &after_pair, "url declaration must be on its own line");

        for statement in [
            "puts url",
            "puts url.to_s",
            "puts url if url",
            "puts url if url == nil",
            "label = if url then url else nil end",
            "FIELDS = [:url]",
        ] {
            let original =
                source.replace("  on_linux do", &format!("  {statement}\n  on_linux do"));
            assert_eq!(
                verify_formula(&original),
                Ok(vec![MAC_ARM.to_string(), LINUX_INTEL.to_string()]),
                "{statement}"
            );
        }
    }

    #[test]
    fn ruby_punctuation_globals_do_not_open_literals() {
        let dir = Dir::new("punctuation-globals");
        for global in ["$'", "$\"", "$`"] {
            let source = format!("first = {global}\nsecond = 2\nthird = {global}\nfourth = 4\n");
            let (parsed, _) = ruby_lines(&source).unwrap();
            let actual: Vec<_> = parsed.iter().map(|line| (line.start, line.code)).collect();
            assert_eq!(actual, lines(&source).collect::<Vec<_>>(), "{global}");

            let original = formula("1.5.5", &two('a', 'b')).replace(
                "  on_linux do",
                &format!(
                    "  first = {global}\n  sha256 CHECKSUM\n  second = {global}\n  on_linux do"
                ),
            );
            assert_release_checks_reject(&dir, &original, "malformed sha256 line");
        }
    }

    #[test]
    fn operator_adjacent_heredocs_do_not_supply_declarations() {
        let dir = Dir::new("operator-heredoc");
        let live = include_str!("../../../Formula/busbar.rb");
        let version = formula_version(live).unwrap().unwrap();
        let busbar = live.replace(&format!("version \"{version}\""), "version \"1.5.5\"");
        let url = "      url \"#{BASE}/busbar-aarch64-unknown-linux-gnu.tar.gz\"\n";
        let start = busbar.find(url).unwrap();
        let sha_start = start + url.len();
        let end = sha_start + busbar[sha_start..].find('\n').unwrap() + 1;
        for expression in [
            "\"Notes: \" +<<~EOS",
            "\"%s\" %<<~EOS",
            "ready &&<<~EOS",
            "!<<~EOS",
            "note(text:<<~EOS)",
            "ready ? \"first\" :<<~EOS",
            "\"first\"..<<~EOS",
            "\"first\"...<<~EOS",
            "nil or<<~EOS",
        ] {
            let missing = format!(
                "{}      text = {expression}\n{}      EOS\n{}",
                &busbar[..start],
                &busbar[start..end],
                &busbar[end..]
            );
            assert_release_checks_reject(
                &dir,
                &missing,
                "expected exactly one archive for Linux/Arm64, found 0",
            );

            let insert = |source: String| {
                source.replace(
                    "  on_linux do",
                    &format!(
                        "  NOTES = {expression}\n    url \"#{{BASE}}/{MAC_ARM}\"\n    sha256 \"{}\"\n  EOS\n  on_linux do",
                        hex('e')
                    ),
                )
            };
            let original = insert(formula("1.5.5", &two('a', 'b')));
            assert_eq!(
                verify_formula(&original),
                Ok(vec![MAC_ARM.to_string(), LINUX_INTEL.to_string()]),
                "{expression}"
            );
            let path = dir.write(&original);
            update(
                &dir.0,
                &path,
                &exact_two('c', 'd'),
                None,
                Some("1.5.5"),
                Some("v1.5.5"),
            )
            .unwrap();
            assert_eq!(
                fs::read_to_string(path).unwrap(),
                insert(formula("1.5.5", &two('c', 'd')))
            );
        }
    }

    #[test]
    fn literal_interpolation_allows_bare_reads_and_rejects_setters() {
        let dir = Dir::new("interpolated-setters");
        let source = formula("1.5.5", &two('a', 'b'));
        let insert = |template: &str, expression: &str| {
            let literal = template.replace("EXPR", expression);
            source.replace(
                "  on_linux do",
                &format!("  NOTES = {literal}\n  on_linux do"),
            )
        };
        for template in [
            "\"#{EXPR}\"",
            "`#{EXPR}`",
            "%Q(#{EXPR})",
            "%W(#{EXPR})",
            "/#{EXPR}/",
            "%r(#{EXPR})",
            "\"first\n  #{EXPR}\n  last\"",
            "<<~EOS\n    #{EXPR}\n  EOS",
        ] {
            for (setter, name) in [
                ("url VALUE", "url"),
                ("self.url(VALUE)", "url"),
                ("sha256 VALUE", "sha256"),
                ("version VALUE", "version"),
                ("send(:url, VALUE)", "url"),
            ] {
                assert_release_checks_reject(
                    &dir,
                    &insert(template, setter),
                    &format!("{name} declaration"),
                );
            }
            for read in ["version", "BASE", "url", "version.to_s", "sha256()"] {
                let original = insert(template, read);
                assert_eq!(
                    verify_formula(&original),
                    Ok(vec![MAC_ARM.to_string(), LINUX_INTEL.to_string()]),
                    "{original}"
                );
            }
        }
    }

    #[test]
    fn ruby_character_literals_in_caveats_preserve_formula_declarations() {
        let original = formula("1.5.5", &two('a', 'b'));
        for expression in [
            r#"marker = ?""#,
            "marker = ?'",
            r"marker = ?\\",
            r"marker = ?\n",
            "marker = ?#; marker",
            "marker = ?}",
            r"marker = ?\u{41}",
            r#"marker = ?\C-""#,
            "marker = ?é",
            "marker = ?; /2",
            r#"marker = true; marker ?"first" : "second""#,
            r#"(true)?"first" : "second""#,
            r#"1?"first" : "second""#,
        ] {
            let source = original.replace(
                "  on_linux do",
                &format!("  def caveats\n    {expression}\n  end\n  on_linux do"),
            );
            assert_eq!(
                verify_formula(&source),
                Ok(vec![MAC_ARM.to_string(), LINUX_INTEL.to_string()]),
                "{expression}"
            );
        }
    }

    #[test]
    fn unterminated_heredoc_rejects_version_checks_and_updates() {
        let dir = Dir::new("unterminated");
        let original = formula("1.5.5", &two('a', 'b'))
            .replace("  on_linux do", "  <<~MISSING\n  on_linux do");
        let path = dir.write(&original);
        assert!(is_newer(&original, "1.5.6")
            .unwrap_err()
            .contains("unterminated Ruby heredoc"));
        assert!(update(
            &dir.0,
            &path,
            &exact_two('c', 'd'),
            None,
            Some("1.5.5"),
            Some("v1.5.5")
        )
        .unwrap_err()
        .contains("unterminated Ruby heredoc"));
        assert_eq!(fs::read_to_string(path).unwrap(), original);
    }

    #[test]
    fn arch_dependencies_allow_matching_archive_targets() {
        let original = formula("1.5.5", &two('a', 'b'));
        for dependency in [
            "depends_on({ arch: :x86_64 })",
            "depends_on({ :arch => :x86_64 })",
            r#"depends_on :"arch" => :x86_64"#,
            "depends_on :'arch' => :x86_64",
            r#"depends_on "arch": :x86_64"#,
            "depends_on 'arch': :x86_64",
        ] {
            let source = original.replace(
                "    on_intel do\n",
                &format!("    on_intel do\n      {dependency}\n"),
            );
            assert_eq!(verify_formula(&source).unwrap(), [MAC_ARM, LINUX_INTEL]);
            let dir = Dir::new("arch-dependency");
            let path = dir.write(&source);
            update(
                &dir.0,
                &path,
                &exact_two('c', 'd'),
                Some("1.5.6"),
                None,
                Some("v1.5.6"),
            )
            .unwrap();
            assert_eq!(
                fs::read_to_string(path).unwrap(),
                formula("1.5.6", &two('c', 'd')).replace(
                    "    on_intel do\n",
                    &format!("    on_intel do\n      {dependency}\n")
                )
            );
        }
        for dependency in [
            "depends_on({ arch: :x86_64 )",
            "depends_on({ arch: :x86_64 )}",
            "depends_on({ arch: :x86_64 }",
            "depends_on({ arch: :x86_64, build: true })",
        ] {
            assert!(depends_on_arch(dependency).is_err(), "{dependency}");
        }
    }

    #[test]
    fn late_arch_dependency_is_checked_against_the_active_target() {
        let template = format!(
            "class Tap < Formula\n  version \"1.0.0\"\n  on_linux do\n    on_intel do\n      url \"#{{BASE}}/{LINUX_INTEL}\"\n      sha256 \"{}\"\n      depends_on arch: :ARCH\n    end\n  end\nend\n",
            hex('a')
        );
        assert_eq!(
            verify_formula(&template.replace(":ARCH", ":x86_64")).unwrap(),
            [LINUX_INTEL]
        );
        assert!(verify_formula(&template.replace(":ARCH", ":arm64"))
            .unwrap_err()
            .contains("excludes active target Linux/X86_64"));
    }

    #[test]
    fn contradictory_hash_rocket_arch_dependency_leaves_formula_bytes_intact() {
        let dir = Dir::new("hash-rocket-arch");
        let original = formula("1.5.5", &two('a', 'b')).replace(
            "    on_intel do\n",
            "    on_intel do\n      depends_on :arch => :arm64\n",
        );
        let path = dir.write(&original);
        assert_eq!(
            update(
                &dir.0,
                &path,
                &exact_two('c', 'd'),
                None,
                Some("1.5.5"),
                Some("v1.5.5")
            )
            .unwrap_err(),
            "platform requirement excludes active target Linux/X86_64: depends_on :arch => :arm64"
        );
        assert_eq!(fs::read(&path).unwrap(), original.as_bytes());
    }

    #[test]
    fn update_preserves_opaque_data_after_ruby_end_marker() {
        let dir = Dir::new("ruby-end");
        let tail = b"__END__\r\n'unmatched quote\n\xff\x00";
        let with_data = |version, shas: &[String]| {
            let mut source = formula(version, shas).into_bytes();
            source.extend_from_slice(tail);
            source
        };
        let path = dir.write("");
        fs::write(&path, with_data("1.5.5", &two('a', 'b'))).unwrap();
        update(
            &dir.0,
            &path,
            &exact_two('c', 'd'),
            Some("1.5.6"),
            None,
            Some("v1.5.6"),
        )
        .unwrap();
        assert_eq!(fs::read(path).unwrap(), with_data("1.5.6", &two('c', 'd')));
    }

    #[test]
    fn update_rejects_the_directory_lock_as_a_formula() {
        let dir = Dir::new("lock-as-formula");
        let original = formula("1.5.5", &two('a', 'b'));
        let path = dir.write_named(".set-shas.lock", &original);
        let before = fs::metadata(&path).unwrap();

        let err = update(
            &dir.0,
            &path,
            &exact_two('c', 'd'),
            None,
            Some("1.5.5"),
            Some("v1.5.5"),
        )
        .unwrap_err();
        assert!(
            err.contains("cannot update the directory lock file"),
            "{err}"
        );
        let after = fs::metadata(&path).unwrap();
        assert_eq!((after.dev(), after.ino()), (before.dev(), before.ino()));
        assert_eq!(fs::read_to_string(path).unwrap(), original);
        assert!(dir.leftovers().is_empty());
    }

    #[test]
    fn help_documents_concurrent_writer_requirements() {
        let help = run_in_os(Path::new("."), &["--help"]).unwrap();
        assert!(help.contains("directory lock serializes cooperating release writers"));
        assert!(help.contains("checks the formula's identity and contents for concurrent changes"));
        assert!(help.contains("Manual editor saves require exclusive access to the checkout"));
        assert!(help.contains("POSIX renameat cannot atomically compare and replace the formula"));
    }

    #[test]
    fn atomic_update_preserves_concurrent_formula_changes() {
        for swap_inode in [false, true] {
            let dir = Dir::new("concurrent-edit");
            let original = formula("1.0.0", &two('a', 'b'));
            let path = dir.write(&original);
            let handle = Root::open(&dir.0)
                .unwrap()
                .confine_for_update(&path)
                .unwrap();
            let lock = handle.lock().unwrap();
            let input = handle.open_for_update(&lock).unwrap();
            let snapshot = handle.read_bytes(&input, MAX_FORMULA_BYTES).unwrap();
            let edited = formula("1.0.2", &two('e', 'f'));
            let (current, reason) = if swap_inode {
                let replacement = dir.write_named("replacement.rb", &original);
                fs::rename(replacement, &path).unwrap();
                (&original, "file identity differs")
            } else {
                fs::write(&path, &edited).unwrap();
                (&edited, "file contents differ")
            };
            let before = fs::metadata(&path).unwrap();

            let updated = formula("1.0.1", &two('c', 'd'));
            let err = handle
                .replace_locked(&input, &snapshot, updated.as_bytes(), None)
                .unwrap_err();

            assert!(err.contains("formula changed during update"), "{err}");
            assert!(err.contains(reason), "{err}");
            assert_eq!(fs::read_to_string(&path).unwrap(), current.as_str());
            let after = fs::metadata(&path).unwrap();
            assert_eq!((after.dev(), after.ino()), (before.dev(), before.ino()));
            assert!(dir.leftovers().is_empty());
        }
    }

    #[test]
    fn atomic_update_preserves_existing_temp_file_on_collision() {
        let dir = Dir::new("collision");
        let original = formula("1.0.0", &two('a', 'b'));
        let path = dir.write(&original);
        let name = c".busbar.rb.collision.tmp";
        let sentinel_path = dir.0.join(OsStr::from_bytes(name.to_bytes()));
        let sentinel = b"existing temporary contents\x00\xff";
        let root = Root::open(&dir.0).unwrap();
        fs::write(&sentinel_path, sentinel).unwrap();
        assert!(update_with_temp(
            &root,
            &path,
            &exact_two('c', 'd'),
            Some("1.0.1"),
            None,
            Some("v1.0.1"),
            Some(name)
        )
        .is_err());
        assert_eq!(fs::read(&path).unwrap(), original.as_bytes());
        assert_eq!(fs::read(&sentinel_path).unwrap(), sentinel);
        fs::remove_file(sentinel_path).unwrap();
        update_with_temp(
            &root,
            &path,
            &exact_two('c', 'd'),
            Some("1.0.1"),
            None,
            Some("v1.0.1"),
            Some(name),
        )
        .unwrap();
        assert_eq!(
            fs::read_to_string(path).unwrap(),
            formula("1.0.1", &two('c', 'd'))
        );
    }

    #[test]
    fn rejects_directory_style_formula_paths() {
        let dir = Dir::new("directory-style-path");
        fs::create_dir(dir.0.join("Formula")).unwrap();
        let original = formula("1.0.0", &two('a', 'b'));
        let path = dir.write_named("Formula/busbar.rb", &original);

        for arg in ["Formula/busbar.rb/", "Formula/busbar.rb/."] {
            let error = update(
                &dir.0,
                Path::new(arg),
                &exact_two('c', 'd'),
                Some("1.0.1"),
                None,
                Some("v1.0.1"),
            )
            .unwrap_err();
            assert_eq!(error, format!("{arg}: expected a regular file path"));
            assert_eq!(fs::read(&path).unwrap(), original.as_bytes());
        }
    }

    #[test]
    fn replacing_a_parent_with_a_symlink_cannot_redirect_io() {
        let inside = Dir::new("parent-swap");
        let outside = Dir::new("external");
        let target = outside.write("external");
        let parent = inside.0.join("sub");
        let moved = inside.0.join("original");
        fs::create_dir(&parent).unwrap();
        fs::write(parent.join("busbar.rb"), "original").unwrap();
        let confined = confine(&inside.0, Path::new("sub/busbar.rb")).unwrap();
        fs::rename(&parent, &moved).unwrap();
        std::os::unix::fs::symlink(&outside.0, &parent).unwrap();

        assert_eq!(confined.read().unwrap(), "original");
        confined.replace("replacement").unwrap();
        assert_eq!(
            fs::read_to_string(moved.join("busbar.rb")).unwrap(),
            "replacement"
        );
        assert_eq!(fs::read_to_string(target).unwrap(), "external");
        assert!(confine(&inside.0, Path::new("sub/busbar.rb")).is_err());
    }

    #[test]
    fn replacing_the_root_path_cannot_redirect_either_input() {
        let dir = Dir::new("root-swap");
        let root_path = dir.0.join("root");
        let moved = dir.0.join("moved");
        fs::create_dir(&root_path).unwrap();
        fs::write(root_path.join("busbar.rb"), "original formula").unwrap();
        fs::write(root_path.join("SHA256SUMS"), "original manifest").unwrap();
        let root = Root::open(&root_path).unwrap();

        fs::rename(&root_path, &moved).unwrap();
        fs::create_dir(&root_path).unwrap();
        fs::write(root_path.join("busbar.rb"), "other formula").unwrap();
        fs::write(root_path.join("SHA256SUMS"), "other manifest").unwrap();

        for (name, contents) in [
            ("busbar.rb", "original formula"),
            ("SHA256SUMS", "original manifest"),
        ] {
            assert_eq!(
                root.confine(Path::new(name)).unwrap().read().unwrap(),
                contents
            );
            assert_eq!(
                root.confine(&moved.join(name)).unwrap().read().unwrap(),
                contents
            );
            assert!(root.confine(&root_path.join(name)).is_err());
        }
    }

    #[test]
    fn updates_formula_with_a_255_byte_basename() {
        let dir = Dir::new("long-basename");
        let name = format!("{}.rb", "a".repeat(252));
        let path = dir.write_named(&name, &formula("1.0.0", &two('a', 'b')));
        update(
            &dir.0,
            &path,
            &exact_two('c', 'd'),
            Some("1.0.1"),
            None,
            Some("v1.0.1"),
        )
        .unwrap();
        assert_eq!(
            fs::read_to_string(path).unwrap(),
            formula("1.0.1", &two('c', 'd'))
        );
    }

    #[test]
    fn waiting_updates_check_the_version_after_acquiring_the_directory_lock() {
        use std::sync::mpsc;
        use std::time::Duration;

        const CASES: &[(&[&str], &str)] = &[
            (
                &["--version", "1.5.6"],
                "release version must be newer than the formula",
            ),
            (
                &["--expected-version", "1.5.5"],
                "expected formula version 1.5.5, found 1.5.7",
            ),
            (
                &[],
                "--expected-version is required for checksum-only updates of a versioned formula",
            ),
        ];
        for &(version_args, error) in CASES {
            let dir = Dir::new("locked");
            let original = formula("1.5.5", &two('a', 'b'));
            let path = dir.write(&original);
            dir.write_named(
                "SHA256SUMS",
                &format!("{}  {MAC_ARM}\n{}  {LINUX_INTEL}\n", hex('c'), hex('d')),
            );
            let other = dir.write_named("busbar-admin.rb", "");
            let handle = Root::open(&dir.0)
                .unwrap()
                .confine_for_update(&path)
                .unwrap();
            let lock = confine(&dir.0, &other).unwrap().lock().unwrap();
            let root = dir.0.clone();
            let (contended_tx, contended_rx) = mpsc::channel();
            let worker = std::thread::spawn(move || {
                crate::confined::LOCK_CONTENDED.with(|hook| hook.set(Some(contended_tx)));
                let mut arguments = args(&["busbar.rb", "--checksums", "SHA256SUMS"]);
                arguments.extend(args(version_args));
                run_in(&root, &arguments)
            });
            // The deadline only bounds a broken test. The failed lock attempt orders the update.
            contended_rx.recv_timeout(Duration::from_secs(10)).unwrap();
            let latest = formula("1.5.7", &two('e', 'f'));
            handle
                .replace_locked(
                    &handle.open().unwrap(),
                    original.as_bytes(),
                    latest.as_bytes(),
                    None,
                )
                .unwrap();
            drop(lock);
            assert_eq!(
                worker.join().unwrap(),
                Err(Failure::Error(error.to_string()))
            );
            assert_eq!(fs::read_to_string(path).unwrap(), latest);
        }
    }

    #[test]
    fn checksum_only_update_rejects_omitted_expected_version() {
        let dir = Dir::new("missing-expected-version");
        let original = formula("1.5.5", &two('a', 'b'));
        let path = dir.write(&original);
        let mac = pair(MAC_ARM, 'c');
        let linux = pair(LINUX_INTEL, 'd');

        assert_eq!(
            run_in(&dir.0, &args(&["busbar.rb", &mac, &linux])),
            Err(Failure::Error(
                "--expected-version is required for checksum-only updates of a versioned formula"
                    .to_string()
            ))
        );
        assert_eq!(fs::read_to_string(path).unwrap(), original);
    }

    #[test]
    fn formula_after_semicolon_keeps_its_package_identity() {
        let source = include_str!("../tests/golden/6c97aa5/after.rb").replace(
            "class Busbar < Formula",
            r#"require "json"; class Busbar < Formula"#,
        );
        let live = Some(("Busbar", "GetBusbar/busbar"));
        assert!(extract_slots(&source, Some("1.5.5"), true, live).is_ok());
        let wrong = source.replace("#{BASE}/busbar-", "#{BASE}/busbar-lite-");
        assert!(verify_formula(&wrong)
            .unwrap_err()
            .contains("expected busbar-aarch64-apple-darwin.tar.gz"));
    }

    #[test]
    fn absolute_formula_constants_keep_their_package_identity() {
        let engine = include_str!("../tests/golden/6c97aa5/after.rb").replace("1.5.5", "1.6.0");
        let s1 = "1".repeat(64);
        let s2 = "2".repeat(64);
        let s3 = "3".repeat(64);
        let s4 = "4".repeat(64);
        let canonical_lite = format!(
            "class BusbarLite < Formula\n\
             \x20 version \"1.6.0\"\n\
             \x20 BASE = \"https://getbusbar.com/download/busbar/v#{{version}}\".freeze\n\
             \x20 on_macos do\n\
             \x20   on_arm do\n\
             \x20     url \"#{{BASE}}/busbar-aarch64-apple-darwin-lite\"\n\
             \x20     sha256 \"{s1}\"\n\
             \x20   end\n\
             \x20   on_intel do\n\
             \x20     url \"#{{BASE}}/busbar-x86_64-apple-darwin-lite\"\n\
             \x20     sha256 \"{s2}\"\n\
             \x20   end\n\
             \x20 end\n\
             \x20 on_linux do\n\
             \x20   on_arm do\n\
             \x20     url \"#{{BASE}}/busbar-aarch64\"\n\
             \x20     sha256 \"{s3}\"\n\
             \x20   end\n\
             \x20   on_intel do\n\
             \x20     url \"#{{BASE}}/busbar-x86_64\"\n\
             \x20     sha256 \"{s4}\"\n\
             \x20   end\n\
             \x20 end\n\
             end\n"
        );
        let canonical_migrate = format!(
            "class BusbarMigrate < Formula\n\
             \x20 version \"1.6.0\"\n\
             \x20 BASE = \"https://getbusbar.com/download/busbar-migrate/v#{{version}}\".freeze\n\
             \x20 on_macos do\n\
             \x20   on_arm do\n\
             \x20     url \"#{{BASE}}/busbar-migrate-#{{version}}-aarch64-apple-darwin.tar.gz\"\n\
             \x20     sha256 \"{s1}\"\n\
             \x20   end\n\
             \x20   on_intel do\n\
             \x20     url \"#{{BASE}}/busbar-migrate-#{{version}}-x86_64-apple-darwin.tar.gz\"\n\
             \x20     sha256 \"{s2}\"\n\
             \x20   end\n\
             \x20 end\n\
             \x20 on_linux do\n\
             \x20   on_arm do\n\
             \x20     url \"#{{BASE}}/busbar-migrate-#{{version}}-aarch64-unknown-linux-gnu.tar.gz\"\n\
             \x20     sha256 \"{s3}\"\n\
             \x20   end\n\
             \x20   on_intel do\n\
             \x20     url \"#{{BASE}}/busbar-migrate-#{{version}}-x86_64-unknown-linux-gnu.tar.gz\"\n\
             \x20     sha256 \"{s4}\"\n\
             \x20   end\n\
             \x20 end\n\
             end\n"
        );
        let admin = include_str!("../../../Formula/busbar-admin.rb").to_owned();
        for (source, from, to) in [
            (engine.as_str(), "#{BASE}/busbar-", "#{BASE}/busbar-lite-"),
            (
                canonical_lite.as_str(),
                "#{BASE}/busbar-aarch64-apple-darwin-lite",
                "#{BASE}/busbar-aarch64-apple-darwin.tar.gz",
            ),
            (
                canonical_migrate.as_str(),
                "#{BASE}/busbar-migrate-#{version}-",
                "#{BASE}/busbar-",
            ),
            (admin.as_str(), "#{BASE}/busbar-admin-", "#{BASE}/busbar-"),
        ] {
            for prefix in ["::", ":: ", "Object::", "Object::\t"] {
                let absolute = source.replace("class Busbar", &format!("class {prefix}Busbar"));
                assert!(verify_formula(&absolute).is_ok(), "rejected {prefix}");
                let wrong = absolute.replace(from, to);
                assert_ne!(absolute, wrong);
                assert!(
                    verify_formula(&wrong).is_err(),
                    "accepted wrong asset for {prefix}"
                );
            }
        }
    }

    #[test]
    fn object_qualified_formula_keeps_its_release_repository() {
        let source = include_str!("../tests/golden/6c97aa5/after.rb")
            .replace("class Busbar", "class Object::Busbar")
            .replace("GetBusbar/busbar/", "GetBusbar/other/");
        assert!(verify_formula(&source)
            .unwrap_err()
            .contains("approved GitHub release repository"));
        assert_eq!(
            formula_class_name("class Other::Busbar < Formula"),
            Some("Other::Busbar")
        );
    }

    #[test]
    fn formula_class_rejects_unresolved_namespaces_and_expressions() {
        let engine = include_str!("../tests/golden/6c97aa5/after.rb");
        for name in [
            "Root::Busbar",
            "::Root::Busbar",
            "Other::Example",
            "Outer::Inner::Busbar",
            "Object::Root::Busbar",
            "::Object::Busbar",
            "Object::Object::Busbar",
            "(Object)::Busbar",
            "((::Object))::Busbar",
            "root()::Busbar",
        ] {
            let source = engine.replace("class Busbar", &format!("Root = Object\nclass {name}"));
            let wrong_asset = source.replace("#{BASE}/busbar-", "#{BASE}/busbar-lite-");
            let wrong_repo = source.replace("GetBusbar/busbar/", "GetBusbar/other/");
            for formula in [&wrong_asset, &wrong_repo, &source] {
                assert!(verify_formula(formula).is_err(), "accepted {name}");
            }
        }
    }

    #[test]
    fn staged_formula_rejects_cross_package_archives_even_with_matching_checksums() {
        let dir = Dir::new("staged-package");
        let engine = include_str!("../tests/golden/6c97aa5/after.rb");
        let admin = include_str!("../tests/golden/3673c1f/after.rb")
            .replace("GetBusbar/busbar-admin/", "GetBusbar/busbar-cli-admin/");
        for (source, inputs, from, to) in [
            (
                engine,
                include_str!("../tests/golden/6c97aa5/inputs.txt"),
                "busbar-",
                "busbar-lite-",
            ),
            (
                engine,
                include_str!("../tests/golden/6c97aa5/inputs.txt"),
                "busbar-",
                "busbar-migrate-",
            ),
            (
                admin.as_str(),
                include_str!("../tests/golden/3673c1f/inputs.txt"),
                "busbar-admin-v",
                "busbar-other-v",
            ),
        ] {
            let (version, sums) = inputs.split_once('\n').unwrap();
            let wrong = source.replace(&format!("#{{BASE}}/{from}"), &format!("#{{BASE}}/{to}"));
            assert_ne!(source, wrong);
            fs::write(dir.0.join("SHA256SUMS"), sums.replace(from, to)).unwrap();
            let tag = format!("--release-tag=v{version}");
            let path = dir.0.join("staged.rb");
            for mode in ["--check-shas", "--version"] {
                let mut args = vec!["staged.rb", "--checksums", "SHA256SUMS", &tag, mode];
                let input = if mode == "--check-shas" {
                    args.push("--expected-version");
                    wrong.clone()
                } else {
                    wrong.replace(version, "0.1.0")
                };
                args.push(version);
                fs::write(&path, &input).unwrap();
                let error = run_in_os(&dir.0, &args).unwrap_err();
                assert!(
                    matches!(error, Failure::Error(message) if message.contains("expected busbar"))
                );
                assert_eq!(fs::read_to_string(&path).unwrap(), input);
            }
        }
    }

    #[test]
    fn second_formula_cannot_reset_staged_package_checks() {
        let source = include_str!("../tests/golden/6c97aa5/after.rb")
            .replace("class Busbar <", "class BusbarLite <")
            .replace("1.5.5", "1.6.0");
        let staged = format!("{source}\nclass Other < Formula\nend\n");
        assert!(verify_formula(&staged)
            .unwrap_err()
            .contains("multiple formula classes"));
    }

    #[test]
    fn companion_archives_match_the_package_and_first_release() {
        let source = include_str!("../../../Formula/busbar.rb");
        let version = formula_version(source).unwrap().unwrap();
        let s1 = "1".repeat(64);
        let s2 = "2".repeat(64);
        let s3 = "3".repeat(64);
        let s4 = "4".repeat(64);
        let canonical_lite = format!(
            "class BusbarLite < Formula\n\
             \x20 version \"1.6.0\"\n\
             \x20 BASE = \"https://getbusbar.com/download/busbar/v#{{version}}\".freeze\n\
             \x20 on_macos do\n\
             \x20   on_arm do\n\
             \x20     url \"#{{BASE}}/busbar-aarch64-apple-darwin-lite\"\n\
             \x20     sha256 \"{s1}\"\n\
             \x20   end\n\
             \x20   on_intel do\n\
             \x20     url \"#{{BASE}}/busbar-x86_64-apple-darwin-lite\"\n\
             \x20     sha256 \"{s2}\"\n\
             \x20   end\n\
             \x20 end\n\
             \x20 on_linux do\n\
             \x20   on_arm do\n\
             \x20     url \"#{{BASE}}/busbar-aarch64\"\n\
             \x20     sha256 \"{s3}\"\n\
             \x20   end\n\
             \x20   on_intel do\n\
             \x20     url \"#{{BASE}}/busbar-x86_64\"\n\
             \x20     sha256 \"{s4}\"\n\
             \x20   end\n\
             \x20 end\n\
             end\n"
        );
        let canonical_migrate = format!(
            "class BusbarMigrate < Formula\n\
             \x20 version \"1.6.0\"\n\
             \x20 BASE = \"https://getbusbar.com/download/busbar-migrate/v#{{version}}\".freeze\n\
             \x20 on_macos do\n\
             \x20   on_arm do\n\
             \x20     url \"#{{BASE}}/busbar-migrate-#{{version}}-aarch64-apple-darwin.tar.gz\"\n\
             \x20     sha256 \"{s1}\"\n\
             \x20   end\n\
             \x20   on_intel do\n\
             \x20     url \"#{{BASE}}/busbar-migrate-#{{version}}-x86_64-apple-darwin.tar.gz\"\n\
             \x20     sha256 \"{s2}\"\n\
             \x20   end\n\
             \x20 end\n\
             \x20 on_linux do\n\
             \x20   on_arm do\n\
             \x20     url \"#{{BASE}}/busbar-migrate-#{{version}}-aarch64-unknown-linux-gnu.tar.gz\"\n\
             \x20     sha256 \"{s3}\"\n\
             \x20   end\n\
             \x20   on_intel do\n\
             \x20     url \"#{{BASE}}/busbar-migrate-#{{version}}-x86_64-unknown-linux-gnu.tar.gz\"\n\
             \x20     sha256 \"{s4}\"\n\
             \x20   end\n\
             \x20 end\n\
             end\n"
        );
        for (class, companion) in [
            ("BusbarLite", canonical_lite),
            ("BusbarMigrate", canonical_migrate),
        ] {
            let default_assets = source
                .replace("class Busbar <", &format!("class {class} <"))
                .replace(version, "1.6.0");
            assert!(verify_formula(&companion).is_ok());
            assert!(verify_formula(&default_assets).is_err());
            assert!(verify_formula(&companion.replace("1.6.0", "1.5.9"))
                .unwrap_err()
                .contains("companions require Busbar 1.6.0 or later"));
        }
    }

    #[test]
    fn documented_targets_require_one_archive_and_compatible_dependencies() {
        let source = include_str!("../../../Formula/busbar.rb");
        let (macos, linux) = source.split_once("  on_linux do\n").unwrap();
        let split_linux = linux
            .replacen("    on_arm do\n", "    depends_on arch: :arm64\n", 1)
            .replacen(
                "    end\n    on_intel do\n",
                "  end\n  on_linux do\n    depends_on arch: :x86_64\n",
                1,
            )
            .replacen("    end\n", "", 1);
        let split = format!("{macos}  on_linux do\n{split_linux}");
        let excluded = source.replacen(
            "  on_linux do\n",
            "  on_linux do\n    depends_on :macos\n",
            1,
        );
        for invalid in [split, excluded] {
            assert!(verify_formula(&invalid)
                .unwrap_err()
                .contains("excludes active target"));
        }

        let (linux_blocks, install) = linux.split_once("  def install").unwrap();
        let (_, intel) = linux_blocks.split_once("    on_intel do\n").unwrap();
        let missing =
            format!("{macos}  on_linux do\n    on_intel do\n{intel}  def install{install}");
        assert!(verify_formula(&missing)
            .unwrap_err()
            .contains("expected exactly one archive for Linux/Arm64, found 0"));

        let intel_archive = intel.split_once("    end\n").unwrap().0;
        let extra_archive = intel_archive.replace("busbar-", "busbar-extra-");
        let duplicate = source.replace(intel_archive, &format!("{intel_archive}{extra_archive}"));
        assert!(verify_formula(&duplicate)
            .unwrap_err()
            .contains("expected exactly one archive for Linux/X86_64, found 2"));

        let predicates = source
            .replace("on_macos do", "if OS.mac?")
            .replace("on_linux do", "if ((OS.linux?))")
            .replace("on_arm do", "if Hardware::CPU.arm?")
            .replace("on_intel do", "if Hardware::CPU.intel?");
        assert_eq!(
            verify_formula(&predicates).unwrap(),
            verify_formula(source).unwrap()
        );
    }

    #[test]
    fn platform_condition_accepts_deeply_nested_selectors() {
        let condition = format!(
            "if {}OS.linux?{} then",
            "( ".repeat(5_000),
            " )".repeat(5_000)
        );
        assert_eq!(
            platform_condition(&condition).unwrap().os,
            Some(TargetOs::Linux)
        );
        for invalid in [
            "if (OS.linux?) && (OS.mac?)",
            "if ((OS.linux?)",
            "if (OS.linux?))",
        ] {
            assert!(platform_condition(invalid).is_none(), "{invalid}");
        }
    }

    #[test]
    fn admin_linux_arm64_requires_an_archive_selector_or_platform_requirement() {
        let source = include_str!("../../../Formula/busbar-admin.rb");
        let (prefix, linux) = source.split_once("  on_linux do\n").unwrap();
        let (_, linux) = linux.split_once('\n').unwrap();
        let unguarded = format!("{prefix}  on_linux do\n{linux}");
        assert!(verify_formula(&unguarded)
            .unwrap_err()
            .contains("archive applies to unsupported platform Linux/Arm64"));

        let (archive, rest) = linux.split_once("  end\n").unwrap();
        let selected =
            format!("{prefix}  on_linux do\n    on_intel do\n{archive}    end\n  end\n{rest}");
        let excluded = format!(
            "{prefix}  on_linux do\n    on_arm do\n      depends_on :macos\n    end\n{linux}"
        );
        let expected = verify_formula(source).unwrap();
        assert_eq!(verify_formula(&selected).unwrap(), expected);
        assert_eq!(verify_formula(&excluded).unwrap(), expected);
    }

    #[test]
    fn expected_version_allows_checksum_only_updates_at_the_matching_version() {
        let dir = Dir::new("expected-version");
        let path = dir.write(&formula("1.5.5", &two('a', 'b')));
        let mac = pair(MAC_ARM, 'c');
        let linux = pair(LINUX_INTEL, 'd');
        assert_eq!(
            run_in(
                &dir.0,
                &args(&[
                    "busbar.rb",
                    &mac,
                    &linux,
                    "--expected-version",
                    "1.5.5",
                    "--release-tag",
                    "v1.5.5"
                ])
            ),
            Ok(String::new())
        );
        assert_eq!(
            fs::read_to_string(path).unwrap(),
            formula("1.5.5", &two('c', 'd'))
        );

        for flag in ["--version", "--check-version"] {
            assert!(matches!(
                run_in(
                    &dir.0,
                    &args(&["busbar.rb", "--expected-version", "1.5.5", flag, "1.5.6"])
                ),
                Err(Failure::Usage(_))
            ));
        }
    }

    #[test]
    fn manifest_with_only_native_filename_bytes_has_no_usable_entries() {
        let mut contents = format!("{}  ", hex('a')).into_bytes();
        contents.extend_from_slice(b"\xff.tar.gz\n");
        assert_eq!(
            parse_checksum_bytes(&contents).unwrap_err(),
            "checksums file contains no usable archive entries"
        );
    }

    #[test]
    fn check_shas_verifies_manifest_and_pairs_without_writing() {
        let dir = Dir::new("check-shas");
        let original = formula("1.5.5", &two('a', 'b'));
        let path = dir.write(&original);
        let before = fs::metadata(&path).unwrap();

        for (mac, linux, mismatch) in [
            ('a', 'b', None),
            ('c', 'b', Some(MAC_ARM)),
            ('a', 'd', Some(LINUX_INTEL)),
            ('b', 'a', Some(MAC_ARM)),
        ] {
            dir.write_named(
                "SHA256SUMS",
                &format!("{}  {LINUX_INTEL}\n{}  {MAC_ARM}\n", hex(linux), hex(mac)),
            );
            let mac = pair(MAC_ARM, mac);
            let linux = pair(LINUX_INTEL, linux);
            for arguments in [
                args(&[
                    "busbar.rb",
                    "--check-shas",
                    "--checksums",
                    "SHA256SUMS",
                    "--expected-version",
                    "1.5.5",
                    "--release-tag",
                    "v1.5.5",
                ]),
                args(&[
                    "busbar.rb",
                    "--verify",
                    &linux,
                    &mac,
                    "--expected-version",
                    "1.5.5",
                    "--release-tag",
                    "v1.5.5",
                ]),
            ] {
                let result = run_in(&dir.0, &arguments);
                if let Some(asset) = mismatch {
                    assert!(matches!(result, Err(Failure::Error(message))
                        if message.contains(&format!("sha256 mismatch for archive '{asset}'"))));
                } else {
                    assert_eq!(result, Ok(String::new()));
                }
            }
        }

        let manifest_args = ["busbar.rb", "--check-shas", "--checksums", "SHA256SUMS"];
        let mut wrong_version = args(&manifest_args);
        wrong_version.extend(args(&["--expected-version", "1.5.6"]));
        assert!(matches!(
            run_in(&dir.0, &wrong_version),
            Err(Failure::Error(message)) if message.contains("expected formula version 1.5.6, found 1.5.5")
        ));
        for flag in ["--version", "--check-version"] {
            let mut conflicting = args(&manifest_args);
            conflicting.extend(args(&[flag, "1.5.6"]));
            assert!(matches!(
                run_in(&dir.0, &conflicting),
                Err(Failure::Usage(_))
            ));
        }

        assert_eq!(fs::read_to_string(&path).unwrap(), original);
        let after = fs::metadata(&path).unwrap();
        assert_eq!(after.ino(), before.ino());
        assert_eq!(after.modified().unwrap(), before.modified().unwrap());
        assert!(!dir.0.join(".set-shas.lock").exists());
        assert_eq!(dir.leftovers(), ["SHA256SUMS"]);
    }

    #[test]
    fn check_shas_requires_expected_version_for_versioned_formula() {
        let dir = Dir::new("check-shas-missing-version");
        let original = formula("1.5.5", &two('a', 'b'));
        let path = dir.write(&original);
        dir.write_named(
            "SHA256SUMS",
            &format!("{}  {MAC_ARM}\n{}  {LINUX_INTEL}\n", hex('a'), hex('b')),
        );

        assert!(matches!(
            run_in(&dir.0, &args(&["busbar.rb", "--check-shas", "--checksums", "SHA256SUMS"])),
            Err(Failure::Error(message)) if message.contains("--expected-version is required")
        ));
        assert_eq!(fs::read_to_string(&path).unwrap(), original);

        dir.write(&original.replace("  version \"1.5.5\"\n", ""));
        assert_eq!(
            run_in(
                &dir.0,
                &args(&["busbar.rb", "--check-shas", "--checksums", "SHA256SUMS"])
            ),
            Ok(String::new())
        );
        for mode in [None, Some("--check-shas")] {
            let mut arguments = args(&[
                "busbar.rb",
                "--checksums",
                "SHA256SUMS",
                "--release-tag",
                "v1.5.5",
            ]);
            arguments.extend(mode.map(str::to_owned));
            assert_eq!(
                run_in(&dir.0, &arguments),
                Err(Failure::Error(
                    "--release-tag requires a versioned formula".to_string()
                ))
            );
        }
    }

    #[test]
    fn check_shas_can_read_through_search_only_directories() {
        unsafe extern "C" {
            fn geteuid() -> u32;
        }
        // Root bypasses the directory permission check.
        if unsafe { geteuid() } == 0 {
            return;
        }

        struct RestorePermissions([PathBuf; 3]);
        impl Drop for RestorePermissions {
            fn drop(&mut self) {
                for path in &self.0 {
                    let _ = fs::set_permissions(path, fs::Permissions::from_mode(0o700));
                }
            }
        }

        let dir = Dir::new("search-only");
        fs::create_dir(dir.0.join("Formula")).unwrap();
        fs::create_dir(dir.0.join("release")).unwrap();
        dir.write_named("Formula/tap.rb", &formula("1.5.5", &two('a', 'b')));
        dir.write_named(
            "release/SHA256SUMS",
            &format!("{}  {MAC_ARM}\n{}  {LINUX_INTEL}\n", hex('a'), hex('b')),
        );
        let permissions =
            RestorePermissions([dir.0.clone(), dir.0.join("Formula"), dir.0.join("release")]);
        for path in &permissions.0 {
            fs::set_permissions(path, fs::Permissions::from_mode(0o111)).unwrap();
            assert_eq!(
                fs::read_dir(path).unwrap_err().kind(),
                std::io::ErrorKind::PermissionDenied
            );
        }

        assert_eq!(
            run_in(
                &dir.0,
                &args(&[
                    "Formula/tap.rb",
                    "--check-shas",
                    "--checksums",
                    "release/SHA256SUMS",
                    "--expected-version",
                    "1.5.5",
                    "--release-tag",
                    "v1.5.5",
                ])
            ),
            Ok(String::new())
        );
    }

    #[test]
    fn rejects_multiline_and_splatted_dependencies() {
        let original = formula("1.5.5", &two('a', 'b'));
        for dependency in [
            "depends_on(**{\n        arch: :arm64\n      })",
            "depends_on(\n        :macos\n      )",
            "depends_on {\n        arch: :arm64\n      }",
            "depends_on [\n        :macos\n      ]",
            "depends_on \"example\",\n        arch: :arm64",
            "depends_on :arch =>\n        :arm64",
            concat!("depends_on \\", "\n        :macos"),
            "depends_on\n        .something",
            "depends_on(*[:macos])",
            "depends_on(**{arch: :arm64})",
        ] {
            let source = original.replace(
                "    on_intel do\n",
                &format!("    on_intel do\n      {dependency}\n"),
            );
            assert_eq!(
                verify_formula(&source).unwrap_err(),
                "multiline or splatted depends_on arguments are unsupported",
                "{dependency}"
            );
        }
    }

    #[test]
    fn checksum_verification_and_updates_reject_stale_release_base() {
        let dir = Dir::new("check-shas-stale-base");
        let original = formula("1.5.5", &two('a', 'b')).replace("/v#{version}", "/v1.5.4");
        let path = dir.write(&original);
        let arguments = args(&[
            "busbar.rb",
            "--check-shas",
            "--expected-version",
            "1.5.5",
            &pair(MAC_ARM, 'a'),
            &pair(LINUX_INTEL, 'b'),
        ]);

        assert!(matches!(
            run_in(&dir.0, &arguments),
            Err(Failure::Error(message)) if message.contains("requires BASE to use #{version}")
        ));
        assert_eq!(fs::read_to_string(&path).unwrap(), original);

        let arguments = args(&[
            "busbar.rb",
            "--expected-version",
            "1.5.5",
            &pair(MAC_ARM, 'c'),
            &pair(LINUX_INTEL, 'd'),
        ]);
        assert!(matches!(
            run_in(&dir.0, &arguments),
            Err(Failure::Error(message)) if message.contains("requires BASE to use #{version}")
        ));
        assert_eq!(fs::read_to_string(path).unwrap(), original);
    }

    #[test]
    fn manifest_rejects_duplicate_normalized_names_without_writing() {
        let dir = Dir::new("duplicate-manifest");
        let original = formula("1.5.5", &two('a', 'b'));
        let path = dir.write(&original);
        dir.write_named(
            "SHA256SUMS",
            &format!(
                "{}  ./{MAC_ARM}\n{}  {MAC_ARM}\n{}  {LINUX_INTEL}\n",
                hex('c'),
                hex('c'),
                hex('d')
            ),
        );
        assert!(matches!(
            run_in(&dir.0, &args(&["busbar.rb", "--checksums", "SHA256SUMS"])),
            Err(Failure::Error(message)) if message.contains("duplicate archive entry")
        ));
        assert_eq!(fs::read_to_string(path).unwrap(), original);
    }

    #[test]
    fn cli_rejects_duplicate_explicit_asset_pairs_without_writing() {
        let dir = Dir::new("duplicate-explicit-pairs");
        let original = formula("1.5.5", &two('a', 'b'));
        let path = dir.write(&original);
        let p1 = pair(MAC_ARM, 'c');
        let p2 = pair(MAC_ARM, 'e');
        let p3 = pair(LINUX_INTEL, 'd');
        assert!(matches!(
            run_in(
                &dir.0,
                &args(&[
                    "busbar.rb",
                    "--version",
                    "1.5.6",
                    "--release-tag",
                    "v1.5.6",
                    &p1,
                    &p2,
                    &p3,
                ]),
            ),
            Err(Failure::Error(message)) if message.contains("duplicate archive entry")
        ));
        assert_eq!(fs::read_to_string(path).unwrap(), original);
    }

    #[test]
    fn cli_rejects_oversized_formula_and_manifest_before_parsing() {
        let dir = Dir::new("limits");
        let path = dir.write("invalid formula");
        fs::File::create(&path)
            .unwrap()
            .set_len(MAX_FORMULA_BYTES + 1)
            .unwrap();
        let file = path.to_str().unwrap();
        assert!(matches!(
            run_in(&dir.0, &args(&[file, "--check-version", "1.0.1"])),
            Err(Failure::Error(message)) if message.contains("input exceeds 1048576 bytes")
        ));
        let sums = fs::File::create(dir.0.join("SHA256SUMS")).unwrap();
        sums.set_len(MAX_CHECKSUM_BYTES + 1).unwrap();
        assert!(matches!(
            run_in(&dir.0, &args(&[file, "--checksums", "SHA256SUMS"])),
            Err(Failure::Error(message)) if message.contains("input exceeds 16777216 bytes")
        ));
        let oversized_line = format!("{}  {}", hex('a'), "x".repeat(64 * 1024));
        assert!(parse_checksums_file(&oversized_line)
            .unwrap_err()
            .contains("line exceeds"));
    }

    #[test]
    fn manifest_bounds_entries_and_accepts_unrelated_native_filename_bytes() {
        let sha = hex('a');
        let mut manifest = format!("{sha}  {MAC_ARM}\n{sha}  unrelated-").into_bytes();
        manifest.extend_from_slice(b"\xff\n");
        let entries = parse_checksum_bytes(&manifest).unwrap();
        assert_eq!(entries.len(), 1);
        assert_eq!(entries[MAC_ARM], sha);

        use std::fmt::Write as _;
        let mut manifest = String::new();
        for index in 0..=65_536 {
            writeln!(manifest, "{sha}  asset-{index}").unwrap();
        }
        assert!(parse_checksums_file(&manifest)
            .unwrap_err()
            .contains("exceeds 65536 entries"));
    }

    #[test]
    fn tab_delimited_formula_class_recognizes_version_and_targets() {
        let dir = Dir::new("tab-class");
        let source = include_str!("../tests/golden/6c97aa5/after.rb")
            .replacen("class Busbar < Formula", "class\tBusbar < Formula", 1)
            .replacen("version \"1.5.5\"", "version \"1.5.5\";", 1);
        assert_eq!(formula_version(&source).unwrap(), Some("1.5.5"));
        verify_formula(&source).unwrap();

        let path = dir.0.join("busbar.rb");
        fs::write(&path, &source).unwrap();
        let (_, manifest) = include_str!("../tests/golden/6c97aa5/inputs.txt")
            .split_once('\n')
            .unwrap();
        fs::write(dir.0.join("--release.sums"), manifest).unwrap();
        run_in_os(
            &dir.0,
            &[
                "busbar.rb",
                "--check-shas",
                "--checksums=--release.sums",
                "--expected-version=1.5.5",
                "--release-tag=v1.5.5",
            ],
        )
        .unwrap();

        let extra_end = format!("{source}\nend\n");
        assert!(verify_formula(&extra_end)
            .unwrap_err()
            .contains("unexpected end without matching block"));

        let admin_src = include_str!("../tests/golden/3673c1f/after.rb")
            .replacen(
                "https://github.com/GetBusbar/busbar-admin/",
                "https://github.com/GetBusbar/busbar-cli-admin/",
                1,
            )
            .replacen("depends_on arch: :x86_64", "depends_on arch: :x86_64;", 1);
        verify_formula(&admin_src).unwrap();
        let admin_path = dir.0.join("busbar-admin.rb");
        fs::write(&admin_path, &admin_src).unwrap();
        let (_, admin_manifest) = include_str!("../tests/golden/3673c1f/inputs.txt")
            .split_once('\n')
            .unwrap();
        fs::write(dir.0.join("admin.sums"), admin_manifest).unwrap();
        run_in_os(
            &dir.0,
            &[
                "busbar-admin.rb",
                "--check-shas",
                "--checksums=admin.sums",
                "--expected-version=0.2.4",
                "--release-tag=v0.2.4",
            ],
        )
        .unwrap();
    }

    #[test]
    #[cfg(target_os = "linux")]
    fn cli_preserves_non_utf8_paths_and_rejects_non_utf8_text() {
        use std::os::unix::ffi::OsStringExt;

        let dir = Dir::new("native-paths");
        let formula_name = OsString::from_vec(b"formula-\xff.rb".to_vec());
        let sums_name = OsString::from_vec(b"sums-\xff".to_vec());
        let path = dir.0.join(&formula_name);
        fs::write(&path, formula("1.0.0", &two('a', 'b'))).unwrap();
        fs::write(
            dir.0.join(&sums_name),
            format!("{}  {MAC_ARM}\n{}  {LINUX_INTEL}\n", hex('c'), hex('d')),
        )
        .unwrap();

        let mut inline = OsString::from("--checksums=");
        inline.push(sums_name);
        run_in_os(
            &dir.0,
            &[
                formula_name.clone(),
                inline,
                "--expected-version=1.0.0".into(),
                "--release-tag=v1.0.0".into(),
            ],
        )
        .unwrap();
        assert_eq!(
            fs::read_to_string(&path).unwrap(),
            formula("1.0.0", &two('c', 'd'))
        );

        let bad_text = OsString::from_vec(vec![0xff]);
        assert!(matches!(
            run_in_os(&dir.0, &[formula_name, "--version".into(), bad_text]),
            Err(Failure::Usage(message)) if message.contains("valid UTF-8")
        ));
    }

    #[test]
    fn rejects_unmatched_delimiters_and_wrong_release_repository() {
        let dir = Dir::new("delimiters-and-repo");
        fs::create_dir_all(dir.0.join("Formula")).unwrap();

        let busbar_src = include_str!("../../../Formula/busbar.rb");
        let unclosed_paren = busbar_src.replacen("desc \"", "desc(\"", 1);
        assert!(verify_formula(&unclosed_paren)
            .unwrap_err()
            .contains("unclosed Ruby parenthesis"));

        let unclosed_bracket =
            busbar_src.replacen("def install", "def install\n    args = [\"a\"", 1);
        assert!(verify_formula(&unclosed_bracket)
            .unwrap_err()
            .contains("unclosed Ruby bracket"));

        let mut wrong_busbar_lines: Vec<String> = busbar_src.lines().map(str::to_string).collect();
        let mut busbar_replaced = false;
        for line in &mut wrong_busbar_lines {
            if line.trim_start().starts_with("BASE =") {
                *line =
                    r#"  BASE = "https://github.com/evil/busbar/releases/download/v#{version}".freeze"#
                        .to_string();
                busbar_replaced = true;
                break;
            }
        }
        assert!(busbar_replaced, "expected BASE line in Formula/busbar.rb");
        let wrong_busbar_repo = format!("{}\n", wrong_busbar_lines.join("\n"));
        assert_ne!(wrong_busbar_repo, busbar_src);
        fs::write(dir.0.join("Formula/busbar.rb"), &wrong_busbar_repo).unwrap();
        let busbar_ver = formula_version(busbar_src).unwrap().unwrap();
        let mut busbar_sums = String::new();
        for (sha, asset) in busbar_src
            .lines()
            .filter_map(|l| l.trim().strip_prefix("sha256 \"")?.strip_suffix('"'))
            .zip(verify_formula(busbar_src).unwrap())
        {
            busbar_sums.push_str(&format!("{sha}  {asset}\n"));
        }
        fs::write(dir.0.join("busbar.sums"), &busbar_sums).unwrap();
        let err = run_in_os(
            &dir.0,
            &[
                "Formula/busbar.rb",
                "--check-shas",
                "--checksums=busbar.sums",
                &format!("--expected-version={busbar_ver}"),
                &format!("--release-tag=v{busbar_ver}"),
            ],
        )
        .unwrap_err();
        assert!(
            matches!(err, Failure::Error(ref msg) if msg.contains("approved GitHub release repository")),
            "unexpected error: {err:?}"
        );

        let direct_evil_busbar = busbar_src.replacen(
            "#{BASE}/busbar-aarch64-apple-darwin.tar.gz",
            "https://github.com/evil/busbar/releases/download/v#{version}/busbar-aarch64-apple-darwin.tar.gz",
            1,
        );
        assert_ne!(direct_evil_busbar, busbar_src);
        let direct_path = dir.0.join("Formula/busbar.rb");
        fs::write(&direct_path, &direct_evil_busbar).unwrap();
        let err_check = run_in_os(
            &dir.0,
            &[
                "Formula/busbar.rb",
                "--check-shas",
                "--checksums=busbar.sums",
                &format!("--expected-version={busbar_ver}"),
                &format!("--release-tag=v{busbar_ver}"),
            ],
        )
        .unwrap_err();
        assert!(
            matches!(err_check, Failure::Error(ref msg) if msg.contains("must reference the approved GitHub release repository")),
            "unexpected direct-url --check-shas error: {err_check:?}"
        );
        let mut updated_sums = String::new();
        for (i, asset) in verify_formula(busbar_src).unwrap().iter().enumerate() {
            let fill = char::from(b'a' + (i as u8));
            updated_sums.push_str(&format!("{}  {asset}\n", hex(fill)));
        }
        fs::write(dir.0.join("busbar-update.sums"), &updated_sums).unwrap();
        let err_update = run_in_os(
            &dir.0,
            &[
                "Formula/busbar.rb",
                "--checksums=busbar-update.sums",
                &format!("--expected-version={busbar_ver}"),
                &format!("--release-tag=v{busbar_ver}"),
            ],
        )
        .unwrap_err();
        assert!(
            matches!(err_update, Failure::Error(ref msg) if msg.contains("must reference the approved GitHub release repository")),
            "unexpected direct-url update error: {err_update:?}"
        );
        assert_eq!(
            fs::read_to_string(&direct_path).unwrap(),
            direct_evil_busbar
        );

        let admin_src = include_str!("../../../Formula/busbar-admin.rb");
        let mut wrong_admin_lines: Vec<String> = admin_src.lines().map(str::to_string).collect();
        let mut admin_replaced = false;
        for line in &mut wrong_admin_lines {
            if line.trim_start().starts_with("BASE =") {
                *line = r#"  BASE = "https://github.com/GetBusbar/busbar-admin/releases/download/v#{version}".freeze"#
                    .to_string();
                admin_replaced = true;
                break;
            }
        }
        assert!(
            admin_replaced,
            "expected BASE line in Formula/busbar-admin.rb"
        );
        let wrong_admin_repo = format!("{}\n", wrong_admin_lines.join("\n"));
        assert_ne!(wrong_admin_repo, admin_src);
        fs::write(dir.0.join("Formula/busbar-admin.rb"), &wrong_admin_repo).unwrap();
        let admin_ver = formula_version(admin_src).unwrap().unwrap();
        let mut admin_sums = String::new();
        for (sha, asset) in admin_src
            .lines()
            .filter_map(|l| l.trim().strip_prefix("sha256 \"")?.strip_suffix('"'))
            .zip(verify_formula(admin_src).unwrap())
        {
            admin_sums.push_str(&format!("{sha}  {asset}\n"));
        }
        fs::write(dir.0.join("admin.sums"), &admin_sums).unwrap();
        let err = run_in_os(
            &dir.0,
            &[
                "Formula/busbar-admin.rb",
                "--check-shas",
                "--checksums=admin.sums",
                &format!("--expected-version={admin_ver}"),
                &format!("--release-tag=v{admin_ver}"),
            ],
        )
        .unwrap_err();
        assert!(
            matches!(err, Failure::Error(ref msg) if msg.contains("approved GitHub release repository")),
            "unexpected error: {err:?}"
        );

        let err_lower = run_in_os(
            &dir.0,
            &[
                "formula/busbar-admin.rb",
                "--check-shas",
                "--checksums=admin.sums",
                &format!("--expected-version={admin_ver}"),
                &format!("--release-tag=v{admin_ver}"),
            ],
        )
        .unwrap_err();
        #[cfg(target_os = "macos")]
        assert!(
            matches!(err_lower, Failure::Error(ref msg) if msg.contains("approved GitHub release repository")),
            "unexpected error for lowercase path on macOS: {err_lower:?}"
        );
        #[cfg(not(target_os = "macos"))]
        assert!(
            matches!(err_lower, Failure::Error(ref msg) if msg.contains("No such file") || msg.contains("not found") || msg.contains("approved GitHub release repository")),
            "unexpected error for lowercase path on non-macOS: {err_lower:?}"
        );

        let broken_ruby =
            busbar_src.replacen("bin.install \"busbar\"", "bin.install \"busbar\",", 1);
        fs::write(dir.0.join("Formula/busbar.rb"), &broken_ruby).unwrap();
        let err_syntax = run_in_os(
            &dir.0,
            &[
                "Formula/busbar.rb",
                "--check-shas",
                "--checksums=busbar.sums",
                &format!("--expected-version={busbar_ver}"),
                &format!("--release-tag=v{busbar_ver}"),
            ],
        )
        .unwrap_err();
        assert!(
            matches!(err_syntax, Failure::Error(ref msg) if msg.contains("Ruby syntax check")),
            "unexpected error for invalid Ruby: {err_syntax:?}"
        );

        let local_url_var = busbar_src.replacen(
            "bin.install \"busbar\"",
            "url=\"unused\"\n    bin.install \"busbar\"",
            1,
        );
        verify_formula(&local_url_var).unwrap();
    }

    #[test]
    fn check_ruby_syntax_drains_large_stderr_without_deadlock() {
        let mut noisy = String::with_capacity(120_000);
        noisy.push_str("class Noisy\n");
        for _ in 0..4000 {
            noisy.push_str("  /a/ =~ \"a\" if /x/\n");
        }
        noisy.push_str("end\n");
        check_ruby_syntax(noisy.as_bytes()).unwrap();
    }

    #[test]
    fn check_ruby_syntax_accepts_large_data_section_after_end_marker() {
        let mut formula = String::with_capacity(280_000);
        formula.push_str("class LargeData < Formula\n  def install\n    bin.install \"busbar\"\n  end\nend\n__END__\n");
        for _ in 0..4096 {
            formula.push_str("0123456789abcdef0123456789abcdef0123456789abcdef0123456789abcdef\n");
        }
        check_ruby_syntax(formula.as_bytes()).unwrap();
    }

    #[test]
    fn getbusbar_download_base_accepted_for_busbar_and_rejected_for_admin() {
        let dir = Dir::new("getbusbar-base");
        fs::create_dir(dir.0.join("Formula")).unwrap();
        let busbar_src = include_str!("../../../Formula/busbar.rb").replacen(
            "https://github.com/GetBusbar/busbar/releases/download/v#{version}",
            "https://getbusbar.com/download/busbar/v#{version}",
            1,
        );
        fs::write(dir.0.join("Formula/busbar.rb"), &busbar_src).unwrap();
        let busbar_ver = formula_version(&busbar_src).unwrap().unwrap();
        let mut busbar_sums = String::new();
        for (sha, asset) in busbar_src
            .lines()
            .filter_map(|l| l.trim().strip_prefix("sha256 \"")?.strip_suffix('"'))
            .zip(verify_formula(&busbar_src).unwrap())
        {
            busbar_sums.push_str(&format!("{sha}  {asset}\n"));
        }
        fs::write(dir.0.join("busbar.sums"), &busbar_sums).unwrap();
        run_in_os(
            &dir.0,
            &[
                "Formula/busbar.rb",
                "--check-shas",
                "--checksums=busbar.sums",
                &format!("--expected-version={busbar_ver}"),
                &format!("--release-tag=v{busbar_ver}"),
            ],
        )
        .unwrap();
        let bumped_ver = "9.9.9";
        let mut new_sums = String::new();
        for (idx, asset) in verify_formula(&busbar_src).unwrap().into_iter().enumerate() {
            let ch = char::from(b'a' + (idx as u8));
            let digest: String = std::iter::repeat_n(ch, 64).collect();
            new_sums.push_str(&format!("{digest}  {asset}\n"));
        }
        fs::write(dir.0.join("busbar-new.sums"), &new_sums).unwrap();
        run_in_os(
            &dir.0,
            &[
                "Formula/busbar.rb",
                &format!("--version={bumped_ver}"),
                "--checksums=busbar-new.sums",
                &format!("--release-tag=v{bumped_ver}"),
            ],
        )
        .unwrap();

        let admin_orig = include_str!("../../../Formula/busbar-admin.rb");
        let admin_assets = verify_formula(admin_orig).unwrap();
        let admin_src = admin_orig.replacen(
            "https://github.com/GetBusbar/busbar-cli-admin/releases/download/v#{version}",
            "https://getbusbar.com/download/busbar/v#{version}",
            1,
        );
        fs::write(dir.0.join("Formula/busbar-admin.rb"), &admin_src).unwrap();
        let admin_ver = formula_version(&admin_src).unwrap().unwrap();
        let mut admin_sums = String::new();
        for (sha, asset) in admin_src
            .lines()
            .filter_map(|l| l.trim().strip_prefix("sha256 \"")?.strip_suffix('"'))
            .zip(admin_assets)
        {
            admin_sums.push_str(&format!("{sha}  {asset}\n"));
        }
        fs::write(dir.0.join("admin.sums"), &admin_sums).unwrap();
        let err = run_in_os(
            &dir.0,
            &[
                "Formula/busbar-admin.rb",
                "--check-shas",
                "--checksums=admin.sums",
                &format!("--expected-version={admin_ver}"),
                &format!("--release-tag=v{admin_ver}"),
            ],
        )
        .unwrap_err();
        assert!(
            matches!(err, Failure::Error(ref msg) if msg.contains("approved GitHub release repository")),
            "admin formula must reject getbusbar.com BASE, got: {err:?}"
        );
    }

    #[test]
    fn invalid_utf8_before_end_marker_reports_utf8_error() {
        let mut bytes = b"class Busbar < Formula\n  desc \"caf".to_vec();
        bytes.push(0xe9);
        bytes.extend_from_slice(b"\"\nend\n");
        let err = formula_text(&bytes).unwrap_err();
        assert!(
            err.contains("utf-8") || err.contains("UTF-8"),
            "expected UTF-8 decode error instead of unclosed block error, got: {err}"
        );
    }

    #[test]
    fn check_ruby_syntax_accepts_non_ascii_formula_in_c_locale() {
        let mut busbar_src = include_str!("../../../Formula/busbar.rb").to_string();
        busbar_src = busbar_src.replacen("class Busbar < Formula\n", "# caf\u{00e9}\nclass Busbar < Formula\n", 1);
        check_ruby_syntax_with_env(busbar_src.as_bytes(), &[("LC_ALL", "C"), ("LANG", "C")]).unwrap();
    }

    #[test]
    fn live_tap_identity_applies_when_invoked_from_formula_dir() {
        let dir = Dir::new("formula-cwd");
        let formula_dir = dir.0.join("Formula");
        fs::create_dir(&formula_dir).unwrap();
        let renamed = include_str!("../../../Formula/busbar.rb")
            .replacen("class Busbar < Formula", "class RenamedBusbar < Formula", 1);
        fs::write(formula_dir.join("busbar.rb"), renamed).unwrap();
        let ver = formula_version(include_str!("../../../Formula/busbar.rb"))
            .unwrap()
            .unwrap();
        let sums = [
            format!("{}  busbar-aarch64-apple-darwin.tar.gz", "a".repeat(64)),
            format!("{}  busbar-x86_64-apple-darwin.tar.gz", "b".repeat(64)),
            format!("{}  busbar-x86_64-unknown-linux-gnu.tar.gz", "c".repeat(64)),
            format!("{}  busbar-aarch64-unknown-linux-gnu.tar.gz", "d".repeat(64)),
        ]
        .join("\n");
        fs::write(formula_dir.join("engine.sums"), sums).unwrap();
        let err = run_in(
            &formula_dir,
            &args(&[
                "busbar.rb",
                "--check-shas",
                "--checksums=engine.sums",
                &format!("--expected-version={ver}"),
                &format!("--release-tag=v{ver}"),
            ]),
        )
        .unwrap_err();
        assert!(
            matches!(err, Failure::Error(ref msg) if msg.contains("expected 'class Busbar < Formula' for live tap formula")),
            "expected live tap class check from Formula/ cwd, got: {err:?}"
        );
    }

    #[test]
    fn migrate_formula_rejects_unversioned_and_mismatched_archives() {
        let unversioned = r##"class BusbarMigrate < Formula
  version "1.6.0"
  BASE = "https://getbusbar.com/download/busbar-migrate/v#{version}".freeze
  on_macos do
    on_arm do
      url "#{BASE}/busbar-migrate-aarch64-apple-darwin.tar.gz"
      sha256 "1111111111111111111111111111111111111111111111111111111111111111"
    end
  end
end
"##;
        let err = verify_formula(unversioned).unwrap_err();
        assert!(
            err.contains("must reference a versioned busbar-migrate archive"),
            "expected unversioned migrate error, got: {err}"
        );

        let mismatched = r##"class BusbarMigrate < Formula
  version "1.6.0"
  BASE = "https://getbusbar.com/download/busbar-migrate/v#{version}".freeze
  on_macos do
    on_arm do
      url "#{BASE}/busbar-migrate-#{version}-x86_64-apple-darwin.tar.gz"
      sha256 "1111111111111111111111111111111111111111111111111111111111111111"
    end
    on_intel do
      url "#{BASE}/busbar-migrate-#{version}-aarch64-apple-darwin.tar.gz"
      sha256 "2222222222222222222222222222222222222222222222222222222222222222"
    end
  end
  on_linux do
    on_arm do
      url "#{BASE}/busbar-migrate-#{version}-aarch64-unknown-linux-gnu.tar.gz"
      sha256 "3333333333333333333333333333333333333333333333333333333333333333"
    end
    on_intel do
      url "#{BASE}/busbar-migrate-#{version}-x86_64-unknown-linux-gnu.tar.gz"
      sha256 "4444444444444444444444444444444444444444444444444444444444444444"
    end
  end
end
"##;
        let err = verify_formula(mismatched).unwrap_err();
        assert!(
            err.contains("incorrect Migrate archive"),
            "expected mismatched migrate archive error, got: {err}"
        );
    }

    #[test]
    fn heredoc_interpolation_allows_bare_reads_and_rejects_setters() {
        let mut caveats_formula = include_str!("../../../Formula/busbar.rb")
            .strip_suffix("end\n")
            .expect("ends with end")
            .to_string();
        caveats_formula.push_str(
            "  def caveats\n    <<~EOS\n      busbar #{version} is installed.\n    EOS\n  end\nend\n",
        );
        verify_formula(&caveats_formula).expect("bare #{version} read in heredoc must pass");

        let mut setter_formula = include_str!("../../../Formula/busbar.rb")
            .strip_suffix("end\n")
            .expect("ends with end")
            .to_string();
        setter_formula.push_str(
            "  def caveats\n    <<~EOS\n      #{version \"1.2.3\"}\n    EOS\n  end\nend\n",
        );
        let err = verify_formula(&setter_formula).unwrap_err();
        assert!(
            err.contains("heredoc interpolation"),
            "expected heredoc declaration error, got: {err}"
        );
    }

    #[test]
    fn non_regular_formula_and_manifest_are_rejected_without_blocking() {
        use std::process::Command;
        use std::sync::mpsc;
        use std::time::Duration;

        let dir = Dir::new("non-regular-cli");
        let ok = dir.write(&formula("1.0.0", &two('a', 'b')));
        fs::create_dir(dir.0.join("dir.rb")).unwrap();
        let p1 = pair(MAC_ARM, 'c');
        let p2 = pair(LINUX_INTEL, 'd');

        let err = run_in(
            &dir.0,
            &args(&[
                "dir.rb",
                "--expected-version",
                "1.0.0",
                "--release-tag",
                "v1.0.0",
                &p1,
                &p2,
            ]),
        )
        .unwrap_err();
        assert!(
            matches!(err, Failure::Error(ref msg) if msg.contains("not a regular file")),
            "expected directory formula rejection, got: {err:?}"
        );

        let err = run_in(
            &dir.0,
            &args(&[
                ok.to_str().unwrap(),
                "--expected-version",
                "1.0.0",
                "--release-tag",
                "v1.0.0",
                "--checksums",
                "dir.rb",
            ]),
        )
        .unwrap_err();
        assert!(
            matches!(err, Failure::Error(ref msg) if msg.contains("not a regular file")),
            "expected directory manifest rejection, got: {err:?}"
        );

        let fifo_formula = dir.0.join("fifo.rb");
        assert!(Command::new("mkfifo")
            .arg(&fifo_formula)
            .status()
            .unwrap()
            .success());
        let fifo_sums = dir.0.join("fifo.sums");
        assert!(Command::new("mkfifo")
            .arg(&fifo_sums)
            .status()
            .unwrap()
            .success());

        let (tx, rx) = mpsc::channel();
        let root = dir.0.clone();
        let ok_str = ok.to_str().unwrap().to_string();
        std::thread::spawn(move || {
            let r1 = run_in(
                &root,
                &args(&[
                    "fifo.rb",
                    "--expected-version",
                    "1.0.0",
                    "--release-tag",
                    "v1.0.0",
                    &p1,
                    &p2,
                ]),
            );
            let r2 = run_in(
                &root,
                &args(&[
                    &ok_str,
                    "--expected-version",
                    "1.0.0",
                    "--release-tag",
                    "v1.0.0",
                    "--checksums",
                    "fifo.sums",
                ]),
            );
            let _ = tx.send((r1, r2));
        });
        let (r1, r2) = rx
            .recv_timeout(Duration::from_secs(2))
            .expect("FIFO open must not block");
        assert!(matches!(r1, Err(Failure::Error(ref msg)) if msg.contains("not a regular file")));
        assert!(matches!(r2, Err(Failure::Error(ref msg)) if msg.contains("not a regular file")));
    }

    #[test]
    fn continued_literal_with_def_text_does_not_hide_outer_block_parameter() {
        let mut source = formula("1.0.0", &two('a', 'b'))
            .strip_suffix("end\n")
            .expect("ends with end")
            .to_string();
        source.push_str(
            "  def install\n    [4].each do |n|\n      puts \"a\ndef z\"; [1].each do |m| puts n /2; end\n    end\n    bin.install \"busbar\"\n  end\nend\n",
        );
        check_ruby_syntax(source.as_bytes()).unwrap();
        verify_formula(&source).unwrap();
    }

    #[test]
    fn canonical_lite_and_migrate_contracts_fail_closed() {
        let s1 = "1".repeat(64);
        let s2 = "2".repeat(64);
        let s3 = "3".repeat(64);
        let s4 = "4".repeat(64);

        let canonical_lite = format!(
            "class BusbarLite < Formula\n\
             \x20 version \"1.6.0\"\n\
             \x20 BASE = \"https://getbusbar.com/download/busbar/v#{{version}}\".freeze\n\
             \x20 on_macos do\n\
             \x20   on_arm do\n\
             \x20     url \"#{{BASE}}/busbar-aarch64-apple-darwin-lite\"\n\
             \x20     sha256 \"{s1}\"\n\
             \x20   end\n\
             \x20   on_intel do\n\
             \x20     url \"#{{BASE}}/busbar-x86_64-apple-darwin-lite\"\n\
             \x20     sha256 \"{s2}\"\n\
             \x20   end\n\
             \x20 end\n\
             \x20 on_linux do\n\
             \x20   on_arm do\n\
             \x20     url \"#{{BASE}}/busbar-aarch64\"\n\
             \x20     sha256 \"{s3}\"\n\
             \x20   end\n\
             \x20   on_intel do\n\
             \x20     url \"#{{BASE}}/busbar-x86_64\"\n\
             \x20     sha256 \"{s4}\"\n\
             \x20   end\n\
             \x20 end\n\
             end\n"
        );
        assert_eq!(
            verify_formula(&canonical_lite).unwrap(),
            vec![
                "busbar-aarch64-apple-darwin-lite",
                "busbar-x86_64-apple-darwin-lite",
                "busbar-aarch64",
                "busbar-x86_64",
            ]
        );

        let linux_only_lite = format!(
            "class BusbarLite < Formula\n\
             \x20 version \"1.6.0\"\n\
             \x20 BASE = \"https://getbusbar.com/download/busbar/v#{{version}}\".freeze\n\
             \x20 depends_on :linux\n\
             \x20 on_linux do\n\
             \x20   on_arm do\n\
             \x20     url \"#{{BASE}}/busbar-aarch64\"\n\
             \x20     sha256 \"{s3}\"\n\
             \x20   end\n\
             \x20   on_intel do\n\
             \x20     url \"#{{BASE}}/busbar-x86_64\"\n\
             \x20     sha256 \"{s4}\"\n\
             \x20   end\n\
             \x20 end\n\
             end\n"
        );
        assert!(verify_formula(&linux_only_lite).is_err());

        let legacy_tarball_lite = format!(
            "class BusbarLite < Formula\n\
             \x20 version \"1.6.0\"\n\
             \x20 BASE = \"https://getbusbar.com/download/busbar/v#{{version}}\".freeze\n\
             \x20 on_macos do\n\
             \x20   on_arm do\n\
             \x20     url \"#{{BASE}}/busbar-lite-aarch64-apple-darwin.tar.gz\"\n\
             \x20     sha256 \"{s1}\"\n\
             \x20   end\n\
             \x20   on_intel do\n\
             \x20     url \"#{{BASE}}/busbar-lite-x86_64-apple-darwin.tar.gz\"\n\
             \x20     sha256 \"{s2}\"\n\
             \x20   end\n\
             \x20 end\n\
             \x20 on_linux do\n\
             \x20   on_arm do\n\
             \x20     url \"#{{BASE}}/busbar-lite-aarch64-unknown-linux-gnu.tar.gz\"\n\
             \x20     sha256 \"{s3}\"\n\
             \x20   end\n\
             \x20   on_intel do\n\
             \x20     url \"#{{BASE}}/busbar-lite-x86_64-unknown-linux-gnu.tar.gz\"\n\
             \x20     sha256 \"{s4}\"\n\
             \x20   end\n\
             \x20 end\n\
             end\n"
        );
        assert!(verify_formula(&legacy_tarball_lite)
            .unwrap_err()
            .contains("incorrect Lite binary"));

        let canonical_migrate = format!(
            "class BusbarMigrate < Formula\n\
             \x20 version \"1.6.0\"\n\
             \x20 BASE = \"https://getbusbar.com/download/busbar-migrate/v#{{version}}\".freeze\n\
             \x20 on_macos do\n\
             \x20   on_arm do\n\
             \x20     url \"#{{BASE}}/busbar-migrate-#{{version}}-aarch64-apple-darwin.tar.gz\"\n\
             \x20     sha256 \"{s1}\"\n\
             \x20   end\n\
             \x20   on_intel do\n\
             \x20     url \"#{{BASE}}/busbar-migrate-#{{version}}-x86_64-apple-darwin.tar.gz\"\n\
             \x20     sha256 \"{s2}\"\n\
             \x20   end\n\
             \x20 end\n\
             \x20 on_linux do\n\
             \x20   on_arm do\n\
             \x20     url \"#{{BASE}}/busbar-migrate-#{{version}}-aarch64-unknown-linux-gnu.tar.gz\"\n\
             \x20     sha256 \"{s3}\"\n\
             \x20   end\n\
             \x20   on_intel do\n\
             \x20     url \"#{{BASE}}/busbar-migrate-#{{version}}-x86_64-unknown-linux-gnu.tar.gz\"\n\
             \x20     sha256 \"{s4}\"\n\
             \x20   end\n\
             \x20 end\n\
             end\n"
        );
        assert_eq!(
            verify_formula(&canonical_migrate).unwrap(),
            vec![
                "busbar-migrate-1.6.0-aarch64-apple-darwin.tar.gz",
                "busbar-migrate-1.6.0-x86_64-apple-darwin.tar.gz",
                "busbar-migrate-1.6.0-aarch64-unknown-linux-gnu.tar.gz",
                "busbar-migrate-1.6.0-x86_64-unknown-linux-gnu.tar.gz",
            ]
        );

        let engine_hosted_migrate = canonical_migrate.replace(
            "https://getbusbar.com/download/busbar-migrate/v#{version}",
            "https://getbusbar.com/download/busbar/v#{version}",
        );
        assert!(verify_formula(&engine_hosted_migrate).is_err());

        let github_hosted_migrate = canonical_migrate.replace(
            "https://getbusbar.com/download/busbar-migrate/v#{version}",
            "https://github.com/GetBusbar/busbar-migrate/releases/download/v#{version}",
        );
        assert!(verify_formula(&github_hosted_migrate).is_err());

        let unversioned_migrate =
            canonical_migrate.replace("busbar-migrate-#{version}-", "busbar-migrate-");
        assert!(verify_formula(&unversioned_migrate).is_err());

        let hardcoded_version_migrate =
            canonical_migrate.replace("busbar-migrate-#{version}-", "busbar-migrate-1.6.0-");
        assert!(verify_formula(&hardcoded_version_migrate).is_err());
    }
}
