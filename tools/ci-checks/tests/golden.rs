//! Golden-equivalence test: for every committed real bump (fixtures extracted from git
//! history), running `set-shas` on the BEFORE formula with archive-bound checksums
//! (both via `--checksums SHA256SUMS` and via `ASSET=SHA256`, even in reversed order)
//! must reproduce AFTER byte for byte, while bare positional checksums must be rejected.
//!
//! Each tests/golden/<commit>/ holds before.rb, after.rb and inputs.txt (first line the
//! version, remaining lines `<sha256>  <archive>`).

use std::env;
use std::fs;
use std::path::{Path, PathBuf};
use std::process::Command;
use std::sync::atomic::{AtomicU64, Ordering};

use ci_checks::{formula_version, run_in, verify_formula, Failure, USAGE};

struct Scratch(PathBuf);

impl Scratch {
    fn new(name: &str) -> Self {
        static COUNTER: AtomicU64 = AtomicU64::new(0);
        let root = Path::new(env!("CARGO_TARGET_TMPDIR"));
        fs::create_dir_all(root).unwrap();
        loop {
            let dir = root.join(format!(
                "golden-{name}-{}-{}",
                std::process::id(),
                COUNTER.fetch_add(1, Ordering::Relaxed)
            ));
            match fs::create_dir(&dir) {
                Ok(()) => return Self(dir),
                Err(error) if error.kind() == std::io::ErrorKind::AlreadyExists => continue,
                Err(error) => panic!("could not create {}: {error}", dir.display()),
            }
        }
    }
}

impl Drop for Scratch {
    fn drop(&mut self) {
        let _ = fs::remove_dir_all(&self.0);
    }
}

#[test]
fn set_shas_reports_exact_exit_codes_and_output() {
    let scratch = Scratch::new("cli-exit-codes");
    let work = &scratch.0;
    fs::write(
        work.join("formula.rb"),
        "class Example < Formula\n  version \"1.5.5\"\nend\n",
    )
    .unwrap();
    fs::write(work.join("no-version.rb"), "class Example < Formula\nend\n").unwrap();

    let run = |args: &[&str]| {
        Command::new(env!("CARGO_BIN_EXE_set-shas"))
            .current_dir(work)
            .args(args)
            .output()
            .unwrap()
    };
    let success = run(&["formula.rb", "--check-version", "1.5.6"]);
    let usage = run(&[]);
    let missing_value = run(&["formula.rb", "--check-version", "--version"]);
    let failure = run(&["no-version.rb", "--check-version", "1.5.6"]);

    assert_eq!(success.status.code(), Some(0));
    assert_eq!(success.stdout.as_slice(), b"newer\n");
    assert!(success.stderr.is_empty());

    assert_eq!(usage.status.code(), Some(2));
    assert_eq!(missing_value.status.code(), Some(2));
    assert!(String::from_utf8_lossy(&missing_value.stderr)
        .contains("--check-version expects one argument"));
    assert!(usage.stdout.is_empty());
    assert_eq!(
        usage.stderr,
        format!("{USAGE}\nset-shas: error: the following argument is required: formula\n")
            .into_bytes()
    );

    assert_eq!(failure.status.code(), Some(1));
    assert!(failure.stdout.is_empty());
    assert_eq!(
        failure.stderr.as_slice(),
        b"expected exactly one explicit formula version\n"
    );
}

#[test]
fn archive_bound_matching_reproduces_recorded_formulae() {
    let root = Path::new(env!("CARGO_MANIFEST_DIR")).join("tests/golden");
    let mut dirs: Vec<PathBuf> = fs::read_dir(&root)
        .unwrap()
        .map(|e| e.unwrap().path())
        .filter(|p| p.is_dir())
        .collect();
    dirs.sort();
    assert!(
        dirs.len() >= 9,
        "expected the golden fixtures, found {}",
        dirs.len()
    );
    for dir in dirs {
        let name = dir.file_name().unwrap().to_string_lossy().into_owned();
        let normalize_retired_admin_repo = |raw: Vec<u8>| -> Vec<u8> {
            String::from_utf8(raw)
                .unwrap()
                .replace(
                    "https://github.com/GetBusbar/busbar-admin/",
                    "https://github.com/GetBusbar/busbar-cli-admin/",
                )
                .into_bytes()
        };
        let before = normalize_retired_admin_repo(fs::read(dir.join("before.rb")).unwrap());
        let after = normalize_retired_admin_repo(fs::read(dir.join("after.rb")).unwrap());
        let inputs = fs::read_to_string(dir.join("inputs.txt")).unwrap();
        let mut lines = inputs.lines().map(|l| l.trim().to_string());
        let version = lines.next().unwrap();
        let release_tag = format!("v{version}");
        let entries: Vec<(String, String)> = lines
            .filter(|l| !l.is_empty())
            .map(|l| {
                let mut parts = l.split_whitespace();
                let sha = parts.next().unwrap().to_string();
                let asset = parts.next().unwrap().to_string();
                assert!(parts.next().is_none(), "{}: unexpected extra token", name);
                (sha, asset)
            })
            .collect();

        let scratch = Scratch::new(&name);
        let work = &scratch.0;

        // 1. --checksums SHA256SUMS in reversed order reproduces AFTER byte for byte.
        let formula = work.join("formula.rb");
        fs::write(&formula, &before).unwrap();
        let sums = work.join("SHA256SUMS");
        let reversed_sums: String = entries
            .iter()
            .rev()
            .map(|(sha, asset)| format!("{}  {}\n", sha, asset))
            .collect();
        fs::write(&sums, reversed_sums).unwrap();
        let args = vec![
            formula.to_string_lossy().into_owned(),
            "--checksums".to_string(),
            sums.to_string_lossy().into_owned(),
            "--version".to_string(),
            version.clone(),
            "--release-tag".to_string(),
            release_tag.clone(),
        ];
        run_in(work, &args)
            .unwrap_or_else(|e| panic!("{}: set-shas --checksums failed: {:?}", name, e));
        let produced = fs::read(&formula).unwrap();
        assert!(
            produced == after,
            "{}: --checksums output differs from recorded formula\n--- produced ---\n{}\n--- recorded ---\n{}",
            name,
            String::from_utf8_lossy(&produced),
            String::from_utf8_lossy(&after)
        );

        // 2. Explicit ASSET=SHA256 pairs in reversed order also reproduce AFTER byte for byte.
        fs::write(&formula, &before).unwrap();
        let mut pair_args = vec![formula.to_string_lossy().into_owned()];
        for (sha, asset) in entries.iter().rev() {
            pair_args.push(format!("{}={}", asset, sha));
        }
        pair_args.extend([
            "--version".to_string(),
            version.clone(),
            "--release-tag".to_string(),
            release_tag.clone(),
        ]);
        run_in(work, &pair_args)
            .unwrap_or_else(|e| panic!("{}: set-shas ASSET=SHA256 failed: {:?}", name, e));
        let produced = fs::read(&formula).unwrap();
        assert!(
            produced == after,
            "{}: ASSET=SHA256 output differs from recorded formula",
            name
        );

        // 3. Bare positional SHAs must be rejected without modifying the formula.
        fs::write(&formula, &before).unwrap();
        let mut positional_args = vec![formula.to_string_lossy().into_owned()];
        for (sha, _) in &entries {
            positional_args.push(sha.clone());
        }
        positional_args.extend([
            "--version".to_string(),
            version.clone(),
            "--release-tag".to_string(),
            release_tag,
        ]);
        assert!(
            matches!(
                run_in(work, &positional_args),
                Err(Failure::Error(message))
                    if message.contains("bare positional checksums are not allowed")
            ),
            "{}: bare positional checksums should be rejected",
            name
        );
        assert_eq!(fs::read(&formula).unwrap(), before, "{}", name);

        // 4. BEFORE is older than the version, AFTER is current.
        let check = |file: &Path| {
            run_in(
                work,
                &[
                    file.to_string_lossy().into_owned(),
                    "--check-version".to_string(),
                    version.clone(),
                ],
            )
            .unwrap()
        };
        fs::write(work.join("after.rb"), &after).unwrap();
        assert_eq!(check(&work.join("after.rb")), "current\n", "{}", name);
        fs::write(work.join("before.rb"), &before).unwrap();
        assert_eq!(check(&work.join("before.rb")), "newer\n", "{}", name);
    }
}

#[test]
fn gateway_bump_and_verification_require_the_manifest_release_tag() {
    let scratch = Scratch::new("gateway-release-tag");
    let work = &scratch.0;
    let path = "Formula/busbar.rb";
    fs::create_dir(work.join("Formula")).unwrap();
    let before = include_bytes!("golden/6c97aa5/after.rb");
    fs::write(work.join(path), before).unwrap();

    let (_, old_manifest) = include_str!("golden/02a1c90/inputs.txt")
        .split_once('\n')
        .unwrap();
    fs::write(work.join("old.sums"), old_manifest).unwrap();
    let new_manifest: String = old_manifest
        .lines()
        .enumerate()
        .map(|(index, line)| {
            let (_, asset) = line.split_once("  ").unwrap();
            format!("{index:064x}  {asset}\n")
        })
        .collect();
    fs::write(work.join("new.sums"), new_manifest).unwrap();

    let run = |flags: &[&str]| {
        let arguments: Vec<_> = flags.iter().map(|flag| (*flag).to_owned()).collect();
        run_in(work, &arguments)
    };
    assert!(matches!(
        run(&[path, "--version", "1.5.6", "--checksums", "old.sums"]),
        Err(Failure::Error(message)) if message.contains("--release-tag v1.5.6 is required")
    ));
    let mismatch = Err(Failure::Error(
        "expected release tag v1.5.6, found v1.5.4".to_string(),
    ));
    assert_eq!(
        run(&[
            path,
            "--version",
            "1.5.6",
            "--checksums",
            "old.sums",
            "--release-tag",
            "v1.5.4",
        ]),
        mismatch
    );
    assert_eq!(fs::read(work.join(path)).unwrap().as_slice(), before);

    run(&[
        path,
        "--version",
        "1.5.6",
        "--checksums",
        "new.sums",
        "--release-tag",
        "v1.5.6",
    ])
    .unwrap();
    let after = fs::read_to_string(work.join(path)).unwrap();
    assert_eq!(formula_version(&after).unwrap(), Some("1.5.6"));
    for mode in [None, Some("--check-shas")] {
        let mut flags = vec![
            path,
            "--expected-version",
            "1.5.6",
            "--checksums",
            "new.sums",
        ];
        flags.extend(mode);
        assert!(matches!(
            run(&flags),
            Err(Failure::Error(message)) if message.contains("--release-tag v1.5.6 is required")
        ));
        flags.extend(["--release-tag", "v1.5.4"]);
        assert_eq!(run(&flags), mismatch);
        *flags.last_mut().unwrap() = "v1.5.6";
        run(&flags).unwrap();
    }
    assert_eq!(fs::read_to_string(work.join(path)).unwrap(), after);
}

#[test]
fn rendered_release_packages_pass_set_shas() {
    let repo = Path::new(env!("CARGO_MANIFEST_DIR")).join("../..");
    let status = Command::new("sh")
        .arg("scripts/ci/test_render_release.sh")
        .current_dir(repo)
        .env("SET_SHAS_BIN", env!("CARGO_BIN_EXE_set-shas"))
        .status()
        .unwrap();
    assert!(status.success());
}

#[test]
fn formula_check_script_propagates_release_checksum_failures() {
    let repo = Path::new(env!("CARGO_MANIFEST_DIR")).join("../..");
    let scratch = Scratch::new("formula-check-script");
    let work = &scratch.0;
    for directory in ["Formula", "core-submission"] {
        fs::create_dir(work.join(directory)).unwrap();
    }
    for file in ["README.md", "core-submission/busbar.rb"] {
        fs::copy(repo.join(file), work.join(file)).unwrap();
    }

    let mut check = Command::new("sh");
    check
        .arg(repo.join("scripts/ci/check_formulae.sh"))
        .current_dir(work);
    let binary_dir = Path::new(env!("CARGO_BIN_EXE_set-shas")).parent().unwrap();
    let inherited_path = env::var_os("PATH").unwrap_or_default();
    let paths = std::iter::once(binary_dir.to_path_buf()).chain(env::split_paths(&inherited_path));
    check.env("PATH", env::join_paths(paths).unwrap());

    for (binary, prefix) in [
        ("busbar", "BUSBAR"),
        ("busbar-lite", "BUSBAR"),
        ("busbar-migrate", "BUSBAR_MIGRATE"),
        ("busbar-admin", "BUSBAR_ADMIN"),
    ] {
        let file = format!("Formula/{binary}.rb");
        if matches!(binary, "busbar-lite" | "busbar-migrate") && !repo.join(&file).exists() {
            continue;
        }
        fs::copy(repo.join(&file), work.join(&file)).unwrap();
        let source = fs::read_to_string(work.join(&file)).unwrap();
        let version = formula_version(&source).unwrap().unwrap();
        let assets = verify_formula(&source).unwrap();
        let digests: Vec<_> = source
            .lines()
            .filter_map(|line| line.trim().strip_prefix("sha256 \"")?.strip_suffix('"'))
            .collect();
        assert_eq!(digests.len(), assets.len());
        let manifest: String = digests
            .iter()
            .zip(assets)
            .map(|(digest, asset)| format!("{digest}  {asset}\n"))
            .collect();
        let manifest_file = match prefix {
            "BUSBAR" => "busbar.sums",
            "BUSBAR_MIGRATE" => "busbar-migrate.sums",
            "BUSBAR_ADMIN" => "busbar-admin.sums",
            _ => unreachable!(),
        };
        let path = work.join(manifest_file);
        let mut entries = fs::read_to_string(&path).unwrap_or_default();
        entries.push_str(&manifest);
        fs::write(path, entries).unwrap();
        check
            .env(format!("{prefix}_SHA256SUMS"), manifest_file)
            .env(format!("{prefix}_EXPECTED_VERSION"), version)
            .env(format!("{prefix}_RELEASE_TAG"), format!("v{version}"));
    }

    let output = check.output().unwrap();
    assert!(
        output.status.success(),
        "{}",
        String::from_utf8_lossy(&output.stderr)
    );

    let manifest_file = work.join("busbar.sums");
    let mut manifest = fs::read_to_string(&manifest_file).unwrap();
    let replacement = if manifest.starts_with('a') { "b" } else { "a" };
    manifest.replace_range(..1, replacement);
    fs::write(manifest_file, manifest).unwrap();

    let output = check.output().unwrap();
    let stderr = String::from_utf8_lossy(&output.stderr);
    assert!(!output.status.success(), "{stderr}");
    assert!(stderr.contains("sha256 mismatch for archive"), "{stderr}");
    assert!(
        stderr.contains("Formula/busbar.rb: release checksum verification"),
        "{stderr}"
    );
}

#[test]
fn live_tap_formulae_have_valid_arch_url_bindings() {
    let repo_root = Path::new(env!("CARGO_MANIFEST_DIR"))
        .parent()
        .unwrap()
        .parent()
        .unwrap();

    let busbar_src = fs::read_to_string(repo_root.join("Formula/busbar.rb")).unwrap();
    let mut busbar_assets = verify_formula(&busbar_src).unwrap();
    busbar_assets.sort();
    let mut expected_busbar = vec![
        "busbar-aarch64-apple-darwin.tar.gz".to_string(),
        "busbar-x86_64-apple-darwin.tar.gz".to_string(),
        "busbar-aarch64-unknown-linux-gnu.tar.gz".to_string(),
        "busbar-x86_64-unknown-linux-gnu.tar.gz".to_string(),
    ];
    expected_busbar.sort();
    assert_eq!(busbar_assets, expected_busbar);

    let admin_src = fs::read_to_string(repo_root.join("Formula/busbar-admin.rb")).unwrap();
    let version = formula_version(&admin_src)
        .expect("admin formula should parse")
        .expect("admin formula should declare a version");
    let mut admin_assets = verify_formula(&admin_src).unwrap();
    admin_assets.sort();
    let mut expected_admin = vec![
        format!("busbar-admin-v{version}-aarch64-apple-darwin.tar.gz"),
        format!("busbar-admin-v{version}-x86_64-apple-darwin.tar.gz"),
        format!("busbar-admin-v{version}-x86_64-unknown-linux-gnu.tar.gz"),
    ];
    expected_admin.sort();
    assert_eq!(admin_assets, expected_admin);
}
