//! Validate release versions and atomically update a formula's version/checksums.
//!
//! Each checksum is strictly matched to its archive filename (from `SHA256SUMS` or explicit
//! `ASSET=SHA256` pairs) and verified against the enclosing OS/architecture block in the formula.
//! Std only.

use std::cmp::Ordering;
use std::collections::{BTreeMap, BTreeSet};
use std::fs;
use std::io::Write;
use std::os::unix::fs::PermissionsExt;
use std::path::{Path, PathBuf};
use std::sync::atomic::{AtomicU64, Ordering as AtomicOrdering};

pub type Result<T> = std::result::Result<T, String>;

pub const USAGE: &str = "usage: set-shas FORMULA --checksums FILE [--version VERSION]\n       \
set-shas FORMULA ASSET=SHA256 [ASSET=SHA256 ...] [--version VERSION]\n       \
set-shas FORMULA --check-version VERSION\n\n\
Each checksum must be bound to the exact archive filename referenced by a url\n\
declaration in the formula (either via a SHA256SUMS file or ASSET=SHA256 pairs).\n\
Positional bare SHA256 values are rejected to prevent silent architecture swaps.";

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

// Byte span of the quoted value of a `version "X"` line, relative to the line.
fn version_value(line: &str) -> Option<(usize, usize)> {
    let trimmed = line.trim_start();
    let lead = line.len() - trimmed.len();
    let prefix = "version \"";
    let rest = trimmed.strip_prefix(prefix)?;
    let end = rest.find('"')?;
    if end == 0 || !rest[end + 1..].chars().all(|c| c == ' ' || c == '\t') {
        return None;
    }
    Some((lead + prefix.len(), lead + prefix.len() + end))
}

fn formula_version_span(source: &str) -> Result<Option<(usize, usize)>> {
    let mut spans: Vec<(usize, usize)> = Vec::new();
    let mut heredoc_end: Option<String> = None;
    for (start, line) in lines(source) {
        if heredoc_end.is_some() {
            if heredoc_end.as_deref() == Some(line.trim_start_matches([' ', '\t'])) {
                heredoc_end = None;
            }
            continue;
        }
        if let Some((from, to)) = version_value(line) {
            spans.push((start + from, start + to));
        }
        let code = strip_comment(line).trim();
        if let Some(tag) = heredoc_tag(code) {
            heredoc_end = Some(tag.to_string());
        }
    }
    match spans.len() {
        0 => Ok(None),
        1 => Ok(Some(spans[0])),
        _ => Err("expected exactly one explicit formula version".to_string()),
    }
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
    let mut map = BTreeMap::new();
    for (idx, raw_line) in contents.lines().enumerate() {
        let line = raw_line.trim();
        if line.is_empty() {
            continue;
        }
        let line_no = idx + 1;
        let split = line.find([' ', '\t']).ok_or_else(|| {
            format!(
                "checksums line {}: expected '<sha256>  <filename>'",
                line_no
            )
        })?;
        let sha = &line[..split];
        if !is_sha256(sha) {
            return Err(format!(
                "checksums line {}: checksums must be 64 lowercase hexadecimal digits",
                line_no
            ));
        }
        let rest = line[split..].trim_start_matches([' ', '\t']);
        let asset = rest.strip_prefix('*').unwrap_or(rest);
        let asset = asset.strip_prefix("./").unwrap_or(asset);
        validate_asset_name(asset).map_err(|e| format!("checksums line {}: {}", line_no, e))?;
        if map.insert(asset.to_string(), sha.to_string()).is_some() {
            return Err(format!(
                "checksums line {}: duplicate archive entry '{}'",
                line_no, asset
            ));
        }
    }
    if map.is_empty() {
        return Err("checksums file contains no entries".to_string());
    }
    Ok(map)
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
    let (_, tail) = raw_url
        .rsplit_once('/')
        .ok_or_else(|| format!("url '{}' has no archive filename", raw_url))?;
    let resolved = if tail.contains("#{version}") {
        let ver = target_version
            .ok_or_else(|| "expected exactly one explicit formula version".to_string())?;
        tail.replace("#{version}", ver)
    } else {
        tail.to_string()
    };
    if resolved.contains("#{") {
        return Err(format!(
            "url '{}' has an unsupported interpolation in archive filename",
            raw_url
        ));
    }
    validate_asset_name(&resolved)
        .map_err(|_| format!("url '{}' has an invalid archive filename", raw_url))?;
    Ok(resolved)
}

fn strip_comment(line: &str) -> &str {
    let mut in_double = false;
    let mut in_single = false;
    let bytes = line.as_bytes();
    let mut i = 0;
    while i < bytes.len() {
        match bytes[i] {
            b'\\' if in_double || in_single => {
                i += 2;
                continue;
            }
            b'"' if !in_single => in_double = !in_double,
            b'\'' if !in_double => in_single = !in_single,
            b'#' if !in_double && !in_single => return &line[..i],
            _ => {}
        }
        i += 1;
    }
    line
}

fn heredoc_tag(code: &str) -> Option<&str> {
    let idx = code.find("<<~").or_else(|| code.find("<<-"))?;
    let rest = &code[idx + 3..];
    let rest = rest
        .strip_prefix('\'')
        .or_else(|| rest.strip_prefix('"'))
        .unwrap_or(rest);
    let end = rest
        .find(|c: char| !(c.is_ascii_alphanumeric() || c == '_'))
        .unwrap_or(rest.len());
    let tag = &rest[..end];
    if tag.is_empty() {
        None
    } else {
        Some(tag)
    }
}

fn classify_block_opener(code: &str) -> Option<BlockFrame> {
    if code == "on_macos do" {
        return Some(BlockFrame {
            os: Some(TargetOs::Macos),
            arch: None,
        });
    }
    if code == "on_linux do" {
        return Some(BlockFrame {
            os: Some(TargetOs::Linux),
            arch: None,
        });
    }
    if code == "on_arm do" {
        return Some(BlockFrame {
            os: None,
            arch: Some(TargetArch::Arm64),
        });
    }
    if code == "on_intel do" {
        return Some(BlockFrame {
            os: None,
            arch: Some(TargetArch::X86_64),
        });
    }
    let starts_keyword = ["class ", "module ", "def ", "if ", "unless ", "case "]
        .iter()
        .any(|kw| code.starts_with(kw));
    let ends_do = code.ends_with(" do") || (code.contains(" do |") && code.ends_with('|'));
    if starts_keyword || ends_do {
        return Some(BlockFrame {
            os: None,
            arch: None,
        });
    }
    None
}

fn depends_on_arch(code: &str) -> Option<TargetArch> {
    let rest = code.strip_prefix("depends_on")?.trim_start();
    let rest = rest.strip_prefix("arch:")?.trim_start();
    if rest == ":x86_64" || rest.starts_with(":x86_64,") || rest.starts_with(":x86_64 ") {
        Some(TargetArch::X86_64)
    } else if rest == ":arm64" || rest.starts_with(":arm64,") || rest.starts_with(":arm64 ") {
        Some(TargetArch::Arm64)
    } else {
        None
    }
}

fn active_os(stack: &[BlockFrame]) -> Option<TargetOs> {
    stack.iter().rev().find_map(|f| f.os)
}

fn active_arch(stack: &[BlockFrame]) -> Option<TargetArch> {
    stack.iter().rev().find_map(|f| f.arch)
}

fn verify_block_binding(asset: &str, os: Option<TargetOs>, arch: Option<TargetArch>) -> Result<()> {
    let lower = asset.to_ascii_lowercase();
    let dash_dot: Vec<&str> = lower.split(['-', '.']).collect();
    let all_tokens: Vec<&str> = lower.split(['-', '.', '_']).collect();

    let is_macos = all_tokens
        .iter()
        .any(|t| matches!(*t, "darwin" | "macos" | "osx"));
    let is_linux = all_tokens.iter().any(|t| *t == "linux");
    let is_arm64 = all_tokens.iter().any(|t| matches!(*t, "aarch64" | "arm64"));
    let is_x86_64 = dash_dot.iter().any(|t| matches!(*t, "x86_64" | "amd64"))
        || all_tokens.iter().any(|t| *t == "amd64")
        || lower.contains("x86_64");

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

fn extract_slots(source: &str, target_version: Option<&str>) -> Result<Vec<ShaSlot>> {
    let mut stack: Vec<BlockFrame> = Vec::new();
    let mut pending_url: Option<String> = None;
    let mut slots: Vec<ShaSlot> = Vec::new();
    let mut seen_assets: BTreeSet<String> = BTreeSet::new();
    let mut heredoc_end: Option<String> = None;

    for (line_index, line) in source.split('\n').enumerate() {
        if heredoc_end.is_some() {
            if heredoc_end.as_deref() == Some(line.trim_start_matches([' ', '\t'])) {
                heredoc_end = None;
            }
            continue;
        }
        if let Some(parsed) = sha_line(line) {
            let sha_offset = parsed.ok_or_else(|| {
                "formula has a malformed sha256 line (expected 64 lowercase hex digits)".to_string()
            })?;
            let asset = pending_url
                .take()
                .ok_or_else(|| "sha256 line is not preceded by a url declaration".to_string())?;
            verify_block_binding(&asset, active_os(&stack), active_arch(&stack))?;
            if !seen_assets.insert(asset.clone()) {
                return Err(format!("duplicate archive url in formula: '{}'", asset));
            }
            slots.push(ShaSlot {
                line_index,
                sha_offset,
                current_sha: line[sha_offset..sha_offset + 64].to_string(),
                asset,
            });
            continue;
        }
        if let Some(parsed) = url_line(line) {
            let raw_url = parsed.ok_or_else(|| "formula has a malformed url line".to_string())?;
            if pending_url.is_some() {
                return Err("url declaration is missing a matching sha256 line".to_string());
            }
            pending_url = Some(asset_from_url(raw_url, target_version)?);
            continue;
        }

        let code = strip_comment(line).trim();
        if code.is_empty() {
            continue;
        }
        if let Some(tag) = heredoc_tag(code) {
            heredoc_end = Some(tag.to_string());
        }
        if code == "end" {
            if pending_url.is_some() {
                return Err("url declaration is missing a matching sha256 line".to_string());
            }
            stack.pop();
            continue;
        }
        if let Some(arch) = depends_on_arch(code) {
            if let Some(existing) = active_arch(&stack) {
                if existing != arch {
                    return Err("conflicting architecture constraints in formula block".to_string());
                }
            }
            if let Some(frame) = stack.last_mut() {
                frame.arch = Some(arch);
            }
            continue;
        }
        if let Some(frame) = classify_block_opener(code) {
            if pending_url.is_some() {
                return Err("url declaration is missing a matching sha256 line".to_string());
            }
            stack.push(frame);
        }
    }

    if pending_url.is_some() {
        return Err("url declaration is missing a matching sha256 line".to_string());
    }
    if slots.is_empty() {
        return Err("formula has no url/sha256 entries".to_string());
    }
    Ok(slots)
}

/// Validates a formula's `url`/`sha256` architecture bindings without modifying it,
/// returning the bound archive filenames in formula order.
pub fn verify_formula(source: &str) -> Result<Vec<String>> {
    let target_version = formula_version_span(source)?.map(|(s, e)| &source[s..e]);
    let slots = extract_slots(source, target_version)?;
    let mut unique_shas: Vec<&str> = slots.iter().map(|s| s.current_sha.as_str()).collect();
    unique_shas.sort_unstable();
    unique_shas.dedup();
    if unique_shas.len() != slots.len() {
        return Err("duplicate checksums: each platform archive has its own sha256".to_string());
    }
    Ok(slots.into_iter().map(|s| s.asset).collect())
}

/// A regular file proven to resolve inside the root it was confined to (see [`confine`]); the
/// only handle this tool reads or replaces a formula through.
#[derive(Debug)]
pub struct Confined(PathBuf);

static COUNTER: AtomicU64 = AtomicU64::new(0);

impl Confined {
    /// The canonical path, inside the root.
    pub fn path(&self) -> &Path {
        &self.0
    }

    /// The whole file as text.
    pub fn read(&self) -> Result<String> {
        fs::read_to_string(&self.0).map_err(|e| format!("{}: {}", self.0.display(), e))
    }

    /// Replaces the file with `contents` atomically, keeping its permission bits.
    pub fn replace(&self, contents: &str) -> Result<()> {
        write_atomically(&self.0, contents)
    }
}

/// Only reachable through [`Confined::replace`], so `path` is always a confined, canonical file.
fn write_atomically(path: &Path, contents: &str) -> Result<()> {
    let io = |e: std::io::Error| format!("{}: {}", path.display(), e);
    let parent: PathBuf = match path.parent() {
        Some(p) if !p.as_os_str().is_empty() => p.to_path_buf(),
        _ => PathBuf::from("."),
    };
    let name = path
        .file_name()
        .map(|n| n.to_string_lossy().into_owned())
        .unwrap_or_default();
    let temporary = parent.join(format!(
        ".{}.{}-{}.tmp",
        name,
        std::process::id(),
        COUNTER.fetch_add(1, AtomicOrdering::SeqCst)
    ));
    let mut created = false;
    let result = (|| -> Result<()> {
        let mode = fs::metadata(path).map_err(io)?.permissions().mode() & 0o777;
        let mut out = fs::OpenOptions::new()
            .write(true)
            .create_new(true)
            .open(&temporary)
            .map_err(io)?;
        created = true;
        out.write_all(contents.as_bytes()).map_err(io)?;
        out.flush().map_err(io)?;
        out.sync_all().map_err(io)?;
        drop(out);
        fs::set_permissions(&temporary, fs::Permissions::from_mode(mode)).map_err(io)?;
        fs::rename(&temporary, path).map_err(io)?;
        Ok(())
    })();
    if result.is_err() {
        if created {
            let _ = fs::remove_file(&temporary);
        }
        return result;
    }
    // Best effort: the formula is already updated, so a failed directory sync must not
    // report the update as failed.
    if let Ok(directory) = fs::File::open(&parent) {
        let _ = directory.sync_all();
    }
    Ok(())
}

/// Resolves `path` against `root` and refuses anything that leaves it: parent (`..`)
/// components, absolute paths outside the root, and symlinks that escape it.
/// Returns the canonical path, which is the only form that is ever read or written.
pub fn confine(root: &Path, path: &Path) -> Result<Confined> {
    if path
        .components()
        .any(|c| matches!(c, std::path::Component::ParentDir))
    {
        return Err(format!(
            "{}: path must not contain '..' components",
            path.display()
        ));
    }
    let canonical_root =
        fs::canonicalize(root).map_err(|e| format!("{}: {}", root.display(), e))?;
    let canonical = fs::canonicalize(canonical_root.join(path))
        .map_err(|e| format!("{}: {}", path.display(), e))?;
    if !canonical.starts_with(&canonical_root) {
        return Err(format!(
            "{}: path resolves outside the working directory {}",
            path.display(),
            canonical_root.display()
        ));
    }
    if !canonical.is_file() {
        return Err(format!("{}: not a regular file", path.display()));
    }
    Ok(Confined(canonical))
}

pub fn update(
    root: &Path,
    path: &Path,
    checksums: &Checksums,
    version: Option<&str>,
) -> Result<()> {
    let map = match checksums {
        Checksums::Exact(m) | Checksums::Manifest(m) => m,
    };
    if map.is_empty() {
        return Err("checksums must be 64 lowercase hexadecimal digits".to_string());
    }
    for (asset, sha) in map {
        validate_asset_name(asset)?;
        if !is_sha256(sha) {
            return Err("checksums must be 64 lowercase hexadecimal digits".to_string());
        }
    }

    let formula = confine(root, path)?;
    let mut source = formula.read()?;

    let version_span = if let Some(new_ver) = version {
        let span = newer_version_span(&source, new_ver)?
            .ok_or_else(|| "release version must be newer than the formula".to_string())?;
        Some((span, new_ver))
    } else {
        None
    };

    let target_version = match version_span {
        Some((_, new_ver)) => Some(new_ver),
        None => formula_version_span(&source)?.map(|(s, e)| &source[s..e]),
    };

    let slots = extract_slots(&source, target_version)?;

    if let Checksums::Exact(exact_map) = checksums {
        let expected_assets: BTreeSet<&str> = slots.iter().map(|s| s.asset.as_str()).collect();
        for asset in exact_map.keys() {
            if !expected_assets.contains(asset.as_str()) {
                return Err(format!(
                    "unexpected archive '{}' not referenced by formula",
                    asset
                ));
            }
        }
    }

    let mut resolved: Vec<String> = Vec::with_capacity(slots.len());
    for slot in &slots {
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
        return Ok(());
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
    formula.replace(&out)
}

/// Runs the tool for `args` (without the program name); Ok holds the text for stdout.
pub fn run(args: &[String]) -> std::result::Result<String, Failure> {
    let root = std::env::current_dir()
        .map_err(|e| Failure::Error(format!("cannot determine the working directory: {}", e)))?;
    run_in(&root, args)
}

/// Like `run`, but the formula (and any `--checksums` file) must live under `root`.
pub fn run_in(root: &Path, args: &[String]) -> std::result::Result<String, Failure> {
    let mut positional: Vec<String> = Vec::new();
    let mut version: Option<String> = None;
    let mut check: Option<String> = None;
    let mut checksums_file: Option<String> = None;
    let mut iter = args.iter();
    let mut only_positional = false;
    while let Some(arg) = iter.next() {
        let mut option =
            |name: &str, slot: &mut Option<String>| -> std::result::Result<(), Failure> {
                let value = match arg.strip_prefix(&format!("{}=", name)) {
                    Some(v) => v.to_string(),
                    None => iter
                        .next()
                        .ok_or_else(|| Failure::Usage(format!("{} expects one argument", name)))?
                        .clone(),
                };
                *slot = Some(value);
                Ok(())
            };
        if only_positional {
            positional.push(arg.clone());
        } else if arg == "--" {
            only_positional = true;
        } else if arg == "--version" || arg.starts_with("--version=") {
            option("--version", &mut version)?;
        } else if arg == "--check-version" || arg.starts_with("--check-version=") {
            option("--check-version", &mut check)?;
        } else if arg == "--checksums" || arg.starts_with("--checksums=") {
            option("--checksums", &mut checksums_file)?;
        } else if arg == "-h" || arg == "--help" {
            return Ok(format!("{}\n", USAGE));
        } else if arg.starts_with("--") {
            return Err(Failure::Usage(format!("unrecognized argument: {}", arg)));
        } else {
            positional.push(arg.clone());
        }
    }
    if positional.is_empty() {
        return Err(Failure::Usage(
            "the following argument is required: formula".to_string(),
        ));
    }
    let formula = PathBuf::from(positional.remove(0));
    if let Some(candidate) = check {
        if version.is_some() || checksums_file.is_some() || !positional.is_empty() {
            return Err(Failure::Usage(
                "--check-version cannot update the formula".to_string(),
            ));
        }
        let formula = confine(root, &formula).map_err(Failure::Error)?;
        let source = formula.read().map_err(Failure::Error)?;
        let newer = is_newer(&source, &candidate).map_err(Failure::Error)?;
        return Ok(format!("{}\n", if newer { "newer" } else { "current" }));
    }
    let checksums = if let Some(sums_path) = checksums_file {
        if !positional.is_empty() {
            return Err(Failure::Usage(
                "--checksums cannot be combined with explicit ASSET=SHA256 arguments".to_string(),
            ));
        }
        let confined_sums = confine(root, Path::new(&sums_path)).map_err(Failure::Error)?;
        let sums_text = confined_sums.read().map_err(Failure::Error)?;
        Checksums::Manifest(parse_checksums_file(&sums_text).map_err(Failure::Error)?)
    } else {
        if positional.is_empty() {
            return Err(Failure::Usage(
                "expected --checksums FILE or ASSET=SHA256 arguments".to_string(),
            ));
        }
        Checksums::Exact(parse_asset_pairs(&positional).map_err(Failure::Error)?)
    };
    update(root, &formula, &checksums, version.as_deref()).map_err(Failure::Error)?;
    Ok(String::new())
}

#[cfg(test)]
mod tests {
    use super::*;

    const MAC_ARM: &str = "busbar-aarch64-apple-darwin.tar.gz";
    const LINUX_INTEL: &str = "busbar-x86_64-unknown-linux-gnu.tar.gz";

    fn hex(c: char) -> String {
        c.to_string().repeat(64)
    }

    fn formula(version: &str, shas: &[String]) -> String {
        format!(
            "class Busbar < Formula\n  version \"{}\"\n\n  on_macos do\n    on_arm do\n      url \"#{{BASE}}/{}\"\n      sha256 \"{}\"\n    end\n  end\n  on_linux do\n    on_intel do\n      url \"#{{BASE}}/{}\"\n      sha256 \"{}\"  \n    end\n  end\nend\n",
            version, MAC_ARM, shas[0], LINUX_INTEL, shas[1]
        )
    }

    fn two(a: char, b: char) -> Vec<String> {
        vec![hex(a), hex(b)]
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
            let dir = std::env::temp_dir().join(format!(
                "set-shas-{}-{}-{}",
                name,
                std::process::id(),
                COUNTER.fetch_add(1, AtomicOrdering::SeqCst)
            ));
            let _ = fs::remove_dir_all(&dir);
            fs::create_dir_all(&dir).unwrap();
            Dir(dir)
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
                .filter(|n| n != "busbar.rb")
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
    fn newer_requires_exactly_one_valid_formula_version() {
        let none = "class X < Formula\nend\n";
        assert_eq!(
            is_newer(none, "1.0.0").unwrap_err(),
            "expected exactly one explicit formula version"
        );
        let two_versions = "  version \"1.0.0\"\n  version \"1.0.1\"\n";
        assert!(is_newer(two_versions, "2.0.0").is_err());
        let odd = "  version \"head\"\n";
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
        run_in(&dir.0, &args(&[file, &linux_arg, &mac_arg])).unwrap();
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
                "{}  busbar-x86_64-pc-windows-msvc.zip\n{} *./{}\n{}  {}\n",
                hex('f'),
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
            &args(&[file, "--checksums", sums_str, "--version", "1.0.1"]),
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
            "class BusbarAdmin < Formula\n  version \"0.2.3\"\n  on_macos do\n    on_arm do\n      url \"#{{BASE}}/busbar-admin-v#{{version}}-aarch64-apple-darwin.tar.gz\"\n      sha256 \"{}\"\n    end\n  end\n  on_linux do\n    depends_on arch: :x86_64 # no arm64\n    url \"#{{BASE}}/busbar-admin-v#{{version}}-x86_64-unknown-linux-gnu.tar.gz\"\n    sha256 \"{}\"\n  end\nend\n",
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
        run_in(
            &dir.0,
            &args(&[file, &new_linux, &new_mac, "--version", "0.2.4"]),
        )
        .unwrap();
        let updated = fs::read_to_string(&path).unwrap();
        assert!(updated.contains("version \"0.2.4\""));
        assert!(updated.contains(&format!("sha256 \"{}\"", hex('c'))));
        assert!(updated.contains(&format!("sha256 \"{}\"", hex('d'))));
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
            // x86_64 archive inside on_arm
            format!(
                "class Busbar < Formula\n  version \"1.0.0\"\n  on_macos do\n    on_arm do\n      url \"#{{BASE}}/busbar-x86_64-apple-darwin.tar.gz\"\n      sha256 \"{}\"\n    end\n  end\nend\n",
                hex('a')
            ),
            // aarch64 archive inside on_intel
            format!(
                "class Busbar < Formula\n  version \"1.0.0\"\n  on_macos do\n    on_intel do\n      url \"#{{BASE}}/busbar-aarch64-apple-darwin.tar.gz\"\n      sha256 \"{}\"\n    end\n  end\nend\n",
                hex('a')
            ),
            // aarch64 archive with depends_on arch: :x86_64
            format!(
                "class Busbar < Formula\n  version \"1.0.0\"\n  on_linux do\n    depends_on arch: :x86_64\n    url \"#{{BASE}}/busbar-aarch64-unknown-linux-gnu.tar.gz\"\n    sha256 \"{}\"\n  end\nend\n",
                hex('a')
            ),
            // linux archive inside on_macos
            format!(
                "class Busbar < Formula\n  version \"1.0.0\"\n  on_macos do\n    on_arm do\n      url \"#{{BASE}}/busbar-aarch64-unknown-linux-gnu.tar.gz\"\n      sha256 \"{}\"\n    end\n  end\nend\n",
                hex('a')
            ),
            // darwin archive inside on_linux
            format!(
                "class Busbar < Formula\n  version \"1.0.0\"\n  on_linux do\n    on_intel do\n      url \"#{{BASE}}/busbar-x86_64-apple-darwin.tar.gz\"\n      sha256 \"{}\"\n    end\n  end\nend\n",
                hex('a')
            ),
        ];
        for src in &bad_cases {
            assert!(verify_formula(src).is_err(), "expected error for:\n{}", src);
        }
    }

    #[test]
    fn rejects_unpaired_url_or_orphan_sha256_or_duplicate_url() {
        let orphan_sha = format!(
            "class Busbar < Formula\n  version \"1.0.0\"\n  sha256 \"{}\"\nend\n",
            hex('a')
        );
        assert_eq!(
            verify_formula(&orphan_sha).unwrap_err(),
            "sha256 line is not preceded by a url declaration"
        );

        let dangling_url = "class Busbar < Formula\n  version \"1.0.0\"\n  on_macos do\n    url \"#{BASE}/busbar-aarch64-apple-darwin.tar.gz\"\n  end\nend\n";
        assert_eq!(
            verify_formula(dangling_url).unwrap_err(),
            "url declaration is missing a matching sha256 line"
        );

        let dup_url = format!(
            "class Busbar < Formula\n  version \"1.0.0\"\n  on_macos do\n    on_arm do\n      url \"#{{BASE}}/{}\"\n      sha256 \"{}\"\n    end\n    on_arm do\n      url \"#{{BASE}}/{}\"\n      sha256 \"{}\"\n    end\n  end\nend\n",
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
        update(&dir.0, &path, &exact_two('a', 'b'), None).unwrap();
        assert_eq!(fs::read_to_string(&path).unwrap(), original);
        assert!(dir.leftovers().is_empty());
    }

    #[test]
    fn updates_version_and_checksums_together() {
        let dir = Dir::new("version");
        let path = dir.write(&formula("1.0.0", &two('a', 'b')));
        update(&dir.0, &path, &exact_two('c', 'd'), Some("1.0.1")).unwrap();
        assert_eq!(
            fs::read_to_string(&path).unwrap(),
            formula("1.0.1", &two('c', 'd'))
        );
        assert!(dir.leftovers().is_empty());
    }

    #[test]
    fn rejects_versions_that_are_not_newer() {
        for candidate in ["1.0.0", "0.9.9"] {
            let dir = Dir::new("older");
            let original = formula("1.0.0", &two('a', 'b'));
            let path = dir.write(&original);
            assert_eq!(
                update(&dir.0, &path, &exact_two('c', 'd'), Some(candidate)).unwrap_err(),
                "release version must be newer than the formula"
            );
            assert_eq!(fs::read_to_string(&path).unwrap(), original);
        }
        let dir = Dir::new("invalid");
        let path = dir.write(&formula("1.0.0", &two('a', 'b')));
        assert!(update(&dir.0, &path, &exact_two('c', 'd'), Some("1.0")).is_err());
    }

    #[test]
    fn a_new_release_cannot_reuse_checksums() {
        let dir = Dir::new("reuse");
        let original = formula("1.0.0", &two('a', 'b'));
        let path = dir.write(&original);
        assert_eq!(
            update(&dir.0, &path, &exact_two('c', 'a'), Some("1.0.1")).unwrap_err(),
            "a new release cannot reuse the previous release's checksums"
        );
        assert_eq!(fs::read_to_string(&path).unwrap(), original);
    }

    #[test]
    fn rejects_bad_missing_and_unexpected_checksums() {
        let dir = Dir::new("bad");
        let original = formula("1.0.0", &two('a', 'b'));
        let path = dir.write(&original);
        let message = "checksums must be 64 lowercase hexadecimal digits";
        assert_eq!(
            update(&dir.0, &path, &Checksums::Exact(BTreeMap::new()), None).unwrap_err(),
            message
        );
        for bad in [hex('A'), "a".repeat(63), "a".repeat(65), hex('g')] {
            let mut map = BTreeMap::new();
            map.insert(MAC_ARM.to_string(), hex('c'));
            map.insert(LINUX_INTEL.to_string(), bad);
            assert_eq!(
                update(&dir.0, &path, &Checksums::Exact(map), None).unwrap_err(),
                message
            );
        }
        assert_eq!(
            update(&dir.0, &path, &exact_two('c', 'c'), None).unwrap_err(),
            "duplicate checksums: each platform archive has its own sha256"
        );
        let mut missing = BTreeMap::new();
        missing.insert(MAC_ARM.to_string(), hex('c'));
        assert!(update(&dir.0, &path, &Checksums::Exact(missing), None)
            .unwrap_err()
            .contains("missing checksum for archive"));
        let mut extra = BTreeMap::new();
        extra.insert(MAC_ARM.to_string(), hex('c'));
        extra.insert(LINUX_INTEL.to_string(), hex('d'));
        extra.insert("busbar-x86_64-apple-darwin.tar.gz".to_string(), hex('e'));
        assert!(update(&dir.0, &path, &Checksums::Exact(extra), None)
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
                "class Busbar < Formula\n  version \"1.0.0\"\n  on_macos do\n    on_arm do\n      url \"#{{BASE}}/{}\"\n      sha256 \"{}\"\n    end\n  end\n  on_linux do\n    on_intel do\n      url \"#{{BASE}}/{}\"\n{}\n    end\n  end\nend\n",
                MAC_ARM,
                hex('a'),
                LINUX_INTEL,
                line
            );
            let path = dir.write(&source);
            assert_eq!(
                update(&dir.0, &path, &exact_two('c', 'd'), None).unwrap_err(),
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
            "  version \"1.0.0\"\n  url \"#{{BASE}}/{}\"\n  sha256sum \"x\"\n  sha256 \"{}\"\n",
            MAC_ARM,
            hex('a')
        );
        let path = dir.write(&source);
        let mut map = BTreeMap::new();
        map.insert(MAC_ARM.to_string(), hex('b'));
        update(&dir.0, &path, &Checksums::Exact(map), None).unwrap();
        assert_eq!(
            fs::read_to_string(&path).unwrap(),
            format!(
                "  version \"1.0.0\"\n  url \"#{{BASE}}/{}\"\n  sha256sum \"x\"\n  sha256 \"{}\"\n",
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
        update(&dir.0, &path, &exact_two('c', 'd'), None).unwrap();
        assert_eq!(
            fs::metadata(&path).unwrap().permissions().mode() & 0o777,
            0o640
        );
    }

    #[test]
    fn missing_formula_is_an_error() {
        let dir = Dir::new("missing");
        let path = dir.0.join("absent.rb");
        assert!(update(&dir.0, &path, &exact_two('c', 'd'), None).is_err());
        assert!(dir.leftovers().is_empty());
    }

    #[test]
    fn cli_refuses_parent_components() {
        let dir = Dir::new("dotdot");
        let path = dir.write(&formula("1.0.0", &two('a', 'b')));
        let sneaky = dir
            .0
            .join("..")
            .join(dir.0.file_name().unwrap())
            .join("busbar.rb");
        assert!(sneaky.exists());
        let file = sneaky.to_str().unwrap();
        let p1 = pair(MAC_ARM, 'c');
        let p2 = pair(LINUX_INTEL, 'd');
        assert!(matches!(
            run(&args(&[file, "--check-version", "1.0.1"])),
            Err(Failure::Error(_))
        ));
        assert!(matches!(
            run(&args(&[file, &p1, &p2])),
            Err(Failure::Error(_))
        ));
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
        assert!(matches!(
            run_in(&inside.0, &args(&[file, &p1, &p2])),
            Err(Failure::Error(_))
        ));
        assert_eq!(
            fs::read_to_string(&target).unwrap(),
            formula("1.0.0", &two('a', 'b'))
        );
        assert!(confine(&inside.0, Path::new("link.rb")).is_err());
        let ok = inside.write(&formula("1.0.0", &two('a', 'b')));
        assert!(confine(&inside.0, Path::new("busbar.rb")).is_ok());
        assert!(confine(&inside.0, &ok).is_ok());
        assert!(confine(&inside.0, Path::new("sub/../busbar.rb")).is_err());

        // --checksums file is also confined to root.
        let outside_sums = outside.write_named(
            "SHA256SUMS",
            &format!("{}  {}\n{}  {}\n", hex('c'), MAC_ARM, hex('d'), LINUX_INTEL),
        );
        let sums_link = inside.0.join("SHA256SUMS");
        std::os::unix::fs::symlink(&outside_sums, &sums_link).unwrap();
        assert!(matches!(
            run_in(
                &inside.0,
                &args(&[ok.to_str().unwrap(), "--checksums", "SHA256SUMS"])
            ),
            Err(Failure::Error(_))
        ));
    }

    #[test]
    fn cli_refuses_paths_outside_the_working_directory() {
        let dir = Dir::new("outside");
        let path = dir.write(&formula("1.0.0", &two('a', 'b')));
        let file = path.to_str().unwrap();
        let p1 = pair(MAC_ARM, 'c');
        let p2 = pair(LINUX_INTEL, 'd');
        assert!(matches!(
            run(&args(&[file, &p1, &p2])),
            Err(Failure::Error(_))
        ));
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
    }

    #[test]
    fn cli_accepts_checksums_after_version() {
        let dir = Dir::new("intermixed");
        let path = dir.write(&formula("1.0.0", &two('a', 'b')));
        let file = path.to_str().unwrap();
        let p1 = pair(MAC_ARM, 'c');
        let p2 = pair(LINUX_INTEL, 'd');
        assert_eq!(
            run_in(&dir.0, &args(&[file, "--version", "1.0.1", &p2, &p1])).unwrap(),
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
}
