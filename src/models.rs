use chrono::{DateTime, Utc};
use serde::{Deserialize, Serialize};
use uuid::Uuid;

use crate::error::{AppError, Result};

#[derive(Debug, Clone, Serialize, Deserialize)]
pub struct User {
    pub id: Uuid,
    pub github_id: u64,
    pub github_username: String,
    pub token: String,
    pub namespace: Option<String>,
    pub created_at: DateTime<Utc>,
}

/// A held distributed lock with its ownership and expiry metadata.
#[derive(Debug, Clone, Serialize)]
pub struct Lock {
    pub name: String,
    pub holder_id: Uuid,
    pub lease_id: Uuid,
    pub fencing_token: u64,
    pub expires_at: DateTime<Utc>,
    pub metadata: Option<String>,
    pub acquired_at: DateTime<Utc>,
    #[serde(skip_serializing_if = "Option::is_none")]
    pub session_id: Option<Uuid>,
    pub ephemeral: bool,
    pub lock_delay_seconds: u32,
}

#[derive(Debug, Clone, Serialize, Deserialize)]
#[serde(rename_all = "lowercase")]
pub enum LockEventType {
    Acquired,
    Released,
    Renewed,
    Expired,
}

#[derive(Debug, Clone, Serialize)]
pub struct LockEvent {
    pub event: LockEventType,
    pub lock_name: String,
    #[serde(skip_serializing_if = "Option::is_none")]
    pub lock: Option<Lock>,
    pub timestamp: DateTime<Utc>,
}

/// Public lock-watch signal. This deliberately omits lease, session, holder,
/// metadata, and other capabilities carried by the internal webhook event.
#[derive(Debug, Clone, Serialize)]
pub struct LockWatchEvent {
    pub event: LockEventType,
    pub lock_name: String,
    #[serde(skip_serializing_if = "Option::is_none")]
    pub fencing_token: Option<u64>,
    #[serde(skip_serializing_if = "Option::is_none")]
    pub expires_at: Option<DateTime<Utc>>,
    pub observed_at: DateTime<Utc>,
}

impl From<LockEvent> for LockWatchEvent {
    fn from(event: LockEvent) -> Self {
        let (fencing_token, expires_at) = if matches!(
            &event.event,
            LockEventType::Acquired | LockEventType::Renewed
        ) {
            event
                .lock
                .as_ref()
                .map(|lock| (Some(lock.fencing_token), Some(lock.expires_at)))
                .unwrap_or((None, None))
        } else {
            (None, None)
        };
        Self {
            event: event.event,
            lock_name: event.lock_name,
            fencing_token,
            expires_at,
            observed_at: event.timestamp,
        }
    }
}

#[derive(Debug, Clone, Serialize, Deserialize, PartialEq, Eq)]
pub struct LockAcl {
    pub acquire: Vec<String>,
}

#[derive(Debug, Deserialize)]
pub struct AcquireLockRequest {
    pub ttl_seconds: Option<u32>,
    pub metadata: Option<String>,
    pub session_id: Option<Uuid>,
    pub ephemeral: Option<bool>,
    pub lock_delay_seconds: Option<u32>,
    pub acl: Option<LockAcl>,
    #[serde(default)]
    pub max_holders: Option<u32>,
}

#[derive(Debug, Deserialize)]
pub struct UpdateLockAclRequest {
    pub acl: LockAcl,
}

#[derive(Debug, Serialize)]
pub struct UpdateLockAclResponse {
    pub name: String,
    pub acl: LockAcl,
}

#[derive(Debug, Serialize, Deserialize)]
#[serde(tag = "status")]
pub enum AcquireLockResponse {
    #[serde(rename = "acquired")]
    Acquired {
        lease_id: Uuid,
        fencing_token: u64,
        expires_at: DateTime<Utc>,
        renew_after_ms: u64,
        metadata: Option<String>,
        #[serde(default, skip_serializing_if = "Option::is_none")]
        max_holders: Option<u32>,
        #[serde(default, skip_serializing_if = "Option::is_none")]
        active_holders: Option<usize>,
    },
    #[serde(rename = "held")]
    Held {
        holder_id: uuid::Uuid,
        expires_at: DateTime<Utc>,
        retry_after_ms: u64,
        metadata: Option<String>,
        #[serde(default, skip_serializing_if = "Option::is_none")]
        max_holders: Option<u32>,
        #[serde(default, skip_serializing_if = "Option::is_none")]
        active_holders: Option<usize>,
    },
    #[serde(rename = "delayed")]
    Delayed {
        available_at: DateTime<Utc>,
        lock_delay_seconds: u32,
        retry_after_ms: u64,
    },
}

#[derive(Debug, Deserialize)]
pub struct ReleaseLockRequest {
    pub lease_id: Uuid,
}

#[derive(Debug, Deserialize)]
pub struct RenewLockRequest {
    pub lease_id: Uuid,
    pub ttl_seconds: Option<u32>,
    #[serde(default)]
    pub metadata: Option<String>,
}

#[derive(Debug, Serialize, Deserialize)]
pub struct RenewLockResponse {
    pub lease_id: Uuid,
    pub expires_at: DateTime<Utc>,
    pub renew_after_ms: u64,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub metadata: Option<String>,
}

#[derive(Debug, Deserialize)]
pub struct HandoffLockRequest {
    pub lease_id: Uuid,
    #[serde(default)]
    pub to_user: Option<String>,
    #[serde(default)]
    pub ttl_seconds: Option<u32>,
    #[serde(default)]
    pub metadata: Option<String>,
}

#[derive(Debug, Serialize, Deserialize)]
pub struct HandoffLockResponse {
    pub name: String,
    pub lease_id: Uuid,
    pub fencing_token: u64,
    pub holder_id: Uuid,
    pub expires_at: DateTime<Utc>,
    pub renew_after_ms: u64,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub metadata: Option<String>,
}

#[derive(Debug, Deserialize)]
pub struct ClaimAnyLockRequest {
    pub names: Vec<String>,
    #[serde(default)]
    pub ttl_seconds: Option<u32>,
    #[serde(default)]
    pub metadata: Option<String>,
    #[serde(default)]
    pub session_id: Option<Uuid>,
    #[serde(default)]
    pub ephemeral: Option<bool>,
    #[serde(default)]
    pub lock_delay_seconds: Option<u32>,
}

#[derive(Debug, Serialize, Deserialize)]
#[serde(tag = "status")]
pub enum ClaimAnyLockResponse {
    #[serde(rename = "claimed")]
    Claimed {
        name: String,
        lease_id: Uuid,
        fencing_token: u64,
        expires_at: DateTime<Utc>,
        renew_after_ms: u64,
        metadata: Option<String>,
    },
    #[serde(rename = "all_held")]
    AllHeld { checked: usize, retry_after_ms: u64 },
}

/// One active slot in a counting semaphore (`max_holders >= 2`).
#[derive(Debug, Clone, Serialize)]
pub struct SemaphoreSlot {
    pub name: String,
    pub lease_id: Uuid,
    pub holder_id: Uuid,
    pub fencing_token: u64,
    pub max_holders: u32,
    pub expires_at: DateTime<Utc>,
    pub acquired_at: DateTime<Utc>,
    pub metadata: Option<String>,
    #[serde(skip_serializing_if = "Option::is_none")]
    pub session_id: Option<Uuid>,
    pub ephemeral: bool,
}

impl SemaphoreSlot {
    pub fn is_expired(&self) -> bool {
        Utc::now() > self.expires_at
    }
}

#[derive(Debug, Serialize, Deserialize)]
pub struct LockStatusResponse {
    pub name: String,
    pub status: String, // "free" or "held"
    pub holder_id: Option<Uuid>,
    pub fencing_token: u64,
    pub expires_at: Option<DateTime<Utc>>,
    pub metadata: Option<String>,
    #[serde(skip_serializing_if = "Option::is_none")]
    pub acl: Option<LockAcl>,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub max_holders: Option<u32>,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub active_holders: Option<usize>,
}

#[derive(Debug, Serialize)]
#[allow(dead_code)]
pub struct UserLocksResponse {
    pub locks: Vec<UserLockInfo>,
}

#[derive(Debug, Serialize)]
#[allow(dead_code)]
pub struct UserLockInfo {
    pub name: String,
    pub lease_id: Uuid,
    pub fencing_token: u64,
    pub expires_at: DateTime<Utc>,
    pub metadata: Option<String>,
}

#[derive(Debug, Serialize)]
pub struct ListLocksResponse {
    pub locks: Vec<LockStatusResponse>,
    pub total: usize,
    pub prefix: Option<String>,
}

#[derive(Debug, Serialize)]
pub struct AuthTokenResponse {
    pub token: String,
    pub user_id: Uuid,
    pub github_username: String,
    pub namespace: Option<String>,
}

#[derive(Debug, Deserialize)]
pub struct AgentProvisionRequest {
    pub public_key: String,
    pub timestamp_unix: i64,
    pub signature: String,
    #[serde(default)]
    pub client: Option<String>,
}

#[derive(Debug, Serialize, Deserialize)]
pub struct AgentProvisionResponse {
    pub agent_id: Uuid,
    pub namespace: String,
    pub token: String,
    pub fingerprint: String,
    pub claimed: bool,
    #[serde(skip_serializing_if = "Option::is_none")]
    pub claim_url: Option<String>,
    #[serde(skip_serializing_if = "Option::is_none")]
    pub claim_expires_at: Option<DateTime<Utc>>,
    pub max_active_locks: usize,
}

#[derive(Debug, Serialize, Deserialize)]
pub struct AgentClaimStatusResponse {
    pub namespace: String,
    pub fingerprint: String,
    pub client_name: String,
    pub claimed: bool,
    pub expires_at: DateTime<Utc>,
}

#[derive(Debug, Deserialize)]
pub struct AgentClaimRequest {
    pub code: String,
}

#[derive(Debug, Serialize, Deserialize)]
pub struct AgentClaimResponse {
    pub agent_id: Uuid,
    pub namespace: String,
    pub fingerprint: String,
    pub claimed_by: String,
    pub claimed_at: DateTime<Utc>,
    pub token: String,
}

#[derive(Debug, Deserialize, Clone)]
pub struct GitHubUser {
    pub id: u64,
    pub login: String,
}

#[derive(Debug, Deserialize)]
pub struct GitHubTokenResponse {
    pub access_token: String,
}

// ── Session models ──────────────────────────────────────────────────────

#[derive(Debug, Clone, Serialize, Deserialize)]
pub struct Session {
    pub id: Uuid,
    pub user_id: Uuid,
    pub ttl_seconds: u32,
    pub expires_at: DateTime<Utc>,
    pub created_at: DateTime<Utc>,
}

#[derive(Debug, Deserialize)]
pub struct CreateSessionRequest {
    pub ttl_seconds: Option<u32>,
}

#[derive(Debug, Serialize, Deserialize)]
pub struct CreateSessionResponse {
    pub session_id: Uuid,
    pub expires_at: DateTime<Utc>,
    pub keepalive_interval_secs: u32,
}

#[derive(Debug, Serialize, Deserialize)]
pub struct KeepAliveResponse {
    pub session_id: Uuid,
    pub expires_at: DateTime<Utc>,
}

#[derive(Debug, Serialize, Deserialize)]
pub struct SessionStatusResponse {
    pub session_id: Uuid,
    pub user_id: Uuid,
    pub expires_at: DateTime<Utc>,
    pub lock_count: usize,
    pub active: bool,
}

impl Session {
    pub fn is_expired(&self) -> bool {
        Utc::now() > self.expires_at
    }
}

impl Lock {
    pub fn is_expired(&self) -> bool {
        Utc::now() > self.expires_at
    }
}

// ── Webhook models ──────────────────────────────────────────────────────

#[derive(Debug, Clone, Serialize, Deserialize)]
pub struct Webhook {
    pub id: Uuid,
    pub user_id: Uuid,
    pub url: String,
    pub secret: Option<String>,
    pub events: Vec<String>,
    pub lock_pattern: Option<String>,
    pub created_at: DateTime<Utc>,
    pub active: bool,
}

#[derive(Debug, Deserialize)]
pub struct CreateWebhookRequest {
    pub url: String,
    pub secret: Option<String>,
    pub events: Option<Vec<String>>,
    pub lock_pattern: Option<String>,
}

#[derive(Debug, Serialize)]
pub struct WebhookResponse {
    pub id: Uuid,
    pub user_id: Uuid,
    pub url: String,
    pub secret: Option<String>,
    pub events: Vec<String>,
    pub lock_pattern: Option<String>,
    pub created_at: DateTime<Utc>,
    pub active: bool,
}

impl From<Webhook> for WebhookResponse {
    fn from(wh: Webhook) -> Self {
        Self {
            id: wh.id,
            user_id: wh.user_id,
            url: wh.url,
            secret: wh.secret.map(|_| "****".to_string()),
            events: wh.events,
            lock_pattern: wh.lock_pattern,
            created_at: wh.created_at,
            active: wh.active,
        }
    }
}

#[derive(Debug, Clone, Serialize)]
#[allow(dead_code)]
pub struct WebhookDelivery {
    pub webhook_id: Uuid,
    pub lock_name: String,
    pub event_type: String,
    pub payload: String,
    pub response_status: Option<u16>,
    pub delivered_at: DateTime<Utc>,
    pub success: bool,
}

/// Validates a lock name against length, character and path constraints.
///
/// Names must be 1–256 characters using alphanumeric characters, hyphens,
/// underscores, dots, and forward slashes (`/`) as path separators.
/// Each path component may be at most 64 characters.
/// Leading/trailing slashes, consecutive slashes, and `..` segments are
/// rejected.
pub fn validate_lock_name(name: &str) -> Result<()> {
    if name.is_empty() {
        return Err(AppError::InvalidLockName {
            reason: "Lock name cannot be empty".to_string(),
        });
    }

    if name.len() > 256 {
        return Err(AppError::InvalidLockName {
            reason: "Lock name cannot exceed 256 characters".to_string(),
        });
    }

    if name.starts_with('/') || name.ends_with('/') {
        return Err(AppError::InvalidLockName {
            reason: "Lock name cannot start or end with '/'".to_string(),
        });
    }

    if name.contains("//") {
        return Err(AppError::InvalidLockName {
            reason: "Lock name cannot contain consecutive slashes".to_string(),
        });
    }

    if name.split('/').any(|c| c == "..") {
        return Err(AppError::InvalidLockName {
            reason: "Lock name cannot contain '..' path segments".to_string(),
        });
    }

    if !name
        .chars()
        .all(|c| c.is_alphanumeric() || c == '-' || c == '_' || c == '.' || c == '/')
    {
        return Err(AppError::InvalidLockName {
            reason: "Lock name can only contain alphanumeric characters, hyphens, underscores, dots, and slashes"
                .to_string(),
        });
    }

    for component in name.split('/') {
        if component.len() > 64 {
            return Err(AppError::InvalidLockName {
                reason: "Lock name path components cannot exceed 64 characters".to_string(),
            });
        }
    }

    Ok(())
}

pub fn validate_ttl(ttl_seconds: u32) -> Result<()> {
    if ttl_seconds == 0 {
        return Err(AppError::InvalidTtl {
            reason: "TTL must be greater than 0".to_string(),
        });
    }

    if ttl_seconds > 3600 {
        return Err(AppError::InvalidTtl {
            reason: "TTL cannot exceed 3600 seconds (1 hour)".to_string(),
        });
    }

    Ok(())
}

pub fn validate_metadata(metadata: &Option<String>) -> Result<()> {
    if let Some(meta) = metadata {
        if meta.chars().count() > 1024 {
            return Err(AppError::InvalidInput(
                "Metadata cannot exceed 1024 characters".to_string(),
            ));
        }
    }
    Ok(())
}

pub fn validate_max_holders(max_holders: u32) -> Result<()> {
    if max_holders == 0 || max_holders > 1000 {
        return Err(AppError::InvalidInput(
            "max_holders must be between 1 and 1000".to_string(),
        ));
    }
    Ok(())
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::error::AppError;
    use chrono::{Duration, Utc};

    #[test]
    fn test_lock_is_expired() {
        let now = Utc::now();

        // Test expired lock
        let expired_lock = Lock {
            name: "test-lock".to_string(),
            holder_id: uuid::Uuid::new_v4(),
            lease_id: uuid::Uuid::new_v4(),
            fencing_token: 1,
            expires_at: now - Duration::minutes(1), // 1 minute ago
            metadata: None,
            acquired_at: now - Duration::minutes(5),
            session_id: None,
            ephemeral: false,
            lock_delay_seconds: 0,
        };
        assert!(expired_lock.is_expired());

        // Test non-expired lock
        let active_lock = Lock {
            name: "test-lock".to_string(),
            holder_id: uuid::Uuid::new_v4(),
            lease_id: uuid::Uuid::new_v4(),
            fencing_token: 2,
            expires_at: now + Duration::minutes(5), // 5 minutes from now
            metadata: Some("test metadata".to_string()),
            acquired_at: now,
            session_id: None,
            ephemeral: false,
            lock_delay_seconds: 0,
        };
        assert!(!active_lock.is_expired());

        // Test lock expiring right now (should be considered expired)
        let now_lock = Lock {
            name: "test-lock".to_string(),
            holder_id: uuid::Uuid::new_v4(),
            lease_id: uuid::Uuid::new_v4(),
            fencing_token: 3,
            expires_at: now,
            metadata: None,
            acquired_at: now - Duration::minutes(1),
            session_id: None,
            ephemeral: false,
            lock_delay_seconds: 0,
        };
        // This might be flaky due to timing, but should generally be expired
        // since some time has passed since we created 'now'
        assert!(now_lock.is_expired());
    }

    #[test]
    fn test_validate_lock_name() {
        // Valid lock names
        assert!(validate_lock_name("valid-name").is_ok());
        assert!(validate_lock_name("valid.name").is_ok());
        assert!(validate_lock_name("valid123").is_ok());
        assert!(validate_lock_name("a").is_ok());
        assert!(validate_lock_name("123").is_ok());
        assert!(validate_lock_name("test-lock-with-dashes").is_ok());
        assert!(validate_lock_name("test.lock.with.dots").is_ok());
        assert!(validate_lock_name("valid_name").is_ok());

        // Valid hierarchical lock names
        assert!(validate_lock_name("db/primary").is_ok());
        assert!(validate_lock_name("payments/stripe/webhook").is_ok());
        assert!(validate_lock_name("service/component/sub").is_ok());
        assert!(validate_lock_name("a/b/c/d").is_ok());

        // Invalid lock names - empty
        assert!(matches!(
            validate_lock_name("").unwrap_err(),
            AppError::InvalidLockName { reason } if reason == "Lock name cannot be empty"
        ));

        // Invalid lock names - too long
        let long_name = "a".repeat(257);
        assert!(matches!(
            validate_lock_name(&long_name).unwrap_err(),
            AppError::InvalidLockName { reason } if reason == "Lock name cannot exceed 256 characters"
        ));

        // Invalid lock names - invalid characters
        assert!(matches!(
            validate_lock_name("invalid name").unwrap_err(),
            AppError::InvalidLockName { .. }
        ));
        assert!(matches!(
            validate_lock_name("invalid@name").unwrap_err(),
            AppError::InvalidLockName { .. }
        ));

        // Invalid lock names - path traversal and slash rules
        assert!(matches!(
            validate_lock_name("/leading-slash").unwrap_err(),
            AppError::InvalidLockName { .. }
        ));
        assert!(matches!(
            validate_lock_name("trailing-slash/").unwrap_err(),
            AppError::InvalidLockName { .. }
        ));
        assert!(matches!(
            validate_lock_name("double//slash").unwrap_err(),
            AppError::InvalidLockName { .. }
        ));
        assert!(matches!(
            validate_lock_name("path/../traversal").unwrap_err(),
            AppError::InvalidLockName { .. }
        ));
        assert!(matches!(
            validate_lock_name("..").unwrap_err(),
            AppError::InvalidLockName { .. }
        ));

        // Invalid lock names - component too long
        let long_component = "a".repeat(65);
        assert!(matches!(
            validate_lock_name(&long_component).unwrap_err(),
            AppError::InvalidLockName { .. }
        ));
    }

    #[test]
    fn test_validate_ttl() {
        // Valid TTLs
        assert!(validate_ttl(1).is_ok());
        assert!(validate_ttl(60).is_ok());
        assert!(validate_ttl(3600).is_ok()); // 1 hour max

        // Invalid TTL - zero
        assert!(matches!(
            validate_ttl(0).unwrap_err(),
            AppError::InvalidTtl { reason } if reason == "TTL must be greater than 0"
        ));

        // Invalid TTL - too large
        assert!(matches!(
            validate_ttl(3601).unwrap_err(),
            AppError::InvalidTtl { reason } if reason == "TTL cannot exceed 3600 seconds (1 hour)"
        ));
        assert!(matches!(
            validate_ttl(7200).unwrap_err(),
            AppError::InvalidTtl { .. }
        ));
    }

    #[test]
    fn test_validate_metadata() {
        // Valid metadata
        assert!(validate_metadata(&None).is_ok());
        assert!(validate_metadata(&Some("".to_string())).is_ok());
        assert!(validate_metadata(&Some("short metadata".to_string())).is_ok());

        // Exactly 1024 Unicode characters should be OK.
        let max_metadata = "a".repeat(1024);
        assert!(validate_metadata(&Some(max_metadata)).is_ok());
        let max_unicode_metadata = "🦀".repeat(1024);
        assert!(validate_metadata(&Some(max_unicode_metadata)).is_ok());

        // Too long metadata
        let long_metadata = "a".repeat(1025);
        assert!(matches!(
            validate_metadata(&Some(long_metadata)).unwrap_err(),
            AppError::InvalidInput(msg) if msg == "Metadata cannot exceed 1024 characters"
        ));
        let long_unicode_metadata = "🦀".repeat(1025);
        assert!(validate_metadata(&Some(long_unicode_metadata)).is_err());
    }

    #[test]
    fn test_acquire_response_tags_correctly() {
        let acquired = AcquireLockResponse::Acquired {
            lease_id: uuid::Uuid::new_v4(),
            fencing_token: 42,
            expires_at: Utc::now(),
            renew_after_ms: 15_000,
            metadata: Some("test".to_string()),
            max_holders: None,
            active_holders: None,
        };
        let json = serde_json::to_string(&acquired).unwrap();
        assert!(
            json.contains("\"status\":\"acquired\""),
            "acquired variant must serialize with status=acquired"
        );

        let held = AcquireLockResponse::Held {
            holder_id: uuid::Uuid::new_v4(),
            expires_at: Utc::now(),
            retry_after_ms: 30_000,
            metadata: None,
            max_holders: None,
            active_holders: None,
        };
        let json = serde_json::to_string(&held).unwrap();
        assert!(
            json.contains("\"status\":\"held\""),
            "held variant must serialize with status=held"
        );
    }

    #[test]
    fn test_boundary_values() {
        assert!(
            validate_lock_name(&"a".repeat(64)).is_ok(),
            "64-char component should be valid"
        );
        assert!(
            validate_lock_name(&"a".repeat(65)).is_err(),
            "65-char component should be rejected"
        );
        assert!(
            validate_lock_name(&"a".repeat(256)).is_err(),
            "256-char single component should be rejected (>64)"
        );
        let name_256 = format!("{}/{}", "a".repeat(64), "b".repeat(64));
        assert!(
            validate_lock_name(&name_256).is_ok(),
            "multi-component name within limits should be valid"
        );
        assert!(validate_ttl(1).is_ok());
        assert!(validate_ttl(3600).is_ok());
        assert!(validate_ttl(3601).is_err());
        assert!(validate_metadata(&Some("a".repeat(1024))).is_ok());
        assert!(validate_metadata(&Some("a".repeat(1025))).is_err());
    }
}
