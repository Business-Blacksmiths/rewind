//! Rewind M0: run a command with `/bin/bash` in an unprivileged user+mount
//! namespace, with an overlayfs over the project root, then diff, commit or
//! roll back the upper layer (PRD R-TX-1..4, R-RS-1). Landlock denies writes
//! outside the root (R-TX-7, R-PO-4).

#[cfg(not(target_os = "linux"))]
compile_error!("rewind M0 is Linux-only; on macOS use `just test` / `just dev` (Docker).");

use serde_json::{Value, json};
use std::collections::{BTreeMap, BTreeSet, HashSet};
use std::ffi::{CStr, CString, OsString};
use std::fs::{self, Metadata};
use std::io;
use std::os::fd::{AsRawFd, FromRawFd, OwnedFd, RawFd};
use std::os::unix::ffi::OsStrExt;
use std::os::unix::fs::{FileTypeExt, MetadataExt, OpenOptionsExt, PermissionsExt, symlink};
use std::os::unix::process::{CommandExt, ExitStatusExt};
use std::path::{Path, PathBuf};
use std::process::{Command, Stdio};
use std::ptr;
use std::sync::atomic::{AtomicI32, Ordering};
use std::time::{Instant, SystemTime, UNIX_EPOCH};

#[derive(Clone, Copy, Debug, PartialEq, Eq, Hash)]
pub enum Op {
    Create,
    Modify,
    Delete,
    Chmod,
}

/// One difference between the transaction's view and the real tree.
#[derive(Debug, PartialEq, Eq, Hash)]
pub struct Change {
    pub path: PathBuf,
    pub op: Op,
    /// Identifies the upper entry behind the change so one command's effects can be told from
    /// earlier ones: its ctime, or for deletes its inode (overlayfs hard-links every whiteout to
    /// one shared inode and cleans that up on each mount, so whiteout ctimes move constantly).
    stamp: i64,
}

/// Stat fingerprint of a real-tree path, `[ino, size, mtime, ctime, mode]`; `None` = absent.
type Fingerprint = Option<[i64; 5]>;

/// The transaction over `root`. Its upper layer, overlay workdir and base fingerprints live in `dir`,
/// under `home`, which holds every project's transactions.
pub struct Txn {
    root: PathBuf,
    home: PathBuf,
    dir: PathBuf,
}

impl Txn {
    /// The (possibly empty) transaction for `root`, kept under `$REWIND_HOME` (default `~/.rewind`).
    pub fn open(root: &Path) -> io::Result<Txn> {
        let root = root.canonicalize()?;
        let home = match std::env::var_os("REWIND_HOME") {
            Some(h) => std::path::absolute(h)?,
            None => PathBuf::from(std::env::var_os("HOME").ok_or_else(|| io::Error::other("HOME is not set"))?)
                .join(".rewind"),
        };
        let key = root.to_string_lossy().replace('%', "%25").replace('/', "%2F");
        Ok(Txn { dir: home.join("txn").join(key), home, root })
    }

    fn upper(&self) -> PathBuf {
        self.dir.join("upper")
    }

    /// Run `command` via `bash -c` inside the transaction. Returns a `rewind.result/v1` value.
    /// Landlock denies writes outside the root, except beneath `allow_write`, where they hit the
    /// real filesystem and are reported as `irreversible`. `landlock: false` allows writes anywhere.
    pub fn run(&self, command: &str, allow_write: &[PathBuf], landlock: bool) -> io::Result<Value> {
        // Canonical, so allow rules that cover it are caught even when HOME is behind a symlink.
        fs::create_dir_all(&self.home)?;
        let home = self.home.canonicalize()?;
        let allow_write = allow_write
            .iter()
            .map(|p| {
                let err = |why: String| io::Error::other(format!("can't allow writes to {}: {why}", p.display()));
                let c = p.canonicalize().map_err(|e| err(e.to_string()))?;
                if home.starts_with(&c) || c.starts_with(&home) {
                    return Err(err(format!("rewind keeps its own state in {}", home.display())));
                }
                Ok(c)
            })
            .collect::<io::Result<Vec<_>>>()?;
        let ruleset = if landlock { Some(write_ruleset(&allow_write)?) } else { None };
        let (upper, work) = (self.upper(), self.dir.join("work"));
        if !upper.exists() {
            fs::create_dir_all(&upper)?;
            // The overlay root takes its attributes from the upper dir, so match the real root.
            fs::set_permissions(&upper, fs::metadata(&self.root)?.permissions())?;
        }
        fs::create_dir_all(&work)?;
        // ponytail: rescans the whole upper layer twice per command; track incrementally for the PRD §8 overhead targets.
        let before: HashSet<Change> = self.changes()?.into_iter().collect();
        let outside = || {
            let mut m = BTreeMap::new();
            allow_write.iter().for_each(|p| self.fingerprint_tree(p, &mut m));
            m
        };
        let outside_before = outside();
        for sig in [libc::SIGINT, libc::SIGTERM, libc::SIGHUP] {
            // Leave a signal ignored if it was, as under nohup.
            if unsafe { libc::signal(sig, kill_sandbox as *const () as libc::sighandler_t) } == libc::SIG_IGN {
                unsafe { libc::signal(sig, libc::SIG_IGN) };
            }
        }
        let start = Instant::now();
        let child = sandbox(&self.root, &upper, &work, command, ruleset)?
            .stdin(Stdio::null())
            .stdout(Stdio::piped())
            .stderr(Stdio::piped())
            .spawn()
            .map_err(|e| {
                io::Error::new(e.kind(), format!("sandbox setup failed: {e} (needs unprivileged user namespaces + overlayfs)"))
            })?;
        SANDBOX.store(child.id() as i32, Ordering::SeqCst);
        let out = child.wait_with_output()?;
        let duration_ms = start.elapsed().as_millis() as u64;
        let after = self.changes()?;
        self.record_base(&after)?;
        let outside_after = outside();
        let irreversible: Vec<Value> = outside_before
            .keys()
            .chain(outside_after.keys())
            .collect::<BTreeSet<_>>()
            .into_iter()
            .filter_map(|p| {
                let op = match (outside_before.get(p), outside_after.get(p)) {
                    (None, _) => "create",
                    (_, None) => "delete",
                    (b, a) if b != a => "modify",
                    _ => return None,
                };
                Some(json!({"path": p.to_string_lossy(), "op": op}))
            })
            .collect();

        let files: Vec<Value> = after
            .iter()
            .filter(|c| !before.contains(c))
            .map(|c| {
                let mut f = json!({"path": c.path.to_string_lossy(), "op": format!("{:?}", c.op).to_lowercase()});
                if c.op != Op::Delete
                    && let Ok(m) = fs::symlink_metadata(upper.join(&c.path))
                    && m.is_file()
                {
                    f["bytes"] = m.len().into();
                }
                f
            })
            .collect();
        // ponytail: no token-budget truncation yet (R-RS-2, M1).
        let stream = |b: &[u8]| json!({"text": String::from_utf8_lossy(b), "truncated": false, "bytes": b.len()});
        let status = out.status;
        Ok(json!({
            "id": format!("cmd_{:x}", SystemTime::now().duration_since(UNIX_EPOCH).unwrap_or_default().as_nanos()),
            "command": command,
            "landlock": landlock,
            "exit_code": status.code().unwrap_or_else(|| 128 + status.signal().unwrap_or(0)),
            "duration_ms": duration_ms,
            "stdout": stream(&out.stdout),
            "stderr": stream(&out.stderr),
            "effects": {"files": files, "processes": [], "network": [], "irreversible": irreversible},
        }))
    }

    /// Every pending change, parents before children; deleted subtrees are listed children first.
    pub fn changes(&self) -> io::Result<Vec<Change>> {
        let mut out = Vec::new();
        if self.upper().exists() {
            self.walk(Path::new(""), &mut out)?;
        }
        Ok(out)
    }

    /// Compare upper dir `rel` with the real tree at the same path.
    fn walk(&self, rel: &Path, out: &mut Vec<Change>) -> io::Result<()> {
        let up = self.upper().join(rel);
        let names = sorted_names(&up)?;
        if is_opaque(&up) {
            // An opaque dir hides everything below it in the real tree that it doesn't itself contain.
            let stamp = fs::symlink_metadata(&up)?.ino() as i64;
            for name in sorted_names(&self.root.join(rel)).unwrap_or_default() {
                if !names.contains(&name) {
                    self.delete_tree(rel.join(name), stamp, out)?;
                }
            }
        }
        for name in names {
            let p = rel.join(&name);
            let u = fs::symlink_metadata(up.join(&name))?;
            let real = fs::symlink_metadata(self.root.join(&p)).ok();
            let (ft, stamp, ino) = (u.file_type(), ctime(&u), u.ino() as i64);
            if ft.is_char_device() && u.rdev() == 0 {
                // Whiteout.
                if real.is_some() {
                    self.delete_tree(p, ino, out)?;
                }
                continue;
            }
            // ponytail: fifos, sockets and devices created in a transaction are ignored.
            if !(ft.is_file() || ft.is_dir() || ft.is_symlink()) {
                continue;
            }
            match real {
                Some(r) if r.file_type() == ft => {
                    let same_content = ft.is_dir()
                        || if ft.is_symlink() {
                            fs::read_link(up.join(&name))? == fs::read_link(self.root.join(&p))?
                        } else {
                            u.len() == r.len() && fs::read(up.join(&name))? == fs::read(self.root.join(&p))?
                        };
                    let op = if !same_content {
                        Some(Op::Modify)
                    } else if u.mode() != r.mode() {
                        Some(Op::Chmod)
                    } else {
                        None
                    };
                    if let Some(op) = op {
                        out.push(Change { path: p.clone(), op, stamp });
                    }
                }
                real => {
                    if real.is_some() {
                        self.delete_tree(p.clone(), ino, out)?; // type changed
                    }
                    out.push(Change { path: p.clone(), op: Op::Create, stamp });
                }
            }
            if ft.is_dir() {
                self.walk(&p, out)?;
            }
        }
        Ok(())
    }

    /// Delete `p` (relative) and everything under it in the real tree, children first.
    fn delete_tree(&self, p: PathBuf, stamp: i64, out: &mut Vec<Change>) -> io::Result<()> {
        let real = self.root.join(&p);
        if fs::symlink_metadata(&real)?.is_dir() {
            for name in sorted_names(&real)? {
                self.delete_tree(p.join(name), stamp, out)?;
            }
        }
        out.push(Change { path: p, op: Op::Delete, stamp });
        Ok(())
    }

    /// Fingerprint `p` and everything under it, except the project, which the overlay hides from the
    /// command. Directories only by inode and mode: their size and times change with their children's.
    // ponytail: walks every allowed tree before and after each command, and blames the command for
    // anything else writing there meanwhile; capture writes as they happen (fanotify, PRD §9) if that hurts.
    fn fingerprint_tree(&self, p: &Path, out: &mut BTreeMap<PathBuf, [i64; 5]>) {
        if p.starts_with(&self.root) {
            return;
        }
        let Some(mut f) = fingerprint(p) else { return };
        if f[4] as u32 & libc::S_IFMT == libc::S_IFDIR {
            f = [f[0], 0, 0, 0, f[4]];
            for e in fs::read_dir(p).into_iter().flatten().flatten() {
                self.fingerprint_tree(&e.path(), out);
            }
        }
        out.insert(p.to_owned(), f);
    }

    fn base_path(&self) -> PathBuf {
        self.dir.join("base.json")
    }

    fn load_base(&self) -> io::Result<BTreeMap<String, Fingerprint>> {
        match fs::read(self.base_path()) {
            Ok(b) => Ok(serde_json::from_slice(&b)?),
            Err(e) if e.kind() == io::ErrorKind::NotFound => Ok(BTreeMap::new()),
            Err(e) => Err(e),
        }
    }

    /// Remember what the real tree looked like the first time the transaction touched each path.
    fn record_base(&self, changes: &[Change]) -> io::Result<()> {
        // ponytail: fingerprints are taken after the command, so an external edit made *during*
        // the first command touching a path goes unnoticed; snapshot before the run to close it.
        let mut base = self.load_base()?;
        for c in changes {
            base.entry(c.path.to_string_lossy().into_owned())
                .or_insert_with(|| fingerprint(&self.root.join(&c.path)));
        }
        fs::write(self.base_path(), serde_json::to_vec(&base)?)
    }

    /// Print each change (`A`/`M`/`D`, `/` for dirs, `-> target` for symlinks, mode changes),
    /// followed by a unified diff from diff(1) for regular files.
    pub fn diff(&self) -> io::Result<()> {
        for c in self.changes()? {
            let old = (c.op != Op::Create).then(|| self.root.join(&c.path));
            let new = (c.op != Op::Delete).then(|| self.upper().join(&c.path));
            let meta = |p: &Option<PathBuf>| p.as_ref().map(fs::symlink_metadata).transpose();
            let (om, nm) = (meta(&old)?, meta(&new)?);
            let (shown, m) = match (&new, &nm) {
                (Some(p), Some(m)) => (p, m),
                _ => (old.as_ref().unwrap(), om.as_ref().unwrap()),
            };
            let tag = match c.op {
                Op::Create => 'A',
                Op::Delete => 'D',
                Op::Modify | Op::Chmod => 'M',
            };
            let mut line = format!("{tag} {}", c.path.display());
            if m.is_dir() {
                line.push('/');
            }
            if m.is_symlink() {
                line += &format!(" -> {}", fs::read_link(shown)?.display());
            }
            if let (Some(o), Some(n)) = (&om, &nm)
                && o.mode() != n.mode()
            {
                line += &format!(" (mode {:o} -> {:o})", o.mode() & 0o7777, n.mode() & 0o7777);
            }
            println!("{line}");

            let is_file = |m: &Option<Metadata>| m.as_ref().is_none_or(Metadata::is_file);
            if c.op != Op::Chmod && is_file(&om) && is_file(&nm) {
                let null = Path::new("/dev/null");
                let label = |side: &str, p: &Option<PathBuf>| match p {
                    Some(_) => format!("{side}/{}", c.path.display()),
                    None => null.display().to_string(),
                };
                Command::new("diff")
                    .args(["-u", "--label", &label("a", &old), "--label", &label("b", &new)])
                    .arg(old.as_deref().unwrap_or(null))
                    .arg(new.as_deref().unwrap_or(null))
                    .status()?;
            }
        }
        Ok(())
    }

    /// Apply the transaction to the real tree and discard it. If any changed path was also
    /// changed in the real tree since the transaction first touched it, nothing is applied and
    /// those paths are returned.
    pub fn commit(&self) -> io::Result<Vec<PathBuf>> {
        let changes = self.changes()?;
        let base = self.load_base()?;
        let mut conflicts: Vec<PathBuf> = changes
            .iter()
            .filter(|c| base.get(&*c.path.to_string_lossy()) != Some(&fingerprint(&self.root.join(&c.path))))
            .map(|c| c.path.clone())
            .collect();
        conflicts.dedup();
        if !conflicts.is_empty() {
            return Ok(conflicts);
        }

        // ponytail: atomic per file, not per commit; a crash mid-way leaves a partial apply.
        // Journal first, then apply (PRD §8) when this graduates from the spike.
        for c in changes.iter().filter(|c| c.op == Op::Delete) {
            let p = self.root.join(&c.path);
            if fs::symlink_metadata(&p)?.is_dir() {
                fs::remove_dir(&p)?;
            } else {
                fs::remove_file(&p)?;
            }
        }
        for c in changes.iter().filter(|c| matches!(c.op, Op::Create | Op::Modify)) {
            let (src, dst) = (self.upper().join(&c.path), self.root.join(&c.path));
            let ft = fs::symlink_metadata(&src)?.file_type();
            if ft.is_dir() {
                fs::create_dir(&dst)?;
                continue;
            }
            let mut tmp_name = OsString::from(".");
            tmp_name.push(c.path.file_name().unwrap());
            tmp_name.push(".rewind-tmp");
            let tmp = dst.with_file_name(tmp_name);
            let _ = fs::remove_file(&tmp);
            if ft.is_symlink() {
                symlink(fs::read_link(&src)?, &tmp)?;
            } else {
                fs::copy(&src, &tmp)?;
            }
            fs::rename(&tmp, &dst)?;
        }
        // Modes last, deepest first, so a read-only dir doesn't block writes into it.
        for c in changes.iter().rev().filter(|c| matches!(c.op, Op::Create | Op::Chmod)) {
            let m = fs::symlink_metadata(self.upper().join(&c.path))?;
            if !m.is_symlink() {
                fs::set_permissions(self.root.join(&c.path), m.permissions())?;
            }
        }
        self.rollback()?;
        Ok(vec![])
    }

    /// Discard the transaction.
    pub fn rollback(&self) -> io::Result<()> {
        // overlayfs leaves work/work at mode 000; make it listable so it can be removed.
        let _ = fs::set_permissions(self.dir.join("work/work"), fs::Permissions::from_mode(0o700));
        match fs::remove_dir_all(&self.dir) {
            Err(e) if e.kind() == io::ErrorKind::NotFound => Ok(()),
            r => r,
        }
    }
}

fn ctime(m: &Metadata) -> i64 {
    m.ctime() * 1_000_000_000 + m.ctime_nsec()
}

fn fingerprint(p: &Path) -> Fingerprint {
    let m = fs::symlink_metadata(p).ok()?;
    Some([m.ino() as i64, m.size() as i64, m.mtime() * 1_000_000_000 + m.mtime_nsec(), ctime(&m), m.mode() as i64])
}

fn sorted_names(dir: &Path) -> io::Result<Vec<OsString>> {
    let mut v = fs::read_dir(dir)?.map(|e| e.map(|e| e.file_name())).collect::<io::Result<Vec<_>>>()?;
    v.sort();
    Ok(v)
}

fn is_opaque(dir: &Path) -> bool {
    let Ok(path) = CString::new(dir.as_os_str().as_bytes()) else { return false };
    let mut v = [0u8; 1];
    let n = unsafe { libc::lgetxattr(path.as_ptr(), c"user.overlay.opaque".as_ptr(), v.as_mut_ptr().cast(), 1) };
    n == 1 && v[0] == b'y'
}

// Landlock (linux/landlock.h).
const LL_WRITE_FILE: u64 = 1 << 1;
const LL_TRUNCATE: u64 = 1 << 14;
/// Every write right: WRITE_FILE, REMOVE_*, MAKE_* (ABI 1), REFER (ABI 2) and TRUNCATE (ABI 3).
const LL_WRITE: u64 = 0x7ff2;
const LL_IOCTL_DEV: u64 = 1 << 15; // ABI 5
/// Abstract Unix sockets and signals: no reaching processes outside the sandbox (ABI 6).
const LL_SCOPE_ALL: u64 = 0b11;

/// `struct landlock_ruleset_attr`.
#[repr(C)]
struct RulesetAttr {
    handled_access_fs: u64,
    handled_access_net: u64,
    scoped: u64,
}

/// `struct landlock_path_beneath_attr`.
#[repr(C, packed)]
struct PathBeneath {
    allowed_access: u64,
    parent_fd: RawFd,
}

/// Allow `access` beneath the file or directory `parent_fd`. Only syscalls, so it's safe in `pre_exec`.
fn add_rule(ruleset: RawFd, access: u64, parent_fd: RawFd) -> io::Result<()> {
    let attr = PathBeneath { allowed_access: access, parent_fd };
    const LANDLOCK_RULE_PATH_BENEATH: libc::c_int = 1;
    cvt(unsafe { libc::syscall(libc::SYS_landlock_add_rule, ruleset, LANDLOCK_RULE_PATH_BENEATH, &attr, 0) } as _)
}

/// A Landlock ruleset that handles every write right and allows writes to `/dev/null` and beneath
/// each of `allow_write`; the sandbox adds the overlaid root, which only it can open. It also denies
/// device ioctls and, scoped, reaching processes outside. Reads and exec aren't handled: no policy
/// restricts them yet (RED-72). Needs ABI 3 (Linux 6.2): before that, truncate(2) gets through.
fn write_ruleset(allow_write: &[PathBuf]) -> io::Result<OwnedFd> {
    const LANDLOCK_CREATE_RULESET_VERSION: libc::c_uint = 1;
    let abi = unsafe {
        libc::syscall(libc::SYS_landlock_create_ruleset, ptr::null::<u8>(), 0, LANDLOCK_CREATE_RULESET_VERSION)
    };
    if abi < 3 {
        let why = if abi < 1 {
            format!("Landlock is unavailable ({})", io::Error::last_os_error())
        } else {
            format!("this kernel's Landlock (ABI {abi}, before Linux 6.2) can't deny truncate(2)")
        };
        return Err(io::Error::other(format!(
            "{why}, so writes outside the project can't be denied. Rewind needs Linux 6.2+ with Landlock \
             enabled. Pass --no-landlock to run without it, unprotected"
        )));
    }
    let attr = RulesetAttr {
        handled_access_fs: LL_WRITE | if abi >= 5 { LL_IOCTL_DEV } else { 0 },
        handled_access_net: 0, // network is the egress proxy's job (RED-92)
        scoped: if abi >= 6 { LL_SCOPE_ALL } else { 0 },
    };
    let fd = unsafe { libc::syscall(libc::SYS_landlock_create_ruleset, &attr, size_of::<RulesetAttr>(), 0) };
    if fd < 0 {
        return Err(io::Error::last_os_error());
    }
    let ruleset = unsafe { OwnedFd::from_raw_fd(fd as RawFd) };
    for p in [Path::new("/dev/null")].into_iter().chain(allow_write.iter().map(PathBuf::as_path)) {
        let f = fs::OpenOptions::new().read(true).custom_flags(libc::O_PATH).open(p)?;
        // A file only takes file rights.
        let access = if f.metadata()?.is_dir() { LL_WRITE } else { LL_WRITE_FILE | LL_TRUNCATE };
        add_rule(ruleset.as_raw_fd(), access, f.as_raw_fd())?;
    }
    Ok(ruleset)
}

/// The running sandbox's pid. It leads its own session, so it's also its process group's id.
static SANDBOX: AtomicI32 = AtomicI32::new(0);

/// SIGINT, SIGTERM or SIGHUP to rewind: kill the sandbox's whole process group, which Ctrl-C doesn't
/// reach since it has a session of its own, then die of the same signal. A descendant that starts its
/// own process group escapes (RED-240).
extern "C" fn kill_sandbox(sig: libc::c_int) {
    let pid = SANDBOX.load(Ordering::SeqCst);
    unsafe {
        if pid > 0 {
            libc::kill(-pid, libc::SIGKILL);
        }
        libc::signal(sig, libc::SIG_DFL);
        libc::raise(sig);
    }
}

/// `bash -c command` in a new user+mount namespace and session where `root` is overlaid with
/// `upper`, confined by the `landlock` ruleset from [`write_ruleset`] if given.
fn sandbox(root: &Path, upper: &Path, work: &Path, command: &str, landlock: Option<OwnedFd>) -> io::Result<Command> {
    let paths = [root, upper, work].map(|p| p.as_os_str().as_bytes());
    if paths.iter().any(|p| p.iter().any(|b| b",:\\".contains(b))) {
        return Err(io::Error::new(io::ErrorKind::InvalidInput, "paths containing ',', ':' or '\\' are not supported"));
    }
    let opts = CString::new(
        [b"lowerdir=", paths[0], b",upperdir=", paths[1], b",workdir=", paths[2], b",userxattr"].concat(),
    )?;
    let target = CString::new(paths[0])?;
    let (uid, gid) = unsafe { (libc::getuid(), libc::getgid()) };
    let (uid_map, gid_map) = (format!("{uid} {uid} 1"), format!("{gid} {gid} 1"));
    let rewind = unsafe { libc::getpid() };

    let mut cmd = Command::new("/bin/bash");
    cmd.arg("-c").arg(command).current_dir(root);
    // Runs in the forked child just before exec: syscalls on pre-built buffers only, no allocation.
    unsafe {
        cmd.pre_exec(move || {
            cvt(libc::unshare(libc::CLONE_NEWUSER | libc::CLONE_NEWNS))?;
            write_proc(c"/proc/self/setgroups", b"deny")?;
            write_proc(c"/proc/self/uid_map", uid_map.as_bytes())?;
            write_proc(c"/proc/self/gid_map", gid_map.as_bytes())?;
            cvt(libc::mount(ptr::null(), c"/".as_ptr(), ptr::null(), libc::MS_REC | libc::MS_PRIVATE, ptr::null()))?;
            cvt(libc::mount(c"overlay".as_ptr(), target.as_ptr(), c"overlay".as_ptr(), 0, opts.as_ptr().cast()))?;
            // Re-enter the cwd so it resolves to the overlay rather than the directory beneath it.
            cvt(libc::chdir(target.as_ptr()))?;
            // Its own session has no controlling terminal, so it can't push keystrokes into the caller's
            // with TIOCSTI. Fds inherited from the caller were opened before Landlock and would stay writable.
            cvt(libc::setsid())?;
            cvt(libc::syscall(libc::SYS_close_range, 3, libc::c_uint::MAX, libc::CLOSE_RANGE_CLOEXEC) as _)?;
            let z: libc::c_ulong = 0;
            if let Some(ruleset) = &landlock {
                // Rules on the real tree don't carry over to the overlay, so allow the overlay itself.
                let fd = libc::open(target.as_ptr(), libc::O_PATH | libc::O_CLOEXEC);
                cvt(fd)?;
                let added = add_rule(ruleset.as_raw_fd(), LL_WRITE, fd);
                libc::close(fd);
                added?;
                cvt(libc::prctl(libc::PR_SET_NO_NEW_PRIVS, 1 as libc::c_ulong, z, z, z))?;
                cvt(libc::syscall(libc::SYS_landlock_restrict_self, ruleset.as_raw_fd(), 0) as _)?;
            }
            // Die with rewind even when it can't run `kill_sandbox` (SIGKILL). The death signal fires when the
            // forking thread exits, which is safe because Txn::run forks and waits on the same thread.
            cvt(libc::prctl(libc::PR_SET_PDEATHSIG, libc::SIGKILL as libc::c_ulong, z, z, z))?;
            // Rewind may have died before the prctl.
            if libc::getppid() != rewind {
                return Err(io::Error::from_raw_os_error(libc::ESRCH));
            }
            Ok(())
        });
    }
    Ok(cmd)
}

fn cvt(r: libc::c_int) -> io::Result<()> {
    if r == -1 { Err(io::Error::last_os_error()) } else { Ok(()) }
}

fn write_proc(path: &CStr, data: &[u8]) -> io::Result<()> {
    unsafe {
        let fd = libc::open(path.as_ptr(), libc::O_WRONLY | libc::O_CLOEXEC);
        cvt(fd)?;
        let n = libc::write(fd, data.as_ptr().cast(), data.len());
        let err = io::Error::last_os_error();
        libc::close(fd);
        if n == data.len() as isize { Ok(()) } else { Err(err) }
    }
}
