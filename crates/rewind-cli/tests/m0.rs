//! M0 exit criteria, run end-to-end against the `rewind` binary (Linux only; `just test`).

use serde_json::{Value, json};
use std::collections::BTreeMap;
use std::fs;
use std::os::linux::net::SocketAddrExt;
use std::os::unix::ffi::OsStrExt;
use std::os::unix::fs::{MetadataExt, PermissionsExt, symlink};
use std::os::unix::net::{SocketAddr, UnixListener};
use std::os::unix::process::ExitStatusExt;
use std::path::{Path, PathBuf};
use std::process::{Command, Output, Stdio};
use std::thread::sleep;
use std::time::Duration;

/// The tree as seen from inside the sandbox: every entry's type, mode and symlink target, plus file hashes.
const VIEW: &str = "find . -printf '%p %y %m %l\\n' | LC_ALL=C sort && find . -type f -exec sha256sum {} + | LC_ALL=C sort";

const REWIND: &str = env!("CARGO_BIN_EXE_rewind");

struct Env {
    project: PathBuf,
    /// `REWIND_HOME`.
    state: PathBuf,
    /// `HOME`, apart from `REWIND_HOME` so that `--allow-write ~` is allowed.
    home: PathBuf,
}

fn setup(name: &str) -> Env {
    let base = std::env::temp_dir().join(format!("rewind-test-{name}-{}", std::process::id()));
    let _ = fs::remove_dir_all(&base);
    fs::create_dir_all(&base).unwrap();
    let base = base.canonicalize().unwrap();
    let (project, state, home) = (base.join("project"), base.join("state"), base.join("home"));
    fs::create_dir(&home).unwrap();
    fs::create_dir_all(project.join("src/nested")).unwrap();
    fs::create_dir_all(project.join("assets")).unwrap();
    fs::write(project.join("README.md"), "hello\n").unwrap();
    fs::write(project.join("src/main.rs"), "fn main() {}\n").unwrap();
    fs::write(project.join("src/nested/lib.rs"), "pub fn f() {}\n").unwrap();
    fs::write(project.join("assets/logo.bin"), [0u8, 1, 2, 255, 0]).unwrap();
    fs::write(project.join("run.sh"), "#!/bin/sh\necho hi\n").unwrap();
    fs::set_permissions(project.join("run.sh"), fs::Permissions::from_mode(0o755)).unwrap();
    symlink("README.md", project.join("link")).unwrap();
    Env { project, state, home }
}

impl Env {
    /// `program` in the project, with this env's `REWIND_HOME` and `HOME`.
    fn command(&self, program: &str) -> Command {
        let mut c = Command::new(program);
        c.current_dir(&self.project).env("REWIND_HOME", &self.state).env("HOME", &self.home);
        c
    }

    fn rewind(&self, args: &[&str]) -> Output {
        self.command(REWIND).args(args).output().unwrap()
    }

    fn run(&self, cmd: &str) -> Value {
        self.run_with(&[], cmd)
    }

    fn run_with(&self, flags: &[&str], cmd: &str) -> Value {
        let out = self.rewind(&[&["run"], flags, &["--", cmd]].concat());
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
    assert_eq!(fs::read_dir(env.state.join("txn")).unwrap().count(), 0, "commit discards the transaction");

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
    let outside = env.home.join("outside");

    let r = env.run("echo x > ~/outside");
    assert_ne!(r["exit_code"], 0, "{r}");
    assert!(r["stderr"]["text"].as_str().unwrap().contains("Permission denied"), "{r}");
    assert!(!outside.exists());
    assert_eq!(r["landlock"], true);
    assert_eq!(r["effects"]["irreversible"], json!([]));

    let r = env.run_with(&["--allow-write", env.home.to_str().unwrap()], "echo x > ~/outside");
    assert_eq!(r["exit_code"], 0, "{r}");
    assert_eq!(fs::read_to_string(&outside).unwrap(), "x\n");
    assert_eq!(r["effects"]["irreversible"], json!([{"path": outside, "op": "create"}]));
    assert_eq!(r["effects"]["files"], json!([]));

    let out = env.rewind(&["run", "--no-landlock", "--", "echo x > ~/unconfined"]);
    assert!(String::from_utf8_lossy(&out.stderr).contains("WARNING"));
    assert!(env.home.join("unconfined").exists());
    let r: Value = serde_json::from_slice(&out.stdout).unwrap();
    assert_eq!(r["landlock"], false, "the result says the command ran unconfined");
    env.rewind(&["rollback"]);
}

#[test]
fn allow_write_refuses_rewinds_own_state() {
    let env = setup("state");
    fs::create_dir_all(env.state.join("txn/other-project")).unwrap();
    let link = env.state.with_file_name("state-link");
    symlink(&env.state, &link).unwrap();
    for (rewind_home, allow) in [
        (None, env.home.clone()),                  // ~ holds the default state dir, ~/.rewind
        (Some(&link), env.state.clone()),          // the state dir, reached through a symlink
        (Some(&env.state), env.state.join("txn/other-project")), // inside it, another project's
    ] {
        let mut cmd = env.command(REWIND);
        match rewind_home {
            Some(h) => cmd.env("REWIND_HOME", h),
            None => cmd.env_remove("REWIND_HOME"),
        };
        let out = cmd.args(["run", "--allow-write", allow.to_str().unwrap(), "--", "true"]).output().unwrap();
        assert_eq!(out.status.code(), Some(125), "{allow:?} with REWIND_HOME={rewind_home:?}");
        assert!(String::from_utf8_lossy(&out.stderr).contains("own state"), "{out:?}");
    }
}

#[test]
fn command_cannot_reach_out_through_the_terminal_inherited_fds_sockets_or_signals() {
    let env = setup("escape");
    // A session of its own, so no controlling terminal to push keystrokes into with TIOCSTI.
    let r = env.run("read -r _ _ _ _ _ sid _ < /proc/self/stat && test $sid = $$");
    assert_eq!(r["exit_code"], 0, "{r}");

    // A file the caller opened was opened before Landlock, so it must not reach the command.
    let out = env.command("bash").args(["-c", r#"exec 3>>~/leak && "$0" run -- 'echo leaked >&3'"#, REWIND]).output().unwrap();
    assert_eq!(out.status.code(), Some(1), "{out:?}");
    assert_eq!(fs::read_to_string(env.home.join("leak")).unwrap(), "");

    let abi = landlock_abi();
    if abi >= 5 {
        let r = env.run(r#"perl -e 'open(F, "<", "/dev/null") or die; my $t = "\0" x 64; ioctl(F, 0x5401, $t); print "$!"'"#);
        assert_eq!(r["stdout"]["text"], "Permission denied", "device ioctls are denied: {r}");
    }
    if abi >= 6 {
        let r = env.run("kill -0 $PPID");
        assert_ne!(r["exit_code"], 0, "rewind can't be signalled: {r}");
        let name = format!("rewind-test-{}", std::process::id());
        let _daemon = UnixListener::bind_addr(&SocketAddr::from_abstract_name(&name).unwrap()).unwrap();
        let connect = format!(
            r#"perl -MSocket -e 'socket(S, AF_UNIX, SOCK_STREAM, 0) or die; connect(S, pack_sockaddr_un("\0{name}")) or print "$!"'"#
        );
        let r = env.run(&connect);
        assert_eq!(r["stdout"]["text"], "Operation not permitted", "abstract sockets outside are out of reach: {r}");
        let r = env.run_with(&["--no-landlock"], &connect);
        assert_eq!(r["stdout"]["text"], "", "the daemon is reachable without Landlock: {r}");
    }
}

#[test]
fn malformed_run_flags_are_usage_errors() {
    let env = setup("flags");
    for args in [
        &["run", "--allow-write=/tmp", "--", "true"][..],
        &["run", "--no-landlok", "--", "true"],
        &["run", "--allow-write", "--", "true"],
        &["run", "--allow-write"],
    ] {
        assert_eq!(env.rewind(args).status.code(), Some(2), "{args:?}");
    }
    for args in [&["diff"][..], &["rollback"]] {
        assert_eq!(env.rewind(args).status.code(), Some(0), "{args:?}");
    }
    assert!(!env.state.exists(), "only `run` creates REWIND_HOME");
}

#[test]
fn interrupting_rewind_kills_the_command_and_its_descendants() {
    let env = setup("interrupt");
    let started = env.home.join("started");
    let mut rewind = env
        .command(REWIND)
        .args(["run", "--allow-write", env.home.to_str().unwrap(), "--"])
        .arg("(touch ~/started; sleep 1; echo survived > ~/after-kill; echo late > late.txt); true")
        .stdout(Stdio::null())
        .spawn()
        .unwrap();
    for _ in 0..200 {
        if started.exists() {
            break;
        }
        sleep(Duration::from_millis(50));
    }
    assert!(started.exists(), "the subshell started");
    unsafe { libc::kill(rewind.id() as i32, libc::SIGINT) };
    assert_eq!(rewind.wait().unwrap().signal(), Some(libc::SIGINT), "rewind dies of the signal");

    sleep(Duration::from_millis(1500));
    assert!(!env.home.join("after-kill").exists(), "the subshell died with rewind");
    let diff = String::from_utf8(env.rewind(&["diff"]).stdout).unwrap();
    assert!(!diff.contains("late.txt"), "nothing wrote to the overlay after rewind died:\n{diff}");
}

/// The kernel's Landlock ABI. Some checks need a newer one than rewind requires.
fn landlock_abi() -> i64 {
    unsafe { libc::syscall(libc::SYS_landlock_create_ruleset, std::ptr::null::<u8>(), 0, 1) }
}
