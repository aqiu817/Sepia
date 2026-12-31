//! Context-probe jobs against a real local upstream: the filler ladder,
//! overflow classification, cancellation, validation and the no-request-row
//! contract of `POST /api/v1/providers/{id}/context-probe`.

use axum::{Router, extract::State, response::IntoResponse, routing::any};
use sepia_gateway::{
    KeyStore, NewProvider, ProviderProtocol, Store,
    metadata::ModelMeta,
    server::{AppState, app},
    store::UserRole,
};
use serde_json::{Value, json};
use std::{
    net::SocketAddr,
    sync::{
        Arc, Mutex,
        atomic::{AtomicBool, Ordering},
    },
    time::Duration,
};
use tokio::net::TcpListener;

async fn serve(router: Router) -> SocketAddr {
    let listener = TcpListener::bind("127.0.0.1:0").await.unwrap();
    let address = listener.local_addr().unwrap();
    tokio::spawn(
        axum::serve(
            listener,
            router.into_make_service_with_connect_info::<SocketAddr>(),
        )
        .into_future(),
    );
    address
}

/// A chat upstream that really serves `threshold` filler tokens: inputs above
/// it are rejected with an OpenAI-style context_length_exceeded body, smaller
/// ones answer with a one-token reply cut by the output limit (`length`).
#[derive(Clone)]
struct Mock {
    threshold: usize,
    /// Answer every chat request with this status and message instead.
    fail: Option<(axum::http::StatusCode, String)>,
    /// Hold the FIRST chat request until the test releases the gate.
    gate: Option<Arc<tokio::sync::Notify>>,
    gated_first: Arc<AtomicBool>,
    hits: Arc<Mutex<Vec<Value>>>,
}

impl Mock {
    fn new(threshold: usize) -> Self {
        Self {
            threshold,
            fail: None,
            gate: None,
            gated_first: Arc::new(AtomicBool::new(false)),
            hits: Arc::new(Mutex::new(Vec::new())),
        }
    }
}

async fn mock_upstream(mock: Mock) -> SocketAddr {
    let handler = any(
        move |State(mock): State<Mock>, request: axum::extract::Request| async move {
            let path = request.uri().path().to_string();
            let body = axum::body::to_bytes(request.into_body(), 64 * 1024 * 1024)
                .await
                .unwrap();
            let value: Value = if body.is_empty() {
                Value::Null
            } else {
                serde_json::from_slice(&body).unwrap()
            };
            mock.hits
                .lock()
                .unwrap()
                .push(json!({"path": path, "body": value}));
            if path.ends_with("/responses") {
                return axum::http::StatusCode::NOT_FOUND.into_response();
            }
            if let Some((status, message)) = &mock.fail {
                return (*status, axum::Json(json!({"error":{"message":message}}))).into_response();
            }
            if let Some(gate) = &mock.gate
                && !mock.gated_first.swap(true, Ordering::SeqCst)
            {
                gate.notified().await;
            }
            let content = value["messages"][0]["content"].as_str().unwrap_or("");
            let tokens = content.matches("data ").count();
            if tokens > mock.threshold {
                return (
                    axum::http::StatusCode::BAD_REQUEST,
                    axum::Json(json!({"error":{
                        "message": format!(
                            "This model's maximum context length is {} tokens. However, your messages resulted in {tokens} tokens. Please reduce the length of the messages.",
                            mock.threshold
                        ),
                        "type": "invalid_request_error",
                        "code": "context_length_exceeded",
                    }})),
                )
                    .into_response();
            }
            axum::Json(json!({
                "id": "chat_1",
                "model": value["model"],
                "choices": [{"index":0,"message":{"role":"assistant","content":"OK"},"finish_reason":"length"}],
                "usage": {"prompt_tokens": tokens, "completion_tokens": 1},
            }))
            .into_response()
        },
    );
    serve(Router::new().fallback(handler).with_state(mock)).await
}

struct Console {
    client: reqwest::Client,
    cookie: String,
    address: SocketAddr,
}

impl Console {
    fn url(&self, provider_id: i64) -> String {
        format!(
            "http://{}/api/v1/providers/{provider_id}/context-probe",
            self.address
        )
    }

    async fn post(&self, provider_id: i64, body: Value) -> reqwest::Response {
        self.client
            .post(self.url(provider_id))
            .header("cookie", &self.cookie)
            .json(&body)
            .send()
            .await
            .unwrap()
    }

    async fn snapshot(&self, provider_id: i64) -> Value {
        let response = self
            .client
            .get(self.url(provider_id))
            .header("cookie", &self.cookie)
            .send()
            .await
            .unwrap();
        assert_eq!(response.status(), 200);
        response.json().await.unwrap()
    }

    async fn delete(&self, provider_id: i64) -> reqwest::Response {
        self.client
            .delete(self.url(provider_id))
            .header("cookie", &self.cookie)
            .send()
            .await
            .unwrap()
    }

    /// Polls the job until it leaves `probing`. The deadline only bounds a
    /// broken job; every assertion is on the observed outcome, never timing.
    async fn wait_finished(&self, provider_id: i64) -> Value {
        for _ in 0..2000 {
            let value = self.snapshot(provider_id).await;
            if value["phase"] != "probing" {
                return value;
            }
            tokio::time::sleep(Duration::from_millis(5)).await;
        }
        panic!("context probe did not finish");
    }
}

async fn console(state: AppState) -> Console {
    let address = serve(app(state)).await;
    let client = reqwest::Client::new();
    client
        .post(format!("http://{address}/api/v1/auth/bootstrap"))
        .json(&json!({"username":"admin","password":"correct horse","token":"test"}))
        .send()
        .await
        .unwrap();
    let login = client
        .post(format!("http://{address}/api/v1/auth/login"))
        .json(&json!({"username":"admin","password":"correct horse"}))
        .send()
        .await
        .unwrap();
    assert_eq!(login.status(), 200);
    let cookie = login
        .headers()
        .get("set-cookie")
        .unwrap()
        .to_str()
        .unwrap()
        .split(';')
        .next()
        .unwrap()
        .to_string();
    Console {
        client,
        cookie,
        address,
    }
}

async fn session_cookie(client: &reqwest::Client, address: SocketAddr, username: &str) -> String {
    let login = client
        .post(format!("http://{address}/api/v1/auth/login"))
        .json(&json!({"username":username,"password":"correct horse"}))
        .send()
        .await
        .unwrap();
    assert_eq!(login.status(), 200, "login failed for {username}");
    login
        .headers()
        .get("set-cookie")
        .unwrap()
        .to_str()
        .unwrap()
        .split(';')
        .next()
        .unwrap()
        .to_string()
}

fn meta(model: &str, context_length: i64) -> (String, ModelMeta) {
    (
        model.to_string(),
        ModelMeta {
            source_id: model.to_string(),
            base_model: model.to_string(),
            display_name: model.to_string(),
            description: String::new(),
            context_length,
            input_modalities: vec!["text".into()],
            output_modalities: vec!["text".into()],
            capabilities: vec![],
            input_price_nanos: None,
            output_price_nanos: None,
            cache_read_price_nanos: None,
            cache_write_price_nanos: None,
        },
    )
}

async fn seed_contexts(store: &Store, state: &AppState, entries: &[(String, ModelMeta)]) {
    store.replace_model_metadata("test", entries).await.unwrap();
    state.snapshots.refresh(store).await.unwrap();
}

async fn provider(
    store: &Store,
    upstream: SocketAddr,
    models: Vec<String>,
) -> sepia_gateway::Provider {
    store
        .create_provider(
            NewProvider {
                name: "ctx".into(),
                protocol: ProviderProtocol::OpenAI,
                endpoint: format!("http://{upstream}"),
                models,
                plugin_id: None,
                mode: "single".into(),
                rewrite: Default::default(),
            },
            "gpt-key",
            &[("gpt-key".into(), vec!["gpt-a".into()])],
            &KeyStore::testing(),
        )
        .await
        .unwrap()
}

#[tokio::test]
async fn context_probe_fits_advertised_and_writes_no_request_rows() {
    let mock = Mock::new(100_000);
    let upstream = mock_upstream(mock.clone()).await;
    let directory = tempfile::tempdir().unwrap();
    let store = Store::connect(&directory.path().join("ctx-fits.db"))
        .await
        .unwrap();
    let provider = provider(&store, upstream, vec!["gpt-a".into()]).await;
    let state = AppState::for_testing(store.clone()).await;
    seed_contexts(&store, &state, &[meta("gpt-a", 8_192)]).await;
    let console = console(state).await;
    let key_id = store.provider_keys(provider.id).await.unwrap()[0].id;

    // Nothing has run in this process yet.
    assert!(console.snapshot(provider.id).await.is_null());
    assert_eq!(console.delete(provider.id).await.status(), 409);

    let started = console
        .post(provider.id, json!({"model":"gpt-a","key_id":key_id}))
        .await;
    assert_eq!(started.status(), 202);
    let started: Value = started.json().await.unwrap();
    assert_eq!(started["phase"], "probing");
    assert_eq!(started["provider_id"], provider.id);
    assert_eq!(started["model"], "gpt-a");
    assert_eq!(started["advertised_tokens"], 8_192);

    let job = console.wait_finished(provider.id).await;
    assert_eq!(job["phase"], "done");
    assert_eq!(job["result"]["fits_advertised"], true);
    assert_eq!(job["result"]["lower_bound"], 8_192 - 64);
    assert!(job["result"]["upper_bound"].is_null());
    assert!(job["error"].is_null());
    let probes = job["probes"].as_array().unwrap();
    assert_eq!(probes.len(), 1);
    assert_eq!(probes[0]["tokens"], 8_192 - 64);
    // The reply was cut at one output token, but the input fit: accepted.
    assert_eq!(probes[0]["outcome"], "accepted");
    assert!(probes[0]["latency_ms"].as_i64().unwrap() >= 0);
    assert!(probes[0]["error"].is_null());

    // Exactly one real probe call, capped at one output token, carrying the
    // filler prompt; no request-log or quota records were written.
    {
        let hits = mock.hits.lock().unwrap();
        assert_eq!(hits.len(), 1);
        assert_eq!(hits[0]["path"], "/v1/chat/completions");
        assert_eq!(hits[0]["body"]["max_tokens"], 1);
        let content = hits[0]["body"]["messages"][0]["content"].as_str().unwrap();
        assert_eq!(content.matches("data ").count(), 8_192 - 64);
        assert!(content.ends_with("Reply OK."));
    }
    assert!(store.requests().await.unwrap().is_empty());

    // The finished job stays readable through the same GET.
    assert_eq!(console.snapshot(provider.id).await["phase"], "done");
}

#[tokio::test]
async fn context_probe_binary_search_converges_to_the_real_limit() {
    let mock = Mock::new(40_000);
    let upstream = mock_upstream(mock.clone()).await;
    let directory = tempfile::tempdir().unwrap();
    let store = Store::connect(&directory.path().join("ctx-search.db"))
        .await
        .unwrap();
    let provider = provider(&store, upstream, vec!["gpt-a".into()]).await;
    let state = AppState::for_testing(store.clone()).await;
    seed_contexts(&store, &state, &[meta("gpt-a", 128_000)]).await;
    let console = console(state).await;

    let started = console.post(provider.id, json!({"model":"gpt-a"})).await;
    assert_eq!(started.status(), 202);
    let job = console.wait_finished(provider.id).await;
    assert_eq!(job["phase"], "done");
    assert_eq!(job["result"]["fits_advertised"], false);
    let lower = job["result"]["lower_bound"].as_i64().unwrap();
    let upper = job["result"]["upper_bound"].as_i64().unwrap();
    // The bracket straddles the real limit at the search precision.
    assert!(lower <= 40_000, "lower {lower}");
    assert!(upper > 40_000, "upper {upper}");
    assert!(upper - lower <= 4_096, "bracket {lower}..{upper}");
    let probes = job["probes"].as_array().unwrap();
    assert!((3..=12).contains(&probes.len()));
    assert_eq!(probes[0]["tokens"], 128_000 - 64);
    assert_eq!(probes[0]["outcome"], "rejected_overflow");
    assert_eq!(probes[1]["tokens"], 1_024);
    assert_eq!(probes[1]["outcome"], "accepted");
    for step in probes {
        let tokens = step["tokens"].as_i64().unwrap();
        match step["outcome"].as_str().unwrap() {
            "accepted" => assert!(tokens <= 40_000, "accepted {tokens}"),
            "rejected_overflow" => assert!(tokens > 40_000, "overflow {tokens}"),
            other => panic!("unexpected outcome {other}"),
        }
    }
    {
        let hits = mock.hits.lock().unwrap();
        assert_eq!(hits.len(), probes.len());
        for hit in hits.iter() {
            assert_eq!(hit["path"], "/v1/chat/completions");
            assert_eq!(hit["body"]["max_tokens"], 1);
        }
    }
    assert!(store.requests().await.unwrap().is_empty());
}

#[tokio::test]
async fn context_probe_non_overflow_error_fails_the_job() {
    let mut mock = Mock::new(100_000);
    // A 400 without overflow markers is a configuration error, not a window
    // rejection: the job must fail with the upstream's words, not search on.
    mock.fail = Some((
        axum::http::StatusCode::BAD_REQUEST,
        "unknown field `temperature`".into(),
    ));
    let upstream = mock_upstream(mock.clone()).await;
    let directory = tempfile::tempdir().unwrap();
    let store = Store::connect(&directory.path().join("ctx-fail.db"))
        .await
        .unwrap();
    let provider = provider(&store, upstream, vec!["gpt-a".into()]).await;
    let state = AppState::for_testing(store.clone()).await;
    seed_contexts(&store, &state, &[meta("gpt-a", 8_192)]).await;
    let console = console(state).await;

    assert_eq!(
        console
            .post(provider.id, json!({"model":"gpt-a"}))
            .await
            .status(),
        202
    );
    let job = console.wait_finished(provider.id).await;
    assert_eq!(job["phase"], "failed");
    assert!(job["result"].is_null());
    let error = job["error"].as_str().unwrap();
    assert!(error.contains("upstream HTTP 400"), "{error}");
    assert!(error.contains("unknown field `temperature`"), "{error}");
    let probes = job["probes"].as_array().unwrap();
    assert_eq!(probes.len(), 1);
    assert_eq!(probes[0]["outcome"], "error");
    assert_eq!(mock.hits.lock().unwrap().len(), 1);
    assert!(store.requests().await.unwrap().is_empty());
}

#[tokio::test]
async fn context_probe_cancel_stops_between_probes_and_running_job_is_shared() {
    let mut mock = Mock::new(40_000);
    let gate = Arc::new(tokio::sync::Notify::new());
    mock.gate = Some(gate.clone());
    let upstream = mock_upstream(mock.clone()).await;
    let directory = tempfile::tempdir().unwrap();
    let store = Store::connect(&directory.path().join("ctx-cancel.db"))
        .await
        .unwrap();
    let provider = provider(&store, upstream, vec!["gpt-a".into(), "gpt-b".into()]).await;
    let state = AppState::for_testing(store.clone()).await;
    seed_contexts(
        &store,
        &state,
        &[meta("gpt-a", 128_000), meta("gpt-b", 128_000)],
    )
    .await;
    let console = console(state).await;

    let started = console.post(provider.id, json!({"model":"gpt-a"})).await;
    assert_eq!(started.status(), 202);
    let started: Value = started.json().await.unwrap();
    // Wait until the first probe is actually in flight at the upstream.
    let hits = mock.hits.clone();
    for _ in 0..2000 {
        if !hits.lock().unwrap().is_empty() {
            break;
        }
        tokio::time::sleep(Duration::from_millis(5)).await;
    }
    assert_eq!(hits.lock().unwrap().len(), 1);

    // A second POST joins the running job instead of starting another one,
    // and every provider's GET reports that same gateway-wide job.
    let joined = console.post(provider.id, json!({"model":"gpt-b"})).await;
    assert_eq!(joined.status(), 202);
    let joined: Value = joined.json().await.unwrap();
    assert_eq!(joined["started_at"], started["started_at"]);
    assert_eq!(joined["model"], "gpt-a");
    assert_eq!(console.snapshot(provider.id).await["model"], "gpt-a");

    // Cancel while the first probe is still in flight: accepted, and the
    // ladder stops before its second probe once the first one lands.
    let cancelled = console.delete(provider.id).await;
    assert_eq!(cancelled.status(), 202);
    gate.notify_one();
    let job = console.wait_finished(provider.id).await;
    assert_eq!(job["phase"], "cancelled");
    assert_eq!(job["error"], sepia_gateway::context_probe::CANCELLED);
    assert!(job["result"].is_null());
    assert_eq!(job["probes"].as_array().unwrap().len(), 1);
    assert_eq!(hits.lock().unwrap().len(), 1, "no probe after the cancel");
    assert_eq!(console.delete(provider.id).await.status(), 409);
    assert!(store.requests().await.unwrap().is_empty());

    // The slot is free again: a new POST starts a fresh job that runs to done.
    let restarted = console.post(provider.id, json!({"model":"gpt-a"})).await;
    assert_eq!(restarted.status(), 202);
    let restarted: Value = restarted.json().await.unwrap();
    assert_ne!(restarted["started_at"], started["started_at"]);
    let job = console.wait_finished(provider.id).await;
    assert_eq!(job["phase"], "done");
    assert_eq!(job["result"]["fits_advertised"], false);
}

#[tokio::test]
async fn context_probe_auth_input_key_and_metadata_validation() {
    let mock = Mock::new(100_000);
    let upstream = mock_upstream(mock.clone()).await;
    let directory = tempfile::tempdir().unwrap();
    let store = Store::connect(&directory.path().join("ctx-validation.db"))
        .await
        .unwrap();
    let provider = store
        .create_provider(
            NewProvider {
                name: "ctx-validation".into(),
                protocol: ProviderProtocol::OpenAI,
                endpoint: format!("http://{upstream}"),
                models: vec!["gpt-a".into(), "gpt-b".into()],
                plugin_id: None,
                mode: "single".into(),
                rewrite: Default::default(),
            },
            "gpt-key",
            &[("gpt-key".into(), vec!["gpt-a".into()])],
            &KeyStore::testing(),
        )
        .await
        .unwrap();
    let other_key_id = store
        .add_provider_key(
            provider.id,
            "other-key",
            Some(&["gpt-b".to_string()]),
            None,
            &KeyStore::testing(),
        )
        .await
        .unwrap();
    let state = AppState::for_testing(store.clone()).await;
    let console = console(state.clone()).await;
    store
        .create_user("viewer", "correct horse", UserRole::Viewer)
        .await
        .unwrap();
    let viewer = session_cookie(&console.client, console.address, "viewer").await;

    // No session: the management auth middleware rejects before the handler.
    let anonymous = console
        .client
        .post(console.url(provider.id))
        .json(&json!({"model":"gpt-a"}))
        .send()
        .await
        .unwrap();
    assert_eq!(anonymous.status(), 401);
    // Viewer role cannot start a probe (editor+ mutation), but may read.
    let read_only = console
        .client
        .post(console.url(provider.id))
        .header("cookie", &viewer)
        .json(&json!({"model":"gpt-a"}))
        .send()
        .await
        .unwrap();
    assert_eq!(read_only.status(), 403);
    let viewer_read = console
        .client
        .get(console.url(provider.id))
        .header("cookie", &viewer)
        .send()
        .await
        .unwrap();
    assert_eq!(viewer_read.status(), 200);
    assert!(viewer_read.json::<Value>().await.unwrap().is_null());

    for (body, message) in [
        (json!({"model":"   "}), "model is required"),
        (
            json!({"model":"absent"}),
            "provider does not serve this model",
        ),
    ] {
        let response = console.post(provider.id, body).await;
        assert_eq!(response.status(), 400);
        let value: Value = response.json().await.unwrap();
        assert_eq!(value["error"]["message"], message);
    }
    let missing = console.post(99_999, json!({"model":"gpt-a"})).await;
    assert_eq!(missing.status(), 404);
    let missing_read = console
        .client
        .get(console.url(99_999))
        .header("cookie", &console.cookie)
        .send()
        .await
        .unwrap();
    assert_eq!(missing_read.status(), 404);

    // No synced metadata: nothing to probe against.
    let no_metadata = console.post(provider.id, json!({"model":"gpt-a"})).await;
    assert_eq!(no_metadata.status(), 400);
    let value: Value = no_metadata.json().await.unwrap();
    assert!(
        value["error"]["message"]
            .as_str()
            .unwrap()
            .contains("sync model metadata"),
        "{value}"
    );

    seed_contexts(&store, &state, &[meta("gpt-a", 8_192)]).await;
    // An unknown key id and a key scoped to another model are both rejected
    // synchronously, before any job starts.
    let unknown_key = console
        .post(provider.id, json!({"model":"gpt-a","key_id":999_999}))
        .await;
    assert_eq!(unknown_key.status(), 400);
    let value: Value = unknown_key.json().await.unwrap();
    assert_eq!(value["error"]["message"], "provider key not found");
    let scoped_out = console
        .post(provider.id, json!({"model":"gpt-a","key_id":other_key_id}))
        .await;
    assert_eq!(scoped_out.status(), 400);
    let value: Value = scoped_out.json().await.unwrap();
    assert_eq!(
        value["error"]["message"],
        sepia_gateway::probe::NO_KEY_SERVES_MODEL
    );

    // A synced window with no probe headroom is rejected too.
    seed_contexts(&store, &state, &[meta("gpt-a", 32)]).await;
    let too_small = console.post(provider.id, json!({"model":"gpt-a"})).await;
    assert_eq!(too_small.status(), 400);
    let value: Value = too_small.json().await.unwrap();
    assert_eq!(
        value["error"]["message"],
        "synced context length is too small to probe"
    );

    assert!(console.snapshot(provider.id).await.is_null());
    assert!(
        mock.hits.lock().unwrap().is_empty(),
        "validation never probes upstream"
    );
    assert!(store.requests().await.unwrap().is_empty());
}
