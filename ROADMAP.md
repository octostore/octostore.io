# OctoStore roadmap

OctoStore is the smallest useful coordination referee for distributed processes and agent fleets: account-free hosted leader elections when several processes need one coordinator, and an authenticated single-binary lease server when task ownership, sessions, ACLs, and private coordination matter.

## Shipped (through v0.15.0)

### Coordination core

- lock acquire, renew (with metadata updates), release, and status
- counting semaphores (`max_holders = 2..=1000`), atomic `POST /locks/claim-any`, and atomic lease `POST /locks/:name/handoff`
- TTL expiry and durable lock-delay cooling tombstones (rollback-compatible with v0.13.2)
- monotonic fencing terms surviving full lock release and restart
- SQLite WAL persistence (`synchronous=NORMAL`, single-transaction `BEGIN IMMEDIATE` acquire, `spawn_blocking` offloads, `acl_cache`/`user_cache`, O(1) atomic active-lock counters), startup recovery, online `octostore backup` (`VACUUM INTO`), and `SELECT 1` health probing
- hierarchical lock namespaces and per-lock metadata
- per-lock sticky ACLs (`user:<name>`, `token:<secret>` with status redaction)

### Agent-first CLI, native supervision, and MCP

- single-binary CLI: `octostore serve`, `election create|hold|status|watch`, `lock hold|status|watch|claim-any|handoff`, `run` (`supervise`), `mcp`, `auth init|status`, `backup`
- native Rust supervisor (`octostore run`) with `setsid` process groups, monotonic watchdog, and zero shell dependencies alongside the tested shell reference (`scripts/reference-supervisor.sh`)
- native stdio JSON-RPC 2.0 MCP server (`octostore mcp`) exposing 12 coordination tools
- versioned `schema_version: 1` JSONL lifecycle events with suspend-inclusive safety budgets and deterministic exit codes
- canonical installable agent skill (`skills/octostore/SKILL.md`), `/llms.txt`, and `/.well-known/agent-skills/index.json` discovery
- sessions, keepalive, and ephemeral locks tied to session liveness
- bounded, capability-free SSE lock watches and public election SSE watches (`GET /elections/:id/watch`) with graceful shutdown cancellation
- DNS-pinned, HTTPS-only signed webhooks with empty-store fast-path short-circuiting
- status, admin, metrics, and time-series endpoints

### Access and security

- autonomous Ed25519 keypair agent provisioning (`POST /auth/agent`) with private namespace (`agent-<fingerprint>`), 5-lock unclaimed cap, and 1-click human Claim UI (`https://octostore.io/claim.html`)
- SHA-256 hashed-at-rest bearer tokens for non-static identities and per-IP invalid-token rate limiting
- static token and descriptor-validated token-file authentication (`O_NOFOLLOW`, mode checks)
- hardened GitHub OAuth (`__Host-` state cookie, 60s one-time handoff exchange) and loopback-restricted optional local registration
- per-user namespace scopes and pseudonymized `public_holder_id`
- account-free, capability-based remote leader election with per-client admission limits and watch stream caps

## Next (v0.16)

- webhook retry backoff, dead-letter inspection, and shared HTTP client pooling
- encrypted-at-rest webhook signing secrets
- exportable OpenTelemetry traces
- Claude Code / Codex plugin marketplace packaging

## Non-goals

- executing prompts or tools
- owning a work queue or DAG language
- mandatory language-specific SDKs
- pretending independent SQLite replicas form a cluster
- large value storage
- mandatory locking of external resources

High availability requires a real consensus or serializable storage boundary. Until OctoStore implements one, the safe topology is one authority per namespace.
