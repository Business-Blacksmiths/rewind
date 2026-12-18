# Rewind

Run real `bash` commands as **transactions**: every write under the project directory lands in a
copy-on-write overlay that you can inspect, **commit** or **roll back**. Each command returns a
structured JSON result. See [the PRD](docs/PRD-1-rewind-transactional-agent-shell.md).

**Status: M0 spike (Linux only).** The spike includes `run`, `diff`, `commit` and `rollback`. Policy, network
isolation, MCP and macOS are not implemented yet.

## How it works

`rewind run -- <cmd>` forks `/bin/bash -c <cmd>` into a new unprivileged **user + mount namespace**
and mounts **overlayfs** over the current directory (lower = your real tree, upper =
`~/.rewind/txn/<dir>/upper`). The real tree is untouched until `rewind commit`.
Git commits made inside a transaction stay in it until `rewind commit`, and `rewind rollback` undoes them.

[Landlock](https://docs.kernel.org/userspace-api/landlock.html) stops the command writing anywhere
else (R-TX-7), including `~` and `/tmp`; `/dev/null` stays writable. The command also runs in a
session of its own with no terminal, gets no file descriptors from its caller beyond stdin, stdout
and stderr, and from Linux 6.12 can't signal processes outside or reach them through abstract Unix
sockets. Ctrl-C, SIGTERM or SIGHUP to rewind kills the command's whole process group. Some writes
outside the project still get through: see [M0 limitations](#m0-limitations).

`--allow-write <path>` (repeatable) lets the command write beneath `path`. Outside the project, those
writes go straight to the real filesystem, so they can't be rolled back, and the result lists them in
`effects.irreversible`. Inside the project they stay in the overlay like any other write. Paths that
hold rewind's state (`$REWIND_HOME`, default `~/.rewind`), or lie inside it, are refused, so `--allow-write ~` only
works with `REWIND_HOME` somewhere else.

| Command | Does |
|---|---|
| `rewind run [--allow-write <path>]… -- <cmd…>` | Runs inside the transaction and prints a `rewind.result/v1` JSON result. Exits with the command's exit code |
| `rewind diff` | Lists `A`/`M`/`D` changes, mode changes and symlinks, with unified diffs for text files |
| `rewind commit` | Applies the changes, writing each file to a temp file and renaming it into place. If the real tree changed under a touched path, it reports conflicts and applies nothing (exit 1) |
| `rewind rollback` | Discards the transaction |

## Demo

```console
$ rewind run -- 'rm -rf src && echo oops > README.md'
{"command":"rm -rf src && echo oops > README.md","duration_ms":1,"exit_code":0,
 "effects":{"files":[{"bytes":5,"op":"modify","path":"README.md"},
                     {"op":"delete","path":"src/main.rs"},{"op":"delete","path":"src"}],
            "irreversible":[],"network":[],"processes":[]},
 "id":"cmd_18ec2dee30b86dd9","landlock":true,"stdout":{"bytes":0,"text":"","truncated":false}, …}
$ ls src                      # real tree untouched
main.rs
$ rewind diff
M README.md
--- a/README.md
+++ b/README.md
@@ -1 +1 @@
-# demo
+oops
D src/main.rs
--- a/src/main.rs
+++ /dev/null
@@ -1 +0,0 @@
-fn main() {}
D src/
$ rewind rollback             # everything is back
$ rewind run -- 'echo v2 > README.md' && rewind commit
{"committed":true,"conflicts":[]}
```

## Local development

You need [`just`](https://github.com/casey/just) and Docker. On macOS everything runs in a Linux container as your own uid.

```sh
just test   # integration tests (rollback restores byte-for-byte, commit, conflict detection)
just dev    # Linux shell with `rewind` on PATH; try the demo in /tmp
```

On a Linux host you can also run `cargo test` directly. This needs unprivileged user namespaces and kernel ≥ 6.2 with Landlock enabled (`cat /sys/kernel/security/lsm` lists `landlock`). On Ubuntu 23.10+, AppArmor blocks unprivileged user namespaces unless you set `kernel.apparmor_restrict_unprivileged_userns=0`.

If the kernel has no Landlock, or is older than 6.2 (its Landlock can't deny `truncate(2)`), `rewind run` refuses to start. `rewind run --no-landlock` runs anyway, prints a warning, and the result says `"landlock": false`: nothing then stops writes outside the project, and they can't be rolled back.

## M0 limitations

- There's no policy file yet (RED-72, RED-194), so allow rules are `--allow-write` flags, and reads and exec aren't restricted.
- `effects.irreversible` comes from walking each `--allow-write` tree before and after the command, which is slow for big trees, and it blames the command for anything else that writes there meanwhile.
- Landlock only stops the command's own writes. The command can still get a process outside the sandbox to write for it through a pathname Unix socket, such as `systemd-run --user` over D-Bus, `docker.sock`, or a tmux or screen server. Before Linux 6.12 it can also do that through abstract Unix sockets. There's no network isolation yet either (RED-92).
- Landlock has no rights for chmod, chown, utime or xattr changes, so the command can still make them outside the project, and they aren't reported. seccomp could close this later.
- `--allow-write` on a single file doesn't allow replacing it atomically (writing a temp file and renaming it over the original), which needs the directory. So `git config --global` and most editors still fail with only `~/.gitconfig` allowed.
- Commit is atomic per file, not per transaction. A crash part-way through leaves a partial apply, because there's no journal yet.
- Conflict detection fingerprints a path after the first command that touches it, so an external edit made *during* that command can be missed.
- Output isn't truncated yet (R-RS-2), and `processes` and `network` effects are always empty.
- FIFOs, sockets and device files created inside a transaction are ignored. Hard links aren't preserved.
- `rewind run` refuses project paths containing `,` `:` or `\`, because they can't be passed safely in overlayfs mount options (RED-148).
- Nothing locks a transaction: concurrent `rewind run`s, or background processes a command leaves running, can write to the same overlay while you `diff` or `commit` (RED-240).
- Interrupting rewind kills the command's process group, but a descendant that starts its own group or session (`setsid`, a daemon) keeps running, and its writes aren't reported (RED-240).
