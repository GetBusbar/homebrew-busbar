//! Golden-equivalence test: for every committed real bump (fixtures extracted from git
//! history, where the formula was produced by the former set_shas.py), running the Rust
//! port on the BEFORE formula with the recorded inputs must reproduce AFTER byte for byte.
//!
//! Each tests/golden/<commit>/ holds before.rb, after.rb and inputs.txt (first line the
//! version, remaining lines the sha256 values in formula order).

use std::fs;
use std::path::{Path, PathBuf};

use ci_checks::run_in;

fn scratch(name: &str) -> PathBuf {
    let dir = Path::new(env!("CARGO_TARGET_TMPDIR")).join(format!("golden-{}", name));
    let _ = fs::remove_dir_all(&dir);
    fs::create_dir_all(&dir).unwrap();
    dir
}

#[test]
fn rust_port_reproduces_recorded_python_output() {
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
        let before = fs::read(dir.join("before.rb")).unwrap();
        let after = fs::read(dir.join("after.rb")).unwrap();
        let inputs = fs::read_to_string(dir.join("inputs.txt")).unwrap();
        let mut lines = inputs.lines().map(|l| l.trim().to_string());
        let version = lines.next().unwrap();
        let shas: Vec<String> = lines.filter(|l| !l.is_empty()).collect();

        let work = scratch(&name);
        let formula = work.join("formula.rb");
        fs::write(&formula, &before).unwrap();
        let mut args = vec![formula.to_string_lossy().into_owned()];
        args.extend(shas.iter().cloned());
        args.push("--version".to_string());
        args.push(version.clone());
        run_in(&work, &args).unwrap_or_else(|e| panic!("{}: set-shas failed: {:?}", name, e));
        let produced = fs::read(&formula).unwrap();
        assert!(
            produced == after,
            "{}: output differs from the recorded formula\n--- produced ---\n{}\n--- recorded ---\n{}",
            name,
            String::from_utf8_lossy(&produced),
            String::from_utf8_lossy(&after)
        );

        // The BEFORE formula must be reported older than the version, AFTER current.
        let check = |file: &Path| {
            run_in(
                &work,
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
        let _ = fs::remove_dir_all(&work);
    }
}
