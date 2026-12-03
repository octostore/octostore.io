use crate::{
    cli::{
        client_builder_with_trust, parse_duration, read_token, resolve_server, validate_server,
        EXIT_ACQUIRE_TIMEOUT, EXIT_LOST, EXIT_SOFTWARE, EXIT_USAGE,
    },
    elections::CampaignResponse,
    models::{validate_lock_name, validate_max_holders, validate_metadata, AcquireLockResponse},
};
use chrono::{DateTime, Utc};
use clap::{Args, Subcommand};
use rand::Rng;
use reqwest::{Client, StatusCode};
use serde_json::{json, Value};
use std::{
    process::Stdio,
    time::{Duration, Instant},
};
use tokio::process::{Child, Command};
use uuid::Uuid;

const AUTHORITY_SAFETY_FRACTION: f64 = 0.8;
const MAX_SHUTDOWN_BUDGET: Duration = Duration::from_secs(2);
const MAX_RETRY_DELAY: Duration = Duration::from_secs(30);
const MIN_RETRY_DELAY: Duration = Duration::from_millis(100);

#[derive(Debug, Clone, Args)]
pub struct RunArgs {
    #[command(subcommand)]
    pub target: RunTarget,
}

#[derive(Debug, Clone, Subcommand)]
pub enum RunTarget {
    /// Lead a shared election room and supervise a child command while leader.
    Election(RunElectionArgs),
    /// Hold a lock (or counting semaphore slot) and supervise a child command while held.
    Lock(RunLockArgs),
}

#[derive(Debug, Clone, Args)]
pub struct RunElectionArgs {
    /// Shared election room ID created once outside the candidates.
    pub election_id: String,
    /// Stable identifier unique to this candidate process.
    #[arg(long)]
    pub candidate: String,
    /// Lease duration in seconds (5..=300).
    #[arg(long, default_value_t = 30)]
    pub ttl: u32,
    /// Stop waiting after this duration (e.g. 60, 60s, 2m); wait indefinitely when omitted.
    #[arg(long)]
    pub acquire_timeout: Option<String>,
    /// Seconds to wait after SIGTERM before SIGKILLing the child process group.
    #[arg(long, default_value_t = 2)]
    pub term_grace: u64,
    /// OctoStore authority. Overrides OCTOSTORE_URL.
    #[arg(long)]
    pub server: Option<String>,
    /// Permit credentials over cleartext HTTP to a non-loopback development server.
    #[arg(long)]
    pub allow_insecure_http: bool,
    /// Emit schema_version 1 JSONL lifecycle events to stdout.
    #[arg(long)]
    pub json: bool,
    /// Command and arguments to execute while holding leadership (after `--`).
    #[arg(last = true, required = true)]
    pub command: Vec<String>,
}

#[derive(Debug, Clone, Args)]
pub struct RunLockArgs {
    /// Stable lock name derived from durable work identity.
    pub name: String,
    /// Lease duration in seconds (1..=3600).
    #[arg(long, default_value_t = 120)]
    pub ttl: u32,
    /// Optional counting semaphore concurrency limit (1 = exclusive mutex, 2..=1000 = semaphore).
    #[arg(long, default_value_t = 1)]
    pub max_holders: u32,
    /// Optional metadata attached to the lease (up to 1024 characters).
    #[arg(long)]
    pub metadata: Option<String>,
    /// Stop waiting after this duration (e.g. 60, 60s, 2m); wait indefinitely when omitted.
    #[arg(long)]
    pub acquire_timeout: Option<String>,
    /// Seconds to wait after SIGTERM before SIGKILLing the child process group.
    #[arg(long, default_value_t = 2)]
    pub term_grace: u64,
    /// OctoStore authority. Overrides OCTOSTORE_URL.
    #[arg(long)]
    pub server: Option<String>,
    /// Permit credentials over cleartext HTTP to a non-loopback development server.
    #[arg(long)]
    pub allow_insecure_http: bool,
    /// Emit schema_version 1 JSONL lifecycle events to stdout.
    #[arg(long)]
    pub json: bool,
    /// Command and arguments to execute while holding the lock (after `--`).
    #[arg(last = true, required = true)]
    pub command: Vec<String>,
}

struct RunEmitter {
    json: bool,
    sequence: u64,
}

impl RunEmitter {
    fn new(json: bool) -> Self {
        Self { json, sequence: 0 }
    }

    #[allow(clippy::too_many_arguments)]
    fn emit(
        &mut self,
        event: &str,
        kind: &str,
        name: &str,
        candidate_id: Option<&str>,
        term: Option<u64>,
        expires_at: Option<DateTime<Utc>>,
        reason_code: Option<&str>,
    ) {
        self.sequence += 1;
        if self.json {
            let mut obj = serde_json::Map::new();
            obj.insert("schema_version".to_string(), json!(1));
            obj.insert("source".to_string(), json!("octostore-run"));
            obj.insert("sequence".to_string(), json!(self.sequence));
            obj.insert("event".to_string(), json!(event));
            obj.insert("kind".to_string(), json!(kind));
            obj.insert("name".to_string(), json!(name));
            if let Some(cid) = candidate_id {
                obj.insert("candidate_id".to_string(), json!(cid));
            }
            if let Some(t) = term {
                obj.insert("term".to_string(), json!(t));
            }
            if let Some(exp) = expires_at {
                obj.insert("expires_at".to_string(), json!(exp.to_rfc3339()));
            }
            if let Some(reason) = reason_code {
                obj.insert("reason_code".to_string(), json!(reason));
            }
            println!("{}", Value::Object(obj));
        } else if let Some(t) = term {
            eprintln!("octostore-run: {event} {kind} {name} (term {t})");
        } else if let Some(reason) = reason_code {
            eprintln!("octostore-run: {event} {kind} {name} ({reason})");
        } else {
            eprintln!("octostore-run: {event} {kind} {name}");
        }
    }
}

enum ReceivedSignal {
    Int,
    Term,
    Hup,
}

impl ReceivedSignal {
    fn exit_code(&self) -> i32 {
        match self {
            ReceivedSignal::Int => 130,
            ReceivedSignal::Term => 143,
            ReceivedSignal::Hup => 129,
        }
    }
}

async fn wait_for_signal() -> ReceivedSignal {
    #[cfg(unix)]
    {
        use tokio::signal::unix::{signal, SignalKind};
        let mut sigint = signal(SignalKind::interrupt()).expect("install SIGINT handler");
        let mut sigterm = signal(SignalKind::terminate()).expect("install SIGTERM handler");
        let mut sighup = signal(SignalKind::hangup()).expect("install SIGHUP handler");
        tokio::select! {
            _ = sigint.recv() => ReceivedSignal::Int,
            _ = sigterm.recv() => ReceivedSignal::Term,
            _ = sighup.recv() => ReceivedSignal::Hup,
        }
    }
    #[cfg(not(unix))]
    {
        let _ = tokio::signal::ctrl_c().await;
        ReceivedSignal::Int
    }
}

fn build_http_client(server: &str, timeout: Duration) -> Result<Client, String> {
    let mut builder = client_builder_with_trust()?;
    if reqwest::Url::parse(server)
        .ok()
        .as_ref()
        .is_some_and(|u| matches!(u.host_str(), Some("localhost" | "127.0.0.1" | "::1")))
    {
        builder = builder.no_proxy();
    }
    builder
        .connect_timeout(Duration::from_secs(5))
        .timeout(timeout)
        .user_agent(format!("octostore-run/{}", env!("CARGO_PKG_VERSION")))
        .build()
        .map_err(|e| format!("failed to build HTTP client: {e}"))
}

fn spawn_supervised_child(
    command: &[String],
    kind: &str,
    name: &str,
    term: u64,
    expires_at: DateTime<Utc>,
    candidate_id: Option<&str>,
    json_stdout: bool,
) -> std::io::Result<Child> {
    let mut cmd = Command::new(&command[0]);
    if command.len() > 1 {
        cmd.args(&command[1..]);
    }
    cmd.env("OCTOSTORE_FENCING_TERM", term.to_string())
        .env("OCTOSTORE_COORDINATION_KIND", kind)
        .env("OCTOSTORE_COORDINATION_NAME", name)
        .env("OCTOSTORE_LEASE_EXPIRES_AT", expires_at.to_rfc3339());
    if kind == "lock" {
        cmd.env("OCTOSTORE_LOCK_NAME", name);
    } else if kind == "election" {
        cmd.env("OCTOSTORE_ELECTION_ID", name);
    }
    if let Some(cid) = candidate_id {
        cmd.env("OCTOSTORE_CANDIDATE_ID", cid);
    }
    // Keep supervisor JSONL stdout clean when `--json` is enabled by routing child stdout to stderr.
    if json_stdout {
        cmd.stdout(Stdio::from(std::io::stderr()));
    }
    #[cfg(unix)]
    unsafe {
        cmd.pre_exec(|| {
            if libc::setsid() == -1 {
                return Err(std::io::Error::last_os_error());
            }
            Ok(())
        });
    }
    cmd.spawn()
}

async fn stop_child_group(child: &mut Child, grace: Duration) {
    if let Ok(Some(_)) = child.try_wait() {
        return;
    }
    #[cfg(unix)]
    if let Some(pid) = child.id() {
        let pgid = -(pid as libc::pid_t);
        unsafe {
            let _ = libc::kill(pgid, libc::SIGTERM);
        }
        if tokio::time::timeout(grace, child.wait()).await.is_ok() {
            return;
        }
        unsafe {
            let _ = libc::kill(pgid, libc::SIGKILL);
        }
        let _ = tokio::time::timeout(Duration::from_secs(2), child.wait()).await;
        return;
    }
    let _ = child.kill().await;
    let _ = child.wait().await;
}

fn retry_delay_with_jitter(server_hint_ms: Option<u64>, attempt: u32) -> Duration {
    let base_ms = server_hint_ms
        .unwrap_or_else(|| 250u64.saturating_mul(1u64 << attempt.min(6)))
        .clamp(
            MIN_RETRY_DELAY.as_millis() as u64,
            MAX_RETRY_DELAY.as_millis() as u64,
        );
    let jitter_pct: f64 = rand::thread_rng().gen_range(0.85..=1.0);
    Duration::from_millis(((base_ms as f64) * jitter_pct).max(50.0) as u64)
}

fn next_renew_instant(request_started: Instant, ttl_seconds: u32, renew_after_ms: u64) -> Instant {
    let half_ttl_ms = (u64::from(ttl_seconds) * 1_000) / 2;
    let delay_ms = renew_after_ms.clamp(100, half_ttl_ms.max(100));
    let jitter_pct: f64 = rand::thread_rng().gen_range(0.85..=0.95);
    request_started + Duration::from_millis(((delay_ms as f64) * jitter_pct).max(100.0) as u64)
}

fn safety_watchdog_instant(request_started: Instant, ttl_seconds: u32, grace: Duration) -> Instant {
    let safety = Duration::from_secs(u64::from(ttl_seconds)).mul_f64(AUTHORITY_SAFETY_FRACTION);
    let watchdog = safety.saturating_sub(grace).max(Duration::from_millis(250));
    request_started + watchdog
}

pub async fn run_supervised(args: RunArgs) -> i32 {
    match args.target {
        RunTarget::Election(e) => run_election(e).await,
        RunTarget::Lock(l) => run_lock(l).await,
    }
}

async fn run_election(args: RunElectionArgs) -> i32 {
    if !(5..=300).contains(&args.ttl) {
        eprintln!("octostore-run: election TTL must be between 5 and 300 seconds");
        return EXIT_USAGE;
    }
    if args.term_grace == 0 || args.term_grace >= u64::from(args.ttl) {
        eprintln!("octostore-run: --term-grace must be >= 1 and strictly less than --ttl");
        return EXIT_USAGE;
    }
    if args.command.is_empty() {
        eprintln!("octostore-run: missing child command after `--`");
        return EXIT_USAGE;
    }
    let deadline = match args.acquire_timeout.as_deref() {
        Some(raw) => match parse_duration(raw) {
            Ok(d) => Some(Instant::now() + d),
            Err(e) => {
                eprintln!("octostore-run: {e}");
                return EXIT_USAGE;
            }
        },
        None => None,
    };
    let server = match resolve_server(args.server.as_deref(), false)
        .and_then(|s| validate_server(&s, true, args.allow_insecure_http))
    {
        Ok(s) => s,
        Err(e) => {
            eprintln!("octostore-run: {e}");
            return EXIT_USAGE;
        }
    };
    let client = match build_http_client(&server, Duration::from_secs(10)) {
        Ok(c) => c,
        Err(e) => {
            eprintln!("octostore-run: {e}");
            return EXIT_SOFTWARE;
        }
    };

    let grace = Duration::from_secs(args.term_grace);
    let mut emitter = RunEmitter::new(args.json);
    let encoded_id = urlencoding::encode(&args.election_id).into_owned();
    let campaign_url = format!("{server}/elections/{encoded_id}/campaign");
    let renew_url = format!("{server}/elections/{encoded_id}/renew");
    let resign_url = format!("{server}/elections/{encoded_id}/resign");

    let mut attempt = 0u32;
    let (leader_token, term, mut expires_at, mut renew_after_ms, mut request_started) = loop {
        if deadline.is_some_and(|d| Instant::now() >= d) {
            emitter.emit(
                "error",
                "election",
                &args.election_id,
                Some(&args.candidate),
                None,
                None,
                Some("acquire_timeout"),
            );
            return EXIT_ACQUIRE_TIMEOUT;
        }
        let started = Instant::now();
        let req_fut = client
            .post(&campaign_url)
            .json(&json!({"candidate_id": args.candidate, "ttl_seconds": args.ttl}))
            .send();

        let resp = tokio::select! {
            res = req_fut => res,
            sig = wait_for_signal() => return sig.exit_code(),
        };

        match resp {
            Ok(http_resp) if http_resp.status() == StatusCode::OK => {
                match http_resp.json::<CampaignResponse>().await {
                    Ok(CampaignResponse::Leader {
                        leader,
                        leader_token,
                        renew_after_ms,
                        ..
                    }) => {
                        break (
                            leader_token,
                            leader.term,
                            leader.expires_at,
                            renew_after_ms,
                            started,
                        );
                    }
                    Ok(CampaignResponse::Follower { retry_after_ms, .. }) => {
                        emitter.emit(
                            "waiting",
                            "election",
                            &args.election_id,
                            Some(&args.candidate),
                            None,
                            None,
                            Some("follower"),
                        );
                        let delay = retry_delay_with_jitter(Some(retry_after_ms), attempt);
                        tokio::select! {
                            _ = tokio::time::sleep(delay) => {}
                            sig = wait_for_signal() => return sig.exit_code(),
                        }
                    }
                    Err(e) => {
                        eprintln!("octostore-run: invalid election response: {e}");
                        return EXIT_SOFTWARE;
                    }
                }
            }
            Ok(http_resp)
                if http_resp.status().is_server_error()
                    || http_resp.status() == StatusCode::TOO_MANY_REQUESTS =>
            {
                emitter.emit(
                    "waiting",
                    "election",
                    &args.election_id,
                    Some(&args.candidate),
                    None,
                    None,
                    Some("retryable_error"),
                );
                let delay = retry_delay_with_jitter(None, attempt);
                tokio::select! {
                    _ = tokio::time::sleep(delay) => {}
                    sig = wait_for_signal() => return sig.exit_code(),
                }
            }
            Ok(http_resp) => {
                eprintln!(
                    "octostore-run: election campaign failed with HTTP {}",
                    http_resp.status()
                );
                return EXIT_USAGE;
            }
            Err(_) => {
                emitter.emit(
                    "waiting",
                    "election",
                    &args.election_id,
                    Some(&args.candidate),
                    None,
                    None,
                    Some("transport_error"),
                );
                let delay = retry_delay_with_jitter(None, attempt);
                tokio::select! {
                    _ = tokio::time::sleep(delay) => {}
                    sig = wait_for_signal() => return sig.exit_code(),
                }
            }
        }
        attempt = attempt.saturating_add(1);
    };

    let resign_election = |client: Client, url: String, token: String| async move {
        let _ = tokio::time::timeout(
            MAX_SHUTDOWN_BUDGET,
            client
                .post(&url)
                .json(&json!({"leader_token": token}))
                .send(),
        )
        .await;
    };

    let mut child = match spawn_supervised_child(
        &args.command,
        "election",
        &args.election_id,
        term,
        expires_at,
        Some(&args.candidate),
        args.json,
    ) {
        Ok(c) => c,
        Err(e) => {
            eprintln!("octostore-run: failed to spawn child command: {e}");
            resign_election(client, resign_url, leader_token).await;
            return EXIT_SOFTWARE;
        }
    };

    emitter.emit(
        "leader",
        "election",
        &args.election_id,
        Some(&args.candidate),
        Some(term),
        Some(expires_at),
        None,
    );

    let mut renew_at = next_renew_instant(request_started, args.ttl, renew_after_ms);
    let mut watchdog_at = safety_watchdog_instant(request_started, args.ttl, grace);

    loop {
        tokio::select! {
            status = child.wait() => {
                resign_election(client, resign_url, leader_token).await;
                emitter.emit(
                    "released",
                    "election",
                    &args.election_id,
                    Some(&args.candidate),
                    Some(term),
                    None,
                    None,
                );
                return match status {
                    Ok(s) => s.code().unwrap_or(1),
                    Err(_) => EXIT_SOFTWARE,
                };
            }
            sig = wait_for_signal() => {
                stop_child_group(&mut child, grace).await;
                resign_election(client, resign_url, leader_token).await;
                emitter.emit(
                    "released",
                    "election",
                    &args.election_id,
                    Some(&args.candidate),
                    Some(term),
                    None,
                    None,
                );
                return sig.exit_code();
            }
            _ = tokio::time::sleep_until(watchdog_at.into()) => {
                stop_child_group(&mut child, grace).await;
                resign_election(client, resign_url, leader_token).await;
                emitter.emit(
                    "uncertain",
                    "election",
                    &args.election_id,
                    Some(&args.candidate),
                    Some(term),
                    None,
                    Some("watchdog_deadline_reached"),
                );
                return EXIT_LOST;
            }
            _ = tokio::time::sleep_until(renew_at.into()) => {
                let started = Instant::now();
                let remaining = watchdog_at.saturating_duration_since(started);
                if remaining.is_zero() {
                    stop_child_group(&mut child, grace).await;
                    resign_election(client, resign_url, leader_token).await;
                    emitter.emit(
                        "uncertain",
                        "election",
                        &args.election_id,
                        Some(&args.candidate),
                        Some(term),
                        None,
                        Some("renewal_deadline_exceeded"),
                    );
                    return EXIT_LOST;
                }
                let renew_res = tokio::time::timeout(
                    remaining,
                    client
                        .post(&renew_url)
                        .json(&json!({"leader_token": leader_token, "ttl_seconds": args.ttl}))
                        .send(),
                )
                .await;

                match renew_res {
                    Ok(Ok(resp)) if resp.status() == StatusCode::OK => {
                        match resp.json::<CampaignResponse>().await {
                            Ok(CampaignResponse::Leader { leader, renew_after_ms: next_ms, .. }) => {
                                request_started = started;
                                expires_at = leader.expires_at;
                                renew_after_ms = next_ms;
                                renew_at = next_renew_instant(request_started, args.ttl, renew_after_ms);
                                watchdog_at = safety_watchdog_instant(request_started, args.ttl, grace);
                                emitter.emit(
                                    "renewed",
                                    "election",
                                    &args.election_id,
                                    Some(&args.candidate),
                                    Some(term),
                                    Some(expires_at),
                                    None,
                                );
                            }
                            _ => {
                                stop_child_group(&mut child, grace).await;
                                emitter.emit(
                                    "lost",
                                    "election",
                                    &args.election_id,
                                    Some(&args.candidate),
                                    Some(term),
                                    None,
                                    Some("lease_not_current"),
                                );
                                return EXIT_LOST;
                            }
                        }
                    }
                    Ok(Ok(resp)) if resp.status().is_client_error() && resp.status() != StatusCode::TOO_MANY_REQUESTS => {
                        stop_child_group(&mut child, grace).await;
                        emitter.emit(
                            "lost",
                            "election",
                            &args.election_id,
                            Some(&args.candidate),
                            Some(term),
                            None,
                            Some("lease_not_current"),
                        );
                        return EXIT_LOST;
                    }
                    _ => {
                        // Transient renewal failure: retry shortly while watchdog protects authority.
                        renew_at = Instant::now() + Duration::from_millis(250);
                    }
                }
            }
        }
    }
}

async fn run_lock(args: RunLockArgs) -> i32 {
    if let Err(e) = validate_lock_name(&args.name) {
        eprintln!("octostore-run: {e}");
        return EXIT_USAGE;
    }
    if args.ttl == 0 || args.ttl > 3600 {
        eprintln!("octostore-run: lock TTL must be between 1 and 3600 seconds");
        return EXIT_USAGE;
    }
    if let Err(e) = validate_max_holders(args.max_holders) {
        eprintln!("octostore-run: {e}");
        return EXIT_USAGE;
    }
    if let Err(e) = validate_metadata(&args.metadata) {
        eprintln!("octostore-run: {e}");
        return EXIT_USAGE;
    }
    if args.term_grace == 0 || args.term_grace >= u64::from(args.ttl) {
        eprintln!("octostore-run: --term-grace must be >= 1 and strictly less than --ttl");
        return EXIT_USAGE;
    }
    if args.command.is_empty() {
        eprintln!("octostore-run: missing child command after `--`");
        return EXIT_USAGE;
    }
    let deadline = match args.acquire_timeout.as_deref() {
        Some(raw) => match parse_duration(raw) {
            Ok(d) => Some(Instant::now() + d),
            Err(e) => {
                eprintln!("octostore-run: {e}");
                return EXIT_USAGE;
            }
        },
        None => None,
    };
    let server = match resolve_server(args.server.as_deref(), false)
        .and_then(|s| validate_server(&s, true, args.allow_insecure_http))
    {
        Ok(s) => s,
        Err(e) => {
            eprintln!("octostore-run: {e}");
            return EXIT_USAGE;
        }
    };
    let token = match read_token() {
        Ok(t) => t,
        Err(e) => {
            eprintln!("octostore-run: {e}");
            return EXIT_USAGE;
        }
    };
    let client = match build_http_client(&server, Duration::from_secs(10)) {
        Ok(c) => c,
        Err(e) => {
            eprintln!("octostore-run: {e}");
            return EXIT_SOFTWARE;
        }
    };

    let grace = Duration::from_secs(args.term_grace);
    let mut emitter = RunEmitter::new(args.json);
    let encoded_name = urlencoding::encode(&args.name).into_owned();
    let acquire_url = format!("{server}/locks/{encoded_name}/acquire");
    let renew_url = format!("{server}/locks/{encoded_name}/renew");
    let release_url = format!("{server}/locks/{encoded_name}/release");

    let mut attempt = 0u32;
    let (lease_id, term, mut expires_at, mut renew_after_ms, mut request_started) = loop {
        if deadline.is_some_and(|d| Instant::now() >= d) {
            emitter.emit(
                "error",
                "lock",
                &args.name,
                None,
                None,
                None,
                Some("acquire_timeout"),
            );
            return EXIT_ACQUIRE_TIMEOUT;
        }
        let started = Instant::now();
        let mut body = json!({
            "ttl_seconds": args.ttl,
            "max_holders": args.max_holders,
        });
        if let Some(ref meta) = args.metadata {
            body["metadata"] = json!(meta);
        }
        let req_fut = client
            .post(&acquire_url)
            .bearer_auth(&token)
            .json(&body)
            .send();

        let resp = tokio::select! {
            res = req_fut => res,
            sig = wait_for_signal() => return sig.exit_code(),
        };

        match resp {
            Ok(http_resp)
                if http_resp.status() == StatusCode::OK
                    || http_resp.status() == StatusCode::CONFLICT =>
            {
                match http_resp.json::<AcquireLockResponse>().await {
                    Ok(AcquireLockResponse::Acquired {
                        lease_id,
                        fencing_token,
                        expires_at,
                        renew_after_ms,
                        ..
                    }) => {
                        break (lease_id, fencing_token, expires_at, renew_after_ms, started);
                    }
                    Ok(AcquireLockResponse::Held { retry_after_ms, .. }) => {
                        emitter.emit(
                            "waiting",
                            "lock",
                            &args.name,
                            None,
                            None,
                            None,
                            Some("held"),
                        );
                        let delay = retry_delay_with_jitter(Some(retry_after_ms), attempt);
                        tokio::select! {
                            _ = tokio::time::sleep(delay) => {}
                            sig = wait_for_signal() => return sig.exit_code(),
                        }
                    }
                    Ok(AcquireLockResponse::Delayed { retry_after_ms, .. }) => {
                        emitter.emit(
                            "waiting",
                            "lock",
                            &args.name,
                            None,
                            None,
                            None,
                            Some("delayed"),
                        );
                        let delay = retry_delay_with_jitter(Some(retry_after_ms), attempt);
                        tokio::select! {
                            _ = tokio::time::sleep(delay) => {}
                            sig = wait_for_signal() => return sig.exit_code(),
                        }
                    }
                    Err(e) => {
                        eprintln!("octostore-run: invalid lock response: {e}");
                        return EXIT_SOFTWARE;
                    }
                }
            }
            Ok(http_resp)
                if http_resp.status().is_server_error()
                    || http_resp.status() == StatusCode::TOO_MANY_REQUESTS =>
            {
                let delay = retry_delay_with_jitter(None, attempt);
                tokio::select! {
                    _ = tokio::time::sleep(delay) => {}
                    sig = wait_for_signal() => return sig.exit_code(),
                }
            }
            Ok(http_resp) => {
                eprintln!(
                    "octostore-run: lock acquire failed with HTTP {}",
                    http_resp.status()
                );
                return EXIT_USAGE;
            }
            Err(_) => {
                let delay = retry_delay_with_jitter(None, attempt);
                tokio::select! {
                    _ = tokio::time::sleep(delay) => {}
                    sig = wait_for_signal() => return sig.exit_code(),
                }
            }
        }
        attempt = attempt.saturating_add(1);
    };

    let release_lock = |client: Client, url: String, tok: String, lid: Uuid| async move {
        let _ = tokio::time::timeout(
            MAX_SHUTDOWN_BUDGET,
            client
                .post(&url)
                .bearer_auth(&tok)
                .json(&json!({"lease_id": lid}))
                .send(),
        )
        .await;
    };

    let mut child = match spawn_supervised_child(
        &args.command,
        "lock",
        &args.name,
        term,
        expires_at,
        None,
        args.json,
    ) {
        Ok(c) => c,
        Err(e) => {
            eprintln!("octostore-run: failed to spawn child command: {e}");
            release_lock(client, release_url, token, lease_id).await;
            return EXIT_SOFTWARE;
        }
    };

    emitter.emit(
        "acquired",
        "lock",
        &args.name,
        None,
        Some(term),
        Some(expires_at),
        None,
    );

    let mut renew_at = next_renew_instant(request_started, args.ttl, renew_after_ms);
    let mut watchdog_at = safety_watchdog_instant(request_started, args.ttl, grace);

    loop {
        tokio::select! {
            status = child.wait() => {
                release_lock(client, release_url, token, lease_id).await;
                emitter.emit("released", "lock", &args.name, None, Some(term), None, None);
                return match status {
                    Ok(s) => s.code().unwrap_or(1),
                    Err(_) => EXIT_SOFTWARE,
                };
            }
            sig = wait_for_signal() => {
                stop_child_group(&mut child, grace).await;
                release_lock(client, release_url, token, lease_id).await;
                emitter.emit("released", "lock", &args.name, None, Some(term), None, None);
                return sig.exit_code();
            }
            _ = tokio::time::sleep_until(watchdog_at.into()) => {
                stop_child_group(&mut child, grace).await;
                release_lock(client, release_url, token, lease_id).await;
                emitter.emit("uncertain", "lock", &args.name, None, Some(term), None, Some("watchdog_deadline_reached"));
                return EXIT_LOST;
            }
            _ = tokio::time::sleep_until(renew_at.into()) => {
                let started = Instant::now();
                let remaining = watchdog_at.saturating_duration_since(started);
                if remaining.is_zero() {
                    stop_child_group(&mut child, grace).await;
                    release_lock(client, release_url, token, lease_id).await;
                    emitter.emit("uncertain", "lock", &args.name, None, Some(term), None, Some("renewal_deadline_exceeded"));
                    return EXIT_LOST;
                }
                let renew_res = tokio::time::timeout(
                    remaining,
                    client
                        .post(&renew_url)
                        .bearer_auth(&token)
                        .json(&json!({"lease_id": lease_id, "ttl_seconds": args.ttl}))
                        .send(),
                )
                .await;

                match renew_res {
                    Ok(Ok(resp)) if resp.status() == StatusCode::OK => {
                        match resp.json::<crate::models::RenewLockResponse>().await {
                            Ok(renewed) => {
                                request_started = started;
                                expires_at = renewed.expires_at;
                                renew_after_ms = renewed.renew_after_ms;
                                renew_at = next_renew_instant(request_started, args.ttl, renew_after_ms);
                                watchdog_at = safety_watchdog_instant(request_started, args.ttl, grace);
                                emitter.emit("renewed", "lock", &args.name, None, Some(term), Some(expires_at), None);
                            }
                            Err(_) => {
                                stop_child_group(&mut child, grace).await;
                                emitter.emit("uncertain", "lock", &args.name, None, Some(term), None, Some("malformed_renew"));
                                return EXIT_LOST;
                            }
                        }
                    }
                    Ok(Ok(resp)) if resp.status().is_client_error() && resp.status() != StatusCode::TOO_MANY_REQUESTS => {
                        stop_child_group(&mut child, grace).await;
                        emitter.emit("lost", "lock", &args.name, None, Some(term), None, Some("lease_not_current"));
                        return EXIT_LOST;
                    }
                    _ => {
                        renew_at = Instant::now() + Duration::from_millis(250);
                    }
                }
            }
        }
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::{
        app::AppState,
        auth::AuthService,
        cli::EXIT_OK,
        config::Config,
        elections::{
            campaign, create_election, election_status, renew_leadership, resign_leadership,
        },
        locks::LockHandlers,
        metrics::Metrics,
        rate_limit::{PublicElectionRateLimiter, PublicElectionWatchLimiter},
        sessions::SessionStore,
        store::{DbConn, LockStore},
        webhooks::WebhookStore,
    };
    use axum::{
        routing::{get, post},
        Router,
    };
    use std::sync::{Arc, Mutex};

    async fn spawn_election_test_server() -> (String, tokio::task::JoinHandle<()>, tempfile::TempDir)
    {
        let dir = tempfile::tempdir().unwrap();
        let db_path = dir.path().join("supervisor-test.db");
        let db: DbConn = Arc::new(Mutex::new(rusqlite::Connection::open(&db_path).unwrap()));
        let config = Config {
            bind_addr: "127.0.0.1:0".to_string(),
            database_url: db_path.to_string_lossy().to_string(),
            github_client_id: None,
            github_client_secret: None,
            github_redirect_uri: "http://127.0.0.1:3000/auth/github/callback".to_string(),
            oauth_api_base_url: None,
            oauth_dashboard_url: None,
            admin_key: None,
            admin_username: None,
            static_tokens: None,
            static_tokens_file: None,
            local_registration_enabled: false,
            public_elections_enabled: true,
            max_public_elections: 1_000,
            public_election_requests_per_minute: 600,
            public_election_watch_streams_global: 100,
            public_election_watch_streams_per_client: 8,
            public_election_watch_max_seconds: 300,
        };
        let auth_service = AuthService::new(config.clone(), db.clone()).unwrap();
        let lock_store = LockStore::new(db.clone(), 0).unwrap();
        let session_store = SessionStore::new(db.clone()).unwrap();
        let webhook_store = WebhookStore::new(db).unwrap();
        let state = AppState {
            lock_handlers: LockHandlers::new(lock_store),
            auth_service,
            config,
            metrics: Metrics::new(),
            public_election_rate_limiter: PublicElectionRateLimiter::new(600),
            public_election_watch_limiter: PublicElectionWatchLimiter::new(100, 8),
            session_store,
            webhook_store,
            shutdown_rx: tokio::sync::watch::channel(false).1,
        };
        let router = Router::new()
            .route("/elections", post(create_election))
            .route("/elections/:id", get(election_status))
            .route("/elections/:id/campaign", post(campaign))
            .route("/elections/:id/renew", post(renew_leadership))
            .route("/elections/:id/resign", post(resign_leadership))
            .with_state(state);
        let listener = tokio::net::TcpListener::bind("127.0.0.1:0").await.unwrap();
        let server = format!("http://{}", listener.local_addr().unwrap());
        let handle = tokio::spawn(async move {
            axum::serve(listener, router).await.unwrap();
        });
        (server, handle, dir)
    }

    #[tokio::test]
    async fn run_election_executes_child_with_fencing_term_and_releases() {
        let (server, handle, dir) = spawn_election_test_server().await;
        let client = Client::builder().no_proxy().build().unwrap();
        let created: Value = client
            .post(format!("{server}/elections"))
            .send()
            .await
            .unwrap()
            .json()
            .await
            .unwrap();
        let election_id = created["election_id"].as_str().unwrap().to_string();
        let marker = dir.path().join("term.txt");

        let code = run_supervised(RunArgs {
            target: RunTarget::Election(RunElectionArgs {
                election_id: election_id.clone(),
                candidate: "worker-1".to_string(),
                ttl: 10,
                acquire_timeout: Some("5s".to_string()),
                term_grace: 2,
                server: Some(server.clone()),
                allow_insecure_http: false,
                json: true,
                command: vec![
                    "sh".to_string(),
                    "-c".to_string(),
                    format!(
                        "printf '%s:%s' \"$OCTOSTORE_FENCING_TERM\" \"$OCTOSTORE_CANDIDATE_ID\" > '{}'",
                        marker.display()
                    ),
                ],
            }),
        })
        .await;
        assert_eq!(code, EXIT_OK);
        assert_eq!(std::fs::read_to_string(&marker).unwrap(), "1:worker-1");

        // Election must be vacant after clean exit.
        let status: Value = client
            .get(format!("{server}/elections/{election_id}"))
            .send()
            .await
            .unwrap()
            .json()
            .await
            .unwrap();
        assert_eq!(status["status"], "vacant");

        handle.abort();
        let _ = handle.await;
    }

    #[tokio::test]
    async fn run_election_two_contenders_elect_one_and_fail_over() {
        let (server, handle, dir) = spawn_election_test_server().await;
        let client = Client::builder().no_proxy().build().unwrap();
        let created: Value = client
            .post(format!("{server}/elections"))
            .send()
            .await
            .unwrap()
            .json()
            .await
            .unwrap();
        let election_id = created["election_id"].as_str().unwrap().to_string();
        let out_a = dir.path().join("a.txt");
        let out_b = dir.path().join("b.txt");

        let args_a = RunArgs {
            target: RunTarget::Election(RunElectionArgs {
                election_id: election_id.clone(),
                candidate: "agent-a".to_string(),
                ttl: 6,
                acquire_timeout: Some("10s".to_string()),
                term_grace: 1,
                server: Some(server.clone()),
                allow_insecure_http: false,
                json: true,
                command: vec![
                    "sh".to_string(),
                    "-c".to_string(),
                    format!(
                        "printf '%s' \"$OCTOSTORE_FENCING_TERM\" > '{}' && sleep 0.4",
                        out_a.display()
                    ),
                ],
            }),
        };
        let args_b = RunArgs {
            target: RunTarget::Election(RunElectionArgs {
                election_id: election_id.clone(),
                candidate: "agent-b".to_string(),
                ttl: 6,
                acquire_timeout: Some("10s".to_string()),
                term_grace: 1,
                server: Some(server.clone()),
                allow_insecure_http: false,
                json: true,
                command: vec![
                    "sh".to_string(),
                    "-c".to_string(),
                    format!(
                        "printf '%s' \"$OCTOSTORE_FENCING_TERM\" > '{}'",
                        out_b.display()
                    ),
                ],
            }),
        };

        let (code_a, code_b) = tokio::join!(run_supervised(args_a), run_supervised(args_b));
        assert_eq!(code_a, EXIT_OK);
        assert_eq!(code_b, EXIT_OK);

        let term_a: u64 = std::fs::read_to_string(&out_a).unwrap().parse().unwrap();
        let term_b: u64 = std::fs::read_to_string(&out_b).unwrap().parse().unwrap();
        let mut terms = [term_a, term_b];
        terms.sort_unstable();
        assert_eq!(
            terms,
            [1, 2],
            "contenders must observe strictly monotonic terms"
        );

        handle.abort();
        let _ = handle.await;
    }
}
