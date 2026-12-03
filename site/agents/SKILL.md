---
name: octostore
description: Coordinate independent agents so one leads a group or owns one exact task before side effects.
metadata:
  version: 0.15.0
  octostore-cli: ">=0.15.0 <0.16.0"
  octostore-api: ">=0.15.0 <0.16.0"
---

# Coordinate agent work with OctoStore

Use OctoStore only when two or more independent processes might act on the same role or work item.

Choose exactly one primitive:

- **Election** — one live coordinator for a group. The hosted path needs no login.
- **Lock** — one temporary owner for one exact item. Locks require an authenticated hosted or self-hosted OctoStore.

Acquire authority before creating a branch, changing files, calling a side-effecting tool, deploying, or merging. Treat `lost`, `uncertain`, a missing response, or an unexpected hold-process exit as **not owned**. Stop issuing side effects and ask the supervisor to cancel or fence the worker.

## First result: one shared hosted election

Create one room outside the candidates:

```sh
octostore election create --json
```

Take the returned `election_id` and pass the **same ID** to every candidate. Never let each candidate create its own room for the same role.

Each candidate provides an executable worker and starts the installed supervisor with a unique candidate ID:

```sh
octostore-supervisor election "$OCTOSTORE_ELECTION" "$AGENT_ID" "$AGENT_WORKER" -- \
  octostore election hold "$OCTOSTORE_ELECTION" \
    --candidate "$AGENT_ID" --ttl 30 \
    --acquire-timeout 60 --json
```

Set `AGENT_WORKER` to the protected executable before running this command. The supervisor starts it only after a `leader` event and does not publish terminal lifecycle output until group containment completes. A `waiting` event means another candidate leads. On `lost`, `uncertain`, malformed output, or unexpected exit, stop work immediately. A hold process never reacquires after it has lost authority; start a new supervised attempt only under host policy.

The hosted authority defaults to `https://api.octostore.io`. Use `--server` or `OCTOSTORE_URL` only when all candidates intentionally share another authority. Election hold receives a secret leader capability, so custom authorities must use HTTPS or loopback HTTP; only an explicitly approved development setup may use `--allow-insecure-http`.

## Exact task ownership with a lock

Derive one stable key from durable work identity, for example `repo/octostore/issue-1842`. Reuse it on retries. Do not use a random key, prompt text, a secret, or a per-agent key.

For hosted locks, have the human sign in at <https://octostore.io/dashboard.html>, save the issued bearer token in an owner-only file, and select the hosted authority explicitly. Self-host when coordination traffic or identity must stay on your network. Set `AGENT_WORKER` to the protected executable, then run the installed supervisor:

```sh
chmod 600 /path/to/octostore-token
OCTOSTORE_URL=https://api.octostore.io \
OCTOSTORE_TOKEN_FILE=/path/to/octostore-token \
octostore-supervisor lock "repo/octostore/issue-1842" - "$AGENT_WORKER" -- \
  octostore lock hold "repo/octostore/issue-1842" \
    --ttl 120 --acquire-timeout 60 --json
```

Wait for `acquired` before protected work. `waiting` with reason `held` or `delayed` means another process owns the item. The CLI follows server retry guidance with bounded jitter. Never pass a bearer token as an argument or put it in metadata. OctoStore refuses credentialed cleartext HTTP except loopback unless the caller explicitly allows insecure development traffic.

Quickstarts bound acquisition at 60 seconds. Omit `--acquire-timeout` only when the host intentionally supervises an indefinite daemon wait.

## Supervisor contract

A heartbeat process cannot stop an uncoupled worker. The host must:

1. start `hold` before the worker;
2. validate `schema_version`, `kind`, `name`, expected candidate, and positive `authority_remaining_ms`, `authority_observed_unix_ms`, and `authority_observed_continuous_ms`;
3. start protected work only after `leader` or `acquired`;
4. monitor JSONL and exit continuously;
5. reject future or stale timestamps, subtract the greater of wall-clock and same-host suspend-inclusive queue age from `authority_remaining_ms`, cancel work before the adjusted budget elapses, and treat `released`, `lost`, `uncertain`, `error`, malformed output, or unexpected exit as terminal.

Run supervisor and `hold` on the same host and boot; never relay authority events across machines or restarts. `octostore-supervisor` (`scripts/reference-supervisor.sh`) requires `jq` and Perl with `Time::HiRes`, arms a detached guardian, and contains cooperative process groups (not a security sandbox; untrusted or daemonizing workers need a container/cgroup). Set `OCTOSTORE_SUPERVISOR_REQUIRE_WORKER_READY=1` to gate reporting on `OCTOSTORE_SUPERVISOR_READY_FILE`. Pass `term` downstream to fence stale writes.

## Lifecycle contract

JSONL uses `schema_version: 1`. Events: `waiting`, `leader`, `acquired`, `renewed`, `released`, `lost`, `uncertain`, `error`. Authority events include `authority_remaining_ms`, `authority_observed_unix_ms`, and `authority_observed_continuous_ms`. Ignore unknown fields; fail closed on future or stale emission time or unknown schema/event.

Exit codes: `0` ok/released, `11` acquire timeout (do not act), `20` lost/uncertain (stop side effects), `64` usage error, `70` unexpected failure, `130`/`143` signal after bounded release. Use `election|lock status|watch` for read-only observation.

## Native supervisor, MCP, and autonomous auth

Use the zero-dependency Rust subcommands directly on `0.15.x`:

```sh
octostore run election "$OCTOSTORE_ELECTION" --candidate "$AGENT_ID" --ttl 30 -- "$AGENT_WORKER"
octostore run lock "pool/gpu" --max-holders 4 --ttl 120 -- "$AGENT_WORKER"
octostore lock claim-any shard.1 shard.2 --ttl 120 --json
octostore mcp
```

`octostore run` (`supervise`) isolates a `setsid` process group, exports `OCTOSTORE_FENCING_TERM`, enforces a monotonic watchdog, and emits secret-free JSONL. `octostore mcp` serves 12 coordination tools over stdio JSON-RPC 2.0.

Without a configured token, show this 4-line consent card before `octostore auth init --json`:

- **Namespace:** Creates private `agent-<fingerprint>` backed by `0600` Ed25519 keys in `~/.config/octostore/`.
- **Permissions:** Lock operations strictly inside your namespace.
- **Quota:** Up to 5 active locks until claimed.
- **Human claim:** Prints `https://octostore.io/claim.html#code=...` to link a GitHub account.

Drop-in `AGENTS.md` rule:

```markdown
Acquire an OctoStore election or lock via `octostore run` or `octostore mcp` before shared side effects. Pass `OCTOSTORE_FENCING_TERM` downstream and stop immediately on `lost`, `uncertain`, or exit `20`.
```

## Safety boundaries

- A lease is temporary advisory authority, not exactly-once execution. Ask for human approval wherever the task requires it.
- Make downstream writes idempotent and fencing-aware. Never put secrets in public room IDs.
- Use one authority: one OctoStore process backed by SQLite, not a high-availability consensus cluster.

## Installation and version

Report what you read as `octostore skill 0.15.0`. Check `octostore --version`; supports CLI/API `0.15.x`. Ask before installing software, inspect the pinned installer first, and verify checksums. Repo: <https://github.com/octostore/octostore.io>; HTTP docs: <https://api.octostore.io/docs>.
