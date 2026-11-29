//! Validate release versions and atomically update a formula's version/checksums.
//!
//! Port of the former scripts/ci/set_shas.py; std only.

use std::cmp::Ordering;
use std::fs;
use std::io::Write;
use std::os::unix::fs::PermissionsExt;
use std::path::{Path, PathBuf};
use std::sync::atomic::{AtomicU64, Ordering as AtomicOrdering};

pub type Result<T> = std::result::Result<T, String>;

pub const USAGE: &str = "usage: set-shas FORMULA [SHA256 ...] [--version VERSION]\n       \
set-shas FORMULA --check-version VERSION\n\n\
SHA256 values are one per sha256 line, in the order those lines appear in the formula\n\
(checksums are matched to archives by position only).";

/// Why a run failed: bad command line (exit 2) or a failed operation (exit 1).
#[derive(Debug, PartialEq)]
pub enum Failure {
    Usage(String),
    Error(String),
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

fn newer_version_span(source: &str, version: &str) -> Result<Option<(usize, usize)>> {
    let spans: Vec<(usize, usize)> = lines(source)
        .filter_map(|(start, line)| {
            version_value(line).map(|(from, to)| (start + from, start + to))
        })
        .collect();
    if spans.len() != 1 {
        return Err("expected exactly one explicit formula version".to_string());
    }
    let span = spans[0];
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

// None: not a sha256 line. Some(None): a sha256 declaration with invalid syntax.
// Some(Some(offset)): a valid one, with the byte offset of its 64 hex digits in the line.
fn sha_line(line: &str) -> Option<Option<usize>> {
    let trimmed = line.trim_start();
    let lead = line.len() - trimmed.len();
    let rest = trimmed.strip_prefix("sha256")?;
    if rest
        .chars()
        .next()
        .map_or(false, |c| c.is_alphanumeric() || c == '_')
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
    let result = (|| -> Result<()> {
        let mode = fs::metadata(path).map_err(io)?.permissions().mode() & 0o777;
        let mut out = fs::OpenOptions::new()
            .write(true)
            .create_new(true)
            .open(&temporary)
            .map_err(io)?;
        out.write_all(contents.as_bytes()).map_err(io)?;
        out.flush().map_err(io)?;
        out.sync_all().map_err(io)?;
        drop(out);
        fs::set_permissions(&temporary, fs::Permissions::from_mode(mode)).map_err(io)?;
        fs::rename(&temporary, path).map_err(io)?;
        Ok(())
    })();
    if result.is_err() {
        let _ = fs::remove_file(&temporary);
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

pub fn update(root: &Path, path: &Path, shas: &[String], version: Option<&str>) -> Result<()> {
    if shas.is_empty() || shas.iter().any(|s| !is_sha256(s)) {
        return Err("checksums must be 64 lowercase hexadecimal digits".to_string());
    }
    let mut unique: Vec<&String> = shas.iter().collect();
    unique.sort();
    unique.dedup();
    if unique.len() != shas.len() {
        return Err("duplicate checksums: each platform archive has its own sha256".to_string());
    }
    let formula = confine(root, path)?;
    let mut source = formula.read()?;
    let found: Vec<Option<usize>> = lines(&source)
        .filter_map(|(_, line)| sha_line(line))
        .collect();
    if found.iter().any(|f| f.is_none()) {
        return Err(
            "formula has a malformed sha256 line (expected 64 lowercase hex digits)".to_string(),
        );
    }
    let current: Vec<String> = lines(&source)
        .filter_map(|(_, line)| {
            sha_line(line)
                .flatten()
                .map(|o| line[o..o + 64].to_string())
        })
        .collect();
    if current.len() != shas.len() {
        return Err("checksum count does not match formula".to_string());
    }
    if let Some(version) = version {
        let (start, end) = newer_version_span(&source, version)?
            .ok_or_else(|| "release version must be newer than the formula".to_string())?;
        if shas.iter().any(|s| current.contains(s)) {
            return Err("a new release cannot reuse the previous release's checksums".to_string());
        }
        source.replace_range(start..end, version);
    } else if current == shas {
        return Ok(());
    }
    let mut values = shas.iter();
    let mut out = String::with_capacity(source.len());
    for (index, line) in source.split('\n').enumerate() {
        if index > 0 {
            out.push('\n');
        }
        match sha_line(line) {
            Some(Some(offset)) => {
                out.push_str(&line[..offset]);
                out.push_str(values.next().expect("checksum count was checked"));
                out.push_str(&line[offset + 64..]);
            }
            _ => out.push_str(line),
        }
    }
    formula.replace(&out)
}

/// Runs the tool for `args` (without the program name); Ok holds the text for stdout.
pub fn run(args: &[String]) -> std::result::Result<String, Failure> {
    let root = std::env::current_dir()
        .map_err(|e| Failure::Error(format!("cannot determine the working directory: {}", e)))?;
    run_in(&root, args)
}

/// Like `run`, but the formula must live under `root`.
pub fn run_in(root: &Path, args: &[String]) -> std::result::Result<String, Failure> {
    let mut positional: Vec<String> = Vec::new();
    let mut version: Option<String> = None;
    let mut check: Option<String> = None;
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
        if version.is_some() || !positional.is_empty() {
            return Err(Failure::Usage(
                "--check-version cannot update the formula".to_string(),
            ));
        }
        let formula = confine(root, &formula).map_err(Failure::Error)?;
        let source = formula.read().map_err(Failure::Error)?;
        let newer = is_newer(&source, &candidate).map_err(Failure::Error)?;
        return Ok(format!("{}\n", if newer { "newer" } else { "current" }));
    }
    update(root, &formula, &positional, version.as_deref()).map_err(Failure::Error)?;
    Ok(String::new())
}

#[cfg(test)]
mod tests {
    use super::*;

    fn hex(c: char) -> String {
        c.to_string().repeat(64)
    }

    fn formula(version: &str, shas: &[String]) -> String {
        format!(
            "class Busbar < Formula\n  version \"{}\"\n\n  on_macos do\n    url \"#{{BASE}}/a.tar.gz\"\n    sha256 \"{}\"\n  end\n  on_linux do\n    url \"#{{BASE}}/b.tar.gz\"\n    sha256 \"{}\"  \n  end\nend\n",
            version, shas[0], shas[1]
        )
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

    fn two(a: char, b: char) -> Vec<String> {
        vec![hex(a), hex(b)]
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
    fn updates_checksums_in_order_and_keeps_formatting() {
        let dir = Dir::new("order");
        let path = dir.write(&formula("1.0.0", &two('a', 'b')));
        update(&dir.0, &path, &two('c', 'd'), None).unwrap();
        assert_eq!(
            fs::read_to_string(&path).unwrap(),
            formula("1.0.0", &two('c', 'd'))
        );
        assert!(dir.leftovers().is_empty());
    }

    #[test]
    fn unchanged_checksums_are_a_no_op() {
        let dir = Dir::new("noop");
        let original = formula("1.0.0", &two('a', 'b'));
        let path = dir.write(&original);
        update(&dir.0, &path, &two('a', 'b'), None).unwrap();
        assert_eq!(fs::read_to_string(&path).unwrap(), original);
        assert!(dir.leftovers().is_empty());
    }

    #[test]
    fn updates_version_and_checksums_together() {
        let dir = Dir::new("version");
        let path = dir.write(&formula("1.0.0", &two('a', 'b')));
        update(&dir.0, &path, &two('c', 'd'), Some("1.0.1")).unwrap();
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
                update(&dir.0, &path, &two('c', 'd'), Some(candidate)).unwrap_err(),
                "release version must be newer than the formula"
            );
            assert_eq!(fs::read_to_string(&path).unwrap(), original);
        }
        let dir = Dir::new("invalid");
        let path = dir.write(&formula("1.0.0", &two('a', 'b')));
        assert!(update(&dir.0, &path, &two('c', 'd'), Some("1.0")).is_err());
    }

    #[test]
    fn a_new_release_cannot_reuse_checksums() {
        let dir = Dir::new("reuse");
        let original = formula("1.0.0", &two('a', 'b'));
        let path = dir.write(&original);
        assert_eq!(
            update(&dir.0, &path, &two('c', 'a'), Some("1.0.1")).unwrap_err(),
            "a new release cannot reuse the previous release's checksums"
        );
        assert_eq!(fs::read_to_string(&path).unwrap(), original);
    }

    #[test]
    fn rejects_bad_checksums() {
        let dir = Dir::new("bad");
        let original = formula("1.0.0", &two('a', 'b'));
        let path = dir.write(&original);
        let message = "checksums must be 64 lowercase hexadecimal digits";
        assert_eq!(update(&dir.0, &path, &[], None).unwrap_err(), message);
        for bad in [hex('A'), "a".repeat(63), "a".repeat(65), hex('g')] {
            assert_eq!(
                update(&dir.0, &path, &[hex('c'), bad], None).unwrap_err(),
                message
            );
        }
        assert_eq!(
            update(&dir.0, &path, &two('c', 'c'), None).unwrap_err(),
            "duplicate checksums: each platform archive has its own sha256"
        );
        assert_eq!(
            update(&dir.0, &path, &[hex('c')], None).unwrap_err(),
            "checksum count does not match formula"
        );
        assert_eq!(
            update(&dir.0, &path, &[hex('c'), hex('d'), hex('e')], None).unwrap_err(),
            "checksum count does not match formula"
        );
        assert_eq!(fs::read_to_string(&path).unwrap(), original);
    }

    #[test]
    fn rejects_malformed_sha256_lines() {
        for line in [
            "    sha256 \"xyz\"",
            "    sha256",
            "    sha256 \"ABCDEF\"",
            "    sha256 'aaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaa'",
            "    sha256 \"aaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaa\" # c",
        ] {
            let dir = Dir::new("malformed");
            let source = format!(
                "  version \"1.0.0\"\n    sha256 \"{}\"\n{}\n",
                hex('a'),
                line
            );
            let path = dir.write(&source);
            assert_eq!(
                update(&dir.0, &path, &two('c', 'd'), None).unwrap_err(),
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
            "  version \"1.0.0\"\n  sha256sum \"x\"\n  sha256 \"{}\"\n",
            hex('a')
        );
        let path = dir.write(&source);
        update(&dir.0, &path, &[hex('b')], None).unwrap();
        assert_eq!(
            fs::read_to_string(&path).unwrap(),
            format!(
                "  version \"1.0.0\"\n  sha256sum \"x\"\n  sha256 \"{}\"\n",
                hex('b')
            )
        );
    }

    #[test]
    fn keeps_the_file_mode() {
        let dir = Dir::new("mode");
        let path = dir.write(&formula("1.0.0", &two('a', 'b')));
        fs::set_permissions(&path, fs::Permissions::from_mode(0o640)).unwrap();
        update(&dir.0, &path, &two('c', 'd'), None).unwrap();
        assert_eq!(
            fs::metadata(&path).unwrap().permissions().mode() & 0o777,
            0o640
        );
    }

    #[test]
    fn missing_formula_is_an_error() {
        let dir = Dir::new("missing");
        let path = dir.0.join("absent.rb");
        assert!(update(&dir.0, &path, &two('c', 'd'), None).is_err());
        assert!(dir.leftovers().is_empty());
    }

    fn args(items: &[&str]) -> Vec<String> {
        items.iter().map(|s| s.to_string()).collect()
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
        assert!(matches!(
            run(&args(&[file, "--check-version", "1.0.1"])),
            Err(Failure::Error(_))
        ));
        assert!(matches!(
            run(&args(&[file, &hex('c'), &hex('d')])),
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
        assert!(matches!(
            run_in(&inside.0, &args(&[file, &hex('c'), &hex('d')])),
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
    }
    #[test]
    fn cli_refuses_paths_outside_the_working_directory() {
        let dir = Dir::new("outside");
        let path = dir.write(&formula("1.0.0", &two('a', 'b')));
        let file = path.to_str().unwrap();
        assert!(matches!(
            run(&args(&[file, &hex('c'), &hex('d')])),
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
        assert!(matches!(
            run_in(
                &dir.0,
                &args(&[file, "--check-version", "1.0.1", &hex('c')])
            ),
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
            run_in(&dir.0, &args(&[file, "--check-version", "bogus"])),
            Err(Failure::Error(_))
        ));
    }

    #[test]
    fn cli_accepts_checksums_after_version() {
        let dir = Dir::new("intermixed");
        let path = dir.write(&formula("1.0.0", &two('a', 'b')));
        let file = path.to_str().unwrap();
        let (c, d) = (hex('c'), hex('d'));
        assert_eq!(
            run_in(&dir.0, &args(&[file, "--version", "1.0.1", &c, &d])).unwrap(),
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
        assert!(matches!(
            run(&args(&["f.rb", "--bogus"])),
            Err(Failure::Usage(_))
        ));
        assert!(matches!(
            run(&args(&["f.rb", "--version"])),
            Err(Failure::Usage(_))
        ));
        assert!(run(&args(&["--help"])).unwrap().contains("usage:"));
    }
}
