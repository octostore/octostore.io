# OctoStore architecture

OctoStore is a single-node coordination plane for agent fleets and distributed workers. One Rust binary serves both the HTTP coordination API (`octostore` / `octostore serve`) and the agent-first coordination CLI (`election`, `lock`). Active leases live in memory and authority changes persist to SQLite in WAL mode before returning success.

The design optimizes for an operator who wants one binary and one database file, not a new consensus cluster.

## Product boundary

OctoStore owns coordination state:

- current task owner
- current fleet leader
- lease expiry, renewal, and durable lock-delay cooling windows
- monotonic fencing term
- agent sessions and ephemeral locks
- per-lock sticky ACLs
- operator metadata, bounded SSE watches, DNS-pinned webhooks, and metrics

It does not execute prompts, schedule DAGs, hold work queues, or make external side effects transactional. Agents keep their execution model. OctoStore decides who is currently authorized to act.

## Request and supervision flow

```text
Agent host (octostore-supervisor + octostore CLI)
    |
    +-- public election route --> capability-based lease + SSE watch
    |
    +-- lock/session route ----> bearer-token authentication + namespace/ACL checks
                                  |
                                  v
                         shared LockStore
                         DashMap + SQLite WAL
                                  |
                                  +--> response with lease + term (pseudonymized holder)
                                  +--> bounded capability-free SSE watch / signed webhook
```

Public elections and authenticated locks share the same `LockStore`. Election records live in a reserved `__election/` namespace that normal lock routes and ACL routes cannot read or mutate.

## Lease lifecycle

### Acquire

Contenders for a lock name serialize through `LockStore`, enforcing per-principal and public-election capacity budgets. A winner receives:

- a random lease ID
- a strictly increasing fencing term
- an expiry timestamp

Before the HTTP handler reports success, OctoStore persists the next fencing counter, the complete lease row, and any initial sticky ACL to SQLite. A database failure becomes a failed acquisition, never a successful response with memory-only authority.

### Renew

Renewal validates both the holder and lease ID. The new expiry is written to SQLite before the in-memory lease changes and before the response is returned.

### Release and cooling

Release validates the same holder and lease ID using generation-checked SQLite predicates. When `lock_delay_seconds > 0`, OctoStore persists a durable cooling tombstone row (`__octostore_cooling_v1:<delay>`, `holder_id = u128::MAX`) so lock-delay windows survive restarts and remain rollback-compatible with v0.13.2.

### Expire

A background task scans active leases every five seconds. Expired leases are removed and an expiration event is broadcast. The request path also treats an expired entry as available, so correctness does not depend on the cleanup interval.

## Fencing terms

TTL handles liveness. Fencing handles stale authority.

A worker can pause during a network partition, lose its lease, then wake up believing it is still leader. Every new acquisition receives a higher term. A downstream resource that remembers the highest accepted term can reject late work from an older leader.

The `fencing_counter` SQLite row stores the next term. Updates use `MAX(counter, new_value)` so slower concurrent writes cannot move it backward. Startup takes the maximum of:

- the persisted next term
- the configured initial value
- one more than every restored live lease

Terms therefore remain monotonic even when every lease was released before restart.

## Account-free elections

`POST /elections` generates a 192-bit URL-safe room ID without creating server-side state. The first campaign creates the lease.

A winning campaign generates two random UUIDs: an internal holder ID and lease ID. Their 32 bytes are encoded as an opaque 256-bit `leader_token`. Possession of that capability is required to renew or resign. Internal IDs and the token are never returned to followers, public status calls, or election watches.

Election properties:

- no account or API key
- public state and bounded SSE watches (`GET /elections/:id/watch`, global/per-client stream caps and max connection lifetime)
- leader-only mutation through an unguessable bearer capability
- 5 to 300 second TTL
- configurable active-room capacity (`MAX_PUBLIC_ELECTIONS`)
- configurable per-client admission rate for room creation and campaigns (`PUBLIC_ELECTION_REQUESTS_PER_MINUTE`)
- operator kill switch through `PUBLIC_ELECTIONS=false`

Room IDs reduce accidental discovery; they are not authentication. Deployments that require a private coordination namespace should self-host behind network policy.

## Authenticated coordination, ACLs, and watches

Private lock, session, and webhook routes use bearer tokens with explicit `identity_source` tracking (`static`, `oauth`, `local`, `legacy`). Static tokens are seeded at startup and cannot be rotated via API; local registration is disabled by default and restricted to loopback binds; GitHub OAuth uses `__Host-` state cookies and 60-second one-time handoff codes.

- **Namespaces and per-lock ACLs**: Scoped users are restricted to `<namespace>.*` on all lock and ACL routes. Locks can carry sticky `lock_acls` (`user:<name>` and `token:<secret>`, redacted in status responses).
- **Pseudonymized holders**: Public lock listings and `Held` responses expose a domain-separated SHA-256 `public_holder_id` rather than raw internal/session UUIDs.
- **Bounded watches**: `LockStore::watch_channels` enforces a hard cap (`16,384` channels), prunes idle channels, and emits capability-free `LockWatchEvent` payloads (omitting `lease_id`, `session_id`, `holder_id`, and `metadata`).
- **Webhooks**: Outbound deliveries are HTTPS-only, disable proxies and redirects, reject private/loopback/link-local ranges, and pin resolved DNS addresses per delivery.

## Agent-first CLI and supervision (`v0.14.x`)

The same binary ships `octostore election create|hold|status|watch` and `octostore lock hold|status|watch`, paired with the canonical `skills/octostore/SKILL.md` and `scripts/reference-supervisor.sh`:

- Emits `schema_version: 1` JSONL lifecycle events with monotonic and suspend-inclusive (`CLOCK_BOOTTIME` / `CLOCK_MONOTONIC_RAW`) safety budgets.
- Reads tokens via `O_NOFOLLOW | O_CLOEXEC` with owner and mode checks, fails closed on authority loss, and exits with deterministic codes (`0/11/20/64/70/130/143`).
- `scripts/reference-supervisor.sh` gates worker start on `leader`/`acquired` and contains cooperative process groups via a detached guardian. Replacing this shell supervisor with a native Rust `octostore run` subcommand is planned for `v0.15`.

## Persistence and concurrency model

SQLite runs in WAL mode through one process-local `DbConn` (`Arc<Mutex<Connection>>`) shared by `LockStore`, `AuthService`, `SessionStore`, and `WebhookStore`.

- Tokio handles asynchronous HTTP, timers, SSE, and webhooks.
- DashMap stores active leases in memory, while capacity-checked acquisitions currently serialize through `LockStore::admission_guard` and session-bound acquisitions through `SessionStore::lifecycle_guard`, with SQLite as the durable single-node writer boundary.
- Planned for `v0.15`: offloading SQLite writes off Tokio worker threads, collapsing per-acquire SQLite transactions, caching user/ACL metadata in memory, and replacing O(N) capacity scans with atomic counters.

The service is single-node by design. Running two OctoStore processes against separate SQLite files creates two authorities and is unsafe. High availability would require consensus or a shared serializable store and is outside the current contract.

## Failure behavior

| Failure | Result |
| --- | --- |
| Agent process crashes | Renewal stops; lease expires |
| Agent loses network | Lease expires unless connectivity returns before TTL |
| OctoStore restarts | Unexpired leases, cooling tombstones, ACLs, and next fencing term restore from SQLite |
| SQLite mutation fails | Authority-changing API call fails; `GET /health` returns 503 if `SELECT 1` fails |
| Webhook fails | Lease remains valid; delivery failure is logged |
| Leader token leaks | Holder can be renewed or resigned; rotate by resigning or waiting for expiry |

## Operational footprint

- one release binary (server + CLI)
- one SQLite database plus WAL files
- standard HTTP health (`SELECT 1`) and lightweight status endpoints
- JSON metrics and admin endpoints
- optional static token file
- reverse proxy for TLS and network policy

That is the whole operational thesis: shared authority without adopting another distributed system to run the distributed system.
