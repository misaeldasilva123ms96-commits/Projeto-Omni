use std::{path::Path as StdPath, time::Duration};

use axum::{
    extract::{Extension, Path, State},
    http::StatusCode,
    Json,
};
use serde_json::{json, Value};

use crate::python_bridge::{run_python, PythonInvocation, StdinMode};
use crate::{observability_auth::AuthenticatedSubject, AppError, AppState};

const CONTROL_TIMEOUT_MS: u64 = 30_000;

pub(crate) async fn pause_run(
    State(state): State<AppState>,
    Path(run_id): Path<String>,
    Extension(subject): Extension<AuthenticatedSubject>,
) -> Result<(StatusCode, Json<Value>), AppError> {
    require_control_write(&subject)?;
    let payload = call_control_cli(
        &state,
        "pause",
        &control_args(&subject, vec![run_id]),
        "run",
    )
    .await?;
    Ok((status_for_control(&payload), Json(payload)))
}

pub(crate) async fn resume_run(
    State(state): State<AppState>,
    Path(run_id): Path<String>,
    Extension(subject): Extension<AuthenticatedSubject>,
) -> Result<(StatusCode, Json<Value>), AppError> {
    require_control_write(&subject)?;
    let payload = call_control_cli(
        &state,
        "resume",
        &control_args(&subject, vec![run_id]),
        "run",
    )
    .await?;
    Ok((status_for_control(&payload), Json(payload)))
}

pub(crate) async fn approve_run(
    State(state): State<AppState>,
    Path(run_id): Path<String>,
    Extension(subject): Extension<AuthenticatedSubject>,
) -> Result<(StatusCode, Json<Value>), AppError> {
    require_control_write(&subject)?;
    let payload = call_control_cli(
        &state,
        "approve",
        &control_args(&subject, vec![run_id]),
        "run",
    )
    .await?;
    Ok((status_for_control(&payload), Json(payload)))
}

pub(crate) async fn list_runs(
    State(state): State<AppState>,
    Extension(subject): Extension<AuthenticatedSubject>,
) -> Result<(StatusCode, Json<Value>), AppError> {
    require_control_read(&subject)?;
    let payload = call_control_cli(
        &state,
        "list",
        &control_args(&subject, vec!["--limit".to_string(), "50".to_string()]),
        "runs",
    )
    .await?;
    Ok((status_for_control(&payload), Json(payload)))
}

pub(crate) async fn resolution_summary(
    State(state): State<AppState>,
    Extension(subject): Extension<AuthenticatedSubject>,
) -> Result<(StatusCode, Json<Value>), AppError> {
    require_control_read(&subject)?;
    let payload = call_control_cli(
        &state,
        "resolution_summary",
        &control_args(&subject, vec![]),
        "summary",
    )
    .await?;
    Ok((status_for_control(&payload), Json(payload)))
}

pub(crate) async fn runs_waiting_operator(
    State(state): State<AppState>,
    Extension(subject): Extension<AuthenticatedSubject>,
) -> Result<(StatusCode, Json<Value>), AppError> {
    require_control_read(&subject)?;
    let payload = call_control_cli(
        &state,
        "runs_waiting_operator",
        &control_args(&subject, vec!["--limit".to_string(), "50".to_string()]),
        "runs",
    )
    .await?;
    Ok((status_for_control(&payload), Json(payload)))
}

pub(crate) async fn runs_with_rollback(
    State(state): State<AppState>,
    Extension(subject): Extension<AuthenticatedSubject>,
) -> Result<(StatusCode, Json<Value>), AppError> {
    require_control_read(&subject)?;
    let payload = call_control_cli(
        &state,
        "runs_with_rollback",
        &control_args(&subject, vec!["--limit".to_string(), "50".to_string()]),
        "runs",
    )
    .await?;
    Ok((status_for_control(&payload), Json(payload)))
}

pub(crate) async fn get_run(
    State(state): State<AppState>,
    Path(run_id): Path<String>,
    Extension(subject): Extension<AuthenticatedSubject>,
) -> Result<(StatusCode, Json<Value>), AppError> {
    require_control_read(&subject)?;
    let payload =
        call_control_cli(&state, "show", &control_args(&subject, vec![run_id]), "run").await?;
    Ok((status_for_control(&payload), Json(payload)))
}

fn require_control_read(subject: &AuthenticatedSubject) -> Result<(), AppError> {
    subject
        .can_read_control()
        .then_some(())
        .ok_or_else(|| AppError::Forbidden("run_control:read capability required".to_string()))
}

fn require_control_write(subject: &AuthenticatedSubject) -> Result<(), AppError> {
    subject
        .can_write_control()
        .then_some(())
        .ok_or_else(|| AppError::Forbidden("run_control:write capability required".to_string()))
}

fn control_args(subject: &AuthenticatedSubject, mut args: Vec<String>) -> Vec<String> {
    args.push("--operator-id".to_string());
    args.push(subject.user_id.clone());
    if subject.is_control_admin() {
        args.push("--allow-global".to_string());
    }
    args
}

fn status_for_control(payload: &Value) -> StatusCode {
    if payload.get("status").and_then(Value::as_str) == Some("ok") {
        return StatusCode::OK;
    }
    if payload.get("error").and_then(Value::as_str) == Some("run_not_found") {
        return StatusCode::NOT_FOUND;
    }
    StatusCode::BAD_REQUEST
}

async fn call_control_cli(
    state: &AppState,
    command_name: &str,
    extra_args: &[String],
    payload_key: &str,
) -> Result<Value, AppError> {
    let cli_timeout_ms = state.python_timeout_ms.min(CONTROL_TIMEOUT_MS);
    let mut args = vec![
        "-m".to_string(),
        "brain.runtime.control.cli".to_string(),
        "--root".to_string(),
        state.project_root.display().to_string(),
        command_name.to_string(),
    ];
    args.extend(extra_args.iter().cloned());

    let invocation = PythonInvocation::new(
        &state.python_bin,
        args.into_iter().map(Into::into).collect(),
    )
    .current_dir(&state.python_root)
    .stdin_mode(StdinMode::Inherit)
    // Do not merge the parent process PYTHONPATH: a polluted or cross-platform
    // value breaks `python -m brain.runtime.control.cli` in tests and CI (500).
    .env("PYTHONPATH", control_cli_pythonpath(&state.python_root))
    .timeout(Some(Duration::from_millis(cli_timeout_ms)));

    let output = match run_python(invocation).await {
        Ok(output) => output,
        Err(error) => {
            return Err(match error {
                crate::python_bridge::BridgeSpawnFailure::Timeout => AppError::python_process(
                    "control_cli_timeout",
                    format!("control CLI timed out after {cli_timeout_ms} ms"),
                    None,
                ),
                crate::python_bridge::BridgeSpawnFailure::Spawn(err)
                | crate::python_bridge::BridgeSpawnFailure::Wait(err)
                | crate::python_bridge::BridgeSpawnFailure::StdinWrite(err) => {
                    AppError::python_process(
                        "control_cli_spawn_failed",
                        format!("failed to spawn control CLI: {err}"),
                        None,
                    )
                }
            });
        }
    };

    let stderr = output.stderr_lossy_trimmed();
    if !output.success {
        return Err(AppError::python_process(
            "control_cli_failed",
            format!(
                "control CLI exited with status {}",
                output.exit_code.unwrap_or(-1)
            ),
            if stderr.is_empty() {
                None
            } else {
                Some(stderr)
            },
        ));
    }

    let stdout = output.stdout_lossy_trimmed();
    if stdout.is_empty() {
        return Ok(graceful_error(
            payload_key,
            "control CLI returned empty stdout".to_string(),
        ));
    }

    serde_json::from_str::<Value>(&stdout).map_err(|error| {
        AppError::python_process(
            "control_cli_invalid_json",
            format!("invalid control JSON: {error}"),
            None,
        )
    })
}

fn graceful_error(payload_key: &str, message: String) -> Value {
    match payload_key {
        "run" => json!({ "status": "error", "error": message, "run": null }),
        "runs" => json!({ "status": "error", "error": message, "runs": [] }),
        "summary" => json!({ "status": "error", "error": message, "summary": {} }),
        _ => json!({ "status": "error", "error": message }),
    }
}

fn control_cli_pythonpath(python_root: &StdPath) -> String {
    python_root.display().to_string()
}

#[cfg(test)]
mod tests {
    use super::*;
    use axum::{
        body::Body,
        http::{header::AUTHORIZATION, Method, Request},
        middleware::from_fn_with_state,
        routing::{get, post},
        Router,
    };
    use jsonwebtoken::{encode, Algorithm, EncodingKey, Header};
    use serde_json::json;
    use std::{
        fs,
        path::{Path, PathBuf},
        sync::{Arc, OnceLock},
    };
    use tokio::sync::Mutex;
    use tower::ServiceExt;

    /// Serialize control-CLI subprocess tests: parallel runs contend on Windows
    /// Python startup / AV hooks and spuriously return 500 from `call_control_cli`.
    static CONTROL_CLI_TEST_LOCK: OnceLock<Mutex<()>> = OnceLock::new();

    fn control_cli_test_lock() -> &'static Mutex<()> {
        CONTROL_CLI_TEST_LOCK.get_or_init(|| Mutex::new(()))
    }

    use crate::{
        observability_auth::{require_supabase_auth, SupabaseAuthConfig},
        DependencyStatus,
    };

    fn project_python_root() -> PathBuf {
        PathBuf::from(env!("CARGO_MANIFEST_DIR"))
            .parent()
            .expect("backend dir")
            .join("python")
    }

    fn temp_workspace(name: &str) -> PathBuf {
        let root =
            std::env::temp_dir().join(format!("omni-run-control-{name}-{}", std::process::id()));
        let _ = fs::remove_dir_all(&root);
        fs::create_dir_all(root.join(".logs").join("fusion-runtime").join("control"))
            .expect("workspace");
        root
    }

    fn build_state(project_root: PathBuf) -> AppState {
        AppState {
            project_root,
            python_root: project_python_root(),
            python_bin: std::env::var("PYTHON_BIN").unwrap_or_else(|_| "python".to_string()),
            python_entry: std::env::temp_dir().join("unused.py"),
            python_timeout_ms: 30_000,
            python_runtime: crate::PythonRuntimeConfig {
                mode: crate::PythonRuntimeMode::Subprocess,
                service_host: "127.0.0.1".to_string(),
                service_port: 7010,
                service_timeout_ms: 30_000,
                fallback_to_subprocess: false,
                retry_attempts: 0,
                circuit_breaker_enabled: true,
                circuit_failure_threshold: 3,
                circuit_reset_ms: 30_000,
            },
            python_circuit: Arc::new(std::sync::Mutex::new(crate::PythonCircuitBreaker::new())),
            runtime_mode: "live".to_string(),
            runtime_session_version: 1,
            mock_mode: false,
            node_bin: "node".to_string(),
            python_health: Arc::new(tokio::sync::RwLock::new(DependencyStatus::default())),
            supabase_auth: Arc::new(SupabaseAuthConfig {
                jwt_secret: "test-secret".to_string(),
                issuer: "https://example.supabase.co/auth/v1".to_string(),
            }),
            observability_stream_tickets: Arc::new(
                crate::observability_auth::ProcessLocalObservabilityStreamTicketStore::default(),
            ),
            chat_security: crate::default_chat_security_state(),
        }
    }

    fn token() -> String {
        let now = std::time::SystemTime::now()
            .duration_since(std::time::UNIX_EPOCH)
            .expect("unix epoch")
            .as_secs() as i64;
        let claims = json!({
            "iss": "https://example.supabase.co/auth/v1",
            "sub": "operator-123",
            "aud": "authenticated",
            "exp": now + 3600,
            "app_metadata": { "role": "operator" },
        });
        encode(
            &Header::new(Algorithm::HS256),
            &claims,
            &EncodingKey::from_secret("test-secret".as_bytes()).expect("non-empty test secret"),
        )
        .expect("encode token")
    }

    fn token_without_control_capability() -> String {
        let now = std::time::SystemTime::now()
            .duration_since(std::time::UNIX_EPOCH)
            .expect("unix epoch")
            .as_secs() as i64;
        let claims = json!({
            "iss": "https://example.supabase.co/auth/v1",
            "sub": "authenticated-user",
            "aud": "authenticated",
            "exp": now + 3600,
        });
        encode(
            &Header::new(Algorithm::HS256),
            &claims,
            &EncodingKey::from_secret("test-secret".as_bytes()).expect("non-empty test secret"),
        )
        .expect("encode token")
    }

    fn control_router(state: AppState) -> Router {
        Router::new()
            .route("/api/control/runs", get(list_runs))
            .route("/api/control/runs/{run_id}", get(get_run))
            .route(
                "/api/control/runs/summary/resolution",
                get(resolution_summary),
            )
            .route(
                "/api/control/runs/waiting-operator",
                get(runs_waiting_operator),
            )
            .route("/api/control/runs/with-rollback", get(runs_with_rollback))
            .route("/api/control/runs/{run_id}/pause", post(pause_run))
            .route("/api/control/runs/{run_id}/resume", post(resume_run))
            .route("/api/control/runs/{run_id}/approve", post(approve_run))
            .route_layer(from_fn_with_state(state.clone(), require_supabase_auth))
            .with_state(state)
    }

    fn seed_run(project_root: &Path, status: &str) {
        let path = project_root
            .join(".logs")
            .join("fusion-runtime")
            .join("control")
            .join("run_registry.json");
        fs::write(
            path,
            serde_json::to_string_pretty(&json!({
                "runs": {
                    "run-1": {
                        "run_id": "run-1",
                        "goal_id": "goal-1",
                        "session_id": "sess-1",
                        "status": status,
                        "started_at": "2026-04-12T00:00:00+00:00",
                        "updated_at": "2026-04-12T00:00:00+00:00",
                        "last_action": "seeded",
                        "progress_score": 0.4,
                        "metadata": {}
                    }
                }
            }))
            .expect("seed registry"),
        )
        .expect("write registry");
    }

    async fn read_json(response: axum::response::Response) -> Value {
        let body = axum::body::to_bytes(response.into_body(), usize::MAX)
            .await
            .expect("read body");
        serde_json::from_slice(&body).expect("json body")
    }

    async fn assert_status(
        response: axum::response::Response,
        expected: StatusCode,
        context: &str,
    ) -> axum::response::Response {
        let actual = response.status();
        if actual != expected {
            let body = axum::body::to_bytes(response.into_body(), usize::MAX)
                .await
                .expect("read error body");
            panic!(
                "{context}: expected {expected}, got {actual}, body={}",
                String::from_utf8_lossy(&body)
            );
        }
        response
    }

    #[tokio::test]
    async fn control_endpoints_require_auth() {
        let workspace = temp_workspace("auth");
        seed_run(&workspace, "paused");
        let response = control_router(build_state(workspace))
            .oneshot(
                Request::builder()
                    .method(Method::GET)
                    .uri("/api/control/runs")
                    .body(Body::empty())
                    .expect("request"),
            )
            .await
            .expect("response");
        assert_eq!(response.status(), StatusCode::UNAUTHORIZED);
    }

    #[tokio::test]
    async fn authenticated_user_without_control_capability_is_forbidden() {
        let workspace = temp_workspace("capability");
        seed_run(&workspace, "paused");
        let response = control_router(build_state(workspace))
            .oneshot(
                Request::builder()
                    .method(Method::GET)
                    .uri("/api/control/runs")
                    .header(
                        AUTHORIZATION,
                        format!("Bearer {}", token_without_control_capability()),
                    )
                    .body(Body::empty())
                    .expect("request"),
            )
            .await
            .expect("response");
        assert_eq!(response.status(), StatusCode::FORBIDDEN);
        let payload = read_json(response).await;
        assert_eq!(payload["code"], "control_capability_required");
    }

    #[tokio::test]
    async fn pause_resume_approve_endpoints_return_ok() {
        let _serial = control_cli_test_lock().lock().await;
        let workspace = temp_workspace("actions");
        seed_run(&workspace, "awaiting_approval");
        let auth = format!("Bearer {}", token());
        let router = control_router(build_state(workspace.clone()));

        let pause = router
            .clone()
            .oneshot(
                Request::builder()
                    .method(Method::POST)
                    .uri("/api/control/runs/run-1/pause")
                    .header(AUTHORIZATION, &auth)
                    .body(Body::empty())
                    .expect("pause request"),
            )
            .await
            .expect("pause response");
        let _pause = assert_status(pause, StatusCode::OK, "pause").await;

        let resume = router
            .clone()
            .oneshot(
                Request::builder()
                    .method(Method::POST)
                    .uri("/api/control/runs/run-1/resume")
                    .header(AUTHORIZATION, &auth)
                    .body(Body::empty())
                    .expect("resume request"),
            )
            .await
            .expect("resume response");
        let _resume = assert_status(resume, StatusCode::OK, "resume").await;

        let approve = router
            .oneshot(
                Request::builder()
                    .method(Method::POST)
                    .uri("/api/control/runs/run-1/approve")
                    .header(AUTHORIZATION, &auth)
                    .body(Body::empty())
                    .expect("approve request"),
            )
            .await
            .expect("approve response");
        let approve = assert_status(approve, StatusCode::OK, "approve").await;

        let payload = read_json(approve).await;
        assert_eq!(payload["status"], "ok");
        assert_eq!(payload["run"]["status"], "running");
    }

    #[tokio::test]
    async fn list_and_get_endpoints_return_structured_json() {
        let _serial = control_cli_test_lock().lock().await;
        let workspace = temp_workspace("inspect");
        seed_run(&workspace, "paused");
        let auth = format!("Bearer {}", token());
        let router = control_router(build_state(workspace));

        let list = router
            .clone()
            .oneshot(
                Request::builder()
                    .method(Method::GET)
                    .uri("/api/control/runs")
                    .header(AUTHORIZATION, &auth)
                    .body(Body::empty())
                    .expect("list request"),
            )
            .await
            .expect("list response");
        let list = assert_status(list, StatusCode::OK, "list").await;
        let list_payload = read_json(list).await;
        assert_eq!(list_payload["status"], "ok");
        assert_eq!(list_payload["runs"][0]["run_id"], "run-1");

        let show = router
            .clone()
            .oneshot(
                Request::builder()
                    .method(Method::GET)
                    .uri("/api/control/runs/run-1")
                    .header(AUTHORIZATION, &auth)
                    .body(Body::empty())
                    .expect("show request"),
            )
            .await
            .expect("show response");
        let show = assert_status(show, StatusCode::OK, "show").await;
        let show_payload = read_json(show).await;
        assert_eq!(show_payload["run"]["status"], "paused");

        let summary = router
            .clone()
            .oneshot(
                Request::builder()
                    .method(Method::GET)
                    .uri("/api/control/runs/summary/resolution")
                    .header(AUTHORIZATION, &auth)
                    .body(Body::empty())
                    .expect("summary request"),
            )
            .await
            .expect("summary response");
        assert_eq!(summary.status(), StatusCode::OK);
        let summary_payload = read_json(summary).await;
        assert_eq!(summary_payload["status"], "ok");
        assert!(summary_payload["summary"]["resolution_counts"].is_object());

        let waiting = router
            .clone()
            .oneshot(
                Request::builder()
                    .method(Method::GET)
                    .uri("/api/control/runs/waiting-operator")
                    .header(AUTHORIZATION, &auth)
                    .body(Body::empty())
                    .expect("waiting request"),
            )
            .await
            .expect("waiting response");
        assert_eq!(waiting.status(), StatusCode::OK);
        let waiting_payload = read_json(waiting).await;
        assert_eq!(waiting_payload["status"], "ok");

        let rollback = router
            .oneshot(
                Request::builder()
                    .method(Method::GET)
                    .uri("/api/control/runs/with-rollback")
                    .header(AUTHORIZATION, &auth)
                    .body(Body::empty())
                    .expect("rollback request"),
            )
            .await
            .expect("rollback response");
        assert_eq!(rollback.status(), StatusCode::OK);
        let rollback_payload = read_json(rollback).await;
        assert_eq!(rollback_payload["status"], "ok");
    }
}
