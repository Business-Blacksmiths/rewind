# PRD 1 — Rewind: a transactional shell runtime for agents

> **Status:** Draft v0.1 · **Date:** 2026-11-28 · **Type:** Commercial product (open-core)
> **Working name:** "Rewind" (placeholder; check trademarks before public use)
> **Companion docs:** `research/01-assumed-permanent-layers.md` (project research note)

---

## 1. Summary

Rewind runs ordinary POSIX shell commands and scripts — real `bash`, real binaries, on a real machine — as **transactions**. Every command runs in a copy-on-write layer over the working tree. It returns a **structured result** (exit status, output, files changed, network attempts, effects that can't be undone), and can then be **committed or rolled back**. A policy engine decides what is allowed, and an append-only log makes every session replayable.

The interface stays the same: anything that runs in bash runs in Rewind. What changes is what's underneath — isolation, transactions and observability.

## 2. Problem

- AI coding agents (Claude Code, Copilot agent mode, Codex, custom harnesses) now run many shell commands that no human has reviewed. The shell was designed in the 1970s for a human watching a terminal.
- Research on the shell names the core gaps: dynamic global state, and the difficulty of writing deterministic, idempotent or debuggable scripts (Greenberg, Kallas, Vasilakis, HotOS 2021).
- What agents need and today's shells don't provide:
  1. **Undo.** A bad `rm`, `sed -i` or migration can't be reversed.
  2. **Structured results.** Agents screen-scrape text and burn tokens parsing it.
  3. **Enforced policy.** Today's "allow lists" are prompts or wrappers inside the agent process — *policy-as-suggestion* rather than policy enforced by the OS.
  4. **An audit trail.** No reliable record of what ran, what it touched, and why.

## 3. Landscape and positioning

| Existing approach | Examples | Gap Rewind fills |
|---|---|---|
| Virtual / simulated shells | bashkit (Rust, virtual FS, no process spawning), ag-bash | Can't run real toolchains (compilers, package managers, docker CLI) |
| New shell languages | IronShell, Nushell | Not POSIX; agents and existing scripts speak bash |
| Container / microVM sandboxes | Docker, Firecracker, NVIDIA OpenShell, E2B-style cloud sandboxes | Heavy; isolation only, with no commit/rollback against the developer's real tree and no structured diff |
| Unprivileged confinement | Sandlock (ASPLOS 2026 Agentic OS workshop), bubblewrap, Landlock | Building blocks, not a product; no transactions or result model |
| Preview primitives | `try` (Brown/MIT, overlayfs-based) | Closest prior art for "run, inspect, commit". Single command, no policy engine, no agent API, no replay |

**Positioning:** *"`try` + policy + structured results + replay, packaged for agents."* Rewind runs real programs, with real performance, on the developer's real tree — transactionally.

## 4. Users and jobs to be done

| Persona | Job |
|---|---|
| **Agent harness developer** (primary) | "Give my agent a shell tool that can't wreck the machine, and returns results my model can reason about cheaply." |
| **Developer using an agent** | "Let the agent work unattended, then show me a reviewable diff of everything it did before anything lands." |
| **Platform / security team** | "Enforce org-wide rules (no network egress except package registries, no access to `~/.ssh`) and audit every agent action." |
| **CI / automation engineer** | "Run flaky or dangerous scripts with dry-run, rollback and a full record of what happened." |

## 5. Goals and non-goals

**Goals (v1)**
- G1. Run unmodified bash scripts and commands with ≥ 99% behavioral compatibility on a defined corpus.
- G2. Make filesystem side effects inside declared roots transactional: preview, commit, roll back.
- G3. Return a stable, typed JSON result for every command.
- G4. Enforce a declarative policy at the OS level (not in the agent process).
- G5. Record a replayable, append-only session log.
- G6. Integrate with agents via MCP and a CLI/JSON-RPC API in under 10 minutes.

**Non-goals (v1)**
- Reimplementing bash or inventing a new shell language.
- Rolling back effects outside the machine (remote APIs, databases, `git push`). These are *detected, classified and gated*, not undone.
- Windows support (WSL2 only).
- A GUI terminal emulator.

## 6. Core concepts

- **Session:** a long-lived context (cwd, env, policy, log) an agent works in.
- **Transaction:** one or more commands whose filesystem effects accumulate in an overlay until `commit` or `rollback`.
- **Effect:** an observed side effect — a file write/delete/chmod, a process spawn, a network connection, an env change. Each has a reversibility class: `reversible` (inside the overlay), `irreversible` (network writes, writes outside the roots, device access) or `blocked`.
- **Policy:** declarative rules over effects (allow / deny / ask), evaluated by the runtime.
- **Result:** the typed record returned for each command.

## 7. Functional requirements

### 7.1 Execution
- **R-EX-1** Run commands with the system's real `bash` (configurable: `sh`, `zsh`) inside the sandbox; never reimplement the language.
- **R-EX-2** Keep the session's shell state (cwd, exported env, shell functions and aliases if requested) across commands, as an interactive shell would.
- **R-EX-3** Support streaming output (for long builds) as well as one-shot results.
- **R-EX-4** Enforce per-command timeouts and CPU/memory limits (cgroups v2 on Linux).
- **R-EX-5** Support background jobs and long-lived processes (dev servers) with explicit handles.

### 7.2 Transactions
- **R-TX-1** Filesystem writes under declared *roots* (default: the project directory) go to a copy-on-write upper layer (overlayfs in a user namespace on Linux; APFS clones or a FUSE fallback on macOS).
- **R-TX-2** `rewind diff` lists created, modified and deleted files, mode changes and symlinks, with unified diffs for text files.
- **R-TX-3** `commit` applies the upper layer to the real tree atomically per file. It detects conflicts if the real tree changed underneath and reports them rather than overwriting.
- **R-TX-4** `rollback` discards the upper layer in O(1).
- **R-TX-5** Savepoints: nested checkpoints inside a transaction (`savepoint`, `rollback-to`).
- **R-TX-6** Auto-commit mode (each command commits on exit code 0) for low-risk policies.
- **R-TX-7** Writes outside the roots are denied by default. If policy allows them, they are flagged `irreversible`.

### 7.3 Structured results
- **R-RS-1** Every command returns a JSON result conforming to a versioned schema (`rewind.result/v1`):
  ```json
  {
    "id": "cmd_01J...",
    "command": "npm test",
    "exit_code": 1,
    "duration_ms": 8423,
    "stdout": {"text": "...", "truncated": true, "bytes": 182733, "ref": "blob_ab12"},
    "stderr": {"text": "...", "truncated": false, "bytes": 2048},
    "effects": {
      "files": [{"path": "coverage/lcov.info", "op": "create", "bytes": 9123}],
      "processes": [{"argv": ["node", "jest"], "exit_code": 1}],
      "network": [{"host": "registry.npmjs.org", "port": 443, "decision": "allow"}],
      "irreversible": []
    },
    "policy": {"decisions": [{"rule": "net.registry", "decision": "allow"}]},
    "summary": {"kind": "test_run", "passed": 41, "failed": 2, "failures": [{"name": "auth › rejects expired token", "file": "src/auth.test.ts", "line": 88}]}
  }
  ```
- **R-RS-2** Output is truncated by token budget (head and tail kept, middle elided, full text addressable by `ref`).
- **R-RS-3** Pluggable **summarizers** recognize common tools (test runners, compilers, linters, `git status`, package managers) and emit a typed `summary`. Ship v1 summarizers for: jest/vitest, pytest, go test, cargo test/build, tsc, eslint, git status/diff, npm/pnpm/pip install.
- **R-RS-4** Errors are machine-classifiable: `exit_nonzero`, `timeout`, `policy_denied`, `oom`, `signal`, `sandbox_error`.

### 7.4 Policy
- **R-PO-1** A policy file (`rewind.policy.toml`) per project, merged with user and org policies (org wins).
- **R-PO-2** Rule targets: filesystem paths (read/write/exec), network (host, port, protocol), process exec (binary path/name), environment variables (readable or redacted), device access.
- **R-PO-3** Decisions: `allow`, `deny`, `ask` (escalate to the human via the API, blocking or deferred).
- **R-PO-4** Enforcement happens in the runtime using kernel mechanisms (Landlock, seccomp-bpf, network namespaces with an egress proxy on Linux; Seatbelt profiles on macOS), never in the agent.
- **R-PO-5** Secrets hygiene: by default, deny reads of `~/.ssh`, `~/.aws`, `~/.config/gcloud`, browser profiles, `.env*` outside the roots; redact matching env vars in results.
- **R-PO-6** `rewind policy explain <command>` dry-runs the policy evaluation.
- **R-PO-7** Ship presets: `strict` (no network, project-only writes), `dev` (package registries + localhost), `ci`.

### 7.5 Audit and replay
- **R-AU-1** An append-only session log (JSONL plus a content-addressed blob store) records commands, results, policy decisions, commits and rollbacks.
- **R-AU-2** Logs are hash-chained for tamper evidence.
- **R-AU-3** `rewind replay <session>` re-executes a session against a clean checkout, and reports where the results diverge.
- **R-AU-4** Export to OpenTelemetry (spans per command) and plain JSON.

### 7.6 Integrations
- **R-IN-1** CLI: `rewind run -- <cmd>`, `rewind shell` (interactive), `rewind diff|commit|rollback|log|replay`.
- **R-IN-2** **MCP server** exposing tools: `run`, `diff`, `commit`, `rollback`, `savepoint`, `read_blob`, `policy_explain`.
- **R-IN-3** JSON-RPC over a Unix socket for harness SDKs. Thin client libraries for TypeScript and Python.
- **R-IN-4** Drop-in docs for using it as the shell tool in Claude Code and other agent harnesses (via MCP or a hook/wrapper).

## 8. Non-functional requirements

| Area | Requirement |
|---|---|
| Overhead | p50 added latency per command ≤ 15 ms on Linux; ≤ 40 ms on macOS |
| Build performance | Large builds (e.g. `cargo build` on a 100k-LoC repo) within 10% of native |
| Compatibility | ≥ 99% pass rate on a corpus of real scripts (PaSh benchmark scripts, popular repos' `scripts/`, Makefiles) compared with plain bash |
| Security | Sandbox escapes are P0. Third-party audit before 1.0. No root required |
| Platforms | Linux x86_64/arm64 (kernel ≥ 5.13 for Landlock) at v1; macOS 14+ at v1.1 |
| Reliability | A crash in the runtime must never partially apply a commit (journal, then apply) |

## 9. Architecture (proposed)

```
 Agent / Human
     │  MCP · JSON-RPC · CLI
 ┌───▼──────────────────────────────┐
 │ rewindd (session manager, Rust)  │
 │  ├─ Policy engine (TOML → IR)    │
 │  ├─ Transaction mgr (overlays)   │
 │  ├─ Result builder + summarizers │
 │  └─ Audit log (JSONL + CAS)      │
 └───┬──────────────────────────────┘
     │ spawns per session
 ┌───▼──────────────────────────────┐
 │ Sandbox                          │
 │  user+mount+net namespaces       │
 │  overlayfs (upper = txn layer)   │
 │  Landlock + seccomp-bpf          │
 │  egress proxy (policy-aware)     │
 │  real /bin/bash ↔ real binaries  │
 └──────────────────────────────────┘
```

- **Language:** Rust for the daemon and sandbox. TypeScript and Python client SDKs.
- **Effect capture:** fanotify / overlay upper-dir scan for files; seccomp user-notify or eBPF (optional, privileged mode) for exec and connect events; the egress proxy for network.
- **Storage:** sessions under `~/.rewind/sessions/<id>/` (upper dir, log, blobs).

## 10. Milestones

| Milestone | Scope | Exit criteria |
|---|---|---|
| **M0 — Spike (2 wks)** | Linux: run a command in user namespace + overlay; diff, commit, rollback | Demo: agent runs `rm -rf src && …`, rollback restores everything |
| **M1 — Alpha (6 wks)** | Sessions, result schema v1, 4 summarizers, `strict`/`dev` policies, MCP server, audit log | 3 design-partner harnesses integrated; ≥ 95% compatibility corpus |
| **M2 — Beta (8 wks)** | Savepoints, egress proxy, secrets hygiene, replay, all v1 summarizers, OTel export | ≥ 99% corpus; overhead targets met; external security review started |
| **M3 — 1.0** | macOS backend, org policy merge, docs, hardening | Security audit closed; public launch |

## 11. Success metrics

- **Activation:** time from install to first agent command under Rewind ≤ 10 minutes.
- **Safety:** destructive incidents recovered by rollback (self-reported or telemetry opt-in).
- **Efficiency:** ≥ 30% fewer tokens per agent task compared with raw shell output, on a benchmark task suite.
- **Adoption:** weekly active sessions; number of harnesses shipping Rewind as their default shell tool.

## 12. Business model (open-core)

- **Open source (Apache-2.0):** runtime, CLI, MCP server, summarizers, local policies.
- **Paid:** org policy management, centralized audit and search, SSO, team replay and review UI, managed remote runners.

## 13. Risks and mitigations

| Risk | Mitigation |
|---|---|
| Platform vendors build this into their agents | Be the neutral, harness-agnostic layer; win the policy and audit standard |
| macOS lacks overlayfs and namespaces | APFS clone + FUSE fallback; scope macOS as v1.1 |
| Effects outside the overlay (DBs, cloud APIs) undermine the "undo" promise | Be explicit: classify as `irreversible`, gate with `ask` by default; never overclaim |
| Compatibility edge cases (inotify, setuid, docker socket) | Compatibility corpus in CI; documented escape hatches per path |
| Sandbox escape | Defense in depth, fuzzing, bug bounty, external audit |

## 14. Open questions

1. Is the primary distribution channel MCP, or SDK embedding inside harnesses? (RED-205)
2. ~~Should commit be per file, or support hunk-level partial commits in v1?~~ **Decided:** per file for v1, as R-TX-3 and the M0 code already do (RED-206).
3. ~~How should Rewind handle `git` inside a transaction (commits in the overlay vs. the real repo)?~~ **Decided:** in the overlay. A `git commit` made inside a transaction stays in the overlay's `.git` until `rewind commit`, and `rewind rollback` undoes it, as the M0 code already does (RED-207).
4. ~~Remote-runner product: in scope for 1.0 or later?~~ **Decided:** out of scope for 1.0; it comes after 1.0 (RED-208).
5. ~~License: GPL-3.0 (the original `LICENSE` file) or Apache-2.0 (§12)?~~ **Decided:** Apache-2.0, as §12 says. `LICENSE` and `Cargo.toml` match (RED-249).

---

## Appendix A — Claude Code kickoff prompt

```
You are building "Rewind", described in PRD-1-rewind-transactional-agent-shell.md (read it fully first).
Scope this session to milestone M0 only (Linux):
1. Set up a Rust workspace: crates `rewind-core` (sandbox + txn), `rewind-cli`.
2. Implement `rewind run -- <cmd>` that executes via /bin/bash inside an unprivileged
   user+mount namespace with an overlayfs upper dir over the current directory.
3. Implement `rewind diff`, `rewind commit`, `rewind rollback` per R-TX-1..R-TX-4.
4. Emit the result JSON (R-RS-1) with exit_code, stdout/stderr, duration and file effects
   (network/process effects may be empty for M0).
5. Write integration tests: destructive command + rollback restores the tree byte-for-byte;
   commit applies creates/modifies/deletes; conflict detection when the real file changed.
Do not implement policy, MCP or macOS yet. Ask before adding dependencies beyond
nix/libc, serde, clap, tokio. Finish with a short README showing the demo.
```
