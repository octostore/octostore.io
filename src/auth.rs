use crate::{
    config::{parse_static_token_list, Config},
    error::{AppError, Result},
    models::{
        AgentClaimRequest, AgentClaimResponse, AgentClaimStatusResponse, AgentProvisionRequest,
        AgentProvisionResponse, AuthTokenResponse, GitHubTokenResponse, GitHubUser, User,
    },
};
use axum::{
    extract::{ConnectInfo, Path, Query, State},
    http::{header, HeaderMap, HeaderValue, StatusCode},
    response::{IntoResponse, Redirect, Response},
    Json,
};
use base64::Engine;
use chrono::{DateTime, Utc};
use dashmap::DashMap;
use rand::{rngs::OsRng, Rng, RngCore};
use reqwest::Client;
use ring::signature::{UnparsedPublicKey, ED25519};
use rusqlite::{params, OptionalExtension, TransactionBehavior};
use serde::{Deserialize, Serialize};
use sha2::{Digest, Sha256};
use std::{
    collections::{HashMap, HashSet},
    net::SocketAddr,
    sync::{Arc, Mutex},
    time::{Duration, Instant},
};
use tracing::{debug, info};
use uuid::Uuid;

const OAUTH_STATE_COOKIE: &str = "__Host-octostore-oauth-state";
const OAUTH_STATE_TTL: Duration = Duration::from_secs(5 * 60);
const OAUTH_HANDOFF_TTL: Duration = Duration::from_secs(60);
const MAX_PENDING_OAUTH_FLOWS: usize = 10_000;
const IDENTITY_SOURCE_LEGACY: &str = "legacy";
const IDENTITY_SOURCE_LOCAL: &str = "local";
const IDENTITY_SOURCE_OAUTH: &str = "oauth";
const IDENTITY_SOURCE_STATIC: &str = "static";
const IDENTITY_SOURCE_AGENT: &str = "agent";
const TOKEN_HASH_PREFIX: &str = "sha256:";
const UNCLAIMED_AGENT_MAX_LOCKS: usize = 32;
const AGENT_CLAIM_TTL_HOURS: i64 = 24;
const AGENT_SIGNATURE_MAX_SKEW_SECS: i64 = 300;
const INVALID_AUTH_WINDOW: Duration = Duration::from_secs(60);
const INVALID_AUTH_MAX_ATTEMPTS: usize = 30;
const INVALID_AUTH_MAX_CLIENTS: usize = 10_000;

/// Computes the deterministic at-rest hash for a bearer token or claim code.
pub fn hash_bearer_token(raw: &str) -> String {
    let digest = Sha256::digest(raw.as_bytes());
    format!("{TOKEN_HASH_PREFIX}{}", hex::encode(digest))
}

#[derive(Clone, Debug)]
pub struct CachedUser {
    pub username: String,
    pub namespace: Option<String>,
    pub identity_source: String,
    pub max_active_locks: Option<usize>,
}

struct OAuthHandoff {
    response: AuthTokenResponse,
    expires_at: Instant,
}

struct StoredIdentity {
    id: String,
    github_id: i64,
    username: String,
    token: String,
    namespace: Option<String>,
    created_at: String,
    identity_source: String,
}

/// Constant-time byte slice comparison to avoid timing leaks on secret checks.
pub(crate) fn constant_time_eq(a: &[u8], b: &[u8]) -> bool {
    let len_diff = a.len() ^ b.len();
    let mut diff = len_diff;
    let max_len = a.len().max(b.len());
    for i in 0..max_len {
        let ab = if i < a.len() { a[i] } else { 0 };
        let bb = if i < b.len() { b[i] } else { 0 };
        diff |= usize::from(ab ^ bb);
    }
    diff == 0
}

// ---------------------------------------------------------------------------
// Local-auth helpers
// ---------------------------------------------------------------------------

/// Derive a stable numeric ID from a username so local users fit the existing
/// `github_id INTEGER UNIQUE` schema.  FNV-1a is deterministic and needs no
/// extra crate.  The high bit is set to keep these well above real GitHub IDs.
fn username_to_local_id(username: &str) -> u64 {
    const FNV_OFFSET: u64 = 14_695_981_039_346_656_037;
    const FNV_PRIME: u64 = 1_099_511_628_211;
    let mut hash = FNV_OFFSET;
    for byte in username.bytes() {
        hash ^= byte as u64;
        hash = hash.wrapping_mul(FNV_PRIME);
    }
    hash | (1u64 << 63) // separate namespace from real GitHub IDs
}

// ---------------------------------------------------------------------------
// AuthService
// ---------------------------------------------------------------------------

#[derive(Clone)]
pub struct AuthService {
    pub db: crate::store::DbConn,
    http_client: Client,
    config: Config,
    /// Cache: sha256(token) → user_id (avoids SQLite mutex and plaintext tokens in RAM)
    token_hash_cache: Arc<DashMap<String, Uuid>>,
    /// Cache: user_id → CachedUser (avoids per-request SQLite namespace/username hits)
    user_cache: Arc<DashMap<Uuid, CachedUser>>,
    /// Bounded per-client-IP invalid bearer attempt tracker (brute-force throttle).
    failed_auth_attempts: Arc<Mutex<HashMap<String, Vec<Instant>>>>,
    /// Browser-bound, one-time OAuth state values.
    oauth_states: Arc<Mutex<HashMap<String, Instant>>>,
    /// Short-lived one-time codes used to hand API credentials to the dashboard.
    oauth_handoffs: Arc<Mutex<HashMap<String, OAuthHandoff>>>,
    #[cfg(test)]
    github_token_endpoint: String,
    #[cfg(test)]
    github_user_endpoint: String,
}

#[derive(Deserialize)]
pub struct GitHubCallbackQuery {
    code: String,
    state: String,
}

#[derive(Deserialize)]
#[serde(deny_unknown_fields)]
pub struct OAuthExchangeRequest {
    pub exchange_code: String,
}

#[derive(Deserialize)]
pub struct RegisterRequest {
    pub username: String,
    pub namespace: Option<String>,
}

#[derive(Serialize)]
pub struct RegisterResponse {
    pub token: String,
    pub user_id: Uuid,
    pub username: String,
    pub namespace: Option<String>,
}

impl AuthService {
    pub fn new(config: Config, db: crate::store::DbConn) -> Result<Self> {
        {
            let conn = db.lock().unwrap();

            conn.execute(
                r#"
            CREATE TABLE IF NOT EXISTS users (
                id TEXT PRIMARY KEY,
                github_id INTEGER NOT NULL UNIQUE,
                github_username TEXT NOT NULL,
                token TEXT NOT NULL UNIQUE,
                namespace TEXT,
                identity_source TEXT NOT NULL DEFAULT 'legacy'
                    CHECK (identity_source IN ('legacy', 'local', 'oauth', 'static')),
                created_at TEXT NOT NULL
            )
            "#,
                [],
            )?;

            let _ = conn.execute("ALTER TABLE users ADD COLUMN namespace TEXT", []);
            if conn
                .prepare("SELECT identity_source FROM users LIMIT 0")
                .is_err()
            {
                conn.execute(
                    "ALTER TABLE users ADD COLUMN identity_source TEXT NOT NULL DEFAULT 'legacy' \
                     CHECK (identity_source IN ('legacy', 'local', 'oauth', 'static'))",
                    [],
                )?;
            }

            // Existing builds used the high bit to separate local/static IDs
            // from real GitHub IDs. Preserve established OAuth sessions while
            // leaving ambiguous negative-ID rows inactive in OAuth mode until
            // their source is proven by configuration or a fresh OAuth login.
            conn.execute(
                "UPDATE users SET identity_source = 'oauth' \
                 WHERE identity_source = 'legacy' AND github_id >= 0",
                [],
            )?;

            // ACL user principals are case-insensitive, so authentication must
            // never materialize two case variants as distinct bearer users.
            // Creating the invariant at startup also fails closed on unsafe
            // legacy databases instead of loading ambiguous identities.
            conn.execute(
                "CREATE UNIQUE INDEX IF NOT EXISTS users_username_nocase_unique \
                 ON users(github_username COLLATE NOCASE)",
                [],
            )?;

            conn.execute(
                r#"
            CREATE TABLE IF NOT EXISTS fencing_counter (
                id INTEGER PRIMARY KEY CHECK (id = 1),
                counter INTEGER NOT NULL DEFAULT 0
            )
            "#,
                [],
            )?;

            conn.execute(
                "INSERT OR IGNORE INTO fencing_counter (id, counter) VALUES (1, 0)",
                [],
            )?;

            // Older builds materialized the synthetic admin principal as a
            // normal user with a fixed bearer token. The nil UUID is an
            // in-process authorization sentinel only: it must never be a
            // durable user or enter the ordinary bearer-token path.
            conn.execute(
                "DELETE FROM users WHERE id = ?",
                params![Uuid::nil().to_string()],
            )?;

            conn.execute(
                r#"
            CREATE TABLE IF NOT EXISTS agent_identities (
                id TEXT PRIMARY KEY,
                public_key_b64 TEXT NOT NULL UNIQUE,
                fingerprint TEXT NOT NULL UNIQUE,
                namespace TEXT NOT NULL UNIQUE,
                token_hash TEXT NOT NULL UNIQUE,
                client_name TEXT NOT NULL,
                claimed_by_user_id TEXT,
                claimed_at TEXT,
                created_at TEXT NOT NULL
            )
            "#,
                [],
            )?;

            conn.execute(
                r#"
            CREATE TABLE IF NOT EXISTS agent_claim_codes (
                code_hash TEXT PRIMARY KEY,
                agent_id TEXT NOT NULL,
                expires_at TEXT NOT NULL,
                claimed_at TEXT,
                created_at TEXT NOT NULL
            )
            "#,
                [],
            )?;

            info!("Database initialized at: {}", config.database_url);
        }

        // Pre-load existing tokens and users into memory caches, migrating legacy
        // plaintext non-static user tokens to sha256 hashes at rest.
        let token_hash_cache = DashMap::new();
        let user_cache = DashMap::new();
        {
            let mut conn = db.lock().unwrap();
            let mut to_migrate: Vec<(String, String)> = Vec::new();
            {
                let mut stmt = conn.prepare(
                    "SELECT token, id, github_username, namespace, identity_source FROM users WHERE id <> ?",
                )?;
                let rows = stmt.query_map(params![Uuid::nil().to_string()], |row| {
                    Ok((
                        row.get::<_, String>(0)?,
                        row.get::<_, String>(1)?,
                        row.get::<_, String>(2)?,
                        row.get::<_, Option<String>>(3)?,
                        row.get::<_, String>(4)?,
                    ))
                })?;
                for (stored_token, id, username, namespace, identity_source) in rows.flatten() {
                    let Ok(uuid) = Uuid::parse_str(&id) else {
                        continue;
                    };
                    if uuid.is_nil() {
                        continue;
                    }
                    let token_hash = if identity_source == IDENTITY_SOURCE_STATIC {
                        if stored_token.starts_with(TOKEN_HASH_PREFIX) {
                            stored_token.clone()
                        } else {
                            hash_bearer_token(&stored_token)
                        }
                    } else if stored_token.starts_with(TOKEN_HASH_PREFIX) {
                        stored_token.clone()
                    } else {
                        let hashed = hash_bearer_token(&stored_token);
                        to_migrate.push((id.clone(), hashed.clone()));
                        hashed
                    };

                    user_cache.insert(
                        uuid,
                        CachedUser {
                            username,
                            namespace,
                            identity_source: identity_source.clone(),
                            max_active_locks: None,
                        },
                    );
                    if Self::identity_source_is_active(&config, &identity_source) {
                        token_hash_cache.insert(token_hash, uuid);
                    }
                }
            }

            if !to_migrate.is_empty() {
                let tx = conn.transaction_with_behavior(TransactionBehavior::Immediate)?;
                for (id, hashed) in &to_migrate {
                    tx.execute(
                        "UPDATE users SET token = ? WHERE id = ?",
                        params![hashed, id],
                    )?;
                }
                tx.commit()?;
                info!(
                    "Migrated {} user tokens to hashed storage at rest",
                    to_migrate.len()
                );
            }

            // Preload anonymous / claimed Ed25519 agent identities.
            {
                let mut stmt = conn.prepare(
                    "SELECT id, fingerprint, namespace, token_hash, claimed_by_user_id FROM agent_identities",
                )?;
                let rows = stmt.query_map([], |row| {
                    Ok((
                        row.get::<_, String>(0)?,
                        row.get::<_, String>(1)?,
                        row.get::<_, String>(2)?,
                        row.get::<_, String>(3)?,
                        row.get::<_, Option<String>>(4)?,
                    ))
                })?;
                for (id, fingerprint, namespace, token_hash, claimed_by) in rows.flatten() {
                    if let Ok(uuid) = Uuid::parse_str(&id) {
                        if !uuid.is_nil() {
                            token_hash_cache.insert(token_hash, uuid);
                            user_cache.insert(
                                uuid,
                                CachedUser {
                                    username: format!("agent-{fingerprint}"),
                                    namespace: Some(namespace),
                                    identity_source: IDENTITY_SOURCE_AGENT.to_string(),
                                    max_active_locks: if claimed_by.is_some() {
                                        None
                                    } else {
                                        Some(UNCLAIMED_AGENT_MAX_LOCKS)
                                    },
                                },
                            );
                        }
                    }
                }
            }

            info!("Loaded {} tokens into auth cache", token_hash_cache.len());
        }

        let http_client = Client::builder()
            .timeout(Duration::from_secs(10))
            .build()
            .unwrap_or_else(|_| Client::new());

        Ok(Self {
            db,
            http_client,
            config,
            token_hash_cache: Arc::new(token_hash_cache),
            user_cache: Arc::new(user_cache),
            failed_auth_attempts: Arc::new(Mutex::new(HashMap::new())),
            oauth_states: Arc::new(Mutex::new(HashMap::new())),
            oauth_handoffs: Arc::new(Mutex::new(HashMap::new())),
            #[cfg(test)]
            github_token_endpoint: "https://github.com/login/oauth/access_token".to_string(),
            #[cfg(test)]
            github_user_endpoint: "https://api.github.com/user".to_string(),
        })
    }

    fn identity_source_is_active(config: &Config, identity_source: &str) -> bool {
        if config.is_github_enabled() {
            identity_source == IDENTITY_SOURCE_OAUTH
        } else {
            matches!(
                identity_source,
                IDENTITY_SOURCE_LEGACY | IDENTITY_SOURCE_LOCAL | IDENTITY_SOURCE_STATIC
            )
        }
    }

    #[cfg(test)]
    #[allow(dead_code)] // Used by the binary's full HTTP-flow tests, not the library test target.
    pub(crate) fn with_github_endpoints(
        mut self,
        token_endpoint: String,
        user_endpoint: String,
    ) -> Self {
        self.github_token_endpoint = token_endpoint;
        self.github_user_endpoint = user_endpoint;
        self
    }

    // -----------------------------------------------------------------------
    // Local-auth: static token seeding (fully synchronous)
    // -----------------------------------------------------------------------

    /// Seed tokens from configured sources. Any read, parse, or persistence
    /// failure is returned so startup cannot silently use a different auth set.
    pub fn seed_static_tokens(&self) -> Result<()> {
        let mut pairs: Vec<(String, String)> = Vec::new();

        if let Some(raw) = &self.config.static_tokens {
            pairs
                .extend(parse_static_token_list(raw, "STATIC_TOKENS").map_err(AppError::Internal)?);
        }

        if let Some(path) = &self.config.static_tokens_file {
            let contents = std::fs::read_to_string(path).map_err(|error| {
                AppError::Internal(anyhow::anyhow!(
                    "failed to read configured STATIC_TOKENS_FILE {path}: {error}"
                ))
            })?;
            pairs.extend(
                parse_static_token_list(&contents, "STATIC_TOKENS_FILE")
                    .map_err(AppError::Internal)?,
            );
        }

        let mut configured_usernames = HashSet::new();
        let mut configured_ids = HashSet::new();
        let mut configured_tokens = HashSet::new();
        for (username, token) in &pairs {
            let normalized_username = username.to_ascii_lowercase();
            let local_id = username_to_local_id(username) as i64;
            if !configured_usernames.insert(normalized_username)
                || !configured_ids.insert(local_id)
                || !configured_tokens.insert(token.clone())
            {
                return Err(AppError::Conflict(
                    "configured static identities are ambiguous or duplicated".to_string(),
                ));
            }
        }

        enum SeedAction {
            Existing {
                user_id: Uuid,
                username: String,
                namespace: Option<String>,
                token: String,
            },
            Insert {
                user_id: Uuid,
                local_id: i64,
                username: String,
                token: String,
                created_at: String,
            },
        }

        let mut conn = self.db.lock().unwrap();
        let transaction = conn.transaction()?;
        let mut actions = Vec::with_capacity(pairs.len());

        // Validate the complete desired set and every possible uniqueness
        // conflict before issuing the first INSERT.
        for (username, token) in pairs {
            let local_id = username_to_local_id(&username) as i64;
            let token_hash = hash_bearer_token(&token);
            let mut statement = transaction.prepare(
                "SELECT id, github_id, github_username, token, identity_source, namespace FROM users \
                 WHERE github_id = ? OR github_username = ? COLLATE NOCASE OR token = ? OR token = ?",
            )?;
            let matches = statement
                .query_map(params![local_id, username, token, token_hash], |row| {
                    Ok((
                        row.get::<_, String>(0)?,
                        row.get::<_, i64>(1)?,
                        row.get::<_, String>(2)?,
                        row.get::<_, String>(3)?,
                        row.get::<_, String>(4)?,
                        row.get::<_, Option<String>>(5)?,
                    ))
                })?
                .collect::<std::result::Result<Vec<_>, _>>()?;
            drop(statement);

            match matches.as_slice() {
                [] => actions.push(SeedAction::Insert {
                    user_id: Uuid::new_v4(),
                    local_id,
                    username,
                    token,
                    created_at: Utc::now().to_rfc3339(),
                }),
                [(
                    stored_id,
                    stored_local_id,
                    stored_username,
                    stored_token,
                    stored_source,
                    stored_namespace,
                )] if *stored_local_id == local_id
                    && stored_username.eq_ignore_ascii_case(&username)
                    && (stored_token == &token || stored_token == &token_hash)
                    && matches!(
                        stored_source.as_str(),
                        IDENTITY_SOURCE_LEGACY | IDENTITY_SOURCE_STATIC
                    ) =>
                {
                    let user_id = Uuid::parse_str(stored_id)?;
                    if user_id.is_nil() {
                        return Err(AppError::Conflict(
                            "configured static identity conflicts with an existing user"
                                .to_string(),
                        ));
                    }
                    actions.push(SeedAction::Existing {
                        user_id,
                        username: stored_username.clone(),
                        namespace: stored_namespace.clone(),
                        token,
                    });
                }
                _ => {
                    return Err(AppError::Conflict(
                        "configured static identity conflicts with an existing user".to_string(),
                    ));
                }
            }
        }

        for action in &actions {
            if let SeedAction::Insert {
                user_id,
                local_id,
                username,
                token,
                created_at,
            } = action
            {
                transaction.execute(
                    "INSERT INTO users \
                     (id, github_id, github_username, token, identity_source, created_at) \
                     VALUES (?, ?, ?, ?, 'static', ?)",
                    params![user_id.to_string(), local_id, username, token, created_at],
                )?;
            }
        }
        for action in &actions {
            if let SeedAction::Existing { user_id, token, .. } = action {
                transaction.execute(
                    "UPDATE users SET identity_source = 'static', token = ? WHERE id = ?",
                    params![token, user_id.to_string()],
                )?;
            }
        }
        transaction.commit()?;

        // Cache mutation happens only after the all-or-nothing DB commit.
        for action in actions {
            let (user_id, username, namespace, token) = match action {
                SeedAction::Existing {
                    user_id,
                    username,
                    namespace,
                    token,
                } => (user_id, username, namespace, token),
                SeedAction::Insert {
                    user_id,
                    username,
                    token,
                    ..
                } => (user_id, username, None, token),
            };
            self.token_hash_cache
                .insert(hash_bearer_token(&token), user_id);
            self.user_cache.insert(
                user_id,
                CachedUser {
                    username,
                    namespace,
                    identity_source: IDENTITY_SOURCE_STATIC.to_string(),
                    max_active_locks: None,
                },
            );
            info!("Static token seeded");
        }

        Ok(())
    }

    // -----------------------------------------------------------------------
    // Local-auth: explicitly enabled loopback registration
    // -----------------------------------------------------------------------

    /// Register a new local user (no GitHub required). Existing usernames are
    /// rejected: an unauthenticated enrollment path must never retrieve an
    /// existing bearer credential.
    pub async fn register_local_user(
        &self,
        username: &str,
        namespace: Option<&str>,
    ) -> Result<RegisterResponse> {
        if !self.config.local_registration_enabled {
            return Err(AppError::NotFound("local registration".to_string()));
        }
        if username.is_empty() || username.len() > 64 {
            return Err(AppError::InvalidInput(
                "username must be 1–64 characters".to_string(),
            ));
        }
        if !username
            .chars()
            .all(|c| c.is_ascii_alphanumeric() || c == '-' || c == '_')
        {
            return Err(AppError::InvalidInput(
                "username may only contain alphanumeric characters, hyphens, and underscores"
                    .to_string(),
            ));
        }

        let desired_namespace = namespace
            .map(|n| n.trim_matches('/').to_string())
            .filter(|n| !n.is_empty());
        if desired_namespace.as_ref().is_some_and(|namespace| {
            namespace.len() > 64
                || !namespace.chars().all(|character| {
                    character.is_ascii_alphanumeric() || matches!(character, '-' | '_' | '.')
                })
        }) {
            return Err(AppError::InvalidInput(
                "namespace must be 1–64 alphanumeric, hyphen, underscore, or dot characters"
                    .to_string(),
            ));
        }

        let local_id = username_to_local_id(username) as i64;
        let user_id = Uuid::new_v4();
        let token = self.generate_token();
        let token_hash = hash_bearer_token(&token);
        let created_at = Utc::now().to_rfc3339();
        {
            let conn = self.db.lock().unwrap();
            let exists: bool = conn.query_row(
                "SELECT EXISTS(SELECT 1 FROM users \
                 WHERE github_id = ? OR github_username = ? COLLATE NOCASE)",
                params![local_id, username],
                |row| row.get(0),
            )?;
            if exists {
                return Err(AppError::Conflict(
                    "local registration is unavailable for that username".to_string(),
                ));
            }
            conn.execute(
                "INSERT INTO users \
                 (id, github_id, github_username, token, namespace, identity_source, created_at) \
                 VALUES (?, ?, ?, ?, ?, 'local', ?)",
                params![
                    user_id.to_string(),
                    local_id,
                    username,
                    token_hash,
                    desired_namespace,
                    created_at
                ],
            )?;
        }
        self.token_hash_cache.insert(token_hash, user_id);
        self.user_cache.insert(
            user_id,
            CachedUser {
                username: username.to_string(),
                namespace: desired_namespace.clone(),
                identity_source: IDENTITY_SOURCE_LOCAL.to_string(),
                max_active_locks: None,
            },
        );

        Ok(RegisterResponse {
            token,
            user_id,
            username: username.to_string(),
            namespace: desired_namespace,
        })
    }

    // -----------------------------------------------------------------------
    // GitHub OAuth
    // -----------------------------------------------------------------------

    fn random_urlsafe_secret() -> String {
        let mut bytes = [0u8; 32];
        OsRng.fill_bytes(&mut bytes);
        base64::engine::general_purpose::URL_SAFE_NO_PAD.encode(bytes)
    }

    fn issue_oauth_state(&self) -> Result<String> {
        let now = Instant::now();
        let mut states = self
            .oauth_states
            .lock()
            .map_err(|_| AppError::Internal(anyhow::anyhow!("OAuth state lock poisoned")))?;
        states.retain(|_, expires_at| *expires_at > now);
        if states.len() >= MAX_PENDING_OAUTH_FLOWS {
            return Err(AppError::CapacityExceeded {
                details: "Too many pending OAuth flows".to_string(),
                retry_after_seconds: 1,
            });
        }

        let state = Self::random_urlsafe_secret();
        states.insert(state.clone(), now + OAUTH_STATE_TTL);
        Ok(state)
    }

    fn consume_oauth_state(&self, query_state: &str, cookie_state: Option<&str>) -> Result<()> {
        if cookie_state != Some(query_state) {
            return Err(AppError::InvalidInput(
                "invalid or expired OAuth state".to_string(),
            ));
        }

        let now = Instant::now();
        let mut states = self
            .oauth_states
            .lock()
            .map_err(|_| AppError::Internal(anyhow::anyhow!("OAuth state lock poisoned")))?;
        let valid = states
            .remove(query_state)
            .is_some_and(|expires_at| expires_at > now);
        if !valid {
            return Err(AppError::InvalidInput(
                "invalid or expired OAuth state".to_string(),
            ));
        }

        Ok(())
    }

    fn issue_oauth_handoff(&self, response: AuthTokenResponse) -> Result<String> {
        let now = Instant::now();
        let mut handoffs = self
            .oauth_handoffs
            .lock()
            .map_err(|_| AppError::Internal(anyhow::anyhow!("OAuth handoff lock poisoned")))?;
        handoffs.retain(|_, handoff| handoff.expires_at > now);
        if handoffs.len() >= MAX_PENDING_OAUTH_FLOWS {
            return Err(AppError::CapacityExceeded {
                details: "Too many pending OAuth handoffs".to_string(),
                retry_after_seconds: 1,
            });
        }

        let exchange_code = Self::random_urlsafe_secret();
        handoffs.insert(
            exchange_code.clone(),
            OAuthHandoff {
                response,
                expires_at: now + OAUTH_HANDOFF_TTL,
            },
        );
        Ok(exchange_code)
    }

    pub fn consume_oauth_handoff(&self, exchange_code: &str) -> Result<AuthTokenResponse> {
        let now = Instant::now();
        let mut handoffs = self
            .oauth_handoffs
            .lock()
            .map_err(|_| AppError::Internal(anyhow::anyhow!("OAuth handoff lock poisoned")))?;
        let handoff = handoffs
            .remove(exchange_code)
            .filter(|handoff| handoff.expires_at > now);
        handoff.map(|handoff| handoff.response).ok_or_else(|| {
            AppError::InvalidInput("invalid or expired OAuth exchange code".to_string())
        })
    }

    pub fn github_auth_url(&self) -> Result<(String, String)> {
        let client_id = self.config.github_client_id.as_deref().unwrap_or_default();
        let state = self.issue_oauth_state()?;
        let url = format!(
            "https://github.com/login/oauth/authorize?client_id={}&redirect_uri={}&scope=user:email&state={}",
            client_id,
            urlencoding::encode(&self.config.github_redirect_uri),
            urlencoding::encode(&state)
        );
        Ok((url, state))
    }

    pub async fn handle_github_callback(
        &self,
        query: Query<GitHubCallbackQuery>,
        cookie_state: Option<&str>,
    ) -> Result<String> {
        self.consume_oauth_state(&query.state, cookie_state)?;
        let code = &query.code;
        let token_response = self.exchange_code_for_token(code).await?;
        let github_user = self.get_github_user(&token_response.access_token).await?;
        let user = self.create_or_get_user(github_user).await?;
        self.issue_oauth_handoff(AuthTokenResponse {
            token: user.token,
            user_id: user.id,
            github_username: user.github_username,
            namespace: user.namespace,
        })
    }

    async fn exchange_code_for_token(&self, code: &str) -> Result<GitHubTokenResponse> {
        let client_id = self.config.github_client_id.as_deref().unwrap_or_default();
        let client_secret = self
            .config
            .github_client_secret
            .as_deref()
            .unwrap_or_default();

        let mut params = HashMap::new();
        params.insert("client_id", client_id);
        params.insert("client_secret", client_secret);
        params.insert("code", code);

        #[cfg(test)]
        let token_endpoint = self.github_token_endpoint.as_str();
        #[cfg(not(test))]
        let token_endpoint = "https://github.com/login/oauth/access_token";

        let response = self
            .http_client
            .post(token_endpoint)
            .header("Accept", "application/json")
            .form(&params)
            .send()
            .await?;

        if !response.status().is_success() {
            return Err(AppError::UpstreamUnavailable {
                service: "GitHub OAuth token exchange",
            });
        }

        let token_response: GitHubTokenResponse = response.json().await?;
        Ok(token_response)
    }

    async fn get_github_user(&self, access_token: &str) -> Result<GitHubUser> {
        #[cfg(test)]
        let user_endpoint = self.github_user_endpoint.as_str();
        #[cfg(not(test))]
        let user_endpoint = "https://api.github.com/user";

        let response = self
            .http_client
            .get(user_endpoint)
            .header("Authorization", format!("Bearer {}", access_token))
            .header("User-Agent", "octostore-lock")
            .send()
            .await?;

        if !response.status().is_success() {
            return Err(AppError::UpstreamUnavailable {
                service: "GitHub user API",
            });
        }

        let github_user: GitHubUser = response.json().await?;
        Ok(github_user)
    }

    pub async fn create_or_get_user(&self, github_user: GitHubUser) -> Result<User> {
        let conn = self.db.lock().unwrap();
        let github_id = i64::try_from(github_user.id).map_err(|_| {
            AppError::InvalidInput("GitHub user id is outside the supported range".to_string())
        })?;

        let existing_user: Option<(User, String)> = conn
            .query_row(
                "SELECT id, github_id, github_username, token, namespace, created_at, identity_source \
                 FROM users WHERE github_id = ?",
                params![github_id],
                |row| {
                    Ok((
                        User {
                            id: Uuid::parse_str(&row.get::<_, String>(0)?).unwrap(),
                            github_id: row.get::<_, i64>(1)? as u64,
                            github_username: row.get(2)?,
                            token: row.get(3)?,
                            namespace: row.get(4)?,
                            created_at: chrono::DateTime::parse_from_rfc3339(
                                &row.get::<_, String>(5)?,
                            )
                            .unwrap()
                            .with_timezone(&chrono::Utc),
                        },
                        row.get(6)?,
                    ))
                },
            )
            .optional()?;

        if let Some((mut user, identity_source)) = existing_user {
            if identity_source != IDENTITY_SOURCE_OAUTH {
                return Err(AppError::Conflict(
                    "GitHub identity conflicts with an existing non-OAuth identity".to_string(),
                ));
            }

            let old_token_hash = if user.token.starts_with(TOKEN_HASH_PREFIX) {
                user.token.clone()
            } else {
                hash_bearer_token(&user.token)
            };
            let fresh_token = self.generate_token();
            let fresh_token_hash = hash_bearer_token(&fresh_token);

            if user.github_username != github_user.login {
                let conflicting_user: Option<String> = conn
                    .query_row(
                        "SELECT id FROM users WHERE github_username = ? COLLATE NOCASE AND id <> ?",
                        params![github_user.login, user.id.to_string()],
                        |row| row.get(0),
                    )
                    .optional()?;
                if conflicting_user.is_some() {
                    return Err(AppError::Conflict(
                        "GitHub username conflicts with an existing identity".to_string(),
                    ));
                }
                conn.execute(
                    "UPDATE users SET github_username = ?, token = ? WHERE id = ? AND identity_source = 'oauth'",
                    params![github_user.login, fresh_token_hash, user.id.to_string()],
                )?;
                user.github_username = github_user.login;
            } else {
                conn.execute(
                    "UPDATE users SET token = ? WHERE id = ? AND identity_source = 'oauth'",
                    params![fresh_token_hash, user.id.to_string()],
                )?;
            }
            self.token_hash_cache.remove(&old_token_hash);
            self.token_hash_cache.insert(fresh_token_hash, user.id);
            self.user_cache.insert(
                user.id,
                CachedUser {
                    username: user.github_username.clone(),
                    namespace: user.namespace.clone(),
                    identity_source: IDENTITY_SOURCE_OAUTH.to_string(),
                    max_active_locks: None,
                },
            );
            user.token = fresh_token;
            debug!("Existing OAuth user logged in: {}", user.github_username);
            return Ok(user);
        }

        let same_name: Option<StoredIdentity> = conn
            .query_row(
                "SELECT id, github_id, github_username, token, namespace, created_at, identity_source FROM users \
                 WHERE github_username = ? COLLATE NOCASE",
                params![github_user.login],
                |row| {
                    Ok(StoredIdentity {
                        id: row.get(0)?,
                        github_id: row.get(1)?,
                        username: row.get(2)?,
                        token: row.get(3)?,
                        namespace: row.get(4)?,
                        created_at: row.get(5)?,
                        identity_source: row.get(6)?,
                    })
                },
            )
            .optional()?;
        if let Some(stored) = same_name {
            let is_bootstrap_identity = matches!(
                stored.identity_source.as_str(),
                IDENTITY_SOURCE_LEGACY | IDENTITY_SOURCE_LOCAL | IDENTITY_SOURCE_STATIC
            ) && stored.github_id
                == username_to_local_id(&stored.username) as i64;
            if !is_bootstrap_identity {
                return Err(AppError::Conflict(
                    "GitHub username conflicts with an existing identity".to_string(),
                ));
            }

            let user_id = Uuid::parse_str(&stored.id)?;
            let token = self.generate_token();
            let token_hash = hash_bearer_token(&token);
            let old_token_hash = if stored.token.starts_with(TOKEN_HASH_PREFIX) {
                stored.token.clone()
            } else {
                hash_bearer_token(&stored.token)
            };
            conn.execute(
                "UPDATE users SET github_id = ?, github_username = ?, token = ?, \
                 identity_source = 'oauth' WHERE id = ?",
                params![
                    github_id,
                    github_user.login,
                    token_hash,
                    user_id.to_string()
                ],
            )?;
            self.token_hash_cache.remove(&old_token_hash);
            self.token_hash_cache.insert(token_hash, user_id);
            self.user_cache.insert(
                user_id,
                CachedUser {
                    username: github_user.login.clone(),
                    namespace: stored.namespace.clone(),
                    identity_source: IDENTITY_SOURCE_OAUTH.to_string(),
                    max_active_locks: None,
                },
            );
            return Ok(User {
                id: user_id,
                github_id: github_user.id,
                github_username: github_user.login,
                token,
                namespace: stored.namespace,
                created_at: chrono::DateTime::parse_from_rfc3339(&stored.created_at)
                    .map_err(|error| AppError::Internal(anyhow::anyhow!(error)))?
                    .with_timezone(&Utc),
            });
        }

        let user_id = Uuid::new_v4();
        let token = self.generate_token();
        let token_hash = hash_bearer_token(&token);
        let created_at = Utc::now();

        conn.execute(
            "INSERT INTO users \
             (id, github_id, github_username, token, namespace, identity_source, created_at) \
             VALUES (?, ?, ?, ?, ?, 'oauth', ?)",
            params![
                user_id.to_string(),
                github_id,
                github_user.login,
                token_hash,
                Option::<String>::None,
                created_at.to_rfc3339()
            ],
        )?;

        let user = User {
            id: user_id,
            github_id: github_user.id,
            github_username: github_user.login,
            token,
            namespace: None,
            created_at,
        };

        self.token_hash_cache.insert(token_hash, user.id);
        self.user_cache.insert(
            user.id,
            CachedUser {
                username: user.github_username.clone(),
                namespace: None,
                identity_source: IDENTITY_SOURCE_OAUTH.to_string(),
                max_active_locks: None,
            },
        );
        info!("New user created: {}", user.github_username);
        Ok(user)
    }

    // -----------------------------------------------------------------------
    // Token lifecycle
    // -----------------------------------------------------------------------

    pub async fn rotate_token(&self, current_token: &str) -> Result<String> {
        let conn = self.db.lock().unwrap();
        let current_hash = hash_bearer_token(current_token);
        let new_token = self.generate_token();
        let new_hash = hash_bearer_token(&new_token);

        let existing: Option<(String, String)> = conn
            .query_row(
                "SELECT id, identity_source FROM users \
                 WHERE (token = ?1 OR (identity_source = 'static' AND token = ?2)) AND id <> ?3",
                params![current_hash, current_token, Uuid::nil().to_string()],
                |row| Ok((row.get(0)?, row.get(1)?)),
            )
            .optional()?;

        if let Some((user_id, identity_source)) = existing {
            if !Self::identity_source_is_active(&self.config, &identity_source) {
                return Err(AppError::Unauthorized);
            }
            if identity_source == IDENTITY_SOURCE_STATIC {
                return Err(AppError::Forbidden(
                    "static tokens are configured by the server and cannot be rotated".to_string(),
                ));
            }
            let user_id = Uuid::parse_str(&user_id)?;
            let updated_rows = conn.execute(
                "UPDATE users SET token = ? WHERE token = ? AND id = ?",
                params![new_hash, current_hash, user_id.to_string()],
            )?;
            if updated_rows == 0 {
                return Err(AppError::Unauthorized);
            }
            self.token_hash_cache.remove(&current_hash);
            self.token_hash_cache.insert(new_hash, user_id);
            return Ok(new_token);
        }

        // Also support token rotation for provisioned Ed25519 agent identities.
        let agent_id: Option<String> = conn
            .query_row(
                "SELECT id FROM agent_identities WHERE token_hash = ?",
                params![current_hash],
                |row| row.get(0),
            )
            .optional()?;
        let Some(agent_id_str) = agent_id else {
            return Err(AppError::Unauthorized);
        };
        let agent_uuid = Uuid::parse_str(&agent_id_str)?;
        let updated_rows = conn.execute(
            "UPDATE agent_identities SET token_hash = ? WHERE token_hash = ? AND id = ?",
            params![new_hash, current_hash, agent_id_str],
        )?;
        if updated_rows == 0 {
            return Err(AppError::Unauthorized);
        }
        self.token_hash_cache.remove(&current_hash);
        self.token_hash_cache.insert(new_hash, agent_uuid);
        Ok(new_token)
    }

    fn auth_client_key(headers: &HeaderMap) -> Option<String> {
        headers
            .get("cf-connecting-ip")
            .or_else(|| headers.get("x-forwarded-for"))
            .and_then(|v| v.to_str().ok())
            .and_then(|s| s.split(',').next())
            .map(str::trim)
            .filter(|s| !s.is_empty())
            .map(ToString::to_string)
    }

    fn check_invalid_auth_limit(&self, client_key: &str) -> Result<()> {
        let now = Instant::now();
        let mut map = self.failed_auth_attempts.lock().unwrap();
        if let Some(entries) = map.get_mut(client_key) {
            entries.retain(|ts| now.duration_since(*ts) < INVALID_AUTH_WINDOW);
            if entries.len() >= INVALID_AUTH_MAX_ATTEMPTS {
                return Err(AppError::RateLimited {
                    retry_after_seconds: INVALID_AUTH_WINDOW.as_secs(),
                });
            }
        }
        Ok(())
    }

    fn record_invalid_auth(&self, client_key: &str) {
        let now = Instant::now();
        let mut map = self.failed_auth_attempts.lock().unwrap();
        if map.len() >= INVALID_AUTH_MAX_CLIENTS && !map.contains_key(client_key) {
            map.retain(|_, entries| {
                entries.retain(|ts| now.duration_since(*ts) < INVALID_AUTH_WINDOW);
                !entries.is_empty()
            });
            if map.len() >= INVALID_AUTH_MAX_CLIENTS {
                return;
            }
        }
        let entries = map.entry(client_key.to_string()).or_default();
        entries.retain(|ts| now.duration_since(*ts) < INVALID_AUTH_WINDOW);
        entries.push(now);
    }

    pub fn authenticate(&self, headers: &HeaderMap) -> Result<Uuid> {
        let client_key = Self::auth_client_key(headers);
        if let Some(ref key) = client_key {
            self.check_invalid_auth_limit(key)?;
        }

        let bearer_token = headers
            .get("authorization")
            .and_then(|h| h.to_str().ok())
            .and_then(|h| h.strip_prefix("Bearer "));

        if let Some(admin_key) = &self.config.admin_key {
            let provided_key = headers
                .get("x-admin-key")
                .or_else(|| headers.get("x-octostore-admin-key"))
                .and_then(|v| v.to_str().ok());

            if provided_key
                .map(|provided| constant_time_eq(provided.as_bytes(), admin_key.as_bytes()))
                .unwrap_or(false)
            {
                return Ok(Uuid::nil());
            }
        }

        let token = bearer_token.ok_or(AppError::MissingAuth)?;
        let token_hash = hash_bearer_token(token);

        if let Some(user_id) = self.token_hash_cache.get(&token_hash).map(|value| *value) {
            if !user_id.is_nil() {
                return Ok(user_id);
            }
            self.token_hash_cache.remove(&token_hash);
        }

        let conn = self.db.lock().unwrap();
        let user_row: Option<(String, String, Option<String>, String)> = conn
            .query_row(
                "SELECT id, github_username, namespace, identity_source FROM users \
                 WHERE (token = ?1 OR (identity_source = 'static' AND token = ?2)) AND id <> ?3",
                params![token_hash, token, Uuid::nil().to_string()],
                |row| Ok((row.get(0)?, row.get(1)?, row.get(2)?, row.get(3)?)),
            )
            .optional()?;

        if let Some((user_id, username, namespace, identity_source)) = user_row {
            if !Self::identity_source_is_active(&self.config, &identity_source) {
                if let Some(ref key) = client_key {
                    self.record_invalid_auth(key);
                }
                return Err(AppError::Unauthorized);
            }
            let uuid = Uuid::parse_str(&user_id)?;
            if uuid.is_nil() {
                return Err(AppError::Unauthorized);
            }
            self.token_hash_cache.insert(token_hash, uuid);
            self.user_cache.insert(
                uuid,
                CachedUser {
                    username,
                    namespace,
                    identity_source,
                    max_active_locks: None,
                },
            );
            return Ok(uuid);
        }

        let agent_row: Option<(String, String, String, Option<String>)> = conn
            .query_row(
                "SELECT id, fingerprint, namespace, claimed_by_user_id FROM agent_identities WHERE token_hash = ?",
                params![token_hash],
                |row| Ok((row.get(0)?, row.get(1)?, row.get(2)?, row.get(3)?)),
            )
            .optional()?;
        if let Some((agent_id, fingerprint, namespace, claimed_by)) = agent_row {
            let uuid = Uuid::parse_str(&agent_id)?;
            if !uuid.is_nil() {
                self.token_hash_cache.insert(token_hash, uuid);
                self.user_cache.insert(
                    uuid,
                    CachedUser {
                        username: format!("agent-{fingerprint}"),
                        namespace: Some(namespace),
                        identity_source: IDENTITY_SOURCE_AGENT.to_string(),
                        max_active_locks: if claimed_by.is_some() {
                            None
                        } else {
                            Some(UNCLAIMED_AGENT_MAX_LOCKS)
                        },
                    },
                );
                return Ok(uuid);
            }
        }

        if let Some(ref key) = client_key {
            self.record_invalid_auth(key);
        }
        Err(AppError::Unauthorized)
    }

    /// Provisions or re-authenticates an anonymous Ed25519 agent identity.
    /// Returns `(created_new, response)`.
    pub fn provision_agent_identity(
        &self,
        req: &AgentProvisionRequest,
    ) -> Result<(bool, AgentProvisionResponse)> {
        let pk_bytes = base64::engine::general_purpose::STANDARD
            .decode(req.public_key.trim())
            .or_else(|_| {
                base64::engine::general_purpose::URL_SAFE_NO_PAD.decode(req.public_key.trim())
            })
            .map_err(|_| AppError::InvalidInput("public_key must be valid base64".to_string()))?;
        if pk_bytes.len() != 32 {
            return Err(AppError::InvalidInput(
                "public_key must decode to exactly 32 raw Ed25519 bytes".to_string(),
            ));
        }
        let sig_bytes = base64::engine::general_purpose::STANDARD
            .decode(req.signature.trim())
            .or_else(|_| {
                base64::engine::general_purpose::URL_SAFE_NO_PAD.decode(req.signature.trim())
            })
            .map_err(|_| AppError::InvalidInput("signature must be valid base64".to_string()))?;
        if sig_bytes.len() != 64 {
            return Err(AppError::InvalidInput(
                "signature must decode to exactly 64 Ed25519 signature bytes".to_string(),
            ));
        }

        let now = Utc::now();
        if (now.timestamp() - req.timestamp_unix).abs() > AGENT_SIGNATURE_MAX_SKEW_SECS {
            return Err(AppError::InvalidInput(
                "timestamp_unix must be within 300 seconds of server UTC time".to_string(),
            ));
        }

        let message = format!(
            "octostore-agent-v1:{}:{}",
            req.public_key.trim(),
            req.timestamp_unix
        );
        UnparsedPublicKey::new(&ED25519, &pk_bytes)
            .verify(message.as_bytes(), &sig_bytes)
            .map_err(|_| AppError::Unauthorized)?;

        let client_name = req
            .client
            .as_deref()
            .map(str::trim)
            .filter(|s| !s.is_empty())
            .unwrap_or("agent");
        if client_name.len() > 64
            || !client_name
                .chars()
                .all(|c| c.is_ascii_alphanumeric() || matches!(c, '-' | '_' | '.' | ' '))
        {
            return Err(AppError::InvalidInput(
                "client must be 1-64 safe ASCII characters".to_string(),
            ));
        }

        let canonical_pk = base64::engine::general_purpose::STANDARD.encode(&pk_bytes);
        let fp_digest = Sha256::digest(&pk_bytes);
        let fingerprint = hex::encode(&fp_digest[..8]);
        let namespace = format!("agent-{fingerprint}");
        let raw_token = self.generate_token();
        let token_hash = hash_bearer_token(&raw_token);

        let mut conn = self.db.lock().unwrap();
        let tx = conn.transaction_with_behavior(TransactionBehavior::Immediate)?;
        let existing: Option<(String, String, Option<String>)> = tx
            .query_row(
                "SELECT id, token_hash, claimed_by_user_id FROM agent_identities WHERE public_key_b64 = ?",
                params![canonical_pk],
                |row| Ok((row.get(0)?, row.get(1)?, row.get(2)?)),
            )
            .optional()?;

        let (created_new, agent_id, old_hash, claimed) =
            if let Some((id_str, old_hash, claimed_by)) = existing {
                let uuid = Uuid::parse_str(&id_str)?;
                tx.execute(
                    "UPDATE agent_identities SET token_hash = ?, client_name = ? WHERE id = ?",
                    params![token_hash, client_name, id_str],
                )?;
                (false, uuid, Some(old_hash), claimed_by.is_some())
            } else {
                let uuid = Uuid::new_v4();
                tx.execute(
                    "INSERT INTO agent_identities \
                 (id, public_key_b64, fingerprint, namespace, token_hash, client_name, created_at) \
                 VALUES (?, ?, ?, ?, ?, ?, ?)",
                    params![
                        uuid.to_string(),
                        canonical_pk,
                        fingerprint,
                        namespace,
                        token_hash,
                        client_name,
                        now.to_rfc3339()
                    ],
                )?;
                (true, uuid, None, false)
            };

        let (claim_url, claim_expires_at) = if claimed {
            (None, None)
        } else {
            let claim_code = Self::random_urlsafe_secret();
            let claim_code_hash = hash_bearer_token(&claim_code);
            let expires_at = now + chrono::Duration::hours(AGENT_CLAIM_TTL_HOURS);
            tx.execute(
                "DELETE FROM agent_claim_codes WHERE agent_id = ? AND claimed_at IS NULL",
                params![agent_id.to_string()],
            )?;
            tx.execute(
                "INSERT INTO agent_claim_codes (code_hash, agent_id, expires_at, created_at) \
                 VALUES (?, ?, ?, ?)",
                params![
                    claim_code_hash,
                    agent_id.to_string(),
                    expires_at.to_rfc3339(),
                    now.to_rfc3339()
                ],
            )?;
            let base = self.claim_base_url();
            (
                Some(format!("{base}/claim.html#code={claim_code}")),
                Some(expires_at),
            )
        };

        tx.commit()?;

        if let Some(old_hash) = old_hash {
            self.token_hash_cache.remove(&old_hash);
        }
        self.token_hash_cache.insert(token_hash, agent_id);
        let max_active_locks = if claimed {
            100
        } else {
            UNCLAIMED_AGENT_MAX_LOCKS
        };
        self.user_cache.insert(
            agent_id,
            CachedUser {
                username: format!("agent-{fingerprint}"),
                namespace: Some(namespace.clone()),
                identity_source: IDENTITY_SOURCE_AGENT.to_string(),
                max_active_locks: if claimed {
                    None
                } else {
                    Some(UNCLAIMED_AGENT_MAX_LOCKS)
                },
            },
        );

        Ok((
            created_new,
            AgentProvisionResponse {
                agent_id,
                namespace,
                token: raw_token,
                fingerprint,
                claimed,
                claim_url,
                claim_expires_at,
                max_active_locks,
            },
        ))
    }

    fn claim_base_url(&self) -> String {
        if let Some(dashboard) = &self.config.oauth_dashboard_url {
            if let Some((origin, _)) = dashboard.rsplit_once('/') {
                if origin.starts_with("http://") || origin.starts_with("https://") {
                    return origin.trim_end_matches('/').to_string();
                }
            }
        }
        "https://octostore.io".to_string()
    }

    pub fn get_agent_claim_status(&self, code: &str) -> Result<AgentClaimStatusResponse> {
        let trimmed = code.trim();
        if trimmed.is_empty() || trimmed.len() > 256 {
            return Err(AppError::NotFound("claim code".to_string()));
        }
        let code_hash = hash_bearer_token(trimmed);
        let conn = self.db.lock().unwrap();
        let row: Option<(String, String, String, Option<String>, String)> = conn
            .query_row(
                "SELECT a.namespace, a.fingerprint, a.client_name, c.claimed_at, c.expires_at \
                 FROM agent_claim_codes c \
                 JOIN agent_identities a ON a.id = c.agent_id \
                 WHERE c.code_hash = ?",
                params![code_hash],
                |row| {
                    Ok((
                        row.get(0)?,
                        row.get(1)?,
                        row.get(2)?,
                        row.get(3)?,
                        row.get(4)?,
                    ))
                },
            )
            .optional()?;
        let Some((namespace, fingerprint, client_name, claimed_at, expires_at_str)) = row else {
            return Err(AppError::NotFound("claim code".to_string()));
        };
        let expires_at = DateTime::parse_from_rfc3339(&expires_at_str)
            .map_err(|e| AppError::Internal(anyhow::anyhow!(e)))?
            .with_timezone(&Utc);
        if claimed_at.is_some() || expires_at <= Utc::now() {
            return Err(AppError::NotFound("claim code".to_string()));
        }
        Ok(AgentClaimStatusResponse {
            namespace,
            fingerprint,
            client_name,
            claimed: false,
            expires_at,
        })
    }

    pub fn claim_agent_identity(
        &self,
        claimant_user_id: Uuid,
        code: &str,
    ) -> Result<AgentClaimResponse> {
        if self.is_agent_identity(claimant_user_id) {
            return Err(AppError::Forbidden(
                "an anonymous agent identity cannot claim another agent namespace".to_string(),
            ));
        }
        let claimant_name = self
            .get_user_by_id(&claimant_user_id.to_string())?
            .ok_or(AppError::Unauthorized)?;

        let trimmed = code.trim();
        if trimmed.is_empty() || trimmed.len() > 256 {
            return Err(AppError::NotFound("claim code".to_string()));
        }
        let code_hash = hash_bearer_token(trimmed);
        let now = Utc::now();
        let new_token = self.generate_token();
        let new_token_hash = hash_bearer_token(&new_token);

        struct ClaimRow {
            agent_id_str: String,
            namespace: String,
            fingerprint: String,
            old_token_hash: String,
            already_claimed_by: Option<String>,
            code_claimed_at: Option<String>,
            expires_at_str: String,
        }
        let mut conn = self.db.lock().unwrap();
        let tx = conn.transaction_with_behavior(TransactionBehavior::Immediate)?;
        let row: Option<ClaimRow> = tx
            .query_row(
                "SELECT a.id, a.namespace, a.fingerprint, a.token_hash, a.claimed_by_user_id, c.claimed_at, c.expires_at \
                 FROM agent_claim_codes c \
                 JOIN agent_identities a ON a.id = c.agent_id \
                 WHERE c.code_hash = ?",
                params![code_hash],
                |row| {
                    Ok(ClaimRow {
                        agent_id_str: row.get(0)?,
                        namespace: row.get(1)?,
                        fingerprint: row.get(2)?,
                        old_token_hash: row.get(3)?,
                        already_claimed_by: row.get(4)?,
                        code_claimed_at: row.get(5)?,
                        expires_at_str: row.get(6)?,
                    })
                },
            )
            .optional()?;
        let Some(ClaimRow {
            agent_id_str,
            namespace,
            fingerprint,
            old_token_hash,
            already_claimed_by,
            code_claimed_at,
            expires_at_str,
        }) = row
        else {
            return Err(AppError::NotFound("claim code".to_string()));
        };
        let expires_at = DateTime::parse_from_rfc3339(&expires_at_str)
            .map_err(|e| AppError::Internal(anyhow::anyhow!(e)))?
            .with_timezone(&Utc);
        if code_claimed_at.is_some() || already_claimed_by.is_some() || expires_at <= now {
            return Err(AppError::Conflict(
                "claim code is expired or already claimed".to_string(),
            ));
        }

        let agent_id = Uuid::parse_str(&agent_id_str)?;
        let claimed_at_str = now.to_rfc3339();
        tx.execute(
            "UPDATE agent_claim_codes SET claimed_at = ? WHERE code_hash = ?",
            params![claimed_at_str, code_hash],
        )?;
        tx.execute(
            "UPDATE agent_identities SET claimed_by_user_id = ?, claimed_at = ?, token_hash = ? WHERE id = ?",
            params![
                claimant_user_id.to_string(),
                claimed_at_str,
                new_token_hash,
                agent_id_str
            ],
        )?;
        tx.commit()?;

        self.token_hash_cache.remove(&old_token_hash);
        self.token_hash_cache.insert(new_token_hash, agent_id);
        self.user_cache.insert(
            agent_id,
            CachedUser {
                username: format!("agent-{fingerprint}"),
                namespace: Some(namespace.clone()),
                identity_source: IDENTITY_SOURCE_AGENT.to_string(),
                max_active_locks: None,
            },
        );

        Ok(AgentClaimResponse {
            agent_id,
            namespace,
            fingerprint,
            claimed_by: claimant_name,
            claimed_at: now,
            token: new_token,
        })
    }

    pub fn is_agent_identity(&self, user_id: Uuid) -> bool {
        if let Some(cached) = self.user_cache.get(&user_id) {
            return cached.identity_source == IDENTITY_SOURCE_AGENT;
        }
        false
    }

    pub fn get_user_max_active_locks(&self, user_id: Uuid, default_limit: usize) -> usize {
        if let Some(cached) = self.user_cache.get(&user_id) {
            return cached.max_active_locks.unwrap_or(default_limit);
        }
        default_limit
    }

    pub fn resolve_user_identifier(&self, identifier: &str) -> Result<Option<Uuid>> {
        let trimmed = identifier.trim();
        if trimmed.is_empty() {
            return Ok(None);
        }
        if let Ok(uuid) = Uuid::parse_str(trimmed) {
            if uuid.is_nil() {
                return Ok(Some(uuid));
            }
            if self.user_cache.contains_key(&uuid) {
                return Ok(Some(uuid));
            }
            if self.get_user_by_id(&uuid.to_string())?.is_some() {
                return Ok(Some(uuid));
            }
            return Ok(None);
        }

        for entry in self.user_cache.iter() {
            if entry.value().username.eq_ignore_ascii_case(trimmed) {
                return Ok(Some(*entry.key()));
            }
        }
        let conn = self.db.lock().unwrap();
        let found: Option<String> = conn
            .query_row(
                "SELECT id FROM users WHERE github_username = ? COLLATE NOCASE",
                params![trimmed],
                |row| row.get(0),
            )
            .optional()?;
        if let Some(id_str) = found {
            return Ok(Uuid::parse_str(&id_str).ok());
        }
        let agent_found: Option<String> = conn
            .query_row(
                "SELECT id FROM agent_identities WHERE namespace = ? COLLATE NOCASE",
                params![trimmed],
                |row| row.get(0),
            )
            .optional()?;
        Ok(agent_found.and_then(|s| Uuid::parse_str(&s).ok()))
    }
    fn generate_token(&self) -> String {
        let mut rng = rand::thread_rng();
        let token_bytes: [u8; 32] = rng.gen();
        base64::engine::general_purpose::STANDARD.encode(token_bytes)
    }

    // -----------------------------------------------------------------------
    // Fencing counter / user helpers (unchanged)
    // -----------------------------------------------------------------------

    pub fn load_fencing_counter(&self) -> Result<u64> {
        let conn = self.db.lock().unwrap();
        let counter: u64 = conn.query_row(
            "SELECT counter FROM fencing_counter WHERE id = 1",
            [],
            |row| row.get(0),
        )?;
        Ok(counter)
    }

    pub fn save_fencing_counter(&self, counter: u64) -> Result<()> {
        let conn = self.db.lock().unwrap();
        conn.execute(
            "UPDATE fencing_counter SET counter = MAX(counter, ?) WHERE id = 1",
            params![counter],
        )?;
        Ok(())
    }

    #[allow(dead_code)]
    pub fn set_user_namespace(&self, user_id: Uuid, namespace: Option<String>) -> Result<()> {
        let conn = self.db.lock().unwrap();
        conn.execute(
            "UPDATE users SET namespace = ? WHERE id = ?",
            params![namespace, user_id.to_string()],
        )?;
        if let Some(mut cached) = self.user_cache.get_mut(&user_id) {
            cached.namespace = namespace;
        }
        Ok(())
    }

    pub fn get_user_namespace(&self, user_id: Uuid) -> Result<Option<String>> {
        if user_id.is_nil() {
            return Ok(None);
        }
        if let Some(cached) = self.user_cache.get(&user_id) {
            return Ok(cached.namespace.clone());
        }
        let conn = self.db.lock().unwrap();
        let row: Option<(String, Option<String>, String)> = conn
            .query_row(
                "SELECT github_username, namespace, identity_source FROM users WHERE id = ?",
                params![user_id.to_string()],
                |row| Ok((row.get(0)?, row.get(1)?, row.get(2)?)),
            )
            .optional()?;
        if let Some((username, namespace, identity_source)) = row {
            self.user_cache.insert(
                user_id,
                CachedUser {
                    username,
                    namespace: namespace.clone(),
                    identity_source,
                    max_active_locks: None,
                },
            );
            return Ok(namespace);
        }
        let agent_row: Option<(String, String, Option<String>)> = conn
            .query_row(
                "SELECT fingerprint, namespace, claimed_by_user_id FROM agent_identities WHERE id = ?",
                params![user_id.to_string()],
                |row| Ok((row.get(0)?, row.get(1)?, row.get(2)?)),
            )
            .optional()?;
        if let Some((fingerprint, namespace, claimed_by)) = agent_row {
            self.user_cache.insert(
                user_id,
                CachedUser {
                    username: format!("agent-{fingerprint}"),
                    namespace: Some(namespace.clone()),
                    identity_source: IDENTITY_SOURCE_AGENT.to_string(),
                    max_active_locks: if claimed_by.is_some() {
                        None
                    } else {
                        Some(UNCLAIMED_AGENT_MAX_LOCKS)
                    },
                },
            );
            return Ok(Some(namespace));
        }
        Ok(None)
    }

    pub fn get_user_by_id(&self, user_id: &str) -> Result<Option<String>> {
        // Special case for admin nil UUID
        if user_id == Uuid::nil().to_string() {
            return Ok(Some("admin".to_string()));
        }

        if let Ok(uuid) = Uuid::parse_str(user_id) {
            if let Some(cached) = self.user_cache.get(&uuid) {
                return Ok(Some(cached.username.clone()));
            }
        }

        let conn = self.db.lock().unwrap();
        let row: Option<(String, Option<String>, String)> = conn
            .query_row(
                "SELECT github_username, namespace, identity_source FROM users WHERE id = ?",
                params![user_id],
                |row| Ok((row.get(0)?, row.get(1)?, row.get(2)?)),
            )
            .optional()?;
        if let Some((username, namespace, identity_source)) = row {
            if let Ok(uuid) = Uuid::parse_str(user_id) {
                self.user_cache.insert(
                    uuid,
                    CachedUser {
                        username: username.clone(),
                        namespace,
                        identity_source,
                        max_active_locks: None,
                    },
                );
            }
            return Ok(Some(username));
        }
        let agent_row: Option<(String, String, Option<String>)> = conn
            .query_row(
                "SELECT fingerprint, namespace, claimed_by_user_id FROM agent_identities WHERE id = ?",
                params![user_id],
                |row| Ok((row.get(0)?, row.get(1)?, row.get(2)?)),
            )
            .optional()?;
        if let Some((fingerprint, namespace, claimed_by)) = agent_row {
            let username = format!("agent-{fingerprint}");
            if let Ok(uuid) = Uuid::parse_str(user_id) {
                self.user_cache.insert(
                    uuid,
                    CachedUser {
                        username: username.clone(),
                        namespace: Some(namespace),
                        identity_source: IDENTITY_SOURCE_AGENT.to_string(),
                        max_active_locks: if claimed_by.is_some() {
                            None
                        } else {
                            Some(UNCLAIMED_AGENT_MAX_LOCKS)
                        },
                    },
                );
            }
            return Ok(Some(username));
        }
        Ok(None)
    }

    pub fn is_oauth_user(&self, user_id: Uuid, expected_username: &str) -> Result<bool> {
        if user_id.is_nil() {
            return Ok(false);
        }
        let conn = self.db.lock().unwrap();
        conn.query_row(
            "SELECT EXISTS(SELECT 1 FROM users WHERE id = ? \
             AND github_username = ? COLLATE NOCASE AND identity_source = 'oauth')",
            params![user_id.to_string(), expected_username],
            |row| row.get(0),
        )
        .map_err(AppError::from)
    }

    pub fn get_all_users(&self) -> Result<Vec<serde_json::Value>> {
        let conn = self.db.lock().unwrap();
        let mut stmt =
            conn.prepare("SELECT id, github_username, created_at FROM users WHERE id <> ?")?;
        let user_rows = stmt.query_map(params![Uuid::nil().to_string()], |row| {
            Ok(serde_json::json!({
                "id": row.get::<_, String>(0)?,
                "github_username": row.get::<_, String>(1)?,
                "created_at": row.get::<_, String>(2)?
            }))
        })?;

        let mut users = Vec::new();
        for user_result in user_rows {
            users.push(user_result?);
        }
        Ok(users)
    }

    pub fn user_count(&self) -> Result<usize> {
        let conn = self.db.lock().unwrap();
        let count: i64 = conn.query_row(
            "SELECT COUNT(*) FROM users WHERE id <> ?",
            params![Uuid::nil().to_string()],
            |row| row.get(0),
        )?;
        Ok(count.max(0) as usize)
    }
}

// ---------------------------------------------------------------------------
// Route handlers
// ---------------------------------------------------------------------------

fn oauth_state_from_headers(headers: &HeaderMap) -> Option<String> {
    headers
        .get_all(header::COOKIE)
        .iter()
        .filter_map(|value| value.to_str().ok())
        .flat_map(|cookies| cookies.split(';'))
        .filter_map(|cookie| cookie.trim().split_once('='))
        .find_map(|(name, value)| (name == OAUTH_STATE_COOKIE).then(|| value.to_string()))
}

fn no_store(mut response: Response) -> Response {
    response
        .headers_mut()
        .insert(header::CACHE_CONTROL, HeaderValue::from_static("no-store"));
    response
        .headers_mut()
        .insert(header::PRAGMA, HeaderValue::from_static("no-cache"));
    response
}

fn dashboard_redirect(config: &Config, exchange_code: &str) -> Result<Redirect> {
    let dashboard = config.oauth_dashboard_url.as_deref().ok_or_else(|| {
        AppError::Internal(anyhow::anyhow!(
            "GitHub OAuth dashboard URL missing after startup validation"
        ))
    })?;
    let issuer = config.oauth_api_base_url.as_deref().ok_or_else(|| {
        AppError::Internal(anyhow::anyhow!(
            "GitHub OAuth API issuer missing after startup validation"
        ))
    })?;
    Ok(Redirect::to(&format!(
        "{dashboard}#exchange_code={}&issuer={}",
        urlencoding::encode(exchange_code),
        urlencoding::encode(issuer)
    )))
}

fn oauth_state_cookie(oauth_state: &str) -> String {
    format!(
        "{OAUTH_STATE_COOKIE}={oauth_state}; Path=/; Max-Age={}; HttpOnly; Secure; SameSite=Lax",
        OAUTH_STATE_TTL.as_secs()
    )
}

pub async fn github_auth(State(state): State<crate::AppState>) -> Result<Response> {
    let (url, oauth_state) = state.auth_service.github_auth_url()?;
    let cookie = oauth_state_cookie(&oauth_state);
    let mut response = no_store(Redirect::to(&url).into_response());
    response.headers_mut().insert(
        header::SET_COOKIE,
        HeaderValue::from_str(&cookie)
            .map_err(|error| AppError::Internal(anyhow::Error::new(error)))?,
    );
    Ok(response)
}

pub async fn github_callback(
    State(state): State<crate::AppState>,
    headers: HeaderMap,
    query: Query<GitHubCallbackQuery>,
) -> Result<Response> {
    let cookie_state = oauth_state_from_headers(&headers);
    let exchange_code = state
        .auth_service
        .handle_github_callback(query, cookie_state.as_deref())
        .await?;
    let mut response = no_store(dashboard_redirect(&state.config, &exchange_code)?.into_response());
    response.headers_mut().insert(
        header::SET_COOKIE,
        HeaderValue::from_static(
            "__Host-octostore-oauth-state=; Path=/; Max-Age=0; HttpOnly; Secure; SameSite=Lax",
        ),
    );
    Ok(response)
}

pub async fn github_exchange(
    State(state): State<crate::AppState>,
    Json(payload): Json<OAuthExchangeRequest>,
) -> Result<Response> {
    let response = state
        .auth_service
        .consume_oauth_handoff(&payload.exchange_code)?;
    Ok(no_store(Json(response).into_response()))
}

pub async fn rotate_token(
    State(state): State<crate::AppState>,
    headers: HeaderMap,
) -> Result<Response> {
    let user_id = state.auth_service.authenticate(&headers)?;

    let current_token = headers
        .get("authorization")
        .and_then(|h| h.to_str().ok())
        .and_then(|h| h.strip_prefix("Bearer "))
        .ok_or(AppError::MissingAuth)?;

    let new_token = state.auth_service.rotate_token(current_token).await?;

    let github_username = state
        .auth_service
        .get_user_by_id(&user_id.to_string())?
        .ok_or(AppError::Unauthorized)?;
    let namespace = state.auth_service.get_user_namespace(user_id)?;

    Ok(no_store(
        Json(AuthTokenResponse {
            token: new_token,
            user_id,
            github_username,
            namespace,
        })
        .into_response(),
    ))
}

/// `POST /auth/agent` — Anonymous Ed25519 keypair namespace provisioning.
/// Verifies proof-of-possession signature over `octostore-agent-v1:<public_key>:<timestamp_unix>`,
/// provisions a scoped `agent-<fingerprint>` namespace + bearer token, and returns a 1-click Claim URL.
pub async fn provision_agent(
    State(state): State<crate::AppState>,
    headers: HeaderMap,
    connect_info: Option<ConnectInfo<SocketAddr>>,
    Json(payload): Json<AgentProvisionRequest>,
) -> Result<Response> {
    let client_key = headers
        .get("cf-connecting-ip")
        .or_else(|| headers.get("x-forwarded-for"))
        .and_then(|v| v.to_str().ok())
        .and_then(|s| s.split(',').next())
        .map(str::trim)
        .filter(|s| !s.is_empty())
        .map(ToString::to_string)
        .or_else(|| connect_info.map(|ci| ci.0.ip().to_string()))
        .unwrap_or_else(|| "unknown".to_string());
    state
        .public_election_rate_limiter
        .check(&client_key)
        .map_err(|retry_after_seconds| AppError::RateLimited {
            retry_after_seconds,
        })?;

    let (created_new, response) = state.auth_service.provision_agent_identity(&payload)?;
    let status = if created_new {
        StatusCode::CREATED
    } else {
        StatusCode::OK
    };
    Ok(no_store((status, Json(response)).into_response()))
}

/// `GET /auth/agent/claim/:code` — Preview an unclaimed agent namespace before claiming.
pub async fn agent_claim_status(
    Path(code): Path<String>,
    State(state): State<crate::AppState>,
) -> Result<Response> {
    let status = state.auth_service.get_agent_claim_status(&code)?;
    Ok(no_store(Json(status).into_response()))
}

/// `POST /auth/agent/claim` — Bind an anonymous agent namespace to an authenticated human account.
pub async fn claim_agent(
    State(state): State<crate::AppState>,
    headers: HeaderMap,
    Json(payload): Json<AgentClaimRequest>,
) -> Result<Response> {
    let user_id = state.auth_service.authenticate(&headers)?;
    let claimed = state
        .auth_service
        .claim_agent_identity(user_id, &payload.code)?;
    Ok(no_store(Json(claimed).into_response()))
}

/// `POST /auth/register` — explicit loopback enrollment mode only.
/// Body: `{"username": "alice"}`
/// Returns a bearer token that works with all lock endpoints.
pub async fn register_local(
    State(state): State<crate::AppState>,
    Json(payload): Json<RegisterRequest>,
) -> Result<Response> {
    if !state.config.local_registration_enabled {
        return Err(AppError::NotFound("local registration".to_string()));
    }
    let resp = state
        .auth_service
        .register_local_user(&payload.username, payload.namespace.as_deref())
        .await?;
    Ok(no_store(Json(resp).into_response()))
}

// ---------------------------------------------------------------------------
// Tests
// ---------------------------------------------------------------------------

#[cfg(test)]
mod tests {
    use super::*;
    use crate::config::Config;
    use rusqlite::Connection;
    use tempfile::NamedTempFile;

    fn local_config() -> Config {
        Config {
            bind_addr: "127.0.0.1:3000".to_string(),
            database_url: ":memory:".to_string(),
            github_client_id: None,
            github_client_secret: None,
            github_redirect_uri: "http://localhost:3000/callback".to_string(),
            oauth_api_base_url: None,
            oauth_dashboard_url: None,
            admin_key: Some("test_admin_key".to_string()),
            admin_username: None,
            static_tokens: None,
            static_tokens_file: None,
            local_registration_enabled: true,
            public_elections_enabled: true,
            max_public_elections: 100,
            public_election_requests_per_minute: 600,
            public_election_watch_streams_global: 100,
            public_election_watch_streams_per_client: 8,
            public_election_watch_max_seconds: 900,
        }
    }

    fn github_config() -> Config {
        Config {
            github_client_id: Some("test_client_id".to_string()),
            github_client_secret: Some("test_client_secret".to_string()),
            github_redirect_uri: "http://localhost:3000/auth/github/callback".to_string(),
            oauth_api_base_url: Some("http://localhost:3000".to_string()),
            oauth_dashboard_url: Some("http://localhost:4173/dashboard.html".to_string()),
            local_registration_enabled: false,
            ..local_config()
        }
    }

    fn make_service(config: Config) -> AuthService {
        let conn = Connection::open(&config.database_url).unwrap();
        let db: crate::store::DbConn = std::sync::Arc::new(std::sync::Mutex::new(conn));
        AuthService::new(config, db).unwrap()
    }

    fn bearer_headers(token: &str) -> HeaderMap {
        HeaderMap::from_iter([(
            header::AUTHORIZATION,
            HeaderValue::from_str(&format!("Bearer {token}")).unwrap(),
        )])
    }

    // -- parse_token_list ---------------------------------------------------

    #[test]
    fn test_parse_token_list_user_token() {
        let pairs = parse_static_token_list("alice:tok1,bob:tok2", "test").unwrap();
        assert_eq!(
            pairs,
            vec![
                ("alice".to_string(), "tok1".to_string()),
                ("bob".to_string(), "tok2".to_string()),
            ]
        );
    }

    #[test]
    fn test_parse_token_list_bare() {
        let pairs = parse_static_token_list("mytoken", "test").unwrap();
        assert_eq!(pairs, vec![("mytoken".to_string(), "mytoken".to_string())]);
    }

    #[test]
    fn test_parse_token_list_file_format() {
        let raw = "# comment\nalice:tok1\nbob:tok2\n\n";
        let pairs = parse_static_token_list(raw, "test").unwrap();
        assert_eq!(pairs.len(), 2);
    }

    // -- username_to_local_id -----------------------------------------------

    #[test]
    fn test_local_id_stable() {
        assert_eq!(username_to_local_id("alice"), username_to_local_id("alice"));
    }

    #[test]
    fn test_local_id_different_users() {
        assert_ne!(username_to_local_id("alice"), username_to_local_id("bob"));
    }

    #[test]
    fn test_local_id_high_bit_set() {
        assert!(username_to_local_id("alice") >= (1u64 << 63));
    }

    // -- register_local_user -----------------------------------------------

    #[test]
    fn test_register_local_user() {
        let svc = make_service(local_config());
        let rt = tokio::runtime::Runtime::new().unwrap();
        let resp = rt.block_on(svc.register_local_user("alice", None)).unwrap();
        assert_eq!(resp.username, "alice");
        assert!(!resp.token.is_empty());
    }

    #[test]
    fn test_register_local_user_rejects_repeated_registration_without_returning_a_token() {
        let svc = make_service(local_config());
        let rt = tokio::runtime::Runtime::new().unwrap();
        let r1 = rt.block_on(svc.register_local_user("alice", None)).unwrap();
        assert!(!r1.token.is_empty());
        assert!(matches!(
            rt.block_on(svc.register_local_user("alice", None)),
            Err(AppError::Conflict(_))
        ));
    }

    #[test]
    fn test_register_local_user_rejects_mixed_case_and_legacy_oauth_collisions() {
        let svc = make_service(local_config());
        let rt = tokio::runtime::Runtime::new().unwrap();
        rt.block_on(svc.register_local_user("alice", None)).unwrap();
        assert!(matches!(
            rt.block_on(svc.register_local_user("ALICE", None)),
            Err(AppError::Conflict(_))
        ));

        rt.block_on(svc.create_or_get_user(GitHubUser {
            id: 1234,
            login: "LegacyUser".to_string(),
        }))
        .unwrap();
        assert!(matches!(
            rt.block_on(svc.register_local_user("legacyuser", None)),
            Err(AppError::Conflict(_))
        ));
    }

    #[test]
    fn test_auth_service_rejects_legacy_case_ambiguous_identities_at_startup() {
        let connection = Connection::open_in_memory().unwrap();
        connection
            .execute_batch(
                "CREATE TABLE users (
                    id TEXT PRIMARY KEY,
                    github_id INTEGER NOT NULL UNIQUE,
                    github_username TEXT NOT NULL,
                    token TEXT NOT NULL UNIQUE,
                    created_at TEXT NOT NULL
                );",
            )
            .unwrap();
        for (github_id, username, token) in
            [(1_i64, "alice", "token-one"), (2_i64, "ALICE", "token-two")]
        {
            connection
                .execute(
                    "INSERT INTO users (id, github_id, github_username, token, created_at) \
                     VALUES (?, ?, ?, ?, ?)",
                    params![
                        Uuid::new_v4().to_string(),
                        github_id,
                        username,
                        token,
                        Utc::now().to_rfc3339()
                    ],
                )
                .unwrap();
        }
        let db = std::sync::Arc::new(std::sync::Mutex::new(connection));
        assert!(AuthService::new(local_config(), db).is_err());
    }

    #[test]
    fn test_register_local_user_rejects_a_static_user_collision() {
        let mut config = local_config();
        config.static_tokens = Some("ops:static-secret".to_string());
        let svc = make_service(config);
        svc.seed_static_tokens().unwrap();
        let rt = tokio::runtime::Runtime::new().unwrap();
        assert!(matches!(
            rt.block_on(svc.register_local_user("ops", None)),
            Err(AppError::Conflict(_))
        ));
        let mut headers = HeaderMap::new();
        headers.insert("authorization", "Bearer static-secret".parse().unwrap());
        assert!(svc.authenticate(&headers).is_ok());
    }

    #[test]
    fn test_register_local_user_rejects_empty() {
        let svc = make_service(local_config());
        let rt = tokio::runtime::Runtime::new().unwrap();
        assert!(rt.block_on(svc.register_local_user("", None)).is_err());
    }

    #[test]
    fn test_register_local_user_rejects_bad_chars() {
        let svc = make_service(local_config());
        let rt = tokio::runtime::Runtime::new().unwrap();
        assert!(rt
            .block_on(svc.register_local_user("alice@example.com", None))
            .is_err());
    }

    #[test]
    fn test_register_local_user_rejects_bad_namespace_as_invalid_input() {
        let svc = make_service(local_config());
        let rt = tokio::runtime::Runtime::new().unwrap();
        assert!(matches!(
            rt.block_on(svc.register_local_user("alice", Some("team one"))),
            Err(AppError::InvalidInput(_))
        ));
    }

    // -- static token seeding ----------------------------------------------

    #[test]
    fn test_seed_static_tokens() {
        let mut cfg = local_config();
        cfg.static_tokens = Some("alice:mytoken123".to_string());
        let svc = make_service(cfg);
        svc.seed_static_tokens().unwrap();

        let mut headers = HeaderMap::new();
        headers.insert("authorization", "Bearer mytoken123".parse().unwrap());
        let user_id = svc.authenticate(&headers).unwrap();
        assert_eq!(svc.get_user_namespace(user_id).unwrap(), None);
    }

    #[test]
    fn admin_key_is_not_accepted_as_a_bearer_token() {
        let svc = make_service(local_config());
        let mut headers = HeaderMap::new();
        headers.insert("authorization", "Bearer test_admin_key".parse().unwrap());
        assert!(matches!(
            svc.authenticate(&headers),
            Err(AppError::Unauthorized)
        ));
    }

    #[test]
    fn test_seed_static_tokens_from_file() {
        let mut file = NamedTempFile::new().unwrap();
        use std::io::Write;
        writeln!(file, "# comment").unwrap();
        writeln!(file, "fileuser:filetoken456").unwrap();

        let mut cfg = local_config();
        cfg.static_tokens_file = Some(file.path().to_str().unwrap().to_string());
        let svc = make_service(cfg);
        svc.seed_static_tokens().unwrap();

        let mut headers = HeaderMap::new();
        headers.insert("authorization", "Bearer filetoken456".parse().unwrap());
        assert!(svc.authenticate(&headers).is_ok());
    }

    #[test]
    fn static_token_seeding_is_all_or_nothing_across_late_conflicts_and_restart() {
        let directory = tempfile::tempdir().unwrap();
        let database_url = directory
            .path()
            .join("static-seeding.db")
            .to_string_lossy()
            .into_owned();

        let mut initial = local_config();
        initial.database_url = database_url.clone();
        initial.local_registration_enabled = false;
        initial.static_tokens = Some("existing-user:correct-token".to_string());
        let initial_service = make_service(initial);
        initial_service.seed_static_tokens().unwrap();
        drop(initial_service);

        let mut conflicting = local_config();
        conflicting.database_url = database_url.clone();
        conflicting.local_registration_enabled = false;
        conflicting.static_tokens =
            Some("new-user:new-token,existing-user:wrong-token".to_string());
        let conflicting_service = make_service(conflicting);
        assert!(matches!(
            conflicting_service.seed_static_tokens(),
            Err(AppError::Conflict(_))
        ));
        let mut new_headers = HeaderMap::new();
        new_headers.insert("authorization", "Bearer new-token".parse().unwrap());
        assert!(matches!(
            conflicting_service.authenticate(&new_headers),
            Err(AppError::Unauthorized)
        ));
        let new_rows: i64 = conflicting_service
            .db
            .lock()
            .unwrap()
            .query_row(
                "SELECT COUNT(*) FROM users WHERE github_username = 'new-user'",
                [],
                |row| row.get(0),
            )
            .unwrap();
        assert_eq!(new_rows, 0);
        drop(conflicting_service);

        let mut restarted = local_config();
        restarted.database_url = database_url;
        restarted.local_registration_enabled = false;
        let restarted_service = make_service(restarted);
        assert!(matches!(
            restarted_service.authenticate(&new_headers),
            Err(AppError::Unauthorized)
        ));
        let mut existing_headers = HeaderMap::new();
        existing_headers.insert("authorization", "Bearer correct-token".parse().unwrap());
        assert!(restarted_service.authenticate(&existing_headers).is_ok());
    }

    #[test]
    fn static_token_seeding_rejects_legacy_hash_and_multirow_matches() {
        for multiple_matches in [false, true] {
            let directory = tempfile::tempdir().unwrap();
            let database_url = directory
                .path()
                .join("legacy-static.db")
                .to_string_lossy()
                .into_owned();
            let mut base = local_config();
            base.database_url = database_url.clone();
            base.local_registration_enabled = false;
            let base_service = make_service(base);
            {
                let conn = base_service.db.lock().unwrap();
                conn.execute(
                    "INSERT INTO users (id, github_id, github_username, token, created_at) \
                     VALUES (?, ?, ?, ?, ?)",
                    params![
                        Uuid::new_v4().to_string(),
                        username_to_local_id("target-user") as i64,
                        "different-user",
                        if multiple_matches {
                            "different-token"
                        } else {
                            "target-token"
                        },
                        Utc::now().to_rfc3339()
                    ],
                )
                .unwrap();
                if multiple_matches {
                    conn.execute(
                        "INSERT INTO users (id, github_id, github_username, token, created_at) \
                         VALUES (?, ?, ?, ?, ?)",
                        params![
                            Uuid::new_v4().to_string(),
                            1234_i64,
                            "target-user",
                            "target-token",
                            Utc::now().to_rfc3339()
                        ],
                    )
                    .unwrap();
                }
            }
            drop(base_service);

            let mut configured = local_config();
            configured.database_url = database_url;
            configured.local_registration_enabled = false;
            configured.static_tokens = Some("target-user:target-token".to_string());
            let configured_service = make_service(configured);
            assert!(matches!(
                configured_service.seed_static_tokens(),
                Err(AppError::Conflict(_))
            ));
        }
    }

    #[test]
    fn checked_static_token_seeding_rejects_an_unreadable_configured_file() {
        let directory = tempfile::tempdir().unwrap();
        let mut cfg = local_config();
        cfg.static_tokens_file = Some(
            directory
                .path()
                .join("missing.tokens")
                .to_string_lossy()
                .into_owned(),
        );
        let svc = make_service(cfg);
        assert!(matches!(
            svc.seed_static_tokens(),
            Err(AppError::Internal(_))
        ));
    }

    #[test]
    fn legacy_migration_and_mode_switches_activate_only_proven_identity_sources() {
        let connection = Connection::open_in_memory().unwrap();
        connection
            .execute_batch(
                "CREATE TABLE users (
                    id TEXT PRIMARY KEY,
                    github_id INTEGER NOT NULL UNIQUE,
                    github_username TEXT NOT NULL,
                    token TEXT NOT NULL UNIQUE,
                    created_at TEXT NOT NULL
                );",
            )
            .unwrap();
        let oauth_user_id = Uuid::new_v4();
        let local_user_id = Uuid::new_v4();
        connection
            .execute(
                "INSERT INTO users (id, github_id, github_username, token, created_at) \
                 VALUES (?, ?, ?, ?, ?)",
                params![
                    oauth_user_id.to_string(),
                    42_i64,
                    "octoadmin",
                    "legacy-oauth-token",
                    Utc::now().to_rfc3339()
                ],
            )
            .unwrap();
        connection
            .execute(
                "INSERT INTO users (id, github_id, github_username, token, created_at) \
                 VALUES (?, ?, ?, ?, ?)",
                params![
                    local_user_id.to_string(),
                    username_to_local_id("local-user") as i64,
                    "local-user",
                    "legacy-local-token",
                    Utc::now().to_rfc3339()
                ],
            )
            .unwrap();
        let db: crate::store::DbConn = Arc::new(Mutex::new(connection));

        let oauth_service = AuthService::new(github_config(), db.clone()).unwrap();
        assert_eq!(
            oauth_service
                .authenticate(&bearer_headers("legacy-oauth-token"))
                .unwrap(),
            oauth_user_id
        );
        assert!(oauth_service
            .is_oauth_user(oauth_user_id, "OCTOADMIN")
            .unwrap());
        assert!(matches!(
            oauth_service.authenticate(&bearer_headers("legacy-local-token")),
            Err(AppError::Unauthorized)
        ));
        drop(oauth_service);

        let mut local = local_config();
        local.local_registration_enabled = false;
        let local_service = AuthService::new(local, db).unwrap();
        assert_eq!(
            local_service
                .authenticate(&bearer_headers("legacy-local-token"))
                .unwrap(),
            local_user_id
        );
        assert!(matches!(
            local_service.authenticate(&bearer_headers("legacy-oauth-token")),
            Err(AppError::Unauthorized)
        ));
    }

    #[test]
    fn oauth_login_promotes_only_a_proven_bootstrap_identity_and_rotates_its_token() {
        let directory = tempfile::tempdir().unwrap();
        let database_url = directory
            .path()
            .join("identity-promotion.db")
            .to_string_lossy()
            .into_owned();

        let mut bootstrap = local_config();
        bootstrap.database_url = database_url.clone();
        bootstrap.local_registration_enabled = false;
        bootstrap.static_tokens = Some("octoadmin:stale-static-token".to_string());
        let bootstrap_service = make_service(bootstrap);
        bootstrap_service.seed_static_tokens().unwrap();
        let bootstrap_user_id = bootstrap_service
            .authenticate(&bearer_headers("stale-static-token"))
            .unwrap();
        drop(bootstrap_service);

        let mut oauth = github_config();
        oauth.database_url = database_url.clone();
        oauth.admin_username = Some("octoadmin".to_string());
        let oauth_service = make_service(oauth);
        assert!(matches!(
            oauth_service.authenticate(&bearer_headers("stale-static-token")),
            Err(AppError::Unauthorized)
        ));
        assert!(!oauth_service
            .is_oauth_user(bootstrap_user_id, "octoadmin")
            .unwrap());

        let runtime = tokio::runtime::Runtime::new().unwrap();
        let promoted = runtime
            .block_on(oauth_service.create_or_get_user(GitHubUser {
                id: 867_5309,
                login: "OctoAdmin".to_string(),
            }))
            .unwrap();
        assert_eq!(promoted.id, bootstrap_user_id);
        assert_ne!(promoted.token, "stale-static-token");
        assert_eq!(
            oauth_service
                .authenticate(&bearer_headers(&promoted.token))
                .unwrap(),
            bootstrap_user_id
        );
        assert!(oauth_service
            .is_oauth_user(bootstrap_user_id, "octoadmin")
            .unwrap());
        assert!(matches!(
            oauth_service.authenticate(&bearer_headers("stale-static-token")),
            Err(AppError::Unauthorized)
        ));
        drop(oauth_service);

        let mut local = local_config();
        local.database_url = database_url;
        local.local_registration_enabled = false;
        let local_service = make_service(local);
        assert!(matches!(
            local_service.authenticate(&bearer_headers(&promoted.token)),
            Err(AppError::Unauthorized)
        ));
    }

    #[test]
    fn oauth_login_updates_the_exact_identity_but_rejects_same_name_id_conflicts() {
        let service = make_service(github_config());
        let runtime = tokio::runtime::Runtime::new().unwrap();
        let created = runtime
            .block_on(service.create_or_get_user(GitHubUser {
                id: 1001,
                login: "old-name".to_string(),
            }))
            .unwrap();
        let renamed = runtime
            .block_on(service.create_or_get_user(GitHubUser {
                id: 1001,
                login: "new-name".to_string(),
            }))
            .unwrap();
        assert_eq!(renamed.id, created.id);
        assert_ne!(renamed.token, created.token);
        assert_eq!(renamed.github_username, "new-name");

        assert!(matches!(
            runtime.block_on(service.create_or_get_user(GitHubUser {
                id: 2002,
                login: "NEW-NAME".to_string(),
            })),
            Err(AppError::Conflict(_))
        ));
        assert!(matches!(
            service.authenticate(&bearer_headers(&created.token)),
            Err(AppError::Unauthorized)
        ));
        assert_eq!(
            service
                .authenticate(&bearer_headers(&renamed.token))
                .unwrap(),
            created.id
        );
    }

    #[test]
    fn oauth_login_rejects_ids_outside_sqlites_supported_range() {
        let service = make_service(github_config());
        let runtime = tokio::runtime::Runtime::new().unwrap();
        assert!(matches!(
            runtime.block_on(service.create_or_get_user(GitHubUser {
                id: u64::MAX,
                login: "outside-range".to_string(),
            })),
            Err(AppError::InvalidInput(_))
        ));
    }

    // -- github_auth_url with optional creds --------------------------------

    #[test]
    fn test_github_auth_url_with_creds() {
        let svc = make_service(github_config());
        let (url, state) = svc.github_auth_url().unwrap();
        assert!(url.contains("client_id=test_client_id"));
        assert!(url.contains(&format!("state={state}")));
    }

    #[test]
    fn test_github_auth_url_without_creds() {
        let svc = make_service(local_config());
        let (url, _) = svc.github_auth_url().unwrap();
        assert!(url.contains("https://github.com/login/oauth/authorize"));
    }

    #[test]
    fn oauth_state_is_cookie_bound_single_use_and_rejects_replay() {
        let svc = make_service(github_config());
        let (_, state) = svc.github_auth_url().unwrap();

        assert!(matches!(
            svc.consume_oauth_state(&state, Some("different-state")),
            Err(AppError::InvalidInput(_))
        ));
        svc.consume_oauth_state(&state, Some(&state)).unwrap();
        assert!(matches!(
            svc.consume_oauth_state(&state, Some(&state)),
            Err(AppError::InvalidInput(_))
        ));
    }

    #[test]
    fn oauth_state_rejects_missing_cookie_and_expiry() {
        let svc = make_service(github_config());
        let (_, missing_cookie_state) = svc.github_auth_url().unwrap();
        assert!(matches!(
            svc.consume_oauth_state(&missing_cookie_state, None),
            Err(AppError::InvalidInput(_))
        ));

        let expired_state = "expired-state".to_string();
        svc.oauth_states.lock().unwrap().insert(
            expired_state.clone(),
            Instant::now() - Duration::from_secs(1),
        );
        assert!(matches!(
            svc.consume_oauth_state(&expired_state, Some(&expired_state)),
            Err(AppError::InvalidInput(_))
        ));
    }

    #[test]
    fn callback_location_contains_only_one_time_handoff_code() {
        let config = github_config();
        let svc = make_service(config.clone());
        let api_token = "api-bearer-secret+/=";
        let exchange_code = svc
            .issue_oauth_handoff(AuthTokenResponse {
                token: api_token.to_string(),
                user_id: Uuid::new_v4(),
                github_username: "sensitive-user".to_string(),
                namespace: Some("sensitive-namespace".to_string()),
            })
            .unwrap();

        let response = no_store(
            dashboard_redirect(&config, &exchange_code)
                .unwrap()
                .into_response(),
        );
        assert_eq!(response.status(), axum::http::StatusCode::SEE_OTHER);
        assert_eq!(
            response
                .headers()
                .get(header::CACHE_CONTROL)
                .and_then(|value| value.to_str().ok()),
            Some("no-store")
        );
        let location = response
            .headers()
            .get(header::LOCATION)
            .unwrap()
            .to_str()
            .unwrap();
        assert!(location.starts_with("http://localhost:4173/dashboard.html#exchange_code="));
        assert!(location.contains("&issuer=http%3A%2F%2Flocalhost%3A3000"));
        let encoded_api_token = urlencoding::encode(api_token);
        for forbidden in [
            api_token,
            encoded_api_token.as_ref(),
            "token=",
            "username=",
            "user_id=",
            "sensitive-user",
        ] {
            assert!(!location.contains(forbidden), "Location leaked {forbidden}");
        }

        let handoff = svc.consume_oauth_handoff(&exchange_code).unwrap();
        assert_eq!(handoff.token, api_token);
        assert!(matches!(
            svc.consume_oauth_handoff(&exchange_code),
            Err(AppError::InvalidInput(_))
        ));

        svc.oauth_handoffs.lock().unwrap().insert(
            "expired-exchange".to_string(),
            OAuthHandoff {
                response: AuthTokenResponse {
                    token: "expired-token".to_string(),
                    user_id: Uuid::new_v4(),
                    github_username: "expired-user".to_string(),
                    namespace: None,
                },
                expires_at: Instant::now() - Duration::from_secs(1),
            },
        );
        assert!(matches!(
            svc.consume_oauth_handoff("expired-exchange"),
            Err(AppError::InvalidInput(_))
        ));
    }

    #[test]
    fn oauth_state_cookie_parser_finds_the_host_only_cookie() {
        let set_cookie = oauth_state_cookie("state-value");
        for required in [
            "__Host-octostore-oauth-state=state-value",
            "Path=/",
            "HttpOnly",
            "Secure",
            "SameSite=Lax",
        ] {
            assert!(set_cookie.contains(required));
        }

        let headers = HeaderMap::from_iter([(
            header::COOKIE,
            HeaderValue::from_static("other=x; __Host-octostore-oauth-state=state-value"),
        )]);
        assert_eq!(
            oauth_state_from_headers(&headers).as_deref(),
            Some("state-value")
        );
    }

    // -- existing tests (unchanged) ----------------------------------------

    #[test]
    fn test_authenticate_valid_token() {
        let svc = make_service(local_config());
        let rt = tokio::runtime::Runtime::new().unwrap();
        let resp = rt
            .block_on(svc.register_local_user("testuser", None))
            .unwrap();

        let mut headers = HeaderMap::new();
        headers.insert(
            "authorization",
            format!("Bearer {}", resp.token).parse().unwrap(),
        );
        assert!(svc.authenticate(&headers).is_ok());
    }

    #[test]
    fn test_authenticate_invalid_token() {
        let svc = make_service(local_config());
        let mut headers = HeaderMap::new();
        headers.insert("authorization", "Bearer invalid".parse().unwrap());
        assert!(matches!(
            svc.authenticate(&headers),
            Err(AppError::Unauthorized)
        ));
    }

    #[test]
    fn test_authenticate_missing_header() {
        let svc = make_service(local_config());
        assert!(matches!(
            svc.authenticate(&HeaderMap::new()),
            Err(AppError::MissingAuth)
        ));
    }

    #[test]
    fn synthetic_admin_never_becomes_a_bearer_user_before_or_after_restart() {
        let database = NamedTempFile::new().unwrap();
        let mut config = local_config();
        config.database_url = database.path().to_string_lossy().to_string();

        let service = make_service(config.clone());
        let admin_headers = HeaderMap::from_iter([(
            "x-admin-key".parse().unwrap(),
            HeaderValue::from_static("test_admin_key"),
        )]);
        assert_eq!(service.authenticate(&admin_headers).unwrap(), Uuid::nil());

        let legacy_bearer = HeaderMap::from_iter([(
            header::AUTHORIZATION,
            HeaderValue::from_static("Bearer admin-internal-token"),
        )]);
        assert!(matches!(
            service.authenticate(&legacy_bearer),
            Err(AppError::Unauthorized)
        ));
        assert_eq!(
            service
                .db
                .lock()
                .unwrap()
                .query_row(
                    "SELECT COUNT(*) FROM users WHERE id = ?",
                    params![Uuid::nil().to_string()],
                    |row| row.get::<_, u64>(0),
                )
                .unwrap(),
            0
        );

        service
            .db
            .lock()
            .unwrap()
            .execute(
                "INSERT INTO users (id, github_id, github_username, token, created_at) VALUES (?, ?, ?, ?, ?)",
                params![
                    Uuid::nil().to_string(),
                    0,
                    "legacy-admin",
                    "admin-internal-token",
                    Utc::now().to_rfc3339(),
                ],
            )
            .unwrap();
        let runtime = tokio::runtime::Runtime::new().unwrap();
        assert!(matches!(
            runtime.block_on(service.rotate_token("admin-internal-token")),
            Err(AppError::Unauthorized)
        ));
        assert!(matches!(
            service.authenticate(&legacy_bearer),
            Err(AppError::Unauthorized)
        ));
        drop(service);

        let restarted = make_service(config);
        assert!(matches!(
            restarted.authenticate(&legacy_bearer),
            Err(AppError::Unauthorized)
        ));
        assert_eq!(
            restarted
                .db
                .lock()
                .unwrap()
                .query_row(
                    "SELECT COUNT(*) FROM users WHERE id = ?",
                    params![Uuid::nil().to_string()],
                    |row| row.get::<_, u64>(0),
                )
                .unwrap(),
            0
        );
    }

    #[test]
    fn test_fencing_counter() {
        let svc = make_service(local_config());
        assert_eq!(svc.load_fencing_counter().unwrap(), 0);
        svc.save_fencing_counter(42).unwrap();
        assert_eq!(svc.load_fencing_counter().unwrap(), 42);
    }

    #[test]
    fn test_auth_service_new_memory() {
        let cfg = local_config();
        let conn = Connection::open(&cfg.database_url).unwrap();
        let db: crate::store::DbConn = std::sync::Arc::new(std::sync::Mutex::new(conn));
        let svc = AuthService::new(cfg, db);
        assert!(svc.is_ok());
    }

    #[test]
    fn test_parse_token_list_whitespace() {
        let pairs = parse_static_token_list(" alice : tok1 , bob : tok2 ", "test").unwrap();
        assert_eq!(
            pairs,
            vec![
                ("alice".to_string(), "tok1".to_string()),
                ("bob".to_string(), "tok2".to_string()),
            ]
        );
    }

    #[tokio::test]
    async fn test_rotate_static_token_is_forbidden_and_preserves_restart() {
        let tmp = NamedTempFile::new().unwrap();
        let mut cfg = local_config();
        cfg.database_url = tmp.path().to_str().unwrap().to_string();
        cfg.local_registration_enabled = false;
        cfg.static_tokens = Some("ops:static-secret-123".to_string());

        let svc = make_service(cfg.clone());
        svc.seed_static_tokens().unwrap();

        let err = svc.rotate_token("static-secret-123").await.unwrap_err();
        assert!(
            matches!(err, AppError::Forbidden(_)),
            "expected Forbidden when rotating a static token, got {err:?}"
        );

        // Re-seeding on restart must still succeed with the original static token intact.
        let restarted = make_service(cfg);
        restarted.seed_static_tokens().unwrap();
        assert!(restarted
            .authenticate(&bearer_headers("static-secret-123"))
            .is_ok());
    }

    #[tokio::test]
    async fn tokens_are_hashed_at_rest_and_legacy_plaintext_migrates_on_startup() {
        let tmp = NamedTempFile::new().unwrap();
        let mut cfg = local_config();
        cfg.database_url = tmp.path().to_str().unwrap().to_string();

        let svc = make_service(cfg.clone());
        let reg = svc
            .register_local_user("hashuser", Some("ns1"))
            .await
            .unwrap();
        let stored: String = svc
            .db
            .lock()
            .unwrap()
            .query_row(
                "SELECT token FROM users WHERE id = ?",
                params![reg.user_id.to_string()],
                |r| r.get(0),
            )
            .unwrap();
        assert!(
            stored.starts_with("sha256:"),
            "expected hashed token at rest"
        );
        assert_ne!(stored, reg.token);
        // Sending the literal DB hash as a Bearer token must be rejected.
        assert!(matches!(
            svc.authenticate(&bearer_headers(&stored)),
            Err(AppError::Unauthorized)
        ));
        assert_eq!(
            svc.authenticate(&bearer_headers(&reg.token)).unwrap(),
            reg.user_id
        );

        // Insert a legacy plaintext local user directly and verify startup migrates it.
        let legacy_id = Uuid::new_v4();
        svc.db
            .lock()
            .unwrap()
            .execute(
                "INSERT INTO users (id, github_id, github_username, token, identity_source, created_at) \
                 VALUES (?, ?, ?, ?, 'local', ?)",
                params![
                    legacy_id.to_string(),
                    username_to_local_id("legacyplain") as i64,
                    "legacyplain",
                    "raw-legacy-secret",
                    Utc::now().to_rfc3339()
                ],
            )
            .unwrap();
        drop(svc);

        let restarted = make_service(cfg);
        let migrated: String = restarted
            .db
            .lock()
            .unwrap()
            .query_row(
                "SELECT token FROM users WHERE id = ?",
                params![legacy_id.to_string()],
                |r| r.get(0),
            )
            .unwrap();
        assert!(migrated.starts_with("sha256:"));
        assert_eq!(
            restarted
                .authenticate(&bearer_headers("raw-legacy-secret"))
                .unwrap(),
            legacy_id
        );
        assert!(matches!(
            restarted.authenticate(&bearer_headers(&migrated)),
            Err(AppError::Unauthorized)
        ));
    }

    #[test]
    fn invalid_bearer_attempts_are_rate_limited_per_client_ip() {
        let svc = make_service(local_config());
        let mut headers = bearer_headers("wrong-token");
        headers.insert("x-forwarded-for", HeaderValue::from_static("198.51.100.42"));
        for _ in 0..INVALID_AUTH_MAX_ATTEMPTS {
            assert!(matches!(
                svc.authenticate(&headers),
                Err(AppError::Unauthorized)
            ));
        }
        assert!(matches!(
            svc.authenticate(&headers),
            Err(AppError::RateLimited { .. })
        ));
        // A different IP is unaffected.
        let mut other = bearer_headers("wrong-token");
        other.insert("x-forwarded-for", HeaderValue::from_static("198.51.100.99"));
        assert!(matches!(
            svc.authenticate(&other),
            Err(AppError::Unauthorized)
        ));
    }

    #[tokio::test]
    async fn ed25519_agent_provisioning_and_human_claim_lifecycle() {
        use ring::rand::SystemRandom;
        use ring::signature::{Ed25519KeyPair, KeyPair};

        let svc = make_service(local_config());
        let rng = SystemRandom::new();
        let pkcs8 = Ed25519KeyPair::generate_pkcs8(&rng).unwrap();
        let keypair = Ed25519KeyPair::from_pkcs8(pkcs8.as_ref()).unwrap();
        let pk_b64 =
            base64::engine::general_purpose::STANDARD.encode(keypair.public_key().as_ref());
        let ts = Utc::now().timestamp();
        let msg = format!("octostore-agent-v1:{pk_b64}:{ts}");
        let sig_b64 =
            base64::engine::general_purpose::STANDARD.encode(keypair.sign(msg.as_bytes()).as_ref());

        // Bad signature rejected 401.
        let bad_req = AgentProvisionRequest {
            public_key: pk_b64.clone(),
            timestamp_unix: ts,
            signature: base64::engine::general_purpose::STANDARD.encode([0u8; 64]),
            client: Some("claude-code".to_string()),
        };
        assert!(matches!(
            svc.provision_agent_identity(&bad_req),
            Err(AppError::Unauthorized)
        ));

        // Stale timestamp rejected 400.
        let stale_ts = ts - 600;
        let stale_msg = format!("octostore-agent-v1:{pk_b64}:{stale_ts}");
        let stale_sig = base64::engine::general_purpose::STANDARD
            .encode(keypair.sign(stale_msg.as_bytes()).as_ref());
        assert!(matches!(
            svc.provision_agent_identity(&AgentProvisionRequest {
                public_key: pk_b64.clone(),
                timestamp_unix: stale_ts,
                signature: stale_sig,
                client: None,
            }),
            Err(AppError::InvalidInput(_))
        ));

        // Valid provision creates namespace + claim URL + 32-lock unclaimed cap.
        let (created_new, first) = svc
            .provision_agent_identity(&AgentProvisionRequest {
                public_key: pk_b64.clone(),
                timestamp_unix: ts,
                signature: sig_b64.clone(),
                client: Some("claude-code".to_string()),
            })
            .unwrap();
        assert!(created_new);
        assert!(first.namespace.starts_with("agent-"));
        assert!(!first.claimed);
        assert_eq!(first.max_active_locks, UNCLAIMED_AGENT_MAX_LOCKS);
        assert_eq!(
            svc.authenticate(&bearer_headers(&first.token)).unwrap(),
            first.agent_id
        );
        assert_eq!(
            svc.get_user_namespace(first.agent_id).unwrap().as_deref(),
            Some(first.namespace.as_str())
        );

        // Idempotent re-auth rotates token and preserves namespace.
        let (created_second, second) = svc
            .provision_agent_identity(&AgentProvisionRequest {
                public_key: pk_b64,
                timestamp_unix: ts,
                signature: sig_b64,
                client: Some("claude-code".to_string()),
            })
            .unwrap();
        assert!(!created_second);
        assert_eq!(second.agent_id, first.agent_id);
        assert_eq!(second.namespace, first.namespace);
        assert_ne!(second.token, first.token);
        assert!(svc.authenticate(&bearer_headers(&first.token)).is_err());
        assert_eq!(
            svc.authenticate(&bearer_headers(&second.token)).unwrap(),
            second.agent_id
        );

        let claim_url = second.claim_url.expect("unclaimed agent gets claim_url");
        let code = claim_url.split("#code=").nth(1).unwrap();
        let preview = svc.get_agent_claim_status(code).unwrap();
        assert_eq!(preview.namespace, second.namespace);
        assert!(!preview.claimed);

        // Agent cannot claim itself.
        assert!(matches!(
            svc.claim_agent_identity(second.agent_id, code),
            Err(AppError::Forbidden(_))
        ));

        // Human claims the namespace, lifting unclaimed cap and rotating token.
        let human = svc.register_local_user("humanowner", None).await.unwrap();
        let claimed = svc.claim_agent_identity(human.user_id, code).unwrap();
        assert_eq!(claimed.namespace, second.namespace);
        assert_eq!(claimed.claimed_by, "humanowner");
        assert_ne!(claimed.token, second.token);
        assert_eq!(svc.get_user_max_active_locks(second.agent_id, 100), 100);
        assert_eq!(
            svc.authenticate(&bearer_headers(&claimed.token)).unwrap(),
            second.agent_id
        );

        // Second claim attempt is rejected.
        assert!(matches!(
            svc.claim_agent_identity(human.user_id, code),
            Err(AppError::Conflict(_))
        ));
    }
}
