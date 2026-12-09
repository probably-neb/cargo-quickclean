use std::{fs, process::Command};

#[test]
fn clean_matching_projects() {
    let root = std::env::current_dir()
        .unwrap()
        .join("target")
        .join(format!("glob-traversal-{}", std::process::id()));
    fs::create_dir_all(&root).unwrap();
    let root = root.canonicalize().unwrap();
    let projects = ["repo-a", "repo-a/nested", "repo-b", ".hidden", "unselected"];
    #[cfg(unix)]
    std::os::unix::fs::symlink(root.join("unselected"), root.join("repo-link")).unwrap();

    let absolute = root.join("repo-*");
    let cases: &[(&[&str], &[&str])] = &[
        (&["--dry", "*"], &projects),
        (&["*"], &[".hidden"]),
        (&["~"], &[".hidden"]),
        (&["~/repo-*"], &[".hidden", "unselected"]),
        (&[absolute.to_str().unwrap()], &[".hidden", "unselected"]),
        (&["repo-*"], &[".hidden", "unselected"]),
        (&["repo-{a,b}"], &[".hidden", "unselected"]),
        (&["{repo-{a,b},unselected}"], &[".hidden"]),
        (&["**/{nested,repo-b}"], &["repo-a", ".hidden", "unselected"]),
        (&["{repo-a/nested,repo-b}"], &["repo-a", ".hidden", "unselected"]),
        (&["**/**/nested"], &["repo-a", "repo-b", ".hidden", "unselected"]),
        (&["repo-?/nest*"], &["repo-a", "repo-b", ".hidden", "unselected"]),
        (&["repo-a/**"], &["repo-b", ".hidden", "unselected"]),
        (&["{.,repo-b}"], &[".hidden"]),
        (&["{repo-a/.,repo-b}"], &[".hidden", "unselected"]),
        (&["repo-a/{.,nested}"], &["repo-b", ".hidden", "unselected"]),
        (&["{.hidden,repo-b}"], &["repo-a", "repo-a/nested", "unselected"]),
        (&["{repo-a,missing}"], &["repo-b", ".hidden", "unselected"]),
        (&["{repo-a,repo-link}"], &["repo-b", ".hidden", "unselected"]),
        (&["**/target"], &[".hidden"]),
        (
            &["--ignore", "repo-a/target", "repo-a"],
            &["repo-a", "repo-b", ".hidden", "unselected"],
        ),
        (
            &["--ignore", "repo-a", "repo-*"],
            &["repo-a", "repo-a/nested", ".hidden", "unselected"],
        ),
        (
            &["--ignore", "~/repo-a", "~/repo-*"],
            &["repo-a", "repo-a/nested", ".hidden", "unselected"],
        ),
        (&["--hidden", "*"], &[]),
        (&["missing-*"], &projects),
    ];
    for (args, remaining) in cases {
        for project in projects {
            let directory = root.join(project);
            fs::create_dir_all(directory.join("target/debug/target")).unwrap();
            fs::write(directory.join("Cargo.toml"), "[workspace]\n").unwrap();
            fs::write(directory.join("target/debug/Cargo.toml"), "[workspace]\n").unwrap();
            fs::write(directory.join("target/debug/artifact"), "build output").unwrap();
        }
        let output = Command::new(env!("CARGO_BIN_EXE_cargo-quickclean"))
            .current_dir(&root)
            .env("HOME", &root)
            .args(["quickclean", "--no-size"])
            .args(*args)
            .output()
            .unwrap();
        assert_eq!(
            (output.status.code(), String::from_utf8(output.stderr).unwrap()),
            (Some(0), String::new()),
            "{args:?}",
        );
        let actual = projects
            .into_iter()
            .filter(|project| root.join(project).join("target").exists())
            .collect::<Vec<_>>();
        assert_eq!(actual, *remaining, "{args:?}");
    }
    for pattern in ["repo-{a,b", "repo-a}", "repo-{}"] {
        let output = Command::new(env!("CARGO_BIN_EXE_cargo-quickclean"))
            .current_dir(&root)
            .args(["quickclean", pattern])
            .output()
            .unwrap();
        assert_eq!(
            (output.status.code(), String::from_utf8(output.stderr).unwrap()),
            (
                Some(1),
                format!("cargo quickclean: invalid braces in {}\n", root.join(pattern).display()),
            ),
        );
    }
    fs::remove_dir_all(root).unwrap();
}

#[cfg(unix)]
#[test]
fn literal_braces_skip_parent_read_dir() {
    use std::os::unix::fs::PermissionsExt;

    let root = std::env::current_dir()
        .unwrap()
        .join("target")
        .join(format!("literal-bypass-{}", std::process::id()));
    let _ = fs::remove_dir_all(&root);
    let container = root.join("exec-only");
    for name in ["alpha", "beta", "gamma"] {
        let project = container.join(name);
        fs::create_dir_all(project.join("target/debug")).unwrap();
        fs::write(project.join("Cargo.toml"), "[workspace]\n").unwrap();
        fs::write(project.join("target/debug/out"), "data").unwrap();
    }

    // Execute-only permission: read_dir fails with EACCES, but direct lookup succeeds.
    fs::set_permissions(&container, fs::Permissions::from_mode(0o111)).unwrap();

    let output = Command::new(env!("CARGO_BIN_EXE_cargo-quickclean"))
        .current_dir(&root)
        .args(["quickclean", "--no-size", "exec-only/{alpha,beta}"])
        .output()
        .unwrap();

    fs::set_permissions(&container, fs::Permissions::from_mode(0o755)).unwrap();

    assert_eq!(
        (output.status.code(), String::from_utf8(output.stderr).unwrap()),
        (Some(0), String::new()),
    );
    assert!(!container.join("alpha/target").exists());
    assert!(!container.join("beta/target").exists());
    assert!(container.join("gamma/target").exists());

    fs::remove_dir_all(root).unwrap();
}

#[test]
fn parallel_removal_and_special_targets() {
    let root = std::env::current_dir()
        .unwrap()
        .join("target")
        .join(format!("parallel-removal-{}", std::process::id()));
    let _ = fs::remove_dir_all(&root);
    fs::create_dir_all(&root).unwrap();

    // Large target with many flat files (exceeding chunk size) + nested subdirs.
    let big = root.join("big-project");
    fs::create_dir_all(big.join("target/debug/deps")).unwrap();
    fs::write(big.join("Cargo.toml"), "[workspace]\n").unwrap();
    for i in 0..650 {
        fs::write(big.join(format!("target/debug/deps/file-{i}.rlib")), "artifact").unwrap();
    }
    for dir in 0..24 {
        let sub = big.join(format!("target/debug/build/crate-{dir}/out"));
        fs::create_dir_all(&sub).unwrap();
        for f in 0..10 {
            fs::write(sub.join(format!("gen-{f}.rs")), "// generated\n").unwrap();
        }
    }

    // Stale staging directory inside a non-project dir.
    let stale = root.join(".cargo-quickclean-999999-0-0");
    fs::create_dir_all(stale.join("nested")).unwrap();
    fs::write(stale.join("nested/file"), "stale").unwrap();

    // Non-Rust `target/` directory containing a real nested Cargo project.
    let nested = root.join("nonrust/target/nested-crate");
    fs::create_dir_all(nested.join("target/debug")).unwrap();
    fs::write(nested.join("Cargo.toml"), "[workspace]\n").unwrap();
    fs::write(nested.join("target/debug/bin"), "bin").unwrap();

    // Symlinked `target` should unlink the symlink without deleting the destination.
    let external = root.join("external-keep");
    fs::create_dir_all(&external).unwrap();
    fs::write(external.join("important"), "keep").unwrap();
    let linked = root.join("symlinked-project");
    fs::create_dir_all(&linked).unwrap();
    fs::write(linked.join("Cargo.toml"), "[workspace]\n").unwrap();
    #[cfg(unix)]
    std::os::unix::fs::symlink(&external, linked.join("target")).unwrap();

    // Dry run with size measurement leaves everything intact.
    let dry = Command::new(env!("CARGO_BIN_EXE_cargo-quickclean"))
        .current_dir(&root)
        .args(["quickclean", "--dry", "."])
        .output()
        .unwrap();
    assert_eq!(
        (dry.status.code(), String::from_utf8(dry.stderr).unwrap()),
        (Some(0), String::new()),
    );
    assert!(big.join("target/debug/deps/file-649.rlib").exists());
    assert!(stale.exists());
    assert!(nested.join("target").exists());

    // Actual clean with size measurement removes all targets cleanly.
    let clean = Command::new(env!("CARGO_BIN_EXE_cargo-quickclean"))
        .current_dir(&root)
        .args(["quickclean", "."])
        .output()
        .unwrap();
    assert_eq!(
        (clean.status.code(), String::from_utf8(clean.stderr).unwrap()),
        (Some(0), String::new()),
    );
    assert!(!big.join("target").exists());
    assert!(!stale.exists());
    assert!(!nested.join("target").exists());
    assert!(root.join("nonrust/target").exists());
    #[cfg(unix)]
    {
        assert!(fs::symlink_metadata(linked.join("target")).is_err());
        assert!(external.join("important").exists());
    }

    fs::remove_dir_all(root).unwrap();
}
