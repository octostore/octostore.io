# OctoStore roadmap

OctoStore is the smallest useful coordination referee for distributed processes and agent fleets: account-free hosted leader elections when several processes need one coordinator, and an authenticated single-binary lease server when task ownership, sessions, ACLs, and private coordination matter.

## Shipped (through v0.14.5)

### Coordination core

- lock acquire, renew, release, and status
- TTL expiry and durable lock-delay cooling tombstones (rollback-compatible with v0.13.2)
- monotonic fencing terms surviving full lock release and restart
- SQLite WAL persistence, startup recovery, and `SELECT 1` health probing
- hierarchical lock namespaces and per-lock metadata
- per-lock sticky ACLs (`user:<name>`, `token:<secret>` with status redaction)

### Agent-first CLI, skill, and supervision

- single-binary CLI: `octostore serve`, `election create|hold|status|watch`, `lock hold|status|watch`
- versioned `schema_version: 1` JSONL lifecycle events with suspend-inclusive safety budgets and deterministic exit codes
- canonical installable agent skill (`skills/octostore/SKILL.md`) and tested reference supervisor (`scripts/reference-supervisor.sh`)
- sessions, keepalive, and ephemeral locks tied to session liveness
- bounded, capability-free SSE lock watches and public election SSE watches (`GET /elections/:id/watch`)
- DNS-pinned, HTTPS-only signed webhooks
- status, admin, metrics, and time-series endpoints

### Access and security

- static token and descriptor-validated token-file authentication (`O_NOFOLLOW`, mode checks)
- hardened GitHub OAuth (`__Host-` state cookie, 60s one-time handoff exchange) and loopback-restricted optional local registration
- per-user namespace scopes and pseudonymized `public_holder_id`
- account-free, capability-based remote leader election with per-client admission limits and watch stream caps

## Next (v0.15)

### Agent-era runtime and ergonomics

- native Rust `octostore run` / `octostore supervise` replacing `scripts/reference-supervisor.sh` (eliminating `jq`/`perl`/`seq` dependencies and 50 Hz fork overhead)
- thin `octostore mcp` stdio server and Claude Code / Codex plugin + `llms.txt` discovery packaging
- anonymous Ed25519 keypair namespace provisioning with 1-click human Claim URL
- counting semaphores (`max_holders = K`), metadata updates on renew, atomic lease handoff, and claim-any-one batch acquire

### Single-node performance and hardening

- dedicated SQLite writer / `spawn_blocking` off Tokio workers, single-transaction acquire, and in-memory user/ACL caching with atomic active-lock counters
- hashed-at-rest bearer tokens and webhook secrets
- configurable trusted proxy headers, invalid-token rate limiting, and shutdown cancellation for `/locks/:name/watch`

### Durability and operations

- online SQLite backup command (`octostore backup`)
- webhook retry backoff, dead-letter inspection, and shared HTTP client pooling
- exportable OpenTelemetry traces

## Non-goals

- executing prompts or tools
- owning a work queue or DAG language
- mandatory language-specific SDKs
- pretending independent SQLite replicas form a cluster
- large value storage
- mandatory locking of external resources

High availability requires a real consensus or serializable storage boundary. Until OctoStore implements one, the safe topology is one authority per namespace.
