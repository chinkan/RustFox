//! Portal router integration tests (M2 checklist item).
//!
//! Drives the real Axum router in-process via `tower::ServiceExt::oneshot`
//! with a scripted fake `AgentOps` — no LLM, no network, temp-dir config.
//! Covers: auth gate 401s, login → cookie round trip, bearer path, gen-bump
//! invalidation (ADR 0008A), settings PATCH whitelist + masking, chat 409 /
//! cancel, and tasks mapping.

use std::path::{Path, PathBuf};
use std::sync::atomic::{AtomicBool, AtomicUsize, Ordering};
use std::sync::{Arc, Mutex};

use async_trait::async_trait;

use axum::body::Body;
use axum::http::{header, Request, StatusCode};
use futures::future::BoxFuture;
use serde_json::{json, Value};
use tower::ServiceExt;

use rustfox::config::{Config, PortalConfig};
use rustfox::memory::MemoryStore;
use rustfox::platform::IncomingMessage;
use rustfox::portal::{
    auth::{current_gen, issue_cookie, SESSION_COOKIE},
    AgentOps, PortalState, SkillInfo,
};
use rustfox::scheduler::reminders::{ScheduledTask, ScheduledTaskStore};
use rustfox::seat_run::SeatRunSignal;
use rustfox::secret_store::SecretStore;
use rustfox::tool_registry::{ToolHandler, ToolUiMode};

// ---------------------------------------------------------------------------
// Fake agent
// ---------------------------------------------------------------------------

#[derive(Default)]
struct FakeCounters {
    process_calls: AtomicUsize,
    cancel_calls: AtomicUsize,
    set_model_calls: AtomicUsize,
    reload_calls: AtomicUsize,
    arm_calls: AtomicUsize,
    disarm_calls: AtomicUsize,
    /// When set, arm_task fails — drives the portal rollback tests.
    arm_fail: AtomicBool,
}

/// Scripted AgentOps. `hold_processing` keeps process_message "running"
/// (used to provoke the 409 busy guard without sleeping forever).
struct FakeAgent {
    config: Config,
    counters: FakeCounters,
    busy: Arc<AtomicBool>,
    model: Mutex<String>,
    seat_run: SeatRunSignal,
    /// Agent names that intentionally lack live-signal capability (definition-only).
    definition_only: Mutex<Vec<String>>,
    /// When set, `process_message` writes the turn onto the active
    /// get-or-create conversation (the real agent path). Default off so
    /// older chat tests stay free of memory side effects.
    persist: Mutex<Option<MemoryStore>>,
    /// `bot_id` of the task last passed to `arm_task` (delivery follows it).
    last_armed_bot: Mutex<Option<String>>,
    /// ADR-0068 webhook dispatches recorded by this fake.
    events: Mutex<Vec<rustfox::event_trigger::EventFire>>,
}

impl FakeAgent {
    fn new(config: Config) -> Self {
        Self {
            config,
            counters: FakeCounters::default(),
            busy: Arc::new(AtomicBool::new(false)),
            model: Mutex::new("fake-model".into()),
            seat_run: SeatRunSignal::new(),
            definition_only: Mutex::new(Vec::new()),
            persist: Mutex::new(None),
            last_armed_bot: Mutex::new(None),
            events: Mutex::new(Vec::new()),
        }
    }
}

impl AgentOps for FakeAgent {
    fn current_model(&self) -> BoxFuture<'_, String> {
        Box::pin(async { self.model.lock().unwrap().clone() })
    }
    fn is_processing(&self, _user_id: &str) -> BoxFuture<'_, bool> {
        let busy = self.busy.clone();
        Box::pin(async move { busy.load(Ordering::SeqCst) })
    }
    fn is_seat_running(&self, agent_name: &str) -> bool {
        self.seat_run.is_running(agent_name)
    }
    fn seat_has_live_signal(&self, agent_name: &str) -> bool {
        !self
            .definition_only
            .lock()
            .unwrap()
            .iter()
            .any(|n| n == agent_name)
    }
    fn set_model(&self, model_id: String) -> BoxFuture<'_, anyhow::Result<()>> {
        self.counters.set_model_calls.fetch_add(1, Ordering::SeqCst);
        *self.model.lock().unwrap() = model_id;
        Box::pin(async { Ok(()) })
    }
    fn reload_skills_and_agents(&self) -> BoxFuture<'_, (usize, usize)> {
        self.counters.reload_calls.fetch_add(1, Ordering::SeqCst);
        Box::pin(async { (1, 1) })
    }
    fn cancel_processing(&self, _user_id: String) -> BoxFuture<'_, bool> {
        self.counters.cancel_calls.fetch_add(1, Ordering::SeqCst);
        self.busy.store(false, Ordering::SeqCst);
        Box::pin(async { true })
    }
    fn clear_cancel_token(&self, _user_id: String) -> BoxFuture<'_, ()> {
        Box::pin(async {})
    }
    fn skill_entries(&self) -> BoxFuture<'_, Vec<SkillInfo>> {
        Box::pin(async {
            vec![SkillInfo {
                name: "fake-skill".into(),
                description: "a skill for tests".into(),
                model: None,
            }]
        })
    }
    fn agent_entries(&self) -> BoxFuture<'_, Vec<SkillInfo>> {
        Box::pin(async {
            vec![SkillInfo {
                name: "fake-agent".into(),
                description: "an agent for tests".into(),
                model: Some("m".into()),
            }]
        })
    }
    fn remove_scheduler_job(&self, _job_id: uuid::Uuid) -> BoxFuture<'_, bool> {
        Box::pin(async { true })
    }
    fn arm_task(
        &self,
        task: rustfox::scheduler::reminders::ScheduledTask,
    ) -> BoxFuture<'_, anyhow::Result<uuid::Uuid>> {
        self.counters.arm_calls.fetch_add(1, Ordering::SeqCst);
        *self.last_armed_bot.lock().unwrap() = Some(task.bot_id.clone());
        let fail = self.counters.arm_fail.load(Ordering::SeqCst);
        Box::pin(async move {
            if fail {
                Err(anyhow::anyhow!("fake scheduler down"))
            } else {
                Ok(uuid::Uuid::new_v4())
            }
        })
    }
    fn disarm_task(
        &self,
        _task: rustfox::scheduler::reminders::ScheduledTask,
    ) -> BoxFuture<'_, bool> {
        self.counters.disarm_calls.fetch_add(1, Ordering::SeqCst);
        Box::pin(async { true })
    }
    fn process_message(
        &self,
        _incoming: IncomingMessage,
        _tool_event_tx: Option<
            tokio::sync::mpsc::Sender<rustfox::platform::tool_notifier::ToolEvent>,
        >,
        _stream_token_tx: Option<tokio::sync::mpsc::Sender<String>>,
        _ui_mode: ToolUiMode,
    ) -> BoxFuture<'_, anyhow::Result<String>> {
        self.counters.process_calls.fetch_add(1, Ordering::SeqCst);
        let busy = self.busy.clone();
        let memory = self.persist.lock().unwrap().clone();
        let platform = _incoming.platform.clone();
        let user_id = _incoming.user_id.clone();
        let text = _incoming.text.clone();
        Box::pin(async move {
            // Simulate a generation that returns promptly unless a test
            // holds it open to provoke 409.
            while busy.load(Ordering::SeqCst) {
                tokio::time::sleep(std::time::Duration::from_millis(10)).await;
            }
            if let Some(memory) = memory {
                let conv = memory
                    .get_or_create_conversation(
                        &platform,
                        rustfox::platform::DEFAULT_BOT_ID,
                        &user_id,
                    )
                    .await
                    .expect("persist conversation");
                let user = rustfox::llm::ChatMessage {
                    role: "user".into(),
                    content: Some(rustfox::llm::MessageContent::from_text(&text)),
                    tool_calls: None,
                    tool_call_id: None,
                    reasoning_content: None,
                };
                let assistant = rustfox::llm::ChatMessage {
                    role: "assistant".into(),
                    content: Some(rustfox::llm::MessageContent::from_text("fake answer")),
                    tool_calls: None,
                    tool_call_id: None,
                    reasoning_content: None,
                };
                memory
                    .save_message(&conv, &user)
                    .await
                    .expect("persist user");
                memory
                    .save_message(&conv, &assistant)
                    .await
                    .expect("persist assistant");
            }
            Ok("fake answer".to_string())
        })
    }
    fn set_soul_updated(&self, _value: bool) {}
    fn provider_names(&self) -> Vec<String> {
        vec!["openrouter".into()]
    }
    fn tool_names(&self) -> Vec<String> {
        // Mirrors what the agents editor gates against: read_file/write_file
        // exist; everything else is "not available at runtime".
        vec!["read_file".into(), "write_file".into(), "list_files".into()]
    }
    fn config(&self) -> &Config {
        &self.config
    }
    fn dispatch_event_run(
        &self,
        fire: rustfox::event_trigger::EventFire,
    ) -> BoxFuture<'_, anyhow::Result<()>> {
        self.events.lock().unwrap().push(fire);
        Box::pin(async { Ok(()) })
    }
    fn prepare_background(
        &self,
        incoming: IncomingMessage,
    ) -> BoxFuture<'_, anyhow::Result<Option<String>>> {
        let long = incoming.text.contains("compile the wiki");
        Box::pin(async move {
            if long {
                Ok(Some(rustfox::background::running_ack(None)))
            } else {
                Ok(None)
            }
        })
    }
}

// ---------------------------------------------------------------------------
// Fixtures
// ---------------------------------------------------------------------------

struct Fixture {
    app: axum::Router,
    state: PortalState,
    fake: Arc<FakeAgent>,
    _dir: tempfile::TempDir,
}

const TEST_TOKEN: &str = "test-portal-token-1234";

fn write_config(dir: &Path, portal: PortalConfig) -> PathBuf {
    let path = dir.join("config.toml");
    let token_line = portal
        .token
        .as_deref()
        .map(|t| format!("token = \"{t}\"\n"))
        .unwrap_or_default();
    let hash_line = portal
        .token_sha256
        .as_deref()
        .map(|h| format!("token_sha256 = \"{h}\"\n"))
        .unwrap_or_default();
    std::fs::write(
        &path,
        format!(
            r#"[telegram]
bot_token = "test"
allowed_user_ids = [1]

[openrouter]
api_key = "test"

[sandbox]
allowed_directory = "."

[portal]
enabled = true
port = {}
bind = "{}"
{}{}user_name = "web"
"#,
            portal.port, portal.bind, token_line, hash_line
        ),
    )
    .unwrap();
    path
}

/// A fixture with a temp home (secret file), temp config.toml, in-memory
/// SQLite, and the given portal token config.
async fn fixture(portal: PortalConfig) -> Fixture {
    fixture_with(portal, |_| {}).await
}

/// Same fixture, but lets a test tweak the loaded `Config` before the fake
/// agent is built (e.g. set `system_prompt_file` for ADR 0011 R7 tests).
async fn fixture_with(portal: PortalConfig, tweak: impl FnOnce(&mut Config)) -> Fixture {
    assemble(portal, tweak, None, None).await
}

async fn assemble(
    portal: PortalConfig,
    tweak: impl FnOnce(&mut Config),
    switchbot: Option<rustfox::switchbot::SwitchBotTools>,
    registry_base: Option<&str>,
) -> Fixture {
    let dir = tempfile::tempdir().unwrap();
    let home = dir.path().join("home");
    std::fs::create_dir_all(&home).unwrap();
    let config_path = write_config(dir.path(), portal.clone());

    let mut config = Config::load(&config_path).unwrap();
    config.resolved_home = Some(home.clone());
    tweak(&mut config);

    let memory = MemoryStore::open_in_memory().unwrap();
    let task_store = ScheduledTaskStore::new(memory.connection());
    let fake = Arc::new(FakeAgent::new(config));
    let mut state = PortalState::new(
        fake.clone(),
        memory,
        task_store,
        portal,
        config_path,
        Some(home),
    );
    if let Some(tools) = switchbot {
        state = state.with_switchbot(tools);
    }
    if let Some(base) = registry_base {
        state = state.with_mcp_registry_base(base);
    }
    Fixture {
        app: rustfox::portal::router(state.clone()),
        state,
        fake,
        _dir: dir,
    }
}

fn with_token_token() -> PortalConfig {
    PortalConfig {
        enabled: true,
        port: 8090,
        bind: "127.0.0.1".into(),
        token: Some(TEST_TOKEN.into()),
        token_sha256: None,
        user_name: "web".into(),
    }
}

fn with_hash_token() -> PortalConfig {
    let hash = rustfox::portal::auth::sha256_hex(TEST_TOKEN);
    PortalConfig {
        token_sha256: Some(hash),
        ..with_token_token()
    }
}

async fn body_json(res: axum::response::Response) -> Value {
    let bytes = axum::body::to_bytes(res.into_body(), 4 * 1024 * 1024)
        .await
        .expect("body collect");
    serde_json::from_slice(&bytes).expect("json body")
}

fn get(path: &str) -> Request<Body> {
    Request::builder()
        .method("GET")
        .uri(path)
        .body(Body::empty())
        .unwrap()
}

fn post_json(path: &str, body: Value) -> Request<Body> {
    Request::builder()
        .method("POST")
        .uri(path)
        .header(header::CONTENT_TYPE, "application/json")
        .body(Body::from(body.to_string()))
        .unwrap()
}

fn bearer(req: Request<Body>, token: &str) -> Request<Body> {
    with_header(req, header::AUTHORIZATION, &format!("Bearer {token}"))
}

fn cookie(req: Request<Body>, value: &str) -> Request<Body> {
    with_header(req, header::COOKIE, &format!("{SESSION_COOKIE}={value}"))
}

fn with_header(req: Request<Body>, name: header::HeaderName, value: &str) -> Request<Body> {
    let (mut parts, body) = req.into_parts();
    parts
        .headers
        .insert(name, value.parse().expect("header value"));
    Request::from_parts(parts, body)
}

// ---------------------------------------------------------------------------
// Auth gate
// ---------------------------------------------------------------------------

#[tokio::test]
async fn protected_routes_401_without_credentials() {
    let f = fixture(with_token_token()).await;
    for path in [
        "/api/chat/history",
        "/api/agents",
        "/api/tasks",
        "/api/settings",
        "/api/soul?name=SOUL.md",
        "/api/stats",
        "/api/mcp/registry/search",
        "/api/mcp/registry/servers/io.github.acme%2Fweather",
    ] {
        let res = f.app.clone().oneshot(get(path)).await.unwrap();
        assert_eq!(
            res.status(),
            StatusCode::UNAUTHORIZED,
            "{path} leaked: no auth"
        );
        let body = body_json(res).await;
        assert_eq!(body["error"]["code"], "unauthenticated", "{path}: {body}");
    }
}

#[tokio::test]
async fn mcp_registry_search_rejects_short_query_without_calling_upstream() {
    let f = fixture(with_token_token()).await;
    let res = f
        .app
        .clone()
        .oneshot(bearer(get("/api/mcp/registry/search?q=ab"), TEST_TOKEN))
        .await
        .unwrap();
    assert_eq!(res.status(), StatusCode::BAD_REQUEST);
    let body = body_json(res).await;
    assert_eq!(body["error"]["code"], "search_too_short");
}

#[tokio::test]
async fn mcp_registry_search_and_detail_annotate_install_drafts() {
    let upstream = wiremock::MockServer::start().await;
    let record = serde_json::json!({
        "server": {
            "name": "io.github.acme/weather",
            "description": "Weather tools",
            "version": "1.0.0",
            "remotes": [{
                "type": "streamable-http",
                "url": "https://example.com/mcp",
                "headers": [{
                    "name": "Authorization",
                    "value": "Bearer {token}",
                    "isSecret": true,
                    "isRequired": true
                }]
            }]
        },
        "_meta": {
            "io.modelcontextprotocol.registry/official": { "status": "active", "isLatest": true }
        }
    });
    wiremock::Mock::given(wiremock::matchers::method("GET"))
        .and(wiremock::matchers::path("/v0.1/servers"))
        .and(wiremock::matchers::query_param("version", "latest"))
        .and(wiremock::matchers::query_param("search", "weather"))
        .respond_with(
            wiremock::ResponseTemplate::new(200).set_body_json(serde_json::json!({
                "servers": [record.clone()],
                "metadata": { "count": 1, "nextCursor": "next-1" }
            })),
        )
        .mount(&upstream)
        .await;
    wiremock::Mock::given(wiremock::matchers::method("GET"))
        .and(wiremock::matchers::path(
            "/v0.1/servers/io.github.acme%2Fweather/versions/latest",
        ))
        .respond_with(wiremock::ResponseTemplate::new(200).set_body_json(record))
        .mount(&upstream)
        .await;

    let f = assemble(with_token_token(), |_| {}, None, Some(&upstream.uri())).await;
    let path = f.state.config_path.as_path();
    let mut text = std::fs::read_to_string(path).unwrap();
    text.push_str(
        "\n[[mcp_servers]]\nname = \"weather\"\nurl = \"https://other.example/mcp\"\nenabled = true\n",
    );
    std::fs::write(path, text).unwrap();

    let res = f
        .app
        .clone()
        .oneshot(bearer(
            get("/api/mcp/registry/search?q=weather&limit=10"),
            TEST_TOKEN,
        ))
        .await
        .unwrap();
    assert_eq!(res.status(), StatusCode::OK, "search proxy");
    let body = body_json(res).await;
    assert_eq!(body["metadata"]["nextCursor"], "next-1");
    assert_eq!(body["servers"][0]["install"]["suggestedSlug"], "weather-2");
    assert_eq!(body["servers"][0]["install"]["installable"], true);
    assert_eq!(
        body["servers"][0]["install"]["url"],
        "https://example.com/mcp"
    );
    assert_eq!(
        body["servers"][0]["install"]["registryName"],
        "io.github.acme/weather"
    );
    assert!(body["servers"][0]["install"]["bearer"]["required"]
        .as_bool()
        .unwrap());
    // Official header values stay on `server` so the UI can map static headers.
    // The install draft does not copy the template into a sealed field.
    assert!(
        body["servers"][0]["server"]["remotes"][0]["headers"][0]["value"]
            .as_str()
            .unwrap()
            .contains("Bearer {token}")
    );
    assert!(!body["servers"][0]["install"]
        .to_string()
        .contains("Bearer {token}"));

    let res = f
        .app
        .clone()
        .oneshot(bearer(
            get("/api/mcp/registry/servers/io.github.acme%2Fweather"),
            TEST_TOKEN,
        ))
        .await
        .unwrap();
    assert_eq!(res.status(), StatusCode::OK, "detail proxy");
    let body = body_json(res).await;
    assert_eq!(body["install"]["suggestedSlug"], "weather-2");
    assert_eq!(body["server"]["name"], "io.github.acme/weather");
}

#[tokio::test]
async fn health_and_me_are_public() {
    let f = fixture(with_token_token()).await;
    let res = f.app.clone().oneshot(get("/api/health")).await.unwrap();
    assert_eq!(
        res.status(),
        StatusCode::OK,
        "health must stay public (ADR 0008B)"
    );
    let body = body_json(res).await;
    assert!(
        !body["bootId"].as_str().unwrap().is_empty(),
        "bootId required"
    );

    let res = f.app.clone().oneshot(get("/api/auth/me")).await.unwrap();
    assert_eq!(res.status(), StatusCode::OK);
    let body = body_json(res).await;
    assert_eq!(body["authenticated"], false);
}

#[tokio::test]
async fn login_rejects_bad_token() {
    let f = fixture(with_token_token()).await;
    let res = f
        .app
        .clone()
        .oneshot(post_json("/api/auth/login", json!({ "token": "wrong" })))
        .await
        .unwrap();
    assert_eq!(res.status(), StatusCode::UNAUTHORIZED);
}

#[tokio::test]
async fn login_with_plaintext_token_issues_working_cookie() {
    let f = fixture(with_token_token()).await;
    let res = f
        .app
        .clone()
        .oneshot(post_json("/api/auth/login", json!({ "token": TEST_TOKEN })))
        .await
        .unwrap();
    assert_eq!(res.status(), StatusCode::OK);
    let set_cookie = res
        .headers()
        .get(header::SET_COOKIE)
        .expect("Set-Cookie")
        .to_str()
        .unwrap()
        .to_string();
    assert!(
        set_cookie.contains("HttpOnly"),
        "cookie flags: {set_cookie}"
    );
    let value = set_cookie
        .split(';')
        .next()
        .unwrap()
        .strip_prefix(&format!("{SESSION_COOKIE}="))
        .expect("cookie name")
        .to_string();

    // The issued cookie authenticates a protected route…
    let res = f
        .app
        .clone()
        .oneshot(cookie(get("/api/chat/history"), &value))
        .await
        .unwrap();
    assert_eq!(res.status(), StatusCode::OK);
    // …and /api/auth/me now reports the session.
    let res = f
        .app
        .clone()
        .oneshot(cookie(get("/api/auth/me"), &value))
        .await
        .unwrap();
    let body = body_json(res).await;
    assert_eq!(body["authenticated"], true);
    assert_eq!(body["username"], "web");
}

#[tokio::test]
async fn bearer_token_path_works() {
    let f = fixture(with_token_token()).await;
    let res = f
        .app
        .clone()
        .oneshot(bearer(get("/api/agents"), TEST_TOKEN))
        .await
        .unwrap();
    assert_eq!(res.status(), StatusCode::OK);
    let body = body_json(res).await;
    assert_eq!(body[0]["name"], "rustfox");

    // Garbage bearer token → 401.
    let res = f
        .app
        .clone()
        .oneshot(bearer(get("/api/agents"), "nope"))
        .await
        .unwrap();
    assert_eq!(res.status(), StatusCode::UNAUTHORIZED);
}

#[tokio::test]
async fn sha256_token_auth_accepts_raw_and_rejects_other() {
    let f = fixture(with_hash_token()).await;
    let res = f
        .app
        .clone()
        .oneshot(bearer(get("/api/agents"), TEST_TOKEN))
        .await
        .unwrap();
    assert_eq!(res.status(), StatusCode::OK);

    // Presenting the hash itself as the token must NOT authenticate.
    let hash = rustfox::portal::auth::sha256_hex(TEST_TOKEN);
    let res = f
        .app
        .clone()
        .oneshot(bearer(get("/api/agents"), &hash))
        .await
        .unwrap();
    assert_eq!(res.status(), StatusCode::UNAUTHORIZED);
}

#[tokio::test]
async fn tampered_cookie_rejected() {
    let f = fixture(with_token_token()).await;
    let secret = rustfox::portal::auth::signing_secret(&f.state).unwrap();
    let good = issue_cookie(&secret, "web", chrono::Utc::now().timestamp(), 0).unwrap();
    let (payload, _tag) = good.split_once('.').unwrap();
    // Re-sign a different payload with nothing — must fail.
    let evil = format!("{}.{payload}", "A".repeat(43));
    let res = f
        .app
        .clone()
        .oneshot(cookie(get("/api/agents"), &evil))
        .await
        .unwrap();
    assert_eq!(res.status(), StatusCode::UNAUTHORIZED);

    // Valid cookie authenticates (sanity: the evil test isn't vacuous).
    let res = f
        .app
        .clone()
        .oneshot(cookie(get("/api/agents"), &good))
        .await
        .unwrap();
    assert_eq!(res.status(), StatusCode::OK);
}

#[tokio::test]
async fn expired_cookie_rejected() {
    let f = fixture(with_token_token()).await;
    let secret = rustfox::portal::auth::signing_secret(&f.state).unwrap();
    // Signed 60 days ago (TTL 30 days) — valid signature, dead by clock.
    let past = chrono::Utc::now().timestamp() - 60 * 24 * 3600;
    let stale = issue_cookie(&secret, "web", past, 0).unwrap();
    let res = f
        .app
        .clone()
        .oneshot(cookie(get("/api/agents"), &stale))
        .await
        .unwrap();
    assert_eq!(res.status(), StatusCode::UNAUTHORIZED);
}

#[tokio::test]
async fn gen_bump_invalidates_every_cookie() {
    let f = fixture(with_token_token()).await;
    let secret = rustfox::portal::auth::signing_secret(&f.state).unwrap();

    let before = current_gen(&f.state).await;
    let c1 = issue_cookie(&secret, "web", chrono::Utc::now().timestamp(), before).unwrap();
    assert_eq!(
        f.app
            .clone()
            .oneshot(cookie(get("/api/agents"), &c1))
            .await
            .unwrap()
            .status(),
        StatusCode::OK
    );

    // Global logout path: /auth/logout {everywhere:true} bumps the counter.
    let res = f
        .app
        .clone()
        .oneshot(post_json("/api/auth/logout", json!({ "everywhere": true })))
        .await
        .unwrap();
    assert_eq!(res.status(), StatusCode::NO_CONTENT);
    assert_eq!(current_gen(&f.state).await, before + 1);

    // Old cookie now dead, even though perfectly signed.
    let res = f
        .app
        .clone()
        .oneshot(cookie(get("/api/agents"), &c1))
        .await
        .unwrap();
    assert_eq!(
        res.status(),
        StatusCode::UNAUTHORIZED,
        "gen bump must invalidate cookies"
    );

    // A freshly issued (post-bump gen) cookie works again.
    let c2 = issue_cookie(&secret, "web", chrono::Utc::now().timestamp(), before + 1).unwrap();
    assert_eq!(
        f.app
            .clone()
            .oneshot(cookie(get("/api/agents"), &c2))
            .await
            .unwrap()
            .status(),
        StatusCode::OK
    );
}

#[tokio::test]
async fn plain_logout_only_clears_the_cookie() {
    let f = fixture(with_token_token()).await;
    let before = current_gen(&f.state).await;
    let res = f
        .app
        .clone()
        .oneshot(post_json("/api/auth/logout", json!({})))
        .await
        .unwrap();
    assert_eq!(res.status(), StatusCode::NO_CONTENT);
    assert_eq!(
        current_gen(&f.state).await,
        before,
        "non-global logout must not bump gen"
    );
}

#[tokio::test]
async fn secret_file_created_private_and_reused() {
    let dir = tempfile::tempdir().unwrap();
    let home = dir.path().join("home");
    std::fs::create_dir_all(&home).unwrap();
    let portal = with_token_token();
    let config_path = write_config(dir.path(), portal.clone());
    let mut config = Config::load(&config_path).unwrap();
    config.resolved_home = Some(home.clone());
    let memory = MemoryStore::open_in_memory().unwrap();

    let s1 = PortalState::new(
        Arc::new(FakeAgent::new(config.clone())),
        memory.clone(),
        ScheduledTaskStore::new(memory.connection()),
        portal.clone(),
        config_path.clone(),
        Some(home.clone()),
    );
    let key1 = rustfox::portal::auth::signing_secret(&s1).unwrap();
    let path = home.join("portal_secret.key");
    assert!(path.exists(), "secret file must be created on first use");

    #[cfg(unix)]
    {
        use std::os::unix::fs::PermissionsExt;
        let mode = std::fs::metadata(&path).unwrap().permissions().mode() & 0o777;
        assert_eq!(mode, 0o600, "secret file mode must be 0600, got {mode:o}");
    }

    // A different process-like state (fresh OnceLock) reads the same key.
    let s2 = PortalState::new(
        Arc::new(FakeAgent::new(config)),
        memory,
        ScheduledTaskStore::new(s1.memory.connection()),
        portal,
        config_path,
        Some(home),
    );
    let key2 = rustfox::portal::auth::signing_secret(&s2).unwrap();
    assert_eq!(
        key1, key2,
        "secret must be stable across restarts (files survive)"
    );
}

#[tokio::test]
async fn cookie_survives_new_state_same_home() {
    // The ADR-0008A headline: cookies issued before a restart authenticate
    // after it, because both states read the same portal_secret.key.
    let dir = tempfile::tempdir().unwrap();
    let home = dir.path().join("home");
    std::fs::create_dir_all(&home).unwrap();
    let portal = with_token_token();
    let config_path = write_config(dir.path(), portal.clone());
    let mut config = Config::load(&config_path).unwrap();
    config.resolved_home = Some(home.clone());
    let memory = MemoryStore::open_in_memory().unwrap();

    let mk = |mem: &MemoryStore| {
        PortalState::new(
            Arc::new(FakeAgent::new(config.clone())),
            mem.clone(),
            ScheduledTaskStore::new(mem.connection()),
            portal.clone(),
            config_path.clone(),
            Some(home.clone()),
        )
    };
    let s1 = mk(&memory);
    let secret = rustfox::portal::auth::signing_secret(&s1).unwrap();
    let cookie = issue_cookie(&secret, "web", chrono::Utc::now().timestamp(), 0).unwrap();

    // "Restart": brand-new state (fresh boot_id, no cached secret).
    let s2 = mk(&memory);
    assert_ne!(s1.boot_id, s2.boot_id, "fixture sanity");
    let app = rustfox::portal::router(s2);
    let res = app.oneshot(cookie_request(&cookie)).await.unwrap();
    assert_eq!(
        res.status(),
        StatusCode::OK,
        "old cookie must survive restart"
    );
}

fn cookie_request(value: &str) -> Request<Body> {
    Request::builder()
        .method("GET")
        .uri("/api/agents")
        .header(header::COOKIE, format!("{SESSION_COOKIE}={value}"))
        .body(Body::empty())
        .unwrap()
}

// ---------------------------------------------------------------------------
// Chat
// ---------------------------------------------------------------------------

#[tokio::test]
async fn chat_empty_text_400() {
    let f = fixture(with_token_token()).await;
    let req = bearer(post_json("/api/chat", json!({ "text": "   " })), TEST_TOKEN);
    let res = f.app.clone().oneshot(req).await.unwrap();
    assert_eq!(res.status(), StatusCode::BAD_REQUEST);
    let body = body_json(res).await;
    assert_eq!(body["error"]["code"], "empty_message");
}

#[tokio::test]
async fn chat_busy_guard_returns_409() {
    let f = fixture(with_token_token()).await;
    // Mark the portal identity busy: the second send must bounce with 409.
    let req = bearer(post_json("/api/chat", json!({ "text": "hi" })), TEST_TOKEN);
    let res = f.app.clone().oneshot(req).await.unwrap();
    assert_eq!(res.status(), StatusCode::OK); // stream opened

    // The fake's process_message loops until busy=false, so the SSE call
    // occupies the flag. Second concurrent send → 409.
    let req2 = bearer(
        post_json("/api/chat", json!({ "text": "again" })),
        TEST_TOKEN,
    );
    let res2 = f.app.clone().oneshot(req2).await.unwrap();
    assert_eq!(res2.status(), StatusCode::CONFLICT);
    let body = body_json(res2).await;
    assert_eq!(body["error"]["code"], "chat_in_progress");
}

#[tokio::test]
async fn chat_cancel_reports_true_after_generation() {
    let f = fixture(with_token_token()).await;
    let req = bearer(
        axum::http::Request::builder()
            .method("POST")
            .uri("/api/chat/cancel")
            .body(Body::empty())
            .unwrap(),
        TEST_TOKEN,
    );
    let res = f.app.clone().oneshot(req).await.unwrap();
    assert_eq!(res.status(), StatusCode::OK);
    let body = body_json(res).await;
    assert_eq!(body["cancelled"], true);
}

#[tokio::test]
async fn background_ack_does_not_hold_chat_busy() {
    let f = fixture(with_token_token()).await;
    let req = bearer(
        post_json("/api/chat", json!({ "text": "compile the wiki" })),
        TEST_TOKEN,
    );
    let res = f.app.clone().oneshot(req).await.unwrap();
    assert_eq!(res.status(), StatusCode::OK);
    let bytes = axum::body::to_bytes(res.into_body(), 1024 * 1024)
        .await
        .expect("ack body");
    let body = String::from_utf8(bytes.to_vec()).expect("utf8");
    assert!(
        body.contains("working on this in the background"),
        "ack must be the done event; body={body}"
    );
    let req = bearer(post_json("/api/chat", json!({ "text": "hi" })), TEST_TOKEN);
    let res = f.app.clone().oneshot(req).await.unwrap();
    assert_eq!(res.status(), StatusCode::OK);
}

#[tokio::test]
async fn background_task_routes_are_owner_filtered() {
    let f = fixture(with_token_token()).await;
    insert_background_task(&f.state.memory, "own-job", "default:web", "queued").await;
    insert_background_task(&f.state.memory, "other-job", "default:other", "running").await;

    let res = f
        .app
        .clone()
        .oneshot(bearer(get("/api/background-tasks"), TEST_TOKEN))
        .await
        .unwrap();
    assert_eq!(res.status(), StatusCode::OK);
    let body = body_json(res).await;
    let tasks = body["tasks"].as_array().expect("tasks");
    assert_eq!(tasks.len(), 1);
    assert_eq!(tasks[0]["id"], "own-job");

    let missing = f
        .app
        .clone()
        .oneshot(bearer(get("/api/background-tasks/other-job"), TEST_TOKEN))
        .await
        .unwrap();
    assert_eq!(missing.status(), StatusCode::NOT_FOUND);

    let cancel = f
        .app
        .clone()
        .oneshot(bearer(
            Request::builder()
                .method("POST")
                .uri("/api/background-tasks/own-job/cancel")
                .body(Body::empty())
                .unwrap(),
            TEST_TOKEN,
        ))
        .await
        .unwrap();
    assert_eq!(cancel.status(), StatusCode::OK);
    let body = body_json(cancel).await;
    assert_eq!(body["status"], "cancelled");
    assert_eq!(body["cancelled"], true);
}

async fn insert_background_task(memory: &MemoryStore, id: &str, session_key: &str, status: &str) {
    let conn = memory.connection();
    let conn = conn.lock().await;
    conn.execute(
        "INSERT INTO background_tasks (
            id, session_key, platform, bot_id, chat_id, user_id, goal, prompt, status,
            enqueued_at, process_epoch
         ) VALUES (?1, ?2, 'web', 'default', 'web', 'web', 'compile the wiki', 'compile the wiki', ?3, '2026-12-03T00:00:00Z', 'epoch')",
        rusqlite::params![id, session_key, status],
    )
    .unwrap();
}

// ---------------------------------------------------------------------------
// Settings
// ---------------------------------------------------------------------------

#[tokio::test]
async fn settings_get_masks_secrets_never_leaks_raw_toml() {
    let f = fixture(with_token_token()).await;
    let req = bearer(get("/api/settings"), TEST_TOKEN);
    let res = f.app.clone().oneshot(req).await.unwrap();
    assert_eq!(res.status(), StatusCode::OK);
    let body = body_json(res).await;
    let raw = body.to_string();
    // The bot token ("test") is ≤8 chars → masked to ••••; either way, the
    // projection must carry masked fields and never echo api keys wholesale.
    assert_eq!(
        body["masked"]["telegramBotToken"], "••••",
        "short secrets must fully mask"
    );
    assert!(body["editable"].get("model").is_some());
    assert!(body["restartRequired"]
        .as_array()
        .unwrap()
        .contains(&json!("portalPort")));
    assert!(
        !raw.contains("api_key"),
        "raw TOML key names must not cross the API: {raw}"
    );
}

#[tokio::test]
async fn settings_patch_whitelist_applies_and_backs_up() {
    let f = fixture(with_token_token()).await;
    // Long-ish secret to exercise the partial-mask format: set a distinctive
    // location instead, then PATCH it.
    let req = bearer(
        Request::builder()
            .method(axum::http::Method::PATCH)
            .uri("/api/settings")
            .header(header::CONTENT_TYPE, "application/json")
            .body(Body::from(
                json!({ "generalLocation": "Hong Kong", "defaultAutonomyMode": "autopilot" })
                    .to_string(),
            ))
            .unwrap(),
        TEST_TOKEN,
    );
    let res = f.app.clone().oneshot(req).await.unwrap();
    assert_eq!(res.status(), StatusCode::OK);
    let body = body_json(res).await;
    assert_eq!(body["updated"][0], "generalLocation");
    assert_eq!(body["updated"][1], "defaultAutonomyMode");
    assert!(body["restartRequired"].as_array().unwrap().len() >= 2);

    // Backup written next to the config…
    let bak = f.state.config_path.with_extension("toml.bak");
    assert!(
        bak.exists(),
        "config.toml.bak must be written before mutation"
    );
    // …and the live file now carries the new values.
    let content = std::fs::read_to_string(f.state.config_path.as_ref()).unwrap();
    assert!(
        content.contains("Hong Kong"),
        "location not persisted: {content}"
    );
    assert!(
        content.contains("autopilot"),
        "mode not persisted: {content}"
    );
}

#[tokio::test]
async fn settings_patch_rejects_bad_autonomy_mode() {
    let f = fixture(with_token_token()).await;
    let req = bearer(
        Request::builder()
            .method(axum::http::Method::PATCH)
            .uri("/api/settings")
            .header(header::CONTENT_TYPE, "application/json")
            .body(Body::from(
                json!({ "defaultAutonomyMode": "yolo" }).to_string(),
            ))
            .unwrap(),
        TEST_TOKEN,
    );
    let res = f.app.clone().oneshot(req).await.unwrap();
    assert_eq!(res.status(), StatusCode::BAD_REQUEST);
    let body = body_json(res).await;
    assert_eq!(body["error"]["code"], "invalid_autonomy_mode");
}

#[tokio::test]
async fn settings_patch_rejects_port_zero() {
    let f = fixture(with_token_token()).await;
    let req = bearer(
        Request::builder()
            .method(axum::http::Method::PATCH)
            .uri("/api/settings")
            .header(header::CONTENT_TYPE, "application/json")
            .body(Body::from(json!({ "portalPort": 0 }).to_string()))
            .unwrap(),
        TEST_TOKEN,
    );
    let res = f.app.clone().oneshot(req).await.unwrap();
    assert_eq!(res.status(), StatusCode::BAD_REQUEST);
    let body = body_json(res).await;
    assert_eq!(body["error"]["code"], "invalid_portal_port");
}

struct FailVoiceFetcher {
    calls: Arc<Mutex<Vec<String>>>,
}

#[async_trait]
impl rustfox::asr::VoicePackFetcher for FailVoiceFetcher {
    async fn fetch_pack(&self, pack: rustfox::asr::VoicePack, _dest: &Path) -> Result<(), String> {
        self.calls.lock().unwrap().push(pack.id().to_string());
        Err("disk full".into())
    }
}

#[tokio::test]
async fn settings_voice_patch_rejects_bad_languages_and_hot_reloads() {
    let f = fixture(with_token_token()).await;
    let home = f.state.home_dir.clone().expect("fixture home");
    let mut cfg = f.state.voice.snapshot();
    cfg.model_dir = home.join("models/sensevoice");
    cfg.tts_model_dir = home.join("models/tts-cantonese");
    cfg.tts_en_model_dir = home.join("models/tts-english");
    f.state.voice.set(cfg);
    let calls = Arc::new(Mutex::new(Vec::new()));
    f.state.voice.set_fetcher(Arc::new(FailVoiceFetcher {
        calls: Arc::clone(&calls),
    }));

    let req = bearer(get("/api/settings"), TEST_TOKEN);
    let res = f.app.clone().oneshot(req).await.unwrap();
    assert_eq!(res.status(), StatusCode::OK);
    let body = body_json(res).await;
    assert_eq!(body["editable"]["voiceEnabled"], true);
    assert_eq!(body["editable"]["voiceLanguages"], json!(["yue", "en"]));
    assert_eq!(body["editable"]["voiceTts"], false);
    assert_eq!(body["editable"]["voiceEngine"], "sensevoice");
    assert_eq!(body["editable"]["voiceQwen3AsrLicenseAccepted"], false);
    assert_eq!(body["voiceDownload"]["sensevoice"]["status"], "absent");
    assert_eq!(body["voiceDownload"]["qwen3Asr"]["status"], "absent");
    assert!(
        body["voiceDownload"]["qwen3Asr"]["message"]
            .as_str()
            .unwrap()
            .contains("Apache-2.0"),
        "{}",
        body["voiceDownload"]["qwen3Asr"]["message"]
    );
    assert_eq!(body["voiceDownload"]["ttsCantonese"]["status"], "absent");
    assert_eq!(body["voiceDownload"]["ttsEnglish"]["status"], "absent");
    assert!(
        body["voiceDownload"]["ttsEnglish"]["message"]
            .as_str()
            .unwrap()
            .len()
            < 80
    );
    for field in [
        "voiceEnabled",
        "voiceLanguages",
        "voiceTts",
        "voiceDownload",
    ] {
        assert!(
            !body["restartRequired"]
                .as_array()
                .unwrap()
                .iter()
                .any(|value| value == field),
            "{field} must not require a restart"
        );
    }

    let before = std::fs::read_to_string(f.state.config_path.as_ref()).unwrap();
    let req = bearer(
        Request::builder()
            .method(axum::http::Method::PATCH)
            .uri("/api/settings")
            .header(header::CONTENT_TYPE, "application/json")
            .body(Body::from(
                json!({
                    "voiceLanguages": [],
                    "generalLocation": "should-not-stick",
                    "voiceEnabled": false
                })
                .to_string(),
            ))
            .unwrap(),
        TEST_TOKEN,
    );
    let res = f.app.clone().oneshot(req).await.unwrap();
    assert_eq!(res.status(), StatusCode::BAD_REQUEST);
    let body = body_json(res).await;
    assert_eq!(body["error"]["code"], "invalid_voice_languages");
    let after = std::fs::read_to_string(f.state.config_path.as_ref()).unwrap();
    assert_eq!(before, after, "a bad language list must write nothing");
    assert!(f.state.voice.snapshot().enabled, "live gate stays on");
    assert!(calls.lock().unwrap().is_empty());

    let req = bearer(
        Request::builder()
            .method(axum::http::Method::PATCH)
            .uri("/api/settings")
            .header(header::CONTENT_TYPE, "application/json")
            .body(Body::from(json!({ "voiceLanguages": ["fr"] }).to_string()))
            .unwrap(),
        TEST_TOKEN,
    );
    let res = f.app.clone().oneshot(req).await.unwrap();
    assert_eq!(res.status(), StatusCode::BAD_REQUEST);

    let req = bearer(
        Request::builder()
            .method(axum::http::Method::PATCH)
            .uri("/api/settings")
            .header(header::CONTENT_TYPE, "application/json")
            .body(Body::from(
                json!({
                    "voiceEnabled": true,
                    "voiceLanguages": ["ko", "en", "en"],
                    "voiceTts": true,
                    "openrouterStt": true
                })
                .to_string(),
            ))
            .unwrap(),
        TEST_TOKEN,
    );
    let res = f.app.clone().oneshot(req).await.unwrap();
    assert_eq!(res.status(), StatusCode::OK);
    let body = body_json(res).await;
    for field in ["voiceEnabled", "voiceLanguages", "voiceTts"] {
        assert!(
            body["updated"].as_array().unwrap().contains(&json!(field)),
            "updated={:?}",
            body["updated"]
        );
        assert!(!body["restartRequired"]
            .as_array()
            .unwrap()
            .iter()
            .any(|value| value == field));
    }
    assert!(body["voiceDownload"]["sensevoice"]["status"].is_string());

    let live = f.state.voice.snapshot();
    assert!(live.enabled);
    assert!(live.tts);
    assert!(
        !live.openrouter_stt,
        "OpenRouter STT stays off the whitelist"
    );
    assert_eq!(live.languages, vec!["en".to_string(), "ko".to_string()]);
    assert_eq!(live.stt_language_flag(), "auto");
    let other = f.state.voice.clone();
    assert_eq!(other.snapshot().languages, live.languages);

    let content = std::fs::read_to_string(f.state.config_path.as_ref()).unwrap();
    assert!(content.contains("[voice]"), "{content}");
    assert!(content.contains("enabled = true"), "{content}");
    assert!(content.contains("tts = true"), "{content}");
    assert!(content.contains("\"en\""), "{content}");
    assert!(content.contains("\"ko\""), "{content}");
    assert!(
        !content.contains("openrouter_stt"),
        "cloud STT is not on this whitelist: {content}"
    );
    assert!(
        !content.contains("language ="),
        "Settings overwrite drops legacy language: {content}"
    );
    let bak = f.state.config_path.with_extension("toml.bak");
    assert!(bak.is_file(), "config.toml.bak must exist");

    let deadline = tokio::time::Instant::now() + std::time::Duration::from_secs(2);
    loop {
        let view = f.state.voice.view();
        if view.sensevoice.status == "error"
            && view.tts_cantonese.status == "error"
            && view.tts_english.status == "error"
        {
            assert!(view.sensevoice.message.contains("disk full"));
            assert!(!view.tts_english.message.is_empty());
            break;
        }
        if tokio::time::Instant::now() > deadline {
            panic!("download did not fail soft: {}", view.to_json());
        }
        tokio::time::sleep(std::time::Duration::from_millis(10)).await;
    }
    let seen = calls.lock().unwrap().clone();
    assert!(seen.iter().any(|id| id.contains("sense-voice")), "{seen:?}");
    assert!(seen.iter().any(|id| id.contains("cantonese")), "{seen:?}");
    assert!(seen.iter().any(|id| id.contains("lessac")), "{seen:?}");
    assert!(
        seen.iter().all(|id| !id.contains("qwen3")),
        "a normal voice save must not fetch Qwen3: {seen:?}"
    );
    assert!(
        f.state.voice.snapshot().enabled,
        "failed download keeps the save"
    );

    let req = bearer(get("/api/settings"), TEST_TOKEN);
    let res = f.app.clone().oneshot(req).await.unwrap();
    let body = body_json(res).await;
    assert_eq!(body["editable"]["voiceTts"], true);
    assert_eq!(body["editable"]["voiceLanguages"], json!(["en", "ko"]));
    assert_eq!(body["voiceDownload"]["ttsEnglish"]["status"], "error");
    assert_eq!(body["editable"]["voiceEngine"], "sensevoice");
    assert_eq!(body["voiceDownload"]["qwen3Asr"]["status"], "absent");
}

#[tokio::test]
async fn settings_qwen3_download_waits_for_apache_accept() {
    let f = fixture(with_token_token()).await;
    let home = f.state.home_dir.clone().expect("fixture home");
    let mut cfg = f.state.voice.snapshot();
    cfg.model_dir = home.join("models/sensevoice");
    cfg.qwen3_asr_model_dir = home.join("models/qwen3-asr");
    f.state.voice.set(cfg);
    let calls = Arc::new(Mutex::new(Vec::new()));
    f.state.voice.set_fetcher(Arc::new(FailVoiceFetcher {
        calls: Arc::clone(&calls),
    }));

    let before = std::fs::read_to_string(f.state.config_path.as_ref()).unwrap();
    let req = bearer(
        Request::builder()
            .method(axum::http::Method::PATCH)
            .uri("/api/settings")
            .header(header::CONTENT_TYPE, "application/json")
            .body(Body::from(
                json!({ "voiceEngine": "whisper.cpp" }).to_string(),
            ))
            .unwrap(),
        TEST_TOKEN,
    );
    let res = f.app.clone().oneshot(req).await.unwrap();
    assert_eq!(res.status(), StatusCode::BAD_REQUEST);
    let body = body_json(res).await;
    assert_eq!(body["error"]["code"], "invalid_voice_engine");
    let after = std::fs::read_to_string(f.state.config_path.as_ref()).unwrap();
    assert_eq!(before, after, "an unknown engine must write nothing");
    assert!(calls.lock().unwrap().is_empty());

    let req = bearer(
        Request::builder()
            .method(axum::http::Method::PATCH)
            .uri("/api/settings")
            .header(header::CONTENT_TYPE, "application/json")
            .body(Body::from(
                json!({
                    "voiceEngine": "qwen3-asr",
                    "openrouterStt": true
                })
                .to_string(),
            ))
            .unwrap(),
        TEST_TOKEN,
    );
    let res = f.app.clone().oneshot(req).await.unwrap();
    assert_eq!(res.status(), StatusCode::OK);
    let live = f.state.voice.snapshot();
    assert_eq!(live.engine, "qwen3-asr");
    assert!(!live.qwen3_asr_license_accepted);
    assert!(!live.openrouter_stt, "openrouter_stt does not select Qwen3");
    let deadline = tokio::time::Instant::now() + std::time::Duration::from_secs(2);
    loop {
        let seen = calls.lock().unwrap().clone();
        let view = f.state.voice.view();
        if view.sensevoice.status == "error" {
            assert!(
                seen.iter().all(|id| !id.contains("qwen3")),
                "engine without acceptance must not fetch Qwen3: {seen:?}"
            );
            assert_eq!(view.qwen3_asr.status, "absent");
            break;
        }
        if tokio::time::Instant::now() > deadline {
            panic!("sensevoice ensure did not finish: {}", view.to_json());
        }
        tokio::time::sleep(std::time::Duration::from_millis(10)).await;
    }

    calls.lock().unwrap().clear();
    let req = bearer(
        Request::builder()
            .method(axum::http::Method::PATCH)
            .uri("/api/settings")
            .header(header::CONTENT_TYPE, "application/json")
            .body(Body::from(
                json!({ "voiceQwen3AsrLicenseAccepted": true }).to_string(),
            ))
            .unwrap(),
        TEST_TOKEN,
    );
    let res = f.app.clone().oneshot(req).await.unwrap();
    assert_eq!(res.status(), StatusCode::OK);
    let body = body_json(res).await;
    assert!(body["updated"]
        .as_array()
        .unwrap()
        .contains(&json!("voiceQwen3AsrLicenseAccepted")));
    assert!(f.state.voice.snapshot().qwen3_asr_license_accepted);
    let content = std::fs::read_to_string(f.state.config_path.as_ref()).unwrap();
    assert!(content.contains("engine = \"qwen3-asr\""), "{content}");
    assert!(
        content.contains("qwen3_asr_license_accepted = true"),
        "{content}"
    );
    assert!(!content.contains("openrouter_stt"), "{content}");
    let deadline = tokio::time::Instant::now() + std::time::Duration::from_secs(2);
    loop {
        let seen = calls.lock().unwrap().clone();
        if seen.iter().any(|id| id.contains("qwen3-asr")) {
            assert_eq!(f.state.voice.view().qwen3_asr.status, "error");
            break;
        }
        if tokio::time::Instant::now() > deadline {
            panic!("accepted Qwen3 pack was not fetched: {seen:?}");
        }
        tokio::time::sleep(std::time::Duration::from_millis(10)).await;
    }
}

#[tokio::test]
async fn settings_patch_switchbot_seals_secrets_and_enables_live_tools() {
    let store = Arc::new(rustfox::secret_store::FakeSecretStore::new());
    let switchbot = rustfox::switchbot::SwitchBotTools::from_config(
        rustfox::config::SwitchBotConfig::default(),
        store.clone(),
    );
    let f = assemble(with_token_token(), |_| {}, Some(switchbot), None).await;
    let token = "sb-token-PLAINTEXT-should-not-hit-disk";
    let secret = "sb-secret-PLAINTEXT-should-not-hit-disk";
    let req = bearer(
        Request::builder()
            .method(axum::http::Method::PATCH)
            .uri("/api/settings")
            .header(header::CONTENT_TYPE, "application/json")
            .body(Body::from(
                json!({
                    "switchbotEnabled": true,
                    "switchbotToken": token,
                    "switchbotSecret": secret
                })
                .to_string(),
            ))
            .unwrap(),
        TEST_TOKEN,
    );
    let res = f.app.clone().oneshot(req).await.unwrap();
    assert_eq!(res.status(), StatusCode::OK);
    let body = body_json(res).await;
    assert!(body["updated"]
        .as_array()
        .unwrap()
        .contains(&json!("switchbot")));
    assert!(body["restartRequired"]
        .as_array()
        .unwrap()
        .iter()
        .all(|v| v != "switchbot"));

    let content = std::fs::read_to_string(f.state.config_path.as_ref()).unwrap();
    assert!(content.contains("[switchbot]"), "{content}");
    assert!(content.contains("secret:switchbot.api_token"), "{content}");
    assert!(content.contains("secret:switchbot.api_secret"), "{content}");
    assert!(
        content.contains("enabled = true"),
        "switchbot section must record enabled: {content}"
    );
    assert!(
        !content.contains(token),
        "plaintext token hit config.toml: {content}"
    );
    assert!(
        !content.contains(secret),
        "plaintext secret hit config.toml: {content}"
    );
    assert_eq!(
        store.get("switchbot.api_token").unwrap().unwrap().expose(),
        token
    );
    assert_eq!(
        store.get("switchbot.api_secret").unwrap().unwrap().expose(),
        secret
    );

    let names = f
        .state
        .switchbot
        .define()
        .into_iter()
        .map(|d| d.function.name)
        .collect::<Vec<_>>();
    assert!(
        names.contains(&"switchbot_list_devices".to_string()),
        "{names:?}"
    );

    let req = bearer(get("/api/settings"), TEST_TOKEN);
    let res = f.app.clone().oneshot(req).await.unwrap();
    let body = body_json(res).await;
    let raw = body.to_string();
    assert_eq!(body["switchbot"]["enabled"], true);
    assert!(!raw.contains(token), "{raw}");
    assert!(!raw.contains(secret), "{raw}");
    assert!(body["switchbot"]["tokenMasked"].is_string());
}

#[tokio::test]
async fn settings_patch_switchbot_enable_without_secrets_is_rejected() {
    let f = fixture(with_token_token()).await;
    let req = bearer(
        Request::builder()
            .method(axum::http::Method::PATCH)
            .uri("/api/settings")
            .header(header::CONTENT_TYPE, "application/json")
            .body(Body::from(json!({ "switchbotEnabled": true }).to_string()))
            .unwrap(),
        TEST_TOKEN,
    );
    let res = f.app.clone().oneshot(req).await.unwrap();
    assert_eq!(res.status(), StatusCode::BAD_REQUEST);
    let body = body_json(res).await;
    assert_eq!(body["error"]["code"], "switchbot_credentials_required");
    let content = std::fs::read_to_string(f.state.config_path.as_ref()).unwrap();
    assert!(!content.contains("[switchbot]"), "{content}");
}

#[tokio::test]
async fn soul_whitelist_rejects_unknown_names() {
    let f = fixture(with_token_token()).await;
    let req = bearer(get("/api/soul?name=../etc/passwd"), TEST_TOKEN);
    let res = f.app.clone().oneshot(req).await.unwrap();
    assert_eq!(res.status(), StatusCode::BAD_REQUEST);
    let body = body_json(res).await;
    assert_eq!(body["error"]["code"], "unknown_soul_file");
}

#[tokio::test]
async fn soul_read_write_roundtrip_with_backup() {
    let f = fixture(with_token_token()).await;
    // Seed the file under the fixture home.
    let soul = f.state.home_dir.as_ref().unwrap().join("SOUL.md");
    std::fs::write(&soul, b"old soul").unwrap();

    let req = bearer(get("/api/soul?name=SOUL.md"), TEST_TOKEN);
    let res = f.app.clone().oneshot(req).await.unwrap();
    let body = body_json(res).await;
    assert_eq!(body["content"], "old soul");

    let req = bearer(
        Request::builder()
            .method("PUT")
            .uri("/api/soul")
            .header(header::CONTENT_TYPE, "application/json")
            .body(Body::from(
                json!({ "name": "SOUL.md", "content": "# new soul" }).to_string(),
            ))
            .unwrap(),
        TEST_TOKEN,
    );
    let res = f.app.clone().oneshot(req).await.unwrap();
    assert_eq!(res.status(), StatusCode::OK);
    assert_eq!(std::fs::read_to_string(&soul).unwrap(), "# new soul");
    assert!(
        soul.with_file_name("SOUL.md.bak").exists(),
        "soul backup written"
    );

    // Empty content refused (don't nuke identity by fat-fingering).
    let req = bearer(
        Request::builder()
            .method("PUT")
            .uri("/api/soul")
            .header(header::CONTENT_TYPE, "application/json")
            .body(Body::from(
                json!({ "name": "SOUL.md", "content": "" }).to_string(),
            ))
            .unwrap(),
        TEST_TOKEN,
    );
    let res = f.app.clone().oneshot(req).await.unwrap();
    assert_eq!(res.status(), StatusCode::BAD_REQUEST);
}

// ---------------------------------------------------------------------------
// Data endpoints
// ---------------------------------------------------------------------------

fn make_task(id: &str) -> ScheduledTask {
    ScheduledTask {
        id: id.into(),
        scheduler_job_id: None,
        user_id: "1".into(),
        chat_id: "1".into(),
        platform: "telegram".into(),
        trigger_type: "recurring".into(),
        trigger_value: "0 30 7 * * *".into(),
        prompt: "weather report".into(),
        description: "Daily weather".into(),
        status: "active".into(),
        created_at: "2026-09-01T00:00:00Z".into(),
        next_run_at: Some("2026-09-23T07:30:00+08:00".into()),
        deleted_at: None,
        bot_id: rustfox::platform::DEFAULT_BOT_ID.into(),
        timezone: "UTC".into(),
        expected_artifact: None,
        artifact_grace_secs: rustfox::scheduler::completion::DEFAULT_ARTIFACT_GRACE_SECS,
    }
}

// ---------------------------------------------------------------------------
// T3 — task CRUD + real re-arm (ADR-0011a R6)
// ---------------------------------------------------------------------------

fn put_json(path: &str, body: Value) -> Request<Body> {
    Request::builder()
        .method("PUT")
        .uri(path)
        .header(header::CONTENT_TYPE, "application/json")
        .body(Body::from(body.to_string()))
        .unwrap()
}

fn post_empty(path: &str) -> Request<Body> {
    Request::builder()
        .method("POST")
        .uri(path)
        .body(Body::empty())
        .unwrap()
}

#[tokio::test]
async fn task_create_validates_and_arms() {
    let f = fixture(with_token_token()).await;
    // 4-field cron is rejected (ADR-0021 accepts 5 or 6)
    let res = f
        .app
        .clone()
        .oneshot(bearer(
            post_json(
                "/api/tasks",
                json!({"name":"x","prompt":"p","triggerType":"recurring","triggerValue":"7 * * *"}),
            ),
            TEST_TOKEN,
        ))
        .await
        .unwrap();
    assert_eq!(res.status(), StatusCode::BAD_REQUEST);
    assert_eq!(body_json(res).await["error"]["code"], "invalid_cron");
    assert_eq!(f.fake.counters.arm_calls.load(Ordering::SeqCst), 0);

    // valid 6-field cron → 201 + armed + persisted with scheduler id
    let res = f
        .app
        .clone()
        .oneshot(bearer(
            post_json(
                "/api/tasks",
                json!({"name":"Standup nudge","prompt":"ping me","triggerType":"recurring","triggerValue":"0 30 9 * * 1-5"}),
            ),
            TEST_TOKEN,
        ))
        .await
        .unwrap();
    assert_eq!(res.status(), StatusCode::CREATED);
    let body = body_json(res).await;
    let id = body["id"].as_str().unwrap().to_string();
    assert!(body["schedulerJobId"].is_string());
    assert_eq!(f.fake.counters.arm_calls.load(Ordering::SeqCst), 1);
    let row = f.state.task_store.get_by_id(&id).await.unwrap().unwrap();
    assert_eq!(row.status, "active");
    assert!(
        row.scheduler_job_id.is_some(),
        "job id must persist for disable"
    );
}

/// ADR-0021: a 5-field cron is padded with seconds `0`, stored and echoed.
#[tokio::test]
async fn task_create_pads_five_field_cron() {
    let f = fixture(with_token_token()).await;
    let res = f
        .app
        .clone()
        .oneshot(bearer(
            post_json(
                "/api/tasks",
                json!({"name":"Daily","prompt":"p","triggerType":"recurring","triggerValue":"0 9 * * *"}),
            ),
            TEST_TOKEN,
        ))
        .await
        .unwrap();
    assert_eq!(res.status(), StatusCode::CREATED);
    let body = body_json(res).await;
    assert_eq!(body["triggerValue"], "0 0 9 * * *");
    let id = body["id"].as_str().unwrap();
    let row = f.state.task_store.get_by_id(id).await.unwrap().unwrap();
    assert_eq!(row.trigger_value, "0 0 9 * * *");
}

/// ADR-0021: PUT normalises a 5-field cron and still rejects 4 fields.
#[tokio::test]
async fn task_update_pads_five_field_and_rejects_four() {
    let f = fixture(with_token_token()).await;
    f.state.task_store.create(&make_task("u5")).await.unwrap();
    let res = f
        .app
        .clone()
        .oneshot(bearer(
            put_json("/api/tasks/u5", json!({"triggerValue":"15 8 * * 1-5"})),
            TEST_TOKEN,
        ))
        .await
        .unwrap();
    assert_eq!(res.status(), StatusCode::OK);
    assert_eq!(
        body_json(res).await["updated"]["triggerValue"],
        "0 15 8 * * 1-5"
    );
    let row = f.state.task_store.get_by_id("u5").await.unwrap().unwrap();
    assert_eq!(row.trigger_value, "0 15 8 * * 1-5");

    let res = f
        .app
        .clone()
        .oneshot(bearer(
            put_json("/api/tasks/u5", json!({"triggerValue":"8 * * 1-5"})),
            TEST_TOKEN,
        ))
        .await
        .unwrap();
    assert_eq!(res.status(), StatusCode::BAD_REQUEST);
    assert_eq!(body_json(res).await["error"]["code"], "invalid_cron");
    let row = f.state.task_store.get_by_id("u5").await.unwrap().unwrap();
    assert_eq!(row.trigger_value, "0 15 8 * * 1-5");
}

#[tokio::test]
async fn task_create_rejects_past_oneshot_and_blank_prompt() {
    let f = fixture(with_token_token()).await;
    let res = f
        .app
        .clone()
        .oneshot(bearer(
            post_json(
                "/api/tasks",
                json!({"name":"old","prompt":"p","triggerType":"one_shot","triggerValue":"2020-01-01T09:00:00"}),
            ),
            TEST_TOKEN,
        ))
        .await
        .unwrap();
    assert_eq!(res.status(), StatusCode::BAD_REQUEST);
    assert_eq!(body_json(res).await["error"]["code"], "invalid_trigger");

    let res = f
        .app
        .clone()
        .oneshot(bearer(
            post_json(
                "/api/tasks",
                json!({"name":"blank","prompt":"   ","triggerType":"recurring","triggerValue":"0 0 0 * * *"}),
            ),
            TEST_TOKEN,
        ))
        .await
        .unwrap();
    assert_eq!(res.status(), StatusCode::BAD_REQUEST);
    assert_eq!(body_json(res).await["error"]["code"], "empty_prompt");
}

#[tokio::test]
async fn task_create_rolls_back_row_when_arm_fails() {
    let f = fixture(with_token_token()).await;
    f.fake.counters.arm_fail.store(true, Ordering::SeqCst);
    let res = f
        .app
        .clone()
        .oneshot(bearer(
            post_json(
                "/api/tasks",
                json!({"name":"Doomed","prompt":"p","triggerType":"recurring","triggerValue":"0 0 0 * * *"}),
            ),
            TEST_TOKEN,
        ))
        .await
        .unwrap();
    assert_eq!(res.status(), StatusCode::BAD_REQUEST);
    assert_eq!(body_json(res).await["error"]["code"], "arm_failed");
    // The row must NOT linger as an active-but-unarmed zombie (silently
    // resurface on restart): it is soft-deleted by the rollback.
    let listed = f.state.task_store.list_all_active().await.unwrap();
    assert!(
        listed.iter().all(|t| t.description != "Doomed"),
        "rolled-back task still active"
    );
}

#[tokio::test]
async fn task_create_persists_expected_artifact_and_rejects_bad_glob() {
    let f = fixture(with_token_token()).await;
    let res = f
        .app
        .clone()
        .oneshot(bearer(
            post_json(
                "/api/tasks",
                json!({
                    "name": "Paper",
                    "prompt": "write the paper",
                    "triggerType": "recurring",
                    "triggerValue": "0 0 8 * * *",
                    "expectedArtifact": "workspace/newsheet/frontpage-*.jpg",
                    "artifactGraceSecs": 300
                }),
            ),
            TEST_TOKEN,
        ))
        .await
        .unwrap();
    assert_eq!(res.status(), StatusCode::CREATED);
    let id = body_json(res).await["id"].as_str().unwrap().to_string();
    let row = f.state.task_store.get_by_id(&id).await.unwrap().unwrap();
    assert_eq!(
        row.expected_artifact.as_deref(),
        Some("workspace/newsheet/frontpage-*.jpg")
    );
    assert_eq!(row.artifact_grace_secs, 300);

    let listed = f
        .app
        .clone()
        .oneshot(bearer(get("/api/tasks"), TEST_TOKEN))
        .await
        .unwrap();
    let body = body_json(listed).await;
    let item = body
        .as_array()
        .unwrap()
        .iter()
        .find(|t| t["id"] == id)
        .unwrap();
    assert_eq!(
        item["expectedArtifact"],
        "workspace/newsheet/frontpage-*.jpg"
    );
    assert_eq!(item["artifactGraceSecs"], 300);

    let bad = f
        .app
        .clone()
        .oneshot(bearer(
            post_json(
                "/api/tasks",
                json!({
                    "name": "Bad",
                    "prompt": "p",
                    "triggerType": "recurring",
                    "triggerValue": "0 0 8 * * *",
                    "expectedArtifact": "../secret/*.md"
                }),
            ),
            TEST_TOKEN,
        ))
        .await
        .unwrap();
    assert_eq!(bad.status(), StatusCode::BAD_REQUEST);
    assert_eq!(
        body_json(bad).await["error"]["code"],
        "invalid_artifact_glob"
    );

    let grace = f
        .app
        .clone()
        .oneshot(bearer(
            put_json(
                &format!("/api/tasks/{id}"),
                json!({"artifactGraceSecs": 100}),
            ),
            TEST_TOKEN,
        ))
        .await
        .unwrap();
    assert_eq!(grace.status(), StatusCode::BAD_REQUEST);
    assert_eq!(
        body_json(grace).await["error"]["code"],
        "invalid_artifact_grace"
    );

    let cleared = f
        .app
        .clone()
        .oneshot(bearer(
            put_json(
                &format!("/api/tasks/{id}"),
                json!({"expectedArtifact": null}),
            ),
            TEST_TOKEN,
        ))
        .await
        .unwrap();
    assert_eq!(cleared.status(), StatusCode::OK);
    let row = f.state.task_store.get_by_id(&id).await.unwrap().unwrap();
    assert!(row.expected_artifact.is_none());
    assert_eq!(row.artifact_grace_secs, 300);
}

#[tokio::test]
async fn task_update_rearms_active_and_refuses_type_change() {
    let f = fixture(with_token_token()).await;
    f.state.task_store.create(&make_task("u1")).await.unwrap();
    let before = f.fake.counters.arm_calls.load(Ordering::SeqCst);

    let res = f
        .app
        .clone()
        .oneshot(bearer(
            put_json(
                "/api/tasks/u1",
                json!({"prompt":"new prompt","name":"Renamed"}),
            ),
            TEST_TOKEN,
        ))
        .await
        .unwrap();
    assert_eq!(res.status(), StatusCode::OK);
    let body = body_json(res).await;
    assert_eq!(body["rearmed"], true);
    assert!(body["schedulerJobId"].is_string());
    let ac = f.fake.counters.arm_calls.load(Ordering::SeqCst);
    assert_eq!(ac, before + 1, "active task edit must re-arm exactly once");
    let row = f.state.task_store.get_by_id("u1").await.unwrap().unwrap();
    assert_eq!(row.prompt, "new prompt");
    assert_eq!(row.description, "Renamed");

    // triggerType is immutable (different mechanism → delete + recreate)
    let res = f
        .app
        .clone()
        .oneshot(bearer(
            put_json(
                "/api/tasks/u1",
                json!({"triggerType":"one_shot","triggerValue":"2099-01-01T09:00:00"}),
            ),
            TEST_TOKEN,
        ))
        .await
        .unwrap();
    assert_eq!(res.status(), StatusCode::BAD_REQUEST);
    assert_eq!(
        body_json(res).await["error"]["code"],
        "trigger_type_immutable"
    );

    // bad cron on a recurring task → invalid_cron, row untouched
    let res = f
        .app
        .clone()
        .oneshot(bearer(
            put_json(
                "/api/tasks/u1",
                json!({"triggerValue":"not a cron at all here"}),
            ),
            TEST_TOKEN,
        ))
        .await
        .unwrap();
    assert_eq!(res.status(), StatusCode::BAD_REQUEST);
    assert_eq!(body_json(res).await["error"]["code"], "invalid_cron");
    let row = f.state.task_store.get_by_id("u1").await.unwrap().unwrap();
    assert_eq!(
        row.trigger_value, "0 30 7 * * *",
        "rejected edit must not touch row"
    );

    // unknown id → 404
    let res = f
        .app
        .clone()
        .oneshot(bearer(
            put_json("/api/tasks/nope", json!({"prompt":"x"})),
            TEST_TOKEN,
        ))
        .await
        .unwrap();
    assert_eq!(res.status(), StatusCode::NOT_FOUND);
}

#[tokio::test]
async fn task_delete_is_soft_and_preserves_history() {
    let f = fixture(with_token_token()).await;
    f.state.task_store.create(&make_task("d1")).await.unwrap();
    f.state
        .task_store
        .insert_run(
            "r1",
            "d1",
            "2026-09-24T07:30:00",
            Some("ok"),
            None,
            "completed",
        )
        .await
        .unwrap();

    let res = f
        .app
        .clone()
        .oneshot(bearer(
            Request::builder()
                .method("DELETE")
                .uri("/api/tasks/d1")
                .body(Body::empty())
                .unwrap(),
            TEST_TOKEN,
        ))
        .await
        .unwrap();
    assert_eq!(res.status(), StatusCode::OK);
    let body = body_json(res).await;
    assert_eq!(body["softDeleted"], true);
    assert_eq!(body["historyPreserved"], true);
    assert_eq!(f.fake.counters.disarm_calls.load(Ordering::SeqCst), 1);

    // hidden from listing (GET /api/tasks), gone from active queries…
    let res = f
        .app
        .clone()
        .oneshot(bearer(get("/api/tasks"), TEST_TOKEN))
        .await
        .unwrap();
    let body = body_json(res).await;
    assert!(
        body.as_array().unwrap().iter().all(|t| t["id"] != "d1"),
        "deleted task listed"
    );
    // …but the row and ALL run history survive as evidence (R6).
    let raw = f.state.task_store.get_by_id("d1").await.unwrap();
    assert!(raw.is_some(), "soft-deleted row must survive");
    assert!(raw.unwrap().deleted_at.is_some());
    let runs = f.state.task_store.get_task_runs("d1", 10).await.unwrap();
    assert_eq!(runs.len(), 1, "run history must survive task deletion");

    // second delete / edit of a deleted task → 404
    let res = f
        .app
        .clone()
        .oneshot(bearer(
            Request::builder()
                .method("DELETE")
                .uri("/api/tasks/d1")
                .body(Body::empty())
                .unwrap(),
            TEST_TOKEN,
        ))
        .await
        .unwrap();
    assert_eq!(res.status(), StatusCode::NOT_FOUND);
}

#[tokio::test]
async fn task_enable_really_arms_no_restart_lie() {
    let f = fixture(with_token_token()).await;
    let mut t = make_task("e1");
    t.status = "paused".into();
    f.state.task_store.create(&t).await.unwrap();
    let before = f.fake.counters.arm_calls.load(Ordering::SeqCst);

    let res = f
        .app
        .clone()
        .oneshot(bearer(post_empty("/api/tasks/e1/enable"), TEST_TOKEN))
        .await
        .unwrap();
    assert_eq!(res.status(), StatusCode::OK);
    let body = body_json(res).await;
    assert_eq!(body["enabled"], true);
    // The restartToSchedule fib is dead: a real job id comes back instead.
    assert_eq!(body.get("restartToSchedule"), None);
    assert!(body["schedulerJobId"].is_string());
    assert_eq!(f.fake.counters.arm_calls.load(Ordering::SeqCst), before + 1);
    assert_eq!(
        f.state
            .task_store
            .get_by_id("e1")
            .await
            .unwrap()
            .unwrap()
            .status,
        "active"
    );
}

#[tokio::test]
async fn task_enable_past_oneshot_400_and_status_rolls_back() {
    let f = fixture(with_token_token()).await;
    let mut t = make_task("e2");
    t.status = "paused".into();
    t.trigger_type = "one_shot".into();
    t.trigger_value = "2020-01-01T09:00:00".into();
    f.state.task_store.create(&t).await.unwrap();

    let res = f
        .app
        .clone()
        .oneshot(bearer(post_empty("/api/tasks/e2/enable"), TEST_TOKEN))
        .await
        .unwrap();
    assert_eq!(res.status(), StatusCode::BAD_REQUEST);
    assert_eq!(body_json(res).await["error"]["code"], "trigger_passed");
    // status must roll back to paused — not left "active" but unarmed
    assert_eq!(
        f.state
            .task_store
            .get_by_id("e2")
            .await
            .unwrap()
            .unwrap()
            .status,
        "paused"
    );
}

#[tokio::test]
async fn tasks_listing_exposes_editable_fields() {
    let f = fixture(with_token_token()).await;
    f.state.task_store.create(&make_task("l1")).await.unwrap();
    let res = f
        .app
        .clone()
        .oneshot(bearer(get("/api/tasks"), TEST_TOKEN))
        .await
        .unwrap();
    let body = body_json(res).await;
    let t = &body.as_array().unwrap()[0];
    assert_eq!(t["id"], "l1");
    assert_eq!(t["prompt"], "weather report");
    assert_eq!(t["triggerType"], "recurring");
    assert_eq!(t["triggerValue"], "0 30 7 * * *");
    assert_eq!(t["status"], "active");
    assert_eq!(t["platform"], "telegram");
}

#[tokio::test]
async fn task_update_paused_saves_without_rearming() {
    let f = fixture(with_token_token()).await;
    let mut t = make_task("u2");
    t.status = "paused".into();
    f.state.task_store.create(&t).await.unwrap();
    let before = f.fake.counters.arm_calls.load(Ordering::SeqCst);

    let res = f
        .app
        .clone()
        .oneshot(bearer(
            put_json("/api/tasks/u2", json!({"prompt":"edited while paused"})),
            TEST_TOKEN,
        ))
        .await
        .unwrap();
    assert_eq!(res.status(), StatusCode::OK);
    assert_eq!(body_json(res).await["rearmed"], false);
    assert_eq!(
        f.fake.counters.arm_calls.load(Ordering::SeqCst),
        before,
        "paused edit must not arm"
    );
    assert_eq!(
        f.state
            .task_store
            .get_by_id("u2")
            .await
            .unwrap()
            .unwrap()
            .prompt,
        "edited while paused"
    );
}
#[tokio::test]
async fn tasks_listing_maps_fields() {
    let f = fixture(with_token_token()).await;
    f.state.task_store.create(&make_task("t1")).await.unwrap();
    let req = bearer(get("/api/tasks"), TEST_TOKEN);
    let res = f.app.clone().oneshot(req).await.unwrap();
    assert_eq!(res.status(), StatusCode::OK);
    let body = body_json(res).await;
    assert_eq!(body.as_array().unwrap().len(), 1);
    assert_eq!(body[0]["id"], "t1");
    assert_eq!(body[0]["name"], "Daily weather");
    assert_eq!(body[0]["cron"], "0 30 7 * * *");
    assert_eq!(body[0]["enabled"], true);
    assert_eq!(body[0]["nextRun"], "2026-09-23T07:30:00+08:00");
}

#[tokio::test]
async fn task_disable_flips_status_and_removes_job() {
    let f = fixture(with_token_token()).await;
    f.state.task_store.create(&make_task("t2")).await.unwrap();
    let req = bearer(
        Request::builder()
            .method("POST")
            .uri("/api/tasks/t2/disable")
            .body(Body::empty())
            .unwrap(),
        TEST_TOKEN,
    );
    let res = f.app.clone().oneshot(req).await.unwrap();
    assert_eq!(res.status(), StatusCode::OK);
    let body = body_json(res).await;
    assert_eq!(body["enabled"], false);
    let listed = f.state.task_store.list_all_active().await.unwrap();
    assert!(
        listed.iter().all(|t| t.id != "t2"),
        "disabled task still active"
    );
}

#[tokio::test]
async fn task_enable_unknown_id_404() {
    let f = fixture(with_token_token()).await;
    let req = bearer(
        Request::builder()
            .method("POST")
            .uri("/api/tasks/nope/enable")
            .body(Body::empty())
            .unwrap(),
        TEST_TOKEN,
    );
    let res = f.app.clone().oneshot(req).await.unwrap();
    assert_eq!(res.status(), StatusCode::NOT_FOUND);
}

#[tokio::test]
async fn agents_list_main_is_processing_marks_running() {
    let f = fixture(with_token_token()).await;
    f.fake.busy.store(true, Ordering::SeqCst);
    let res = f
        .app
        .clone()
        .oneshot(bearer(get("/api/agents"), TEST_TOKEN))
        .await
        .unwrap();
    assert_eq!(res.status(), StatusCode::OK);
    let body = body_json(res).await;
    let rows = body.as_array().unwrap();
    let main = rows.iter().find(|r| r["id"] == "main").unwrap();
    assert_eq!(main["status"], "running");
    assert_eq!(main["live_signal"], true);
    assert_eq!(main["definition_only"], false);
    let sub = rows.iter().find(|r| r["name"] == "fake-agent").unwrap();
    assert_eq!(sub["status"], "idle");
    assert_eq!(sub["live_signal"], true);
    assert_eq!(sub["definition_only"], false);
}

#[tokio::test]
async fn agents_list_seat_run_tag_marks_named_seat_running_then_clears() {
    let f = fixture(with_token_token()).await;
    {
        let _g = f.fake.seat_run.enter("fake-agent");
        let res = f
            .app
            .clone()
            .oneshot(bearer(get("/api/agents"), TEST_TOKEN))
            .await
            .unwrap();
        assert_eq!(res.status(), StatusCode::OK);
        let body = body_json(res).await;
        let rows = body.as_array().unwrap();
        let main = rows.iter().find(|r| r["id"] == "main").unwrap();
        assert_eq!(main["status"], "idle", "untagged main must not fake busy");
        let sub = rows.iter().find(|r| r["name"] == "fake-agent").unwrap();
        assert_eq!(sub["status"], "running");
        assert_eq!(sub["live_signal"], true);
        assert_eq!(sub["definition_only"], false);
        assert!(sub["lastActive"].as_str().is_some());
    }
    // Guard dropped → clear.
    let res = f
        .app
        .clone()
        .oneshot(bearer(get("/api/agents"), TEST_TOKEN))
        .await
        .unwrap();
    let body = body_json(res).await;
    let sub = body
        .as_array()
        .unwrap()
        .iter()
        .find(|r| r["name"] == "fake-agent")
        .unwrap();
    assert_eq!(sub["status"], "idle");
    assert!(sub["lastActive"].is_null());
}

#[tokio::test]
async fn agents_list_definition_only_never_fakes_busy() {
    let f = fixture(with_token_token()).await;
    f.fake
        .definition_only
        .lock()
        .unwrap()
        .push("fake-agent".into());
    // Even if a stale tag were present, definition-only seats stay idle.
    let _g = f.fake.seat_run.enter("fake-agent");
    let res = f
        .app
        .clone()
        .oneshot(bearer(get("/api/agents"), TEST_TOKEN))
        .await
        .unwrap();
    assert_eq!(res.status(), StatusCode::OK);
    let body = body_json(res).await;
    let sub = body
        .as_array()
        .unwrap()
        .iter()
        .find(|r| r["name"] == "fake-agent")
        .unwrap();
    assert_eq!(sub["status"], "idle");
    assert_eq!(sub["live_signal"], false);
    assert_eq!(sub["definition_only"], true);
}

#[tokio::test]
async fn agents_skills_reload_endpoints() {
    let f = fixture(with_token_token()).await;
    let res = f
        .app
        .clone()
        .oneshot(bearer(get("/api/agents/skills"), TEST_TOKEN))
        .await
        .unwrap();
    assert_eq!(res.status(), StatusCode::OK);
    let body = body_json(res).await;
    assert_eq!(body.as_array().unwrap().len(), 2); // 1 skill + 1 agent

    let res = f
        .app
        .clone()
        .oneshot(bearer(
            Request::builder()
                .method("POST")
                .uri("/api/agents/reload")
                .body(Body::empty())
                .unwrap(),
            TEST_TOKEN,
        ))
        .await
        .unwrap();
    assert_eq!(res.status(), StatusCode::OK);
    let body = body_json(res).await;
    assert_eq!(body["skillsLoaded"], 1);
}

#[tokio::test]
async fn stats_reports_portal_enabled_and_counts() {
    let f = fixture(with_token_token()).await;
    let res = f
        .app
        .clone()
        .oneshot(bearer(get("/api/stats"), TEST_TOKEN))
        .await
        .unwrap();
    assert_eq!(res.status(), StatusCode::OK);
    let body = body_json(res).await;
    assert_eq!(body["portalEnabled"], true);
    assert!(body.get("model").is_some());
}

#[tokio::test]
async fn chat_history_empty_conversation_ok() {
    let f = fixture(with_token_token()).await;
    let res = f
        .app
        .clone()
        .oneshot(bearer(get("/api/chat/history"), TEST_TOKEN))
        .await
        .unwrap();
    assert_eq!(res.status(), StatusCode::OK);
    let body = body_json(res).await;
    assert_eq!(body["messages"].as_array().unwrap().len(), 0);
    assert!(body["conversationId"].is_string());
}

async fn save_user_text(memory: &MemoryStore, conv: &str, text: &str) {
    memory
        .save_message(
            conv,
            &rustfox::llm::ChatMessage {
                role: "user".into(),
                content: Some(rustfox::llm::MessageContent::from_text(text)),
                tool_calls: None,
                tool_call_id: None,
                reasoning_content: None,
            },
        )
        .await
        .unwrap();
}

async fn archived_flag(memory: &MemoryStore, id: &str) -> i64 {
    let conn = memory.connection();
    let conn = conn.lock().await;
    conn.query_row(
        "SELECT COALESCE(is_archived, 0) FROM conversations WHERE id = ?1",
        rusqlite::params![id],
        |row| row.get(0),
    )
    .unwrap()
}

async fn message_count(memory: &MemoryStore, id: &str) -> i64 {
    let conn = memory.connection();
    let conn = conn.lock().await;
    conn.query_row(
        "SELECT COUNT(*) FROM messages WHERE conversation_id = ?1",
        rusqlite::params![id],
        |row| row.get(0),
    )
    .unwrap()
}

async fn set_updated_at(memory: &MemoryStore, id: &str, stamp: &str) {
    let conn = memory.connection();
    let conn = conn.lock().await;
    conn.execute(
        "UPDATE conversations SET updated_at = ?1 WHERE id = ?2",
        rusqlite::params![stamp, id],
    )
    .unwrap();
}

async fn active_web_count(memory: &MemoryStore) -> i64 {
    let conn = memory.connection();
    let conn = conn.lock().await;
    conn.query_row(
        "SELECT COUNT(*) FROM conversations
         WHERE platform = 'web' AND user_id = 'web'
           AND (is_archived IS NULL OR is_archived = 0)",
        [],
        |row| row.get(0),
    )
    .unwrap()
}

fn contents_of(body: &Value) -> Vec<&str> {
    body["messages"]
        .as_array()
        .unwrap()
        .iter()
        .filter_map(|m| m["content"].as_str())
        .collect()
}

#[tokio::test]
async fn chat_threads_create_requires_auth() {
    let f = fixture(with_token_token()).await;
    let res = f
        .app
        .clone()
        .oneshot(post_json("/api/chat/threads", json!({})))
        .await
        .unwrap();
    assert_eq!(res.status(), StatusCode::UNAUTHORIZED);
    let body = body_json(res).await;
    assert_eq!(body["error"]["code"], "unauthenticated");
}

#[tokio::test]
async fn chat_threads_create_archives_previous_and_send_stays_on_new_id() {
    let f = fixture(with_token_token()).await;
    let old = f
        .state
        .memory
        .get_or_create_conversation("web", "default", "web")
        .await
        .unwrap();
    save_user_text(&f.state.memory, &old, "alphaunique previous thread").await;
    let old_messages = message_count(&f.state.memory, &old).await;

    let telegram = f
        .state
        .memory
        .get_or_create_conversation("telegram", "default", "4242")
        .await
        .unwrap();
    save_user_text(&f.state.memory, &telegram, "telegram stays put").await;
    let other = f
        .state
        .memory
        .get_or_create_conversation("web", "default", "someone-else")
        .await
        .unwrap();
    save_user_text(&f.state.memory, &other, "other user thread").await;

    let created = f
        .app
        .clone()
        .oneshot(bearer(
            post_json("/api/chat/threads", json!({})),
            TEST_TOKEN,
        ))
        .await
        .unwrap();
    assert_eq!(created.status(), StatusCode::OK);
    let created_body = body_json(created).await;
    assert_eq!(created_body["created"], true);
    assert_eq!(created_body["previousId"], old);
    assert_eq!(created_body["title"], "New chat");
    assert_eq!(created_body["messageCount"], 0);
    let new_id = created_body["id"].as_str().unwrap().to_string();
    assert_ne!(new_id, old);
    assert_eq!(archived_flag(&f.state.memory, &old).await, 1);
    assert_eq!(message_count(&f.state.memory, &old).await, old_messages);
    assert_eq!(active_web_count(&f.state.memory).await, 1);
    assert_eq!(archived_flag(&f.state.memory, &telegram).await, 0);

    // Empty active thread: second POST (empty body) is a no-op.
    let again = f
        .app
        .clone()
        .oneshot(bearer(post_empty("/api/chat/threads"), TEST_TOKEN))
        .await
        .unwrap();
    assert_eq!(again.status(), StatusCode::OK);
    let again_body = body_json(again).await;
    assert_eq!(again_body["created"], false);
    assert!(again_body["previousId"].is_null());
    assert_eq!(again_body["id"], new_id);
    assert_eq!(active_web_count(&f.state.memory).await, 1);

    // Older archived row sorts after a more recently updated archived row.
    // updatedAt is the stored column, not the request clock.
    set_updated_at(&f.state.memory, &old, "2020-01-02 03:04:05").await;
    set_updated_at(&f.state.memory, &new_id, "2024-05-06 07:08:09").await;
    // A second archived web row (not a second active one) checks list order.
    {
        let conn = f.state.memory.connection();
        let conn = conn.lock().await;
        conn.execute(
            "INSERT INTO conversations (id, platform, bot_id, user_id, is_archived, updated_at)
             VALUES ('archived-mid', 'web', 'default', 'web', 1, '2023-06-07 08:09:10')",
            [],
        )
        .unwrap();
        conn.execute(
            "INSERT INTO messages (id, conversation_id, role, content)
             VALUES ('m-mid', 'archived-mid', 'user', 'middle archived title')",
            [],
        )
        .unwrap();
    }

    let threads_res = f
        .app
        .clone()
        .oneshot(bearer(get("/api/chat/threads"), TEST_TOKEN))
        .await
        .unwrap();
    assert_eq!(threads_res.status(), StatusCode::OK);
    let threads = body_json(threads_res).await;
    let rows = threads.as_array().unwrap();
    assert!(rows.len() >= 3, "threads: {threads}");
    assert_eq!(rows[0]["id"], new_id);
    assert_eq!(rows[0]["archived"], false);
    assert_eq!(rows[0]["updatedAt"], "2024-05-06T07:08:09Z");
    assert_eq!(rows[1]["id"], "archived-mid");
    assert_eq!(rows[1]["archived"], true);
    assert_eq!(rows[1]["title"], "middle archived title");
    assert_eq!(rows[1]["updatedAt"], "2023-06-07T08:09:10Z");
    assert_eq!(rows[2]["id"], old);
    assert_eq!(rows[2]["archived"], true);
    assert_eq!(rows[2]["title"], "alphaunique previous thread");
    assert_eq!(rows[2]["messageCount"], 1);
    assert_eq!(rows[2]["updatedAt"], "2020-01-02T03:04:05Z");
    assert!(
        f.state.memory.load_messages(&old).await.unwrap().is_empty(),
        "agent load_messages must stay empty for archived ids"
    );
    assert!(
        f.state
            .memory
            .load_messages("archived-mid")
            .await
            .unwrap()
            .is_empty(),
        "archived title/count must not depend on load_messages"
    );

    let old_hist = f
        .app
        .clone()
        .oneshot(bearer(
            get(&format!("/api/chat/history?conversationId={old}")),
            TEST_TOKEN,
        ))
        .await
        .unwrap();
    assert_eq!(old_hist.status(), StatusCode::OK);
    let old_hist_body = body_json(old_hist).await;
    assert_eq!(old_hist_body["conversationId"], old);
    assert_eq!(
        contents_of(&old_hist_body),
        vec!["alphaunique previous thread"]
    );
    assert_eq!(
        archived_flag(&f.state.memory, &old).await,
        1,
        "must not unarchive"
    );
    assert_eq!(
        f.state
            .memory
            .get_or_create_conversation("web", "default", "web")
            .await
            .unwrap(),
        new_id,
        "reading an old id must not get-or-create a replacement"
    );

    let active_hist = f
        .app
        .clone()
        .oneshot(bearer(get("/api/chat/history"), TEST_TOKEN))
        .await
        .unwrap();
    let active_hist_body = body_json(active_hist).await;
    assert_eq!(active_hist_body["conversationId"], new_id);
    assert!(contents_of(&active_hist_body).is_empty());

    for (label, id) in [
        ("telegram", telegram.as_str()),
        ("other-user", other.as_str()),
        ("missing", "00000000-0000-0000-0000-000000000000"),
    ] {
        let res = f
            .app
            .clone()
            .oneshot(bearer(
                get(&format!("/api/chat/history?conversationId={id}")),
                TEST_TOKEN,
            ))
            .await
            .unwrap();
        assert_eq!(res.status(), StatusCode::NOT_FOUND, "{label}");
        let body = body_json(res).await;
        assert_eq!(
            body["error"]["code"], "conversation_not_found",
            "{label}: {body}"
        );
    }

    *f.fake.persist.lock().unwrap() = Some(f.state.memory.clone());
    let send = f
        .app
        .clone()
        .oneshot(bearer(
            post_json("/api/chat", json!({ "text": "only-on-new" })),
            TEST_TOKEN,
        ))
        .await
        .unwrap();
    assert_eq!(send.status(), StatusCode::OK);
    let mut saw_new = false;
    for _ in 0..50 {
        tokio::time::sleep(std::time::Duration::from_millis(20)).await;
        let res = f
            .app
            .clone()
            .oneshot(bearer(get("/api/chat/history"), TEST_TOKEN))
            .await
            .unwrap();
        let body = body_json(res).await;
        if body["conversationId"] == new_id && contents_of(&body).contains(&"only-on-new") {
            saw_new = true;
            assert!(contents_of(&body).contains(&"fake answer"));
            assert!(!contents_of(&body).iter().any(|c| c.contains("alphaunique")));
            break;
        }
    }
    assert!(saw_new, "POST /api/chat must append on the new active id");
    let old_after = f
        .app
        .clone()
        .oneshot(bearer(
            get(&format!("/api/chat/history?conversationId={old}")),
            TEST_TOKEN,
        ))
        .await
        .unwrap();
    let old_after_body = body_json(old_after).await;
    assert_eq!(
        contents_of(&old_after_body),
        vec!["alphaunique previous thread"]
    );
    assert_eq!(message_count(&f.state.memory, &old).await, old_messages);

    f.state
        .memory
        .clear_conversation("telegram", "default", "4242")
        .await
        .unwrap();
    assert_eq!(archived_flag(&f.state.memory, &telegram).await, 1);
    assert_eq!(archived_flag(&f.state.memory, &new_id).await, 0);
    assert_eq!(active_web_count(&f.state.memory).await, 1);
    let found = f
        .state
        .memory
        .search_messages("alphaunique", 5)
        .await
        .unwrap();
    assert!(
        found.iter().any(|m| m
            .content
            .as_ref()
            .is_some_and(|c| c.as_text().contains("alphaunique"))),
        "archived web messages stay searchable"
    );
}

#[tokio::test]
async fn chat_threads_create_409_while_generation_running() {
    let f = fixture(with_token_token()).await;
    let old = f
        .state
        .memory
        .get_or_create_conversation("web", "default", "web")
        .await
        .unwrap();
    save_user_text(&f.state.memory, &old, "do not archive mid stream").await;
    f.state.chat_busy.store(true, Ordering::SeqCst);
    let res = f
        .app
        .clone()
        .oneshot(bearer(
            post_json("/api/chat/threads", json!({})),
            TEST_TOKEN,
        ))
        .await
        .unwrap();
    assert_eq!(res.status(), StatusCode::CONFLICT);
    let body = body_json(res).await;
    assert_eq!(body["error"]["code"], "chat_in_progress");
    assert_eq!(archived_flag(&f.state.memory, &old).await, 0);
    assert_eq!(
        f.state
            .memory
            .get_or_create_conversation("web", "default", "web")
            .await
            .unwrap(),
        old
    );
}

#[tokio::test]
async fn memory_search_smoke() {
    let f = fixture(with_token_token()).await;
    f.state
        .memory
        .remember("fact", "portal-test", "portal integration test fact", None)
        .await
        .unwrap();
    let res = f
        .app
        .clone()
        .oneshot(bearer(
            get("/api/memory/search?q=portal+integration"),
            TEST_TOKEN,
        ))
        .await
        .unwrap();
    assert_eq!(res.status(), StatusCode::OK);
    let body = body_json(res).await;
    assert!(
        body.as_array().unwrap().iter().any(|i| {
            i["text"].as_str().unwrap_or("").contains("portal")
                && i["evidence"]["kind"] == "unknown"
                && i["evidenceText"].as_str().unwrap_or("").contains("無來源")
        }),
        "search miss: {body}"
    );
}

fn kinds_of(body: &Value) -> Vec<&str> {
    body.as_array()
        .unwrap()
        .iter()
        .map(|i| i["kind"].as_str().unwrap_or(""))
        .collect()
}

fn texts_of(body: &Value) -> String {
    body.as_array()
        .unwrap()
        .iter()
        .filter_map(|i| i["text"].as_str())
        .collect::<Vec<_>>()
        .join("\n")
}

#[tokio::test]
async fn memory_browse_lists_conversations_and_splits_fact_knowledge() {
    use rustfox::llm::{ChatMessage, MessageContent};

    let f = fixture(with_token_token()).await;
    f.state
        .memory
        .remember("fact", "city", "beta-fact-value", None)
        .await
        .unwrap();
    f.state
        .memory
        .remember("knowledge", "note", "alpha-knowledge-value", None)
        .await
        .unwrap();
    let conv = f
        .state
        .memory
        .get_or_create_conversation("web", "default", "portal-user")
        .await
        .unwrap();
    f.state
        .memory
        .save_message(
            &conv,
            &ChatMessage {
                role: "user".into(),
                content: Some(MessageContent::from_text("pong browse message")),
                tool_calls: None,
                tool_call_id: None,
                reasoning_content: None,
            },
        )
        .await
        .unwrap();

    async fn search(app: &axum::Router, path: &str) -> Value {
        let res = app
            .clone()
            .oneshot(bearer(get(path), TEST_TOKEN))
            .await
            .unwrap();
        assert_eq!(res.status(), StatusCode::OK);
        body_json(res).await
    }

    let conv_only = search(&f.app, "/api/memory/search?q=&kind=conversation").await;
    let conv_text = texts_of(&conv_only);
    assert!(conv_text.contains("pong browse"), "{conv_text}");
    assert_eq!(kinds_of(&conv_only), vec!["conversation"]);

    let all = search(&f.app, "/api/memory/search?q=").await;
    let all_text = texts_of(&all);
    assert!(
        all_text.contains("pong browse"),
        "all missing messages: {all_text}"
    );
    assert!(
        all_text.contains("beta-fact-value"),
        "all missing fact: {all_text}"
    );
    assert!(
        all_text.contains("alpha-knowledge-value"),
        "all missing knowledge: {all_text}"
    );
    let all_kinds = kinds_of(&all);
    assert!(all_kinds.contains(&"conversation"));
    assert!(all_kinds.contains(&"fact"));
    assert!(all_kinds.contains(&"knowledge"));

    let explicit_all = search(&f.app, "/api/memory/search?q=&kind=all").await;
    assert!(texts_of(&explicit_all).contains("pong browse"));

    let facts = search(&f.app, "/api/memory/search?q=&kind=fact").await;
    let fact_text = texts_of(&facts);
    assert!(fact_text.contains("beta-fact-value"), "{fact_text}");
    assert!(!fact_text.contains("alpha-knowledge-value"), "{fact_text}");
    assert!(!fact_text.contains("pong browse"), "{fact_text}");
    assert!(kinds_of(&facts).iter().all(|k| *k == "fact"));

    let knowledge = search(&f.app, "/api/memory/search?q=&kind=knowledge").await;
    let know_text = texts_of(&knowledge);
    assert!(know_text.contains("alpha-knowledge-value"), "{know_text}");
    assert!(!know_text.contains("beta-fact-value"), "{know_text}");
    assert!(!know_text.contains("pong browse"), "{know_text}");
    assert!(kinds_of(&knowledge).iter().all(|k| *k == "knowledge"));
}

// ---------------------------------------------------------------------------
// Static serving (SPA + fallback)
// ---------------------------------------------------------------------------

#[tokio::test]
async fn unknown_api_path_404_json_not_spa() {
    let f = fixture(with_token_token()).await;
    let res = f
        .app
        .clone()
        .oneshot(bearer(get("/api/nonexistent"), TEST_TOKEN))
        .await
        .unwrap();
    assert_eq!(res.status(), StatusCode::NOT_FOUND);
    // SPA fallback must NOT swallow /api/* — it would confuse clients.
    let ct = res
        .headers()
        .get(header::CONTENT_TYPE)
        .and_then(|v| v.to_str().ok())
        .unwrap_or_default();
    assert!(
        ct.contains("application/json") || ct.contains("text/plain"),
        "ct={ct}"
    );
}

// ===========================================================================
// Skills/agents control plane (ADR 0011) — T1
// ===========================================================================

/// Fixture with skills/agents directories pointed at temp dirs.
/// (Config::load leaves them empty without resolve(); control handlers join
/// against them directly.)
async fn control_fixture() -> Fixture {
    let dir = tempfile::tempdir().unwrap();
    let home = dir.path().join("home");
    std::fs::create_dir_all(&home).unwrap();
    let skills = dir.path().join("skills");
    let agents = dir.path().join("agents");
    std::fs::create_dir_all(&skills).unwrap();
    std::fs::create_dir_all(&agents).unwrap();

    let portal = with_token_token();
    let config_path = write_config(dir.path(), portal.clone());
    let mut config = Config::load(&config_path).unwrap();
    config.resolved_home = Some(home.clone());
    config.skills.directory = skills;
    config.agents.directory = agents;

    let memory = MemoryStore::open_in_memory().unwrap();
    let fake = Arc::new(FakeAgent::new(config));
    let state = PortalState::new(
        fake.clone(),
        memory.clone(),
        ScheduledTaskStore::new(memory.connection()),
        portal,
        config_path,
        Some(home),
    );
    Fixture {
        app: rustfox::portal::router(state.clone()),
        state,
        fake,
        _dir: dir,
    }
}

impl Fixture {
    fn skills_dir(&self) -> PathBuf {
        self.state.agent.config().skills.directory.clone()
    }
    fn agents_dir(&self) -> PathBuf {
        self.state.agent.config().agents.directory.clone()
    }
}

fn write_skill_at(root: &Path, name: &str, body: &str) {
    let dir = root.join(name);
    std::fs::create_dir_all(&dir).unwrap();
    std::fs::write(dir.join("SKILL.md"), body).unwrap();
}

async fn cget(app: &axum::Router, path: &str) -> (StatusCode, Value) {
    let res = app
        .clone()
        .oneshot(bearer(get(path), TEST_TOKEN))
        .await
        .unwrap();
    let status = res.status();
    (status, body_json(res).await)
}

async fn cput(app: &axum::Router, path: &str, payload: Value) -> (StatusCode, Value) {
    let res = app
        .clone()
        .oneshot(
            Request::builder()
                .method("PUT")
                .uri(path)
                .header(header::AUTHORIZATION, format!("Bearer {TEST_TOKEN}"))
                .header(header::CONTENT_TYPE, "application/json")
                .body(Body::from(payload.to_string()))
                .unwrap(),
        )
        .await
        .unwrap();
    let status = res.status();
    (status, body_json(res).await)
}

async fn cpost(app: &axum::Router, path: &str, payload: Value) -> (StatusCode, Value) {
    let res = app
        .clone()
        .oneshot(
            Request::builder()
                .method("POST")
                .uri(path)
                .header(header::AUTHORIZATION, format!("Bearer {TEST_TOKEN}"))
                .header(header::CONTENT_TYPE, "application/json")
                .body(Body::from(payload.to_string()))
                .unwrap(),
        )
        .await
        .unwrap();
    let status = res.status();
    (status, body_json(res).await)
}

async fn cdel(app: &axum::Router, path: &str) -> (StatusCode, Value) {
    let req = Request::builder()
        .method("DELETE")
        .uri(path)
        .body(Body::empty())
        .unwrap();
    let res = app.clone().oneshot(bearer(req, TEST_TOKEN)).await.unwrap();
    let status = res.status();
    (status, body_json(res).await)
}

#[tokio::test]
async fn control_plane_requires_auth() {
    let fx = control_fixture().await;
    for path in ["/api/skills", "/api/skills/any", "/api/agents/any"] {
        let res = fx.app.clone().oneshot(get(path)).await.unwrap();
        assert_eq!(
            res.status(),
            StatusCode::UNAUTHORIZED,
            "{path} must be gated"
        );
    }
}

#[tokio::test]
async fn skills_list_has_kind_provenance_and_hides_artifacts() {
    let fx = control_fixture().await;
    write_skill_at(
        &fx.skills_dir(),
        "my-skill",
        "---\nname: my-skill\ndescription: d\n---\nbody",
    );
    std::fs::write(fx.skills_dir().join("solo.md"), "# solo").unwrap();
    write_skill_at(&fx.skills_dir(), "gone.deleted-20260925000000", "x");
    write_skill_at(&fx.skills_dir(), "alpha.bak", "x");

    let (status, body) = cget(&fx.app, "/api/skills").await;
    assert_eq!(status, StatusCode::OK);
    let names: Vec<&str> = body
        .as_array()
        .unwrap()
        .iter()
        .map(|v| v["name"].as_str().unwrap())
        .collect();
    assert!(names.contains(&"my-skill"), "dir-form listed: {names:?}");
    assert!(names.contains(&"solo"), "standalone .md listed by stem");
    assert!(
        !names
            .iter()
            .any(|n| n.contains(".deleted-") || n.ends_with(".bak")),
        "quarantine/backup artifacts leaked: {names:?}"
    );

    let entry = body
        .as_array()
        .unwrap()
        .iter()
        .find(|v| v["name"] == "my-skill")
        .unwrap();
    assert_eq!(entry["kind"], "skill");
    assert_eq!(entry["provenance"], "user");
    assert_eq!(entry["modified"], true, "never recorded in lock → user");
    assert_eq!(entry["deletable"], true);
}

#[tokio::test]
async fn skills_list_marks_bundled_names_not_deletable() {
    let fx = control_fixture().await;
    let bundled = rustfox::skills::embed::bundled_skill_names();
    assert!(!bundled.is_empty(), "builds embed the repo skills dir");
    write_skill_at(&fx.skills_dir(), &bundled[0], "# bundled copy");
    let (status, body) = cget(&fx.app, "/api/skills").await;
    assert_eq!(status, StatusCode::OK);
    let entry = body
        .as_array()
        .unwrap()
        .iter()
        .find(|v| v["name"].as_str() == Some(bundled[0].as_str()))
        .expect("bundled name listed");
    assert_eq!(entry["provenance"], "bundled");
    assert_eq!(entry["deletable"], false);
}

#[tokio::test]
async fn skill_detail_shape_and_file_list() {
    let fx = control_fixture().await;
    let dir = fx.skills_dir().join("rich");
    std::fs::create_dir_all(dir.join("scripts")).unwrap();
    std::fs::write(dir.join("SKILL.md"), "---\nname: rich\n---\nhi").unwrap();
    std::fs::write(dir.join("scripts/run.md"), "x").unwrap();
    std::fs::write(dir.join("notes.bak"), "old").unwrap();

    let (status, body) = cget(&fx.app, "/api/skills/rich").await;
    assert_eq!(status, StatusCode::OK);
    assert_eq!(body["provenance"], "user");
    assert_eq!(body["content"], "---\nname: rich\n---\nhi");
    let paths: Vec<&str> = body["files"]
        .as_array()
        .unwrap()
        .iter()
        .map(|f| f["path"].as_str().unwrap())
        .collect();
    assert!(paths.contains(&"SKILL.md"));
    assert!(paths.contains(&"scripts/run.md"));
    assert!(
        !paths.iter().any(|p| p.ends_with(".bak")),
        "bak leak: {paths:?}"
    );
}

#[tokio::test]
async fn skill_detail_404_and_invalid_name_400() {
    let fx = control_fixture().await;
    let (status, _) = cget(&fx.app, "/api/skills/nope-not-here").await;
    assert_eq!(status, StatusCode::NOT_FOUND);
    // %20 → space fails validate_skill_name (URL-decoding happens in axum)
    let (status, body) = cget(&fx.app, "/api/skills/not%20a%20name").await;
    assert_eq!(status, StatusCode::BAD_REQUEST);
    assert_eq!(body["error"]["code"], "invalid_name");
}

#[tokio::test]
async fn file_read_roundtrip() {
    let fx = control_fixture().await;
    let dir = fx.skills_dir().join("readable");
    std::fs::create_dir_all(dir.join("sub")).unwrap();
    std::fs::write(dir.join("sub/guide.md"), "guide body").unwrap();
    let (status, body) = cget(&fx.app, "/api/skills/readable/file?path=sub%2Fguide.md").await;
    assert_eq!(status, StatusCode::OK);
    assert_eq!(body["content"], "guide body");
}

#[tokio::test]
async fn write_gates_aux_ok_traversal_empty_mismatch() {
    let fx = control_fixture().await;
    write_skill_at(&fx.skills_dir(), "wr", "---\nname: wr\n---\nold");

    let (status, body) = cput(
        &fx.app,
        "/api/skills/wr/file",
        json!({"path": "docs/x.md", "content": "v1"}),
    )
    .await;
    assert_eq!(status, StatusCode::OK, "aux write: {body}");
    assert_eq!(body["bytes"], 2);
    assert!(fx.skills_dir().join("wr/docs/x.md").is_file());

    let (status, body) = cput(
        &fx.app,
        "/api/skills/wr/file",
        json!({"path": "../evil.md", "content": "x"}),
    )
    .await;
    assert_eq!(status, StatusCode::BAD_REQUEST);
    assert_eq!(body["error"]["code"], "invalid_path");

    let (status, body) = cput(
        &fx.app,
        "/api/skills/wr/file",
        json!({"path": "SKILL.md", "content": "   "}),
    )
    .await;
    assert_eq!(status, StatusCode::BAD_REQUEST);
    assert_eq!(body["error"]["code"], "empty_primary_file");

    let (status, body) = cput(
        &fx.app,
        "/api/skills/wr/file",
        json!({"path": "SKILL.md", "content": "---\nname: other\n---\nbody"}),
    )
    .await;
    assert_eq!(status, StatusCode::BAD_REQUEST);
    assert_eq!(body["error"]["code"], "frontmatter_name_mismatch");
}

#[tokio::test]
async fn write_primary_backs_up_old_content() {
    let fx = control_fixture().await;
    write_skill_at(&fx.skills_dir(), "ed", "v1 content");
    let (status, _) = cput(
        &fx.app,
        "/api/skills/ed/file",
        json!({"path": "SKILL.md", "content": "v2 content"}),
    )
    .await;
    assert_eq!(status, StatusCode::OK);
    assert_eq!(
        std::fs::read_to_string(fx.skills_dir().join("ed/SKILL.md")).unwrap(),
        "v2 content"
    );
    assert_eq!(
        std::fs::read_to_string(fx.skills_dir().join("ed/SKILL.md.bak")).unwrap(),
        "v1 content",
        "overwritten version must survive as .bak"
    );
}

#[tokio::test]
async fn put_update_only_404s_missing_entry() {
    // ADR 0011a R5: PUT is update-only; creation is POST with its own gate.
    let fx = control_fixture().await;
    let (status, body) = cput(
        &fx.app,
        "/api/skills/fresh/file",
        json!({"path": "SKILL.md", "content": "---\nname: fresh\n---\nhello"}),
    )
    .await;
    assert_eq!(status, StatusCode::NOT_FOUND, "PUT must not create: {body}");
    assert!(!fx.skills_dir().join("fresh").exists(), "no dir fabricated");
}

#[tokio::test]
async fn post_creates_skill_and_enforces_gates() {
    let fx = control_fixture().await;
    // happy path
    let (status, body) = cpost(
        &fx.app,
        "/api/skills",
        json!({"name": "fresh", "content": "---\nname: fresh\n---\nhello"}),
    )
    .await;
    assert_eq!(status, StatusCode::OK, "create path: {body}");
    assert_eq!(body["provenance"], "user");
    assert!(fx.skills_dir().join("fresh/SKILL.md").is_file());
    let (status, _) = cget(&fx.app, "/api/skills/fresh").await;
    assert_eq!(status, StatusCode::OK);

    // duplicate create -> 409
    let (status, body) = cpost(
        &fx.app,
        "/api/skills",
        json!({"name": "fresh", "content": "whatever"}),
    )
    .await;
    assert_eq!(status, StatusCode::CONFLICT, "dup create: {body}");

    // frontmatter mismatch refused AND the rolled-back dir must not linger
    let (status, body) = cpost(
        &fx.app,
        "/api/skills",
        json!({"name": "ghost", "content": "---\nname: other\n---\nx"}),
    )
    .await;
    assert_eq!(status, StatusCode::BAD_REQUEST, "fm gate: {body}");
    assert!(
        !fx.skills_dir().join("ghost").exists(),
        "rollback on gate failure"
    );
}

#[tokio::test]
async fn post_creates_agent_with_rendered_frontmatter() {
    // ADR 0011a R5: agents POST renders AGENT.md from structured fields.
    let fx = control_fixture().await;
    let (status, body) = cpost(
        &fx.app,
        "/api/agents",
        json!({
            "name": "scribe",
            "description": "Docs writer \"quoted\"",
            "model": "openai/gpt-5.5",
            "tools": ["read_file", "write_file"],
            "maxIterations": 6,
            "skipBootstrap": true,
            "content": "Write the docs.\nBe terse."
        }),
    )
    .await;
    assert_eq!(status, StatusCode::OK, "agent create: {body}");
    let raw = std::fs::read_to_string(fx.agents_dir().join("scribe/AGENT.md")).unwrap();
    assert!(raw.starts_with("---\n"), "frontmatter block: {raw}");
    assert!(raw.contains("name: scribe\n"));
    assert!(raw.contains("model: openai/gpt-5.5"));
    assert!(raw.contains("  - read_file"));
    assert!(raw.contains("max_iterations: 6"));
    assert!(raw.contains("skip_bootstrap: true"));
    assert!(raw.contains("Write the docs."), "body preserved");

    // tool gate applies to create too: unknown tool -> 400 + rollback
    let (status, body) = cpost(
        &fx.app,
        "/api/agents",
        json!({"name": "broken", "tools": ["nope_not_real"], "content": "x"}),
    )
    .await;
    assert_eq!(
        status,
        StatusCode::BAD_REQUEST,
        "tool gate on create: {body}"
    );
    assert_eq!(body["error"]["code"], "unknown_tools");
    assert!(
        !fx.agents_dir().join("broken").exists(),
        "rollback on tool gate"
    );
}

#[tokio::test]
async fn put_base_hash_conflict_and_force() {
    // ADR 0011a R4: optimistic locking for the Kan-vs-OpenCode race.
    let fx = control_fixture().await;
    write_skill_at(&fx.skills_dir(), "racy", "---\nname: racy\n---\noriginal");
    let (_, detail) = cget(&fx.app, "/api/skills/racy").await;
    let stale_hash = detail["fileHash"].as_str().unwrap().to_string();

    // simulate the other writer landing first (direct fs write, no hash loop)
    write_skill_at(
        &fx.skills_dir(),
        "racy",
        "---\nname: racy\n---\nsomeone else won",
    );

    // our save carries the stale ETag -> 409, file untouched
    let (status, body) = cput(
        &fx.app,
        "/api/skills/racy/file",
        json!({"path": "SKILL.md", "content": "---\nname: racy\n---\nmy edit",
               "baseHash": stale_hash}),
    )
    .await;
    assert_eq!(status, StatusCode::CONFLICT, "stale ETag: {body}");
    assert_eq!(body["error"]["code"], "changed_since_read");
    let on_disk = std::fs::read_to_string(fx.skills_dir().join("racy/SKILL.md")).unwrap();
    assert!(
        on_disk.contains("someone else won"),
        "refused write must not land"
    );

    // force path (no baseHash) still works — CLI parity escape hatch
    let (status, body) = cput(
        &fx.app,
        "/api/skills/racy/file",
        json!({"path": "SKILL.md", "content": "---\nname: racy\n---\nmy edit"}),
    )
    .await;
    assert_eq!(status, StatusCode::OK, "force write: {body}");

    // fresh hash after reload succeeds cleanly
    let (_, detail) = cget(&fx.app, "/api/skills/racy").await;
    let (status, body) = cput(
        &fx.app,
        "/api/skills/racy/file",
        json!({"path": "SKILL.md", "content": "---\nname: racy\n---\nsecond edit",
               "baseHash": detail["fileHash"]}),
    )
    .await;
    assert_eq!(status, StatusCode::OK, "matching hash: {body}");
}

#[tokio::test]
async fn delete_quarantines_instead_of_removing() {
    let fx = control_fixture().await;
    write_skill_at(&fx.skills_dir(), "doomed", "x");
    let (status, body) = cdel(&fx.app, "/api/skills/doomed").await;
    assert_eq!(status, StatusCode::OK);
    let q = body["quarantinedTo"].as_str().unwrap().to_string();
    assert!(q.starts_with("doomed-"), "quarantine name: {q}");
    assert!(!fx.skills_dir().join("doomed").exists());
    assert!(
        fx.skills_dir().join(".trash").join(&q).is_dir(),
        "content preserved in structural .trash (ADR 0011a R3)"
    );
    let (status, _) = cget(&fx.app, "/api/skills/doomed").await;
    assert_eq!(status, StatusCode::NOT_FOUND);
    // and it must not reappear in listings
    let (_, list) = cget(&fx.app, "/api/skills").await;
    assert!(list
        .as_array()
        .unwrap()
        .iter()
        .all(|v| v["name"].as_str() != Some("doomed")));
}

#[tokio::test]
async fn delete_bundled_skill_refused_with_guidance() {
    let fx = control_fixture().await;
    let bundled = rustfox::skills::embed::bundled_skill_names();
    write_skill_at(&fx.skills_dir(), &bundled[0], "local copy");
    let (status, body) = cdel(&fx.app, &format!("/api/skills/{}", bundled[0])).await;
    assert_eq!(status, StatusCode::FORBIDDEN);
    assert_eq!(body["error"]["code"], "bundled_readonly");
    let msg = body["error"]["message"].as_str().unwrap();
    assert!(msg.contains("binary"), "guidance should explain: {msg}");
    assert!(
        fx.skills_dir().join(&bundled[0]).is_dir(),
        "bundled dir must be untouched"
    );
}

#[tokio::test]
async fn agents_detail_parses_frontmatter_and_tool_gate() {
    let fx = control_fixture().await;
    let dir = fx.agents_dir().join("helper");
    std::fs::create_dir_all(&dir).unwrap();
    std::fs::write(
        dir.join("AGENT.md"),
        "---\nname: helper\ntools: [read_file, invoke_agent]\n---\nbody",
    )
    .unwrap();

    let (status, body) = cget(&fx.app, "/api/agents/helper").await;
    assert_eq!(status, StatusCode::OK);
    assert_eq!(body["kind"], "agent");
    assert_eq!(body["provenance"], "user");
    assert_eq!(body["tools"].as_array().unwrap().len(), 2);

    // saving an AGENT.md that declares a non-existent tool is gated…
    let (status, body) = cput(
        &fx.app,
        "/api/agents/helper/file",
        json!({"path": "AGENT.md", "content": "---\nname: helper\ntools: [definitely_not_a_tool_xyz]\n---\nb"}),
    )
    .await;
    assert_eq!(status, StatusCode::BAD_REQUEST);
    assert_eq!(body["error"]["code"], "unknown_tools");
    assert!(body["error"]["message"]
        .as_str()
        .unwrap()
        .contains("definitely_not_a_tool_xyz"));

    // …unless the escape hatch is used, which still records a warning.
    let (status, body) = cput(
        &fx.app,
        "/api/agents/helper/file?allowMissing=1",
        json!({"path": "AGENT.md", "content": "---\nname: helper\ntools: [definitely_not_a_tool_xyz]\n---\nb"}),
    )
    .await;
    assert_eq!(status, StatusCode::OK);
    assert!(body["warnings"]
        .as_array()
        .unwrap()
        .iter()
        .any(|w| w.as_str().unwrap().contains("definitely_not_a_tool_xyz")));

    // a valid tool set saves clean
    let (status, body) = cput(
        &fx.app,
        "/api/agents/helper/file",
        json!({"path": "AGENT.md", "content": "---\nname: helper\ntools: [read_file, write_file]\n---\nb"}),
    )
    .await;
    assert_eq!(status, StatusCode::OK, "valid tools must save: {body}");
    assert!(body["warnings"].as_array().unwrap().is_empty());
}

#[tokio::test]
async fn agents_static_routes_not_shadowed_by_param_route() {
    // /api/agents/skills and /api/agents/{name} coexist: static wins.
    let fx = control_fixture().await;
    let (status, body) = cget(&fx.app, "/api/agents/skills").await;
    assert_eq!(status, StatusCode::OK);
    assert!(body.is_array(), "legacy listing unchanged: {body}");
}

// ---------------------------------------------------------------------------
// ADR 0011 R7 — system prompt file pointer (portal surface)
// ---------------------------------------------------------------------------

#[tokio::test]
async fn soul_system_entry_writes_prompt_file_and_reports_source() {
    let f = fixture_with(with_token_token(), |cfg| {
        cfg.openrouter.system_prompt_file = Some(std::path::PathBuf::from("prompts/system.md"));
    })
    .await;
    let prompt = f.state.home_dir.as_ref().unwrap().join("prompts/system.md");

    // Before the file exists: GET reports the builtin fallback honestly.
    let req = bearer(get("/api/soul?name=system"), TEST_TOKEN);
    let res = f.app.clone().oneshot(req).await.unwrap();
    let body = body_json(res).await;
    assert_eq!(body["content"], "", "missing file reads as empty, not 404");

    let req = bearer(get("/api/settings"), TEST_TOKEN);
    let res = f.app.clone().oneshot(req).await.unwrap();
    let body = body_json(res).await;
    assert_eq!(
        body["systemPrompt"]["source"], "builtin",
        "absent file + serde-default inline => builtin: {body}"
    );
    assert_eq!(body["systemPrompt"]["divergence"], false);

    // PUT through the soul machinery creates the subdir + file with backup.
    let put = |content: &str| {
        bearer(
            Request::builder()
                .method("PUT")
                .uri("/api/soul")
                .header(header::CONTENT_TYPE, "application/json")
                .body(Body::from(
                    json!({ "name": "system", "content": content }).to_string(),
                ))
                .unwrap(),
            TEST_TOKEN,
        )
    };
    let res = f.app.clone().oneshot(put("# live prompt")).await.unwrap();
    assert_eq!(res.status(), StatusCode::OK);
    assert_eq!(std::fs::read_to_string(&prompt).unwrap(), "# live prompt");

    // Now the source flips to file, and reads round-trip.
    let req = bearer(get("/api/settings"), TEST_TOKEN);
    let res = f.app.clone().oneshot(req).await.unwrap();
    let body = body_json(res).await;
    assert_eq!(body["systemPrompt"]["source"], "file", "{body}");

    let req = bearer(get("/api/soul?name=system"), TEST_TOKEN);
    let res = f.app.clone().oneshot(req).await.unwrap();
    let body = body_json(res).await;
    assert_eq!(body["content"], "# live prompt");

    // Second write leaves a .bak of the first.
    let res = f.app.clone().oneshot(put("# v2")).await.unwrap();
    assert_eq!(res.status(), StatusCode::OK);
    assert_eq!(
        std::fs::read_to_string(prompt.with_file_name("system.md.bak")).unwrap(),
        "# live prompt"
    );
}

#[tokio::test]
async fn system_prompt_divergence_flag_surfaces_via_settings() {
    // Pointer set AND a customised inline prompt -> the trap: the file wins,
    // so the inline copy is dead weight. The SPA reads `divergence` to warn.
    let f = fixture_with(with_token_token(), |cfg| {
        cfg.openrouter.system_prompt_file = Some(std::path::PathBuf::from("prompts/system.md"));
        cfg.openrouter.system_prompt = "custom inline that no longer applies".into();
    })
    .await;

    // File absent: effective source falls back to the (custom) inline, but
    // divergence still reports true because both layers are populated.
    let req = bearer(get("/api/settings"), TEST_TOKEN);
    let res = f.app.clone().oneshot(req).await.unwrap();
    let body = body_json(res).await;
    assert_eq!(body["systemPrompt"]["source"], "inline", "{body}");
    assert_eq!(body["systemPrompt"]["divergence"], true);

    // Create the file: it wins, divergence stays true (warning persists
    // until the operator removes the stale inline copy).
    std::fs::create_dir_all(f.state.home_dir.as_ref().unwrap().join("prompts")).unwrap();
    std::fs::write(
        f.state.home_dir.as_ref().unwrap().join("prompts/system.md"),
        "file wins",
    )
    .unwrap();
    let req = bearer(get("/api/settings"), TEST_TOKEN);
    let res = f.app.clone().oneshot(req).await.unwrap();
    let body = body_json(res).await;
    assert_eq!(body["systemPrompt"]["source"], "file");
    assert_eq!(body["systemPrompt"]["divergence"], true);
}

#[tokio::test]
async fn soul_system_alias_names_and_empty_guard() {
    let f = fixture_with(with_token_token(), |cfg| {
        cfg.openrouter.system_prompt_file = Some(std::path::PathBuf::from("prompts/sys.md"));
    })
    .await;
    // All accepted aliases resolve to the pointer.
    for alias in ["system", "SYSTEM.md", "prompts/system.md"] {
        let req = bearer(get(&format!("/api/soul?name={alias}")), TEST_TOKEN);
        let res = f.app.clone().oneshot(req).await.unwrap();
        assert_eq!(res.status(), StatusCode::OK, "alias {alias} rejected");
    }
    // Empty write refused (same guard as SOUL.md).
    let req = bearer(
        Request::builder()
            .method("PUT")
            .uri("/api/soul")
            .header(header::CONTENT_TYPE, "application/json")
            .body(Body::from(
                json!({ "name": "system", "content": "" }).to_string(),
            ))
            .unwrap(),
        TEST_TOKEN,
    );
    let res = f.app.clone().oneshot(req).await.unwrap();
    let body = body_json(res).await;
    assert_eq!(body["error"]["code"], "empty_soul", "{body}");
}

#[tokio::test]
async fn settings_get_reports_system_prompt_projection() {
    let f = fixture(with_token_token()).await;
    let req = bearer(get("/api/settings"), TEST_TOKEN);
    let res = f.app.clone().oneshot(req).await.unwrap();
    let body = body_json(res).await;
    // Default fixture config: no pointer, serde-default inline -> builtin.
    assert_eq!(body["systemPrompt"]["source"], "builtin");
    assert_eq!(body["systemPrompt"]["pointer"], Value::Null);
    assert_eq!(body["systemPrompt"]["divergence"], false);
}

// ---------------------------------------------------------------------------
// Secrets Slice 2 — pending claim → set / expire / cancel
// ---------------------------------------------------------------------------

#[tokio::test]
async fn secret_claim_flow_sets_via_secret_store() {
    let f = fixture(with_token_token()).await;
    // Create pending (auth).
    let create = f
        .app
        .clone()
        .oneshot(bearer(
            post_json("/api/secrets/pending", json!({ "name": "SLICE2_KEY" })),
            TEST_TOKEN,
        ))
        .await
        .unwrap();
    assert_eq!(create.status(), StatusCode::OK);
    let created = body_json(create).await;
    let token = created["claimToken"].as_str().unwrap().to_string();
    let claim_url = created["claimUrl"].as_str().unwrap();
    assert!(claim_url.contains(&token));
    assert!(claim_url.contains("/secrets/claim/"));

    // Public peek — masked metadata only.
    let peek = f
        .app
        .clone()
        .oneshot(get(&format!("/api/secrets/claim/{token}")))
        .await
        .unwrap();
    assert_eq!(peek.status(), StatusCode::OK);
    let meta = body_json(peek).await;
    assert_eq!(meta["name"], "SLICE2_KEY");
    assert!(meta.get("value").is_none());
    assert!(!meta.to_string().contains("sk-"));

    // Submit → SecretStore::set
    let submit = f
        .app
        .clone()
        .oneshot(post_json(
            &format!("/api/secrets/claim/{token}"),
            json!({ "value": "sk-slice2-VALUE-never-echo" }),
        ))
        .await
        .unwrap();
    assert_eq!(submit.status(), StatusCode::OK);
    let stored = f
        .state
        .secret_store
        .get("SLICE2_KEY")
        .unwrap()
        .expect("secret stored");
    assert_eq!(stored.expose(), "sk-slice2-VALUE-never-echo");

    // One-shot consumed.
    let again = f
        .app
        .clone()
        .oneshot(get(&format!("/api/secrets/claim/{token}")))
        .await
        .unwrap();
    assert_eq!(again.status(), StatusCode::NOT_FOUND);
}

#[tokio::test]
async fn secret_claim_cancel_clears_pending() {
    let f = fixture(with_token_token()).await;
    let create = f
        .app
        .clone()
        .oneshot(bearer(
            post_json("/api/secrets/pending", json!({ "name": "CANCEL_ME" })),
            TEST_TOKEN,
        ))
        .await
        .unwrap();
    let created = body_json(create).await;
    let token = created["claimToken"].as_str().unwrap();

    let cancel = f
        .app
        .clone()
        .oneshot(
            Request::builder()
                .method("POST")
                .uri(format!("/api/secrets/claim/{token}/cancel"))
                .body(Body::empty())
                .unwrap(),
        )
        .await
        .unwrap();
    assert_eq!(cancel.status(), StatusCode::OK);

    let peek = f
        .app
        .clone()
        .oneshot(get(&format!("/api/secrets/claim/{token}")))
        .await
        .unwrap();
    assert_eq!(peek.status(), StatusCode::NOT_FOUND);
    assert!(f.state.secret_store.get("CANCEL_ME").unwrap().is_none());
}

#[tokio::test]
async fn secret_claim_expires() {
    use rustfox::secret_store::PendingSecretRegistry;
    use std::sync::Arc;
    use std::time::Duration;

    let dir = tempfile::tempdir().unwrap();
    let home = dir.path().join("home");
    std::fs::create_dir_all(&home).unwrap();
    let portal = with_token_token();
    let config_path = write_config(dir.path(), portal.clone());
    let mut config = Config::load(&config_path).unwrap();
    config.resolved_home = Some(home.clone());
    let memory = MemoryStore::open_in_memory().unwrap();
    let task_store = ScheduledTaskStore::new(memory.connection());
    let fake = Arc::new(FakeAgent::new(config));
    let registry = Arc::new(PendingSecretRegistry::new(Duration::from_millis(40)));
    let state = PortalState::new(
        fake.clone(),
        memory,
        task_store,
        portal,
        config_path,
        Some(home),
    )
    .with_pending_secrets(registry);
    let app = rustfox::portal::router(state.clone());

    let create = app
        .clone()
        .oneshot(bearer(
            post_json("/api/secrets/pending", json!({ "name": "EXPIRING" })),
            TEST_TOKEN,
        ))
        .await
        .unwrap();
    let token = body_json(create).await["claimToken"]
        .as_str()
        .unwrap()
        .to_string();
    tokio::time::sleep(Duration::from_millis(60)).await;
    let peek = app
        .clone()
        .oneshot(get(&format!("/api/secrets/claim/{token}")))
        .await
        .unwrap();
    assert_eq!(peek.status(), StatusCode::NOT_FOUND);
}

#[tokio::test]
async fn secret_notify_helpers_safe_for_telegram() {
    use rustfox::secret_store::{
        format_secret_request_notify, secret_request_claim_url, secret_request_notify_text,
    };
    let name = "NOTIFY_KEY";
    let value = "super-secret-VALUE";
    let token = "deadbeefdeadbeefdeadbeefdeadbeefdeadbeefdeadbeefdeadbeefdeadbeef";
    let url = secret_request_claim_url("http://127.0.0.1:8090/", token);
    let body = secret_request_notify_text(name);
    let msg = format_secret_request_notify(name, &url);
    assert!(body.contains(name));
    assert!(!body.contains(value));
    assert!(!body.contains(token));
    assert!(msg.contains(name));
    assert!(!msg.contains(value));
    assert!(msg.contains(&url));
}

/// #154: portal tasks belong to the shim bot, so the scheduler finds a
/// Telegram owner in single-bot and multi-bot configs alike.
#[tokio::test]
async fn task_create_uses_shim_bot_id() {
    fn bot(id: &str) -> rustfox::config::BotConfig {
        rustfox::config::BotConfig {
            id: id.into(),
            bot_token: format!("tok-{id}"),
            allowed_user_ids: vec![1],
            persona: "main".into(),
            system_prompt_file: None,
            model: None,
            tools: None,
            fully_silent: false,
        }
    }
    for (ids, want) in [
        (vec!["default"], "default"),
        (vec!["researcher", "default", "main"], "main"),
        (vec!["fox", "researcher"], "fox"),
    ] {
        let f = fixture_with(with_token_token(), |c| {
            c.bots = ids.iter().map(|id| bot(id)).collect();
        })
        .await;
        let res = f
            .app
            .clone()
            .oneshot(bearer(
                post_json(
                    "/api/tasks",
                    json!({"name":"n","prompt":"p","triggerType":"recurring","triggerValue":"0 30 9 * * *"}),
                ),
                TEST_TOKEN,
            ))
            .await
            .unwrap();
        assert_eq!(res.status(), StatusCode::CREATED, "{ids:?}");
        let id = body_json(res).await["id"].as_str().unwrap().to_string();
        let row = f.state.task_store.get_by_id(&id).await.unwrap().unwrap();
        assert_eq!(row.bot_id, want, "{ids:?}");

        // Listed, and the portal can still manage it.
        let res = f
            .app
            .clone()
            .oneshot(bearer(get("/api/tasks"), TEST_TOKEN))
            .await
            .unwrap();
        let list = body_json(res).await;
        assert!(
            list.as_array()
                .unwrap()
                .iter()
                .any(|t| t["id"] == id.as_str()),
            "{ids:?}"
        );
        let res = f
            .app
            .clone()
            .oneshot(bearer(
                post_empty(&format!("/api/tasks/{id}/disable")),
                TEST_TOKEN,
            ))
            .await
            .unwrap();
        assert_eq!(res.status(), StatusCode::OK, "{ids:?}");
    }
}

fn test_bot(id: &str, allowed: &[u64]) -> rustfox::config::BotConfig {
    rustfox::config::BotConfig {
        id: id.into(),
        bot_token: format!("tok-{id}"),
        allowed_user_ids: allowed.to_vec(),
        persona: "main".into(),
        system_prompt_file: None,
        model: None,
        tools: None,
        fully_silent: false,
    }
}

/// #417: with both `default` and `main`, the portal lists and edits the old
/// `default` rows that #162 left in place. Rows for an unconfigured bot stay
/// hidden. There is no shim-only filter.
#[tokio::test]
async fn task_list_shows_every_managed_bot_including_default_beside_main() {
    let f = fixture_with(with_token_token(), |c| {
        c.bots = vec![test_bot("default", &[1]), test_bot("main", &[1])];
    })
    .await;
    let mut old = make_task("old-default");
    old.bot_id = "default".into();
    old.description = "Legacy default".into();
    let mut live = make_task("live-main");
    live.bot_id = "main".into();
    live.description = "On main".into();
    let mut ghost = make_task("ghost-task");
    ghost.bot_id = "ghost".into();
    f.state.task_store.create(&old).await.unwrap();
    f.state.task_store.create(&live).await.unwrap();
    f.state.task_store.create(&ghost).await.unwrap();

    let res = f
        .app
        .clone()
        .oneshot(bearer(get("/api/tasks"), TEST_TOKEN))
        .await
        .unwrap();
    assert_eq!(res.status(), StatusCode::OK);
    let body = body_json(res).await;
    let rows = body.as_array().unwrap();
    let ids: Vec<&str> = rows.iter().filter_map(|t| t["id"].as_str()).collect();
    assert!(ids.contains(&"old-default"), "{ids:?}");
    assert!(ids.contains(&"live-main"), "{ids:?}");
    assert!(!ids.contains(&"ghost-task"), "{ids:?}");
    let legacy = rows.iter().find(|t| t["id"] == "old-default").unwrap();
    assert_eq!(legacy["botId"], "default");
    assert_eq!(
        rows.iter().find(|t| t["id"] == "live-main").unwrap()["botId"],
        "main"
    );

    let runs = f
        .app
        .clone()
        .oneshot(bearer(get("/api/tasks/old-default/runs"), TEST_TOKEN))
        .await
        .unwrap();
    assert_eq!(runs.status(), StatusCode::OK);

    let edited = f
        .app
        .clone()
        .oneshot(bearer(
            put_json(
                "/api/tasks/old-default",
                json!({"prompt": "still on default"}),
            ),
            TEST_TOKEN,
        ))
        .await
        .unwrap();
    assert_eq!(edited.status(), StatusCode::OK);
    let row = f
        .state
        .task_store
        .get_by_id("old-default")
        .await
        .unwrap()
        .unwrap();
    assert_eq!(row.prompt, "still on default");
    assert_eq!(row.bot_id, "default");

    let disabled = f
        .app
        .clone()
        .oneshot(bearer(
            post_empty("/api/tasks/old-default/disable"),
            TEST_TOKEN,
        ))
        .await
        .unwrap();
    assert_eq!(disabled.status(), StatusCode::OK);

    let hidden = f
        .app
        .clone()
        .oneshot(bearer(
            put_json("/api/tasks/ghost-task", json!({"prompt": "no"})),
            TEST_TOKEN,
        ))
        .await
        .unwrap();
    assert_eq!(hidden.status(), StatusCode::NOT_FOUND);
}

/// #417: every configured bot is listed. A bot that cannot reach the portal
/// owner's Telegram id stays visible and is not selectable.
#[tokio::test]
async fn schedule_bots_lists_unselectable_bots_and_create_rejects_them() {
    let f = fixture_with(with_token_token(), |c| {
        c.bots = vec![
            test_bot("researcher", &[9]),
            test_bot("default", &[1]),
            test_bot("main", &[1]),
        ];
    })
    .await;

    let anon = f
        .app
        .clone()
        .oneshot(get("/api/schedule/bots"))
        .await
        .unwrap();
    assert_eq!(anon.status(), StatusCode::UNAUTHORIZED);

    let res = f
        .app
        .clone()
        .oneshot(bearer(get("/api/schedule/bots"), TEST_TOKEN))
        .await
        .unwrap();
    assert_eq!(res.status(), StatusCode::OK);
    let body = body_json(res).await;
    let rows = body.as_array().unwrap();
    assert_eq!(rows.len(), 3, "{body}");
    let by_id = |id: &str| rows.iter().find(|b| b["id"] == id).unwrap();
    assert_eq!(by_id("main")["selectable"], true);
    assert_eq!(by_id("main")["default"], true);
    assert!(by_id("main")["reason"].is_null());
    assert_eq!(by_id("default")["selectable"], true);
    assert_eq!(by_id("default")["default"], false);
    assert_eq!(by_id("researcher")["selectable"], false);
    assert_eq!(
        by_id("researcher")["reason"],
        "Portal owner's Telegram id is not in this bot's allowed users"
    );

    let rejected = f
        .app
        .clone()
        .oneshot(bearer(
            post_json(
                "/api/tasks",
                json!({
                    "name": "nope",
                    "prompt": "p",
                    "triggerType": "recurring",
                    "triggerValue": "0 30 9 * * *",
                    "botId": "researcher"
                }),
            ),
            TEST_TOKEN,
        ))
        .await
        .unwrap();
    assert_eq!(rejected.status(), StatusCode::BAD_REQUEST);
    assert_eq!(
        body_json(rejected).await["error"]["code"],
        "bot_not_selectable"
    );
    assert!(f
        .state
        .task_store
        .list_all_active()
        .await
        .unwrap()
        .is_empty());

    let unknown = f
        .app
        .clone()
        .oneshot(bearer(
            post_json(
                "/api/tasks",
                json!({
                    "name": "missing",
                    "prompt": "p",
                    "triggerType": "recurring",
                    "triggerValue": "0 30 9 * * *",
                    "botId": "ghost"
                }),
            ),
            TEST_TOKEN,
        ))
        .await
        .unwrap();
    assert_eq!(unknown.status(), StatusCode::BAD_REQUEST);
    assert_eq!(body_json(unknown).await["error"]["code"], "unknown_bot");

    let created = f
        .app
        .clone()
        .oneshot(bearer(
            post_json(
                "/api/tasks",
                json!({
                    "name": "on default",
                    "prompt": "p",
                    "triggerType": "recurring",
                    "triggerValue": "0 30 9 * * *",
                    "botId": "default"
                }),
            ),
            TEST_TOKEN,
        ))
        .await
        .unwrap();
    assert_eq!(created.status(), StatusCode::CREATED);
    let created_body = body_json(created).await;
    assert_eq!(created_body["botId"], "default");
    let id = created_body["id"].as_str().unwrap().to_string();
    let row = f.state.task_store.get_by_id(&id).await.unwrap().unwrap();
    assert_eq!(row.bot_id, "default");
    assert_eq!(
        f.fake.last_armed_bot.lock().unwrap().as_deref(),
        Some("default")
    );

    let omitted = f
        .app
        .clone()
        .oneshot(bearer(
            post_json(
                "/api/tasks",
                json!({
                    "name": "shim",
                    "prompt": "p",
                    "triggerType": "recurring",
                    "triggerValue": "0 30 9 * * *"
                }),
            ),
            TEST_TOKEN,
        ))
        .await
        .unwrap();
    assert_eq!(omitted.status(), StatusCode::CREATED);
    let omitted_id = body_json(omitted).await["id"].as_str().unwrap().to_string();
    let row = f
        .state
        .task_store
        .get_by_id(&omitted_id)
        .await
        .unwrap()
        .unwrap();
    assert_eq!(row.bot_id, "main");
}

/// #417: editing `botId` is a real field change. A live task is re-armed on
/// the new bot; `triggerType` stays immutable. A paused edit does not arm.
#[tokio::test]
async fn task_edit_bot_id_rearms_live_task_on_the_new_bot() {
    let f = fixture_with(with_token_token(), |c| {
        c.bots = vec![test_bot("default", &[1]), test_bot("main", &[1])];
    })
    .await;
    let mut task = make_task("move-me");
    task.bot_id = "default".into();
    task.platform = "portal".into();
    f.state.task_store.create(&task).await.unwrap();
    let before = f.fake.counters.arm_calls.load(Ordering::SeqCst);

    let res = f
        .app
        .clone()
        .oneshot(bearer(
            put_json("/api/tasks/move-me", json!({"botId": "main"})),
            TEST_TOKEN,
        ))
        .await
        .unwrap();
    assert_eq!(res.status(), StatusCode::OK);
    let body = body_json(res).await;
    assert_eq!(body["rearmed"], true);
    assert_eq!(body["updated"]["botId"], "main");
    assert_eq!(f.fake.counters.arm_calls.load(Ordering::SeqCst), before + 1);
    let row = f
        .state
        .task_store
        .get_by_id("move-me")
        .await
        .unwrap()
        .unwrap();
    assert_eq!(row.bot_id, "main");
    assert_eq!(
        rustfox::agent::Agent::scheduled_incoming(&row).bot_id,
        "main"
    );
    assert_eq!(
        f.fake.last_armed_bot.lock().unwrap().as_deref(),
        Some("main")
    );

    let immutable = f
        .app
        .clone()
        .oneshot(bearer(
            put_json(
                "/api/tasks/move-me",
                json!({"triggerType": "one_shot", "botId": "default"}),
            ),
            TEST_TOKEN,
        ))
        .await
        .unwrap();
    assert_eq!(immutable.status(), StatusCode::BAD_REQUEST);
    assert_eq!(
        body_json(immutable).await["error"]["code"],
        "trigger_type_immutable"
    );
    assert_eq!(
        f.state
            .task_store
            .get_by_id("move-me")
            .await
            .unwrap()
            .unwrap()
            .bot_id,
        "main"
    );

    let mut paused = make_task("paused-move");
    paused.bot_id = "default".into();
    paused.status = "paused".into();
    f.state.task_store.create(&paused).await.unwrap();
    let armed = f.fake.counters.arm_calls.load(Ordering::SeqCst);
    let res = f
        .app
        .clone()
        .oneshot(bearer(
            put_json("/api/tasks/paused-move", json!({"botId": "main"})),
            TEST_TOKEN,
        ))
        .await
        .unwrap();
    assert_eq!(res.status(), StatusCode::OK);
    assert_eq!(body_json(res).await["rearmed"], false);
    assert_eq!(f.fake.counters.arm_calls.load(Ordering::SeqCst), armed);
    assert_eq!(
        f.state
            .task_store
            .get_by_id("paused-move")
            .await
            .unwrap()
            .unwrap()
            .bot_id,
        "main"
    );

    *f.fake.last_armed_bot.lock().unwrap() = None;
    let enabled = f
        .app
        .clone()
        .oneshot(bearer(
            post_empty("/api/tasks/paused-move/enable"),
            TEST_TOKEN,
        ))
        .await
        .unwrap();
    assert_eq!(enabled.status(), StatusCode::OK);
    assert_eq!(
        f.fake.last_armed_bot.lock().unwrap().as_deref(),
        Some("main"),
        "enable arms the stored bot_id"
    );
}

/// A single configured bot keeps today's create path: no explicit bot, shim id.
#[tokio::test]
async fn schedule_bots_single_bot_is_the_shim_default() {
    let f = fixture(with_token_token()).await;
    let res = f
        .app
        .clone()
        .oneshot(bearer(get("/api/schedule/bots"), TEST_TOKEN))
        .await
        .unwrap();
    assert_eq!(res.status(), StatusCode::OK);
    let body = body_json(res).await;
    let rows = body.as_array().unwrap();
    assert_eq!(rows.len(), 1);
    assert_eq!(rows[0]["id"], "default");
    assert_eq!(rows[0]["selectable"], true);
    assert_eq!(rows[0]["default"], true);
    assert!(rows[0]["reason"].is_null());
}

fn post_bytes(path: &str, body: Vec<u8>) -> Request<Body> {
    Request::builder()
        .method("POST")
        .uri(path)
        .body(Body::from(body))
        .unwrap()
}

fn signed_hook(path: &str, secret: &str, body: &[u8], idempotency: Option<&str>) -> Request<Body> {
    let signature = rustfox::event_trigger::sign_body(secret, body);
    let mut req = post_bytes(path, body.to_vec());
    let (mut parts, raw) = req.into_parts();
    parts.headers.insert(
        "x-rustfox-signature",
        signature.parse().expect("signature header"),
    );
    if let Some(key) = idempotency {
        parts
            .headers
            .insert("idempotency-key", key.parse().expect("idempotency header"));
    }
    req = Request::from_parts(parts, raw);
    req
}

/// ADR-0068: HMAC webhook on the portal bind, session CRUD, dedup, caps.
#[tokio::test]
async fn event_webhook_is_hmac_not_a_portal_session() {
    let f = fixture(with_token_token()).await;

    let res = f
        .app
        .clone()
        .oneshot(post_bytes("/api/hooks/missing", b"{}".to_vec()))
        .await
        .unwrap();
    assert_eq!(res.status(), StatusCode::NOT_FOUND);

    let res = f
        .app
        .clone()
        .oneshot(post_json(
            "/api/triggers",
            json!({"name": "ci", "prompt": "summarise"}),
        ))
        .await
        .unwrap();
    assert_eq!(res.status(), StatusCode::UNAUTHORIZED);

    let res = f
        .app
        .clone()
        .oneshot(bearer(
            post_json(
                "/api/triggers",
                json!({"name": "ci", "prompt": "Summarise the event."}),
            ),
            TEST_TOKEN,
        ))
        .await
        .unwrap();
    assert_eq!(res.status(), StatusCode::CREATED);
    let created = body_json(res).await;
    let id = created["id"].as_str().unwrap().to_string();
    let secret = created["secret"].as_str().unwrap().to_string();
    assert!(created["webhookPath"].as_str().unwrap().ends_with(&id));
    assert_eq!(created["botId"], "default");
    assert!(created["secret"].is_string());

    let path = format!("/api/hooks/{id}");
    let body = br#"{"hello":"world"}"#;
    let res = f
        .app
        .clone()
        .oneshot(signed_hook(&path, &secret, body, Some("evt-1")))
        .await
        .unwrap();
    assert_eq!(res.status(), StatusCode::ACCEPTED);
    let started = body_json(res).await;
    assert_eq!(started["deduped"], false);
    let fires = f.fake.events.lock().unwrap().clone();
    assert_eq!(fires.len(), 1);
    assert!(fires[0].user_text.contains("UNTRUSTED EVENT PAYLOAD"));
    assert!(fires[0].user_text.contains(r#"{"hello":"world"}"#));
    assert!(fires[0].user_text.contains("Summarise the event."));

    let res = f
        .app
        .clone()
        .oneshot(signed_hook(&path, &secret, b"different", Some("evt-1")))
        .await
        .unwrap();
    assert_eq!(res.status(), StatusCode::OK);
    let replay = body_json(res).await;
    assert_eq!(replay["deduped"], true);
    assert_eq!(replay["runId"], started["runId"]);
    assert_eq!(f.fake.events.lock().unwrap().len(), 1);

    let res = f
        .app
        .clone()
        .oneshot(post_bytes(&path, body.to_vec()))
        .await
        .unwrap();
    assert_eq!(res.status(), StatusCode::UNAUTHORIZED);

    let huge = vec![b'x'; rustfox::event_trigger::MAX_RAW_BODY + 1];
    let res = f
        .app
        .clone()
        .oneshot(post_bytes(&path, huge))
        .await
        .unwrap();
    assert_eq!(res.status(), StatusCode::PAYLOAD_TOO_LARGE);

    let res = f
        .app
        .clone()
        .oneshot(bearer(
            post_empty(&format!("/api/triggers/{id}/disable")),
            TEST_TOKEN,
        ))
        .await
        .unwrap();
    assert_eq!(res.status(), StatusCode::OK);
    let res = f
        .app
        .clone()
        .oneshot(signed_hook(&path, &secret, b"after-disable", Some("evt-2")))
        .await
        .unwrap();
    assert_eq!(res.status(), StatusCode::FORBIDDEN);

    let res = f
        .app
        .clone()
        .oneshot(bearer(get("/api/triggers"), TEST_TOKEN))
        .await
        .unwrap();
    let listed = body_json(res).await;
    let row = &listed["triggers"][0];
    assert_eq!(row["webhookPath"], created["webhookPath"]);
    assert!(row.get("secret").is_none());
    assert_eq!(row["enabled"], false);
}

#[tokio::test]
async fn event_trigger_stamps_the_named_bot_and_does_not_pick_a_shim() {
    let f = fixture_with(with_token_token(), |config| {
        config.bots = vec![
            rustfox::config::BotConfig {
                id: "main".into(),
                bot_token: "tok-main".into(),
                allowed_user_ids: vec![1],
                persona: "main".into(),
                system_prompt_file: None,
                model: None,
                tools: None,
                fully_silent: false,
            },
            rustfox::config::BotConfig {
                id: "researcher".into(),
                bot_token: "tok-researcher".into(),
                allowed_user_ids: vec![2],
                persona: "researcher".into(),
                system_prompt_file: None,
                model: None,
                tools: None,
                fully_silent: false,
            },
        ];
    })
    .await;
    let res = f
        .app
        .clone()
        .oneshot(bearer(
            post_json("/api/triggers", json!({"name": "n", "prompt": "p"})),
            TEST_TOKEN,
        ))
        .await
        .unwrap();
    assert_eq!(res.status(), StatusCode::BAD_REQUEST);
    let res = f
        .app
        .clone()
        .oneshot(bearer(
            post_json(
                "/api/triggers",
                json!({"name": "n", "prompt": "p", "botId": "researcher"}),
            ),
            TEST_TOKEN,
        ))
        .await
        .unwrap();
    assert_eq!(res.status(), StatusCode::CREATED);
    let created = body_json(res).await;
    assert_eq!(created["botId"], "researcher");
    assert!(created["secret"].as_str().unwrap().len() >= 32);
}
