//! M0 exit criteria, run end-to-end against the `rewind` binary (Linux only; `just test`).

use serde_json::{Value, json};
use std::collections::BTreeMap;
use std::fs;
use std::os::unix::ffi::OsStrExt;
use std::os::unix::fs::{MetadataExt, PermissionsExt, symlink};
use std::path::{Path, PathBuf};
use std::process::{Command, Output};

/// The tree as seen from inside the sandbox: every entry's type, mode and symlink target, plus file hashes.
const VIEW: &str = "find . -printf '%p %y %m %l\\n' | LC_ALL=C sort && find . -type f -exec sha256sum {} + | LC_ALL=C sort";

struct Env {
    project: PathBuf,
    home: PathBuf,
}

fn setup(name: &str) -> Env {
    let base = std::env::temp_dir().join(format!("rewind-test-{name}-{}", std::process::id()));
    let _ = fs::remove_dir_all(&base);
    let (project, home) = (base.join("project"), base.join("home"));
    fs::create_dir_all(project.join("src/nested")).unwrap();
    fs::create_dir_all(project.join("assets")).unwrap();
    fs::write(project.join("README.md"), "hello\n").unwrap();
    fs::write(project.join("src/main.rs"), "fn main() {}\n").unwrap();
    fs::write(project.join("src/nested/lib.rs"), "pub fn f() {}\n").unwrap();
    fs::write(project.join("assets/logo.bin"), [0u8, 1, 2, 255, 0]).unwrap();
    fs::write(project.join("run.sh"), "#!/bin/sh\necho hi\n").unwrap();
    fs::set_permissions(project.join("run.sh"), fs::Permissions::from_mode(0o755)).unwrap();
    symlink("README.md", project.join("link")).unwrap();
    Env { project, home }
}

impl Env {
    fn rewind(&self, args: &[&str]) -> Output {
        Command::new(env!("CARGO_BIN_EXE_rewind"))
            .args(args)
            .current_dir(&self.project)
            .env("REWIND_HOME", &self.home)
            .env("HOME", &self.home)
            .output()
            .unwrap()
    }

    fn run(&self, cmd: &str) -> Value {
        let out = self.rewind(&["run", "--", cmd]);
        assert_ne!(out.status.code(), Some(125), "{}", String::from_utf8_lossy(&out.stderr));
        serde_json::from_slice(&out.stdout).unwrap()
    }

    fn view(&self) -> String {
        self.run(VIEW)["stdout"]["text"].as_str().unwrap().to_owned()
    }
}

/// The real tree: relative path -> (st_mode, file bytes or symlink target).
fn snapshot(root: &Path) -> BTreeMap<String, (u32, Vec<u8>)> {
    let (mut out, mut stack) = (BTreeMap::new(), vec![root.to_path_buf()]);
    while let Some(dir) = stack.pop() {
        for entry in fs::read_dir(&dir).unwrap() {
            let p = entry.unwrap().path();
            let m = fs::symlink_metadata(&p).unwrap();
            let content = if m.is_symlink() {
                fs::read_link(&p).unwrap().as_os_str().as_bytes().to_vec()
            } else if m.is_dir() {
                stack.push(p.clone());
                vec![]
            } else {
                fs::read(&p).unwrap()
            };
            out.insert(p.strip_prefix(root).unwrap().display().to_string(), (m.mode(), content));
        }
    }
    out
}

fn file_effects(result: &Value) -> Vec<(String, String)> {
    result["effects"]["files"]
        .as_array()
        .unwrap()
        .iter()
        .map(|f| (f["path"].as_str().unwrap().to_owned(), f["op"].as_str().unwrap().to_owned()))
        .collect()
}

#[test]
fn destructive_command_then_rollback_restores_everything() {
    let env = setup("rollback");
    let (real_before, view_before) = (snapshot(&env.project), env.view());

    let r = env.run("rm -rf src assets README.md && echo pwned > run.sh && chmod 600 run.sh && echo done");
    assert_eq!(r["exit_code"], 0, "{r}");
    assert_eq!(r["stdout"]["text"], "done\n");
    assert_eq!(snapshot(&env.project), real_before, "real tree must be untouched before commit");

    let inside = env.run("test -e src");
    assert_eq!(inside["exit_code"], 1, "the transaction sees its own deletes");
    assert_eq!(inside["effects"]["files"], json!([]), "effects are per command, not per transaction");

    let diff = String::from_utf8(env.rewind(&["diff"]).stdout).unwrap();
    for line in ["D README.md", "D assets/logo.bin", "D src/nested/lib.rs", "D src/nested/", "D src/", "M run.sh (mode 755 -> 600)", "+pwned"] {
        assert!(diff.contains(line), "missing {line:?} in diff:\n{diff}");
    }

    assert!(env.rewind(&["rollback"]).status.success());
    assert_eq!(snapshot(&env.project), real_before);
    assert_eq!(env.view(), view_before, "sandbox view is byte-for-byte the original again");
    assert!(env.rewind(&["diff"]).stdout.is_empty());
    env.rewind(&["rollback"]);
}

#[test]
fn commit_applies_creates_modifies_deletes() {
    let env = setup("commit");
    let r = env.run(
        "rm -rf src assets link && mkdir src && echo changed > src/main.rs \
         && echo changed > README.md && mkdir -p docs/deep && echo new > docs/deep/new.txt \
         && chmod 644 run.sh && ln -s docs/deep/new.txt newlink",
    );
    assert_eq!(r["exit_code"], 0, "{r}");
    let effects = file_effects(&r);
    for (path, op) in [
        ("README.md", "modify"),
        ("src/main.rs", "modify"),
        ("src/nested/lib.rs", "delete"),
        ("assets", "delete"),
        ("link", "delete"),
        ("docs/deep/new.txt", "create"),
        ("newlink", "create"),
        ("run.sh", "chmod"),
    ] {
        assert!(effects.contains(&(path.into(), op.into())), "missing {op} {path} in {effects:?}");
    }
    let view = env.view();

    let out = env.rewind(&["commit"]);
    assert!(out.status.success(), "{}", String::from_utf8_lossy(&out.stdout));
    assert_eq!(fs::read_dir(env.home.join("txn")).unwrap().count(), 0, "commit discards the transaction");

    let snap = snapshot(&env.project);
    assert_eq!(snap["README.md"].1, b"changed\n");
    assert_eq!(snap["src/main.rs"].1, b"changed\n");
    assert_eq!(snap["docs/deep/new.txt"].1, b"new\n");
    assert_eq!(snap["newlink"].1, b"docs/deep/new.txt");
    assert_eq!(snap["run.sh"].0 & 0o7777, 0o644);
    for gone in ["src/nested", "src/nested/lib.rs", "assets", "assets/logo.bin", "link"] {
        assert!(!snap.contains_key(gone), "{gone} should be deleted");
    }
    assert_eq!(env.view(), view, "real tree now matches what the transaction saw");
    env.rewind(&["rollback"]);
}

#[test]
fn commit_refuses_when_real_tree_changed_underneath() {
    let env = setup("conflict");
    env.run("echo agent > README.md && echo agent > src/main.rs && rm -rf assets");
    fs::write(env.project.join("README.md"), "human edit\n").unwrap();
    fs::write(env.project.join("assets/new-from-human"), "x").unwrap();

    let out = env.rewind(&["commit"]);
    assert_eq!(out.status.code(), Some(1));
    let result: Value = serde_json::from_slice(&out.stdout).unwrap();
    assert_eq!(
        result,
        json!({"committed": false, "conflicts": ["README.md", "assets/new-from-human", "assets"]})
    );
    assert_eq!(fs::read_to_string(env.project.join("README.md")).unwrap(), "human edit\n", "not overwritten");
    assert_eq!(fs::read_to_string(env.project.join("src/main.rs")).unwrap(), "fn main() {}\n", "nothing applied");
    assert!(env.project.join("assets/logo.bin").exists());
    env.rewind(&["rollback"]);
}

#[test]
fn writes_outside_the_project_are_denied_unless_allowed() {
    let env = setup("outside");
    fs::create_dir_all(&env.home).unwrap();
    let home = env.home.canonicalize().unwrap();
    let outside = home.join("outside");

    let r = env.run("echo x > ~/outside");
    assert_ne!(r["exit_code"], 0, "{r}");
    assert!(r["stderr"]["text"].as_str().unwrap().contains("Permission denied"), "{r}");
    assert!(!outside.exists());
    assert_eq!(r["effects"]["irreversible"], json!([]));

    // Allowing ~ also covers the transaction's own state in ~/txn, which must not show up as effects.
    let out = env.rewind(&["run", "--allow-write", home.to_str().unwrap(), "--", "echo x > ~/outside"]);
    let r: Value = serde_json::from_slice(&out.stdout).unwrap();
    assert_eq!(r["exit_code"], 0, "{r}");
    assert_eq!(fs::read_to_string(&outside).unwrap(), "x\n");
    assert_eq!(r["effects"]["irreversible"], json!([{"path": outside, "op": "create"}]));
    assert_eq!(r["effects"]["files"], json!([]));

    let out = env.rewind(&["run", "--no-landlock", "--", "echo x > ~/unconfined"]);
    assert!(String::from_utf8_lossy(&out.stderr).contains("WARNING"));
    assert!(home.join("unconfined").exists());
    env.rewind(&["rollback"]);
}
