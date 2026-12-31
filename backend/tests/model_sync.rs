use axum::{Json, Router, http::HeaderMap, response::IntoResponse, routing::get};
use sepia_gateway::{
    KeyStore, NewProvider, NewRoute, ProviderProtocol, Store,
    server::{AppState, app},
};
use serde_json::{Value, json};
use sqlx::Connection;
use std::net::SocketAddr;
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

async fn admin(client: &reqwest::Client, address: SocketAddr) -> String {
    let base = format!("http://{address}/api/v1");
    let account = json!({"username":"admin","password":"model-sync-test-password"});
    assert_eq!(
        client
            .post(format!("{base}/auth/bootstrap"))
            .json(&json!({"username":"admin","password":"model-sync-test-password","token":"test"}))
            .send()
            .await
            .unwrap()
            .status(),
        200
    );
    let response = client
        .post(format!("{base}/auth/login"))
        .json(&account)
        .send()
        .await
        .unwrap();
    assert_eq!(response.status(), 200);
    response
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

#[tokio::test]
async fn provider_model_sync_merges_the_keys_that_answer_and_reports_failed_keys() {
    use std::sync::{
        Arc,
        atomic::{AtomicBool, Ordering},
    };
    let failing_all = Arc::new(AtomicBool::new(false));
    let upstream_failing_all = failing_all.clone();
    let upstream = serve(Router::new().route(
        "/v1/models",
        get(move |headers: HeaderMap| async move {
            if upstream_failing_all.load(Ordering::SeqCst) {
                return (
                    axum::http::StatusCode::INTERNAL_SERVER_ERROR,
                    Json(json!({"error":"temporary failure"})),
                )
                    .into_response();
            }
            match headers.get("authorization").unwrap().to_str().unwrap() {
                "Bearer first-key" => (
                    axum::http::StatusCode::UNAUTHORIZED,
                    Json(json!({"error":"invalid api key"})),
                )
                    .into_response(),
                "Bearer second-key" => {
                    Json(json!({"data":[{"id":"gpt-new"},{"id":"shared"}]})).into_response()
                }
                _ => Json(json!({"data":[{"id":"claude-new"},{"id":"shared"}]})).into_response(),
            }
        }),
    ))
    .await;
    let directory = tempfile::tempdir().unwrap();
    let store = Store::connect(&directory.path().join("model-sync-partial-failure.db"))
        .await
        .unwrap();
    let provider = store
        .create_provider(
            NewProvider {
                name: "failing key".into(),
                protocol: ProviderProtocol::OpenAI,
                endpoint: format!("http://{upstream}/v1"),
                models: vec!["gpt-old".into(), "shared".into()],
                plugin_id: None,
                mode: "single".into(),
                rewrite: Default::default(),
            },
            "first-key",
            &[],
            &KeyStore::testing(),
        )
        .await
        .unwrap();
    store
        .add_provider_key(provider.id, "second-key", None, None, &KeyStore::testing())
        .await
        .unwrap();
    store
        .add_provider_key(provider.id, "third-key", None, None, &KeyStore::testing())
        .await
        .unwrap();
    let route = store
        .create_route(NewRoute {
            slug: "kept-route".into(),
            name: "kept-route".into(),
            description: String::new(),
            patterns: vec!["gpt-*".into()],
            provider_id: provider.id,
            model: "gpt-old".into(),
            is_default: false,
            list_members: false,
            candidates: vec![(provider.id, "gpt-old".into())],
            rewrite: Default::default(),
        })
        .await
        .unwrap();
    let address = serve(app(AppState::for_testing(store.clone()).await)).await;
    let client = reqwest::Client::new();
    let cookie = admin(&client, address).await;
    let sync_url = format!(
        "http://{address}/api/v1/providers/{}/models/sync",
        provider.id
    );
    // The manual sync is a job: the request answers at once and the console
    // follows it until it ends.
    let body = sync_and_wait(&client, &sync_url, &cookie).await;
    // One revoked key must not block the catalog the other keys report: the
    // union of the keys that answer replaces the catalog, and the failed key
    // is named in the result.
    assert_eq!(body["result"]["added_models"], 2);
    assert_eq!(body["result"]["removed_models"], 1);
    assert_eq!(
        body["result"]["key_errors"],
        json!([{
            "key_index": 1,
            "message": "provider returned HTTP 401 Unauthorized: invalid api key"
        }])
    );
    assert_eq!(
        body["result"]["models"],
        json!(["claude-new", "gpt-new", "shared"])
    );
    // The response carries the status the console translates for this sync.
    assert_eq!(
        body["result"]["status"],
        json!({"kind":"partial","answered":2,"total":3,"failed":[1]})
    );
    assert_eq!(
        store.provider(provider.id).await.unwrap().models,
        ["claude-new", "gpt-new", "shared"]
    );
    let routes = store.routes().await.unwrap();
    assert_eq!(routes.len(), 1);
    assert_eq!(routes[0].id, route.id);
    assert_eq!(routes[0].candidates, [(provider.id, "gpt-new".into())]);
    // The stored status names the failing key without the upstream message.
    assert_eq!(
        store
            .provider_model_sync_state(provider.id)
            .await
            .unwrap()
            .2,
        "synced from 2 of 3 keys; key 1 failed discovery"
    );
    let listed: Value = client
        .get(format!("http://{address}/api/v1/providers"))
        .header("cookie", &cookie)
        .send()
        .await
        .unwrap()
        .json()
        .await
        .unwrap();
    assert_eq!(
        listed[0]["model_sync_last_error"],
        "synced from 2 of 3 keys; key 1 failed discovery"
    );
    assert_eq!(
        listed[0]["model_sync_status"],
        json!({"kind":"partial","answered":2,"total":3,"failed":[1]})
    );

    // When no key answers at all the catalog stays untouched, as before.
    failing_all.store(true, Ordering::SeqCst);
    let job = sync_and_wait(&client, &sync_url, &cookie).await;
    // No key answered: the job ended without applying anything and says why.
    assert_eq!(job["phase"], "done");
    assert_eq!(job["result"], Value::Null);
    assert_eq!(
        job["error"],
        "provider returned HTTP 500 Internal Server Error: temporary failure"
    );
    assert_eq!(
        store.provider(provider.id).await.unwrap().models,
        ["claude-new", "gpt-new", "shared"]
    );
    assert_eq!(
        store
            .provider_model_sync_state(provider.id)
            .await
            .unwrap()
            .2,
        "model discovery failed"
    );
    let listed: Value = client
        .get(format!("http://{address}/api/v1/providers"))
        .header("cookie", &cookie)
        .send()
        .await
        .unwrap()
        .json()
        .await
        .unwrap();
    assert_eq!(listed[0]["model_sync_status"], json!({"kind":"failed"}));
}

#[tokio::test]
async fn provider_model_sync_reconciles_removed_and_matching_models() {
    let upstream = serve(Router::new().route(
        "/v1/models",
        get(|headers: HeaderMap| async move {
            let key = headers.get("authorization").unwrap().to_str().unwrap();
            let models = if key == "Bearer first-key" {
                vec![json!({"id":"gpt-new"}), json!({"id":"existing"})]
            } else {
                vec![json!({"id":"claude-new"})]
            };
            Json(json!({"data":models}))
        }),
    ))
    .await;
    let directory = tempfile::tempdir().unwrap();
    let store = Store::connect(&directory.path().join("model-sync.db"))
        .await
        .unwrap();
    let provider = store
        .create_provider(
            NewProvider {
                name: "catalog source".into(),
                protocol: ProviderProtocol::OpenAI,
                endpoint: format!("http://{upstream}/v1"),
                models: vec!["existing".into(), "gpt-old".into()],
                plugin_id: None,
                mode: "single".into(),
                rewrite: Default::default(),
            },
            "first-key",
            &[],
            &KeyStore::testing(),
        )
        .await
        .unwrap();
    store
        .add_provider_key(provider.id, "second-key", None, None, &KeyStore::testing())
        .await
        .unwrap();
    let mut route_ids = Vec::new();
    for (slug, pattern) in [
        ("gpt-route", "gpt-*"),
        ("claude-route", "claude-*"),
        ("unmatched-route", "gemini-*"),
    ] {
        let route = store
            .create_route(NewRoute {
                slug: slug.into(),
                name: slug.into(),
                description: String::new(),
                patterns: vec![pattern.into()],
                provider_id: provider.id,
                model: "existing".into(),
                is_default: false,
                list_members: false,
                candidates: if slug == "gpt-route" {
                    vec![
                        (provider.id, "existing".into()),
                        (provider.id, "gpt-old".into()),
                    ]
                } else {
                    vec![(provider.id, "existing".into())]
                },
                rewrite: Default::default(),
            })
            .await
            .unwrap();
        route_ids.push(route.id);
    }
    let address = serve(app(AppState::for_testing(store.clone()).await)).await;
    let client = reqwest::Client::new();
    let cookie = admin(&client, address).await;
    let base = format!("http://{address}/api/v1/providers/{}", provider.id);

    // The same sync must expand an explicit wildcard and leave a manual route alone.
    for (slug, patterns) in [("manual", json!([])), ("all-models", json!(["*"]))] {
        let created = client
            .post(format!("http://{address}/api/v1/routes"))
            .header("cookie", &cookie)
            .json(&json!({
                "slug": slug, "name": slug, "description": "", "patterns": patterns,
                "candidates": [[provider.id, "existing"]]
            }))
            .send()
            .await
            .unwrap();
        assert!(
            created.status().is_success(),
            "{slug}: {}",
            created.status()
        );
    }

    let before: Value = client
        .get(format!("http://{address}/api/v1/providers"))
        .header("cookie", &cookie)
        .send()
        .await
        .unwrap()
        .json()
        .await
        .unwrap();
    assert_eq!(before[0]["auto_sync_models"], false);
    assert!(store.due_provider_model_syncs().await.unwrap().is_empty());
    let before_toggle = store.config_version().await.unwrap();
    let enabled = client
        .put(format!("{base}/model-sync"))
        .header("cookie", &cookie)
        .json(&json!({"enabled":true}))
        .send()
        .await
        .unwrap();
    assert_eq!(enabled.status(), 200);
    assert_eq!(store.config_version().await.unwrap(), before_toggle + 1);
    assert_eq!(
        store.due_provider_model_syncs().await.unwrap(),
        vec![provider.id]
    );

    let sync_result = sync_and_wait(&client, &format!("{base}/models/sync"), &cookie).await;
    assert_eq!(sync_result["phase"], "done");
    assert_eq!(sync_result["result"]["key_errors"], json!([]));
    assert_eq!(sync_result["result"]["status"], Value::Null);
    assert_eq!(sync_result["result"]["added_models"], 2);
    assert_eq!(sync_result["result"]["removed_models"], 1);
    assert_eq!(sync_result["result"]["added_candidates"], 4);
    assert_eq!(sync_result["result"]["removed_candidates"], 1);
    let provider_after = store.provider(provider.id).await.unwrap();
    assert_eq!(provider_after.models, ["claude-new", "existing", "gpt-new"]);
    assert!(
        store
            .provider_model_sync_state(provider.id)
            .await
            .unwrap()
            .0
    );
    let routes = store.routes().await.unwrap();
    assert_eq!(
        routes
            .iter()
            .find(|route| route.id == route_ids[0])
            .unwrap()
            .candidates,
        [
            (provider.id, "existing".into()),
            (provider.id, "gpt-new".into())
        ]
    );
    assert_eq!(
        routes
            .iter()
            .find(|route| route.id == route_ids[1])
            .unwrap()
            .candidates,
        [
            (provider.id, "existing".into()),
            (provider.id, "claude-new".into())
        ]
    );
    assert_eq!(
        routes
            .iter()
            .find(|route| route.id == route_ids[2])
            .unwrap()
            .candidates,
        [(provider.id, "existing".into())]
    );

    let repeated_result = sync_and_wait(&client, &format!("{base}/models/sync"), &cookie).await;
    assert_eq!(repeated_result["result"]["added_models"], 0);
    assert_eq!(repeated_result["result"]["removed_models"], 0);
    assert_eq!(repeated_result["result"]["added_candidates"], 0);
    assert_eq!(repeated_result["result"]["removed_candidates"], 0);
    let routes = store.routes().await.unwrap();
    let manual = routes.iter().find(|route| route.slug == "manual").unwrap();
    assert!(manual.patterns.is_empty());
    assert_eq!(manual.candidates, [(provider.id, "existing".into())]);
    let all = routes
        .iter()
        .find(|route| route.slug == "all-models")
        .unwrap();
    assert_eq!(all.patterns, ["*"]);
    assert_eq!(all.candidates.len(), 3);
    for model in &provider_after.models {
        assert!(all.candidates.contains(&(provider.id, model.clone())));
    }
    assert_eq!(
        routes
            .iter()
            .map(|route| route.candidates.len())
            .sum::<usize>(),
        9
    );
    assert_eq!(provider_after.models, ["claude-new", "existing", "gpt-new"]);
    assert!(store.due_provider_model_syncs().await.unwrap().is_empty());
}

#[tokio::test]
async fn provider_model_sync_advances_version_even_if_snapshot_refresh_fails() {
    let upstream = serve(Router::new().route(
        "/v1/models",
        get(|| async { Json(json!({"data":[{"id":"gpt-new"}]})) }),
    ))
    .await;
    let directory = tempfile::tempdir().unwrap();
    let path = directory.path().join("model-sync-refresh.db");
    let store = Store::connect(&path).await.unwrap();
    let provider = store
        .create_provider(
            NewProvider {
                name: "catalog source".into(),
                protocol: ProviderProtocol::OpenAI,
                endpoint: format!("http://{upstream}/v1"),
                models: vec!["gpt-old".into()],
                plugin_id: None,
                mode: "single".into(),
                rewrite: Default::default(),
            },
            "test-key",
            &[],
            &KeyStore::testing(),
        )
        .await
        .unwrap();
    let state = AppState::for_testing(store.clone()).await;
    let before = store.config_version().await.unwrap();
    let mut events = state.events.subscribe();

    // Break only the snapshot read, not the catalog write or new-model backfill.
    let pool = sqlx::SqlitePool::connect(&format!("sqlite://{}", path.display()))
        .await
        .unwrap();
    // A replica can pull immediately on a new version. Check the sync status
    // it would see at that point, not just the final state of the database.
    sqlx::query("CREATE TABLE announced_status (status TEXT NOT NULL)")
        .execute(&pool)
        .await
        .unwrap();
    sqlx::query(
        "CREATE TRIGGER capture_status AFTER INSERT ON site_replication BEGIN \
         INSERT INTO announced_status SELECT last_error FROM provider_model_sync; END",
    )
    .execute(&pool)
    .await
    .unwrap();
    sqlx::query("ALTER TABLE provider_monitor RENAME TO hidden_provider_monitor")
        .execute(&pool)
        .await
        .unwrap();
    let result = sepia_gateway::model_sync::sync_provider(&state, provider.id).await;
    sqlx::query("ALTER TABLE hidden_provider_monitor RENAME TO provider_monitor")
        .execute(&pool)
        .await
        .unwrap();

    assert_eq!(
        result.unwrap_err(),
        "models were saved but the runtime snapshot could not be refreshed"
    );
    assert_eq!(
        store.provider(provider.id).await.unwrap().models,
        ["gpt-new"]
    );
    assert_eq!(state.snapshots.get().providers[0].models, ["gpt-old"]);
    assert_eq!(events.try_recv().unwrap(), ["providers", "routes"]);
    assert!(events.is_empty());
    assert_eq!(store.config_version().await.unwrap(), before + 1);
    let announced: String = sqlx::query_scalar("SELECT status FROM announced_status")
        .fetch_one(&pool)
        .await
        .unwrap();
    assert_eq!(announced, "", "do not mirror a stale in-progress status");
}

#[tokio::test]
async fn openai_model_sync_keeps_prefixed_and_bare_candidates() {
    let upstream = serve(Router::new().route(
        "/v1/models",
        get(|| async { Json(json!({"data":[{"id":"models/alpha"},{"id":"alpha"}]})) }),
    ))
    .await;
    let directory = tempfile::tempdir().unwrap();
    let store = Store::connect(&directory.path().join("prefixed-models.db"))
        .await
        .unwrap();
    let provider = store
        .create_provider(
            NewProvider {
                name: "prefixed models".into(),
                protocol: ProviderProtocol::OpenAI,
                endpoint: format!("http://{upstream}"),
                models: vec!["models/alpha".into(), "alpha".into()],
                plugin_id: None,
                mode: "single".into(),
                rewrite: Default::default(),
            },
            "test-key",
            &[],
            &KeyStore::testing(),
        )
        .await
        .unwrap();
    let candidates = vec![
        (provider.id, "models/alpha".into()),
        (provider.id, "alpha".into()),
    ];
    store
        .create_route(NewRoute {
            slug: "manual".into(),
            name: "manual".into(),
            description: String::new(),
            patterns: vec![],
            provider_id: provider.id,
            model: "models/alpha".into(),
            is_default: false,
            list_members: false,
            candidates: candidates.clone(),
            rewrite: Default::default(),
        })
        .await
        .unwrap();

    let state = AppState::for_testing(store.clone()).await;
    let result = sepia_gateway::model_sync::sync_provider(&state, provider.id)
        .await
        .unwrap();
    assert_eq!(result.removed_models, 0);
    assert_eq!(result.removed_candidates, 0);
    assert_eq!(
        store.provider(provider.id).await.unwrap().models,
        ["alpha", "models/alpha"]
    );
    assert_eq!(store.routes().await.unwrap()[0].candidates, candidates);
}

#[tokio::test]
async fn gemini_model_sync_reads_every_page_and_aborts_without_pruning_on_page_failure() {
    use axum::routing::get;
    use std::collections::HashMap;
    use std::sync::{
        Arc,
        atomic::{AtomicBool, Ordering},
    };
    let failing = Arc::new(AtomicBool::new(false));
    let upstream_failing = failing.clone();
    let upstream = serve(
        Router::new().fallback(get(move |request: axum::extract::Request| {
            let failing = upstream_failing.clone();
            async move {
                let query: HashMap<String, String> =
                    url::form_urlencoded::parse(request.uri().query().unwrap_or("").as_bytes())
                        .map(|(key, value)| (key.into_owned(), value.into_owned()))
                        .collect();
                if query.get("pageToken").map(String::as_str) == Some("page-2") {
                    if failing.load(Ordering::SeqCst) {
                        return (
                            axum::http::StatusCode::INTERNAL_SERVER_ERROR,
                            Json(json!({"error":"page two failed"})),
                        )
                            .into_response();
                    }
                    return Json(json!({"models":[{"name":"models/page-two"}]})).into_response();
                }
                Json(json!({
                    "models":[{"name":"models/page-one"}],
                    "nextPageToken":"page-2"
                }))
                .into_response()
            }
        })),
    )
    .await;
    let directory = tempfile::tempdir().unwrap();
    let store = Store::connect(&directory.path().join("gemini-pages.db"))
        .await
        .unwrap();
    let provider = store
        .create_provider(
            NewProvider {
                name: "gemini pages".into(),
                protocol: ProviderProtocol::Gemini,
                endpoint: format!("http://{upstream}/v1beta"),
                models: vec!["page-one".into(), "page-two".into()],
                plugin_id: None,
                mode: "single".into(),
                rewrite: Default::default(),
            },
            "gemini-key",
            &[],
            &KeyStore::testing(),
        )
        .await
        .unwrap();
    store
        .set_model_price(provider.id, "page-two", 1000, 2000, 0, 0)
        .await
        .unwrap();
    let route = store
        .create_route(NewRoute {
            slug: "gemini-pages".into(),
            name: "gemini pages".into(),
            description: String::new(),
            patterns: vec!["page-two".into()],
            provider_id: provider.id,
            model: "page-two".into(),
            is_default: false,
            list_members: false,
            candidates: vec![(provider.id, "page-two".into())],
            rewrite: Default::default(),
        })
        .await
        .unwrap();
    let state = AppState::for_testing(store.clone()).await;
    let result = sepia_gateway::model_sync::sync_provider(&state, provider.id)
        .await
        .unwrap();
    assert_eq!(result.added_models, 0);
    assert_eq!(result.removed_models, 0);
    assert_eq!(result.removed_candidates, 0);
    assert_eq!(
        store.provider(provider.id).await.unwrap().models,
        ["page-one", "page-two"]
    );
    assert_eq!(
        store
            .channel_price_rows()
            .await
            .unwrap()
            .into_iter()
            .find(|(id, model, ..)| *id == provider.id && model.as_str() == "page-two"),
        Some((provider.id, "page-two".to_string(), 1000, 2000, 0, 0))
    );
    assert_eq!(
        store
            .routes()
            .await
            .unwrap()
            .into_iter()
            .find(|stored| stored.id == route.id)
            .unwrap()
            .candidates,
        [(provider.id, "page-two".into())]
    );

    failing.store(true, Ordering::SeqCst);
    assert!(
        sepia_gateway::model_sync::sync_provider(&state, provider.id)
            .await
            .is_err()
    );
    assert_eq!(
        store.provider(provider.id).await.unwrap().models,
        ["page-one", "page-two"]
    );
    assert_eq!(
        store
            .channel_price_rows()
            .await
            .unwrap()
            .into_iter()
            .find(|(id, model, ..)| *id == provider.id && model.as_str() == "page-two"),
        Some((provider.id, "page-two".to_string(), 1000, 2000, 0, 0))
    );
    assert_eq!(
        store
            .routes()
            .await
            .unwrap()
            .into_iter()
            .find(|stored| stored.id == route.id)
            .unwrap()
            .candidates,
        [(provider.id, "page-two".into())]
    );
}

#[tokio::test]
async fn anthropic_model_sync_reads_every_page_and_aborts_without_pruning_on_page_failure() {
    use axum::routing::get;
    use std::collections::HashMap;
    use std::sync::{
        Arc,
        atomic::{AtomicBool, Ordering},
    };
    let failing = Arc::new(AtomicBool::new(false));
    let upstream_failing = failing.clone();
    let upstream = serve(
        Router::new().fallback(get(move |request: axum::extract::Request| {
            let failing = upstream_failing.clone();
            async move {
                let query: HashMap<String, String> =
                    url::form_urlencoded::parse(request.uri().query().unwrap_or("").as_bytes())
                        .map(|(key, value)| (key.into_owned(), value.into_owned()))
                        .collect();
                if query.get("after_id").map(String::as_str) == Some("cursor-2") {
                    if failing.load(Ordering::SeqCst) {
                        return (
                            axum::http::StatusCode::INTERNAL_SERVER_ERROR,
                            Json(json!({"error":"page two failed"})),
                        )
                            .into_response();
                    }
                    return Json(json!({
                        "data":[{"id":"claude-two"}],
                        "has_more":false,
                        "last_id":"cursor-2"
                    }))
                    .into_response();
                }
                Json(json!({
                    "data":[{"id":"claude-one"}],
                    "has_more":true,
                    "last_id":"cursor-2"
                }))
                .into_response()
            }
        })),
    )
    .await;
    let directory = tempfile::tempdir().unwrap();
    let store = Store::connect(&directory.path().join("anthropic-pages.db"))
        .await
        .unwrap();
    let provider = store
        .create_provider(
            NewProvider {
                name: "anthropic pages".into(),
                protocol: ProviderProtocol::Anthropic,
                endpoint: format!("http://{upstream}"),
                models: vec!["claude-one".into(), "claude-two".into()],
                plugin_id: None,
                mode: "single".into(),
                rewrite: Default::default(),
            },
            "anthropic-key",
            &[],
            &KeyStore::testing(),
        )
        .await
        .unwrap();
    store
        .set_model_price(provider.id, "claude-two", 3000, 4000, 0, 0)
        .await
        .unwrap();
    let route = store
        .create_route(NewRoute {
            slug: "anthropic-pages".into(),
            name: "anthropic pages".into(),
            description: String::new(),
            patterns: vec!["claude-two".into()],
            provider_id: provider.id,
            model: "claude-two".into(),
            is_default: false,
            list_members: false,
            candidates: vec![(provider.id, "claude-two".into())],
            rewrite: Default::default(),
        })
        .await
        .unwrap();
    let state = AppState::for_testing(store.clone()).await;
    let result = sepia_gateway::model_sync::sync_provider(&state, provider.id)
        .await
        .unwrap();
    assert_eq!(result.removed_models, 0);
    assert_eq!(
        store.provider(provider.id).await.unwrap().models,
        ["claude-one", "claude-two"]
    );
    assert_eq!(
        store
            .channel_price_rows()
            .await
            .unwrap()
            .into_iter()
            .find(|(id, model, ..)| *id == provider.id && model.as_str() == "claude-two"),
        Some((provider.id, "claude-two".to_string(), 3000, 4000, 0, 0))
    );
    assert_eq!(
        store
            .routes()
            .await
            .unwrap()
            .into_iter()
            .find(|stored| stored.id == route.id)
            .unwrap()
            .candidates,
        [(provider.id, "claude-two".into())]
    );

    failing.store(true, Ordering::SeqCst);
    assert!(
        sepia_gateway::model_sync::sync_provider(&state, provider.id)
            .await
            .is_err()
    );
    assert_eq!(
        store.provider(provider.id).await.unwrap().models,
        ["claude-one", "claude-two"]
    );
    assert_eq!(
        store
            .channel_price_rows()
            .await
            .unwrap()
            .into_iter()
            .find(|(id, model, ..)| *id == provider.id && model.as_str() == "claude-two"),
        Some((provider.id, "claude-two".to_string(), 3000, 4000, 0, 0))
    );
    assert_eq!(
        store
            .routes()
            .await
            .unwrap()
            .into_iter()
            .find(|stored| stored.id == route.id)
            .unwrap()
            .candidates,
        [(provider.id, "claude-two".into())]
    );
}

#[tokio::test]
async fn cancelling_model_sync_after_catalog_write_starts_returns_conflict() {
    use std::sync::Arc;
    use tokio::sync::Notify;

    let upstream_started = Arc::new(Notify::new());
    let upstream_release = Arc::new(Notify::new());
    let started = upstream_started.clone();
    let release = upstream_release.clone();
    let upstream = serve(Router::new().route(
        "/v1/models",
        get(move || {
            let started = started.clone();
            let release = release.clone();
            async move {
                started.notify_one();
                release.notified().await;
                Json(json!({"data":[{"id":"new-model"}]}))
            }
        }),
    ))
    .await;
    let directory = tempfile::tempdir().unwrap();
    let path = directory.path().join("model-sync-cancel-write.db");
    let store = Store::connect(&path).await.unwrap();
    let provider = store
        .create_provider(
            NewProvider {
                name: "write-stage".into(),
                protocol: ProviderProtocol::OpenAI,
                endpoint: format!("http://{upstream}/v1"),
                models: vec!["old-model".into()],
                plugin_id: None,
                mode: "single".into(),
                rewrite: Default::default(),
            },
            "test-key",
            &[],
            &KeyStore::testing(),
        )
        .await
        .unwrap();
    let address = serve(app(AppState::for_testing(store.clone()).await)).await;
    let client = reqwest::Client::new();
    let cookie = admin(&client, address).await;
    let url = format!(
        "http://{address}/api/v1/providers/{}/models/sync",
        provider.id
    );
    let started = client
        .post(&url)
        .header("cookie", &cookie)
        .send()
        .await
        .unwrap();
    assert_eq!(started.status(), axum::http::StatusCode::ACCEPTED);
    tokio::time::timeout(
        std::time::Duration::from_secs(5),
        upstream_started.notified(),
    )
    .await
    .unwrap();
    let mut lock = sqlx::SqliteConnection::connect(&format!("sqlite://{}", path.display()))
        .await
        .unwrap();
    sqlx::query("BEGIN IMMEDIATE")
        .execute(&mut lock)
        .await
        .unwrap();
    upstream_release.notify_one();
    let phase = wait_for_job(&client, &url, &cookie, |job| job["phase"] == "writing").await;
    assert_eq!(phase["phase"], "writing");
    let cancelled = client
        .delete(&url)
        .header("cookie", &cookie)
        .send()
        .await
        .unwrap();
    assert_eq!(cancelled.status(), axum::http::StatusCode::CONFLICT);
    sqlx::query("ROLLBACK").execute(&mut lock).await.unwrap();
    let completed = wait_for_job(&client, &url, &cookie, |job| job["phase"] == "done").await;
    assert_eq!(completed["result"]["models"], json!(["new-model"]));
    assert_eq!(
        store.provider(provider.id).await.unwrap().models,
        ["new-model"]
    );
}

#[tokio::test]
async fn provider_model_sync_discards_result_when_configuration_changes_during_discovery() {
    use axum::routing::get;
    use std::sync::Arc;
    use tokio::sync::Notify;
    let started = Arc::new(Notify::new());
    let release = Arc::new(Notify::new());
    let upstream_started = started.clone();
    let upstream_release = release.clone();
    let hanging_upstream = serve(Router::new().fallback(get(
        move |request: axum::extract::Request| {
            let started = upstream_started.clone();
            let release = upstream_release.clone();
            async move {
                if request.uri().path() == "/v1/models" {
                    started.notify_one();
                    release.notified().await;
                    return Json(json!({"data":[{"id":"from-old-address"}]})).into_response();
                }
                (
                    axum::http::StatusCode::NOT_FOUND,
                    Json(json!({"error":"not found"})),
                )
                    .into_response()
            }
        },
    )))
    .await;
    let directory = tempfile::tempdir().unwrap();
    let store = Store::connect(&directory.path().join("moving-provider.db"))
        .await
        .unwrap();
    let provider = store
        .create_provider(
            NewProvider {
                name: "moving provider".into(),
                protocol: ProviderProtocol::OpenAI,
                endpoint: format!("http://{hanging_upstream}/v1"),
                models: vec!["old-model".into()],
                plugin_id: None,
                mode: "single".into(),
                rewrite: Default::default(),
            },
            "old-key",
            &[],
            &KeyStore::testing(),
        )
        .await
        .unwrap();
    let address = serve(app(AppState::for_testing(store.clone()).await)).await;
    let client = reqwest::Client::new();
    let cookie = admin(&client, address).await;
    let sync_url = format!(
        "http://{address}/api/v1/providers/{}/models/sync",
        provider.id
    );
    let sync_client = client.clone();
    let sync_cookie = cookie.clone();
    let task_sync_url = sync_url.clone();
    tokio::spawn(async move {
        let started = sync_client
            .post(task_sync_url)
            .header("cookie", sync_cookie)
            .send()
            .await
            .unwrap();
        assert_eq!(started.status(), axum::http::StatusCode::ACCEPTED);
    });
    tokio::time::timeout(std::time::Duration::from_secs(5), started.notified())
        .await
        .unwrap();
    let saved = client
        .put(format!("http://{address}/api/v1/providers/{}", provider.id))
        .header("cookie", &cookie)
        .json(&json!({
            "name":"moving provider",
            "protocol":"openai",
            "endpoint":"http://127.0.0.1:9/v1",
            "models":["new-model"],
            "secret":"",
            "secrets":[]
        }))
        .send()
        .await
        .unwrap();
    assert_eq!(saved.status(), 200, "{}", saved.text().await.unwrap());
    store
        .set_model_price(provider.id, "new-model", 1234, 5678, 0, 0)
        .await
        .unwrap();
    let route = store
        .create_route(NewRoute {
            slug: "new-model-route".into(),
            name: "new model route".into(),
            description: String::new(),
            patterns: vec!["new-*".into()],
            provider_id: provider.id,
            model: "new-model".into(),
            is_default: false,
            list_members: false,
            candidates: vec![(provider.id, "new-model".into())],
            rewrite: Default::default(),
        })
        .await
        .unwrap();
    release.notify_one();
    // The job notices the provider moved on and applies nothing.
    let job = wait_for_job(&client, &sync_url, &cookie, |job| job["phase"] == "done").await;
    assert_eq!(job["result"], Value::Null);
    assert_eq!(
        job["error"],
        "provider configuration changed during model discovery"
    );
    let stored_provider = store.provider(provider.id).await.unwrap();
    assert_eq!(stored_provider.models, ["new-model"]);
    assert_eq!(
        store.provider_endpoints(provider.id).await.unwrap()[0].endpoint,
        "http://127.0.0.1:9/v1"
    );
    assert_eq!(
        store
            .channel_price_rows()
            .await
            .unwrap()
            .into_iter()
            .find(|(id, model, ..)| *id == provider.id && model.as_str() == "new-model"),
        Some((provider.id, "new-model".to_string(), 1234, 5678, 0, 0))
    );
    assert_eq!(
        store
            .routes()
            .await
            .unwrap()
            .into_iter()
            .find(|stored| stored.id == route.id)
            .unwrap()
            .candidates,
        [(provider.id, "new-model".into())]
    );
}

/// Waits until the provider's model sync job satisfies `ready` and returns it.
async fn wait_for_job(
    client: &reqwest::Client,
    url: &str,
    cookie: &str,
    ready: impl Fn(&Value) -> bool,
) -> Value {
    for _ in 0..200 {
        let job: Value = client
            .get(url)
            .header("cookie", cookie)
            .send()
            .await
            .unwrap()
            .json()
            .await
            .unwrap();
        if ready(&job) {
            return job;
        }
        tokio::time::sleep(std::time::Duration::from_millis(50)).await;
    }
    panic!("the model sync job did not reach the expected state");
}

/// Starts a manual sync and follows the job until it ends.
async fn sync_and_wait(client: &reqwest::Client, url: &str, cookie: &str) -> Value {
    let response = client
        .post(url)
        .header("cookie", cookie)
        .send()
        .await
        .unwrap();
    let status = response.status();
    let body: Value = response.json().await.unwrap();
    assert_eq!(status, axum::http::StatusCode::ACCEPTED, "{body}");
    wait_for_job(client, url, cookie, |job| job["phase"] == "done").await
}

/// The manual sync is a job: the request answers at once, the per-key
/// progress is readable while a slow key is still waiting (the other keys
/// are probed at the same time), a second request attaches to the same job,
/// and cancelling ends it without touching the catalog.
#[tokio::test]
async fn manual_sync_runs_as_a_job_with_per_key_progress_and_can_be_cancelled() {
    use std::sync::Arc;
    use tokio::sync::Notify;
    let release = Arc::new(Notify::new());
    let upstream_release = release.clone();
    let upstream = serve(Router::new().route(
        "/v1/models",
        get(move |headers: HeaderMap| {
            let release = upstream_release.clone();
            async move {
                match headers.get("authorization").unwrap().to_str().unwrap() {
                    "Bearer slow-key" => {
                        release.notified().await;
                        Json(json!({"data":[{"id":"slow-model"}]})).into_response()
                    }
                    "Bearer bad-key" => (
                        axum::http::StatusCode::UNAUTHORIZED,
                        Json(json!({"error":"invalid api key"})),
                    )
                        .into_response(),
                    _ => Json(json!({"data":[{"id":"fast-model"}]})).into_response(),
                }
            }
        }),
    ))
    .await;
    let directory = tempfile::tempdir().unwrap();
    let store = Store::connect(&directory.path().join("model-sync-job.db"))
        .await
        .unwrap();
    let provider = store
        .create_provider(
            NewProvider {
                name: "job sync".into(),
                protocol: ProviderProtocol::OpenAI,
                endpoint: format!("http://{upstream}/v1"),
                models: vec!["old-model".into()],
                plugin_id: None,
                mode: "single".into(),
                rewrite: Default::default(),
            },
            "slow-key",
            &[],
            &KeyStore::testing(),
        )
        .await
        .unwrap();
    store
        .add_provider_key(provider.id, "fast-key", None, None, &KeyStore::testing())
        .await
        .unwrap();
    store
        .add_provider_key(provider.id, "bad-key", None, None, &KeyStore::testing())
        .await
        .unwrap();
    let address = serve(app(AppState::for_testing(store.clone()).await)).await;
    let client = reqwest::Client::new();
    let cookie = admin(&client, address).await;
    let url = format!(
        "http://{address}/api/v1/providers/{}/models/sync",
        provider.id
    );

    let version = store.config_version().await.unwrap();
    // Before this process synced the provider there is no job to report.
    let idle: Value = client
        .get(&url)
        .header("cookie", &cookie)
        .send()
        .await
        .unwrap()
        .json()
        .await
        .unwrap();
    assert_eq!(idle, Value::Null);

    let response = client
        .post(&url)
        .header("cookie", &cookie)
        .send()
        .await
        .unwrap();
    let status = response.status();
    let started: Value = response.json().await.unwrap();
    assert_eq!(status, axum::http::StatusCode::ACCEPTED, "{started}");
    assert_eq!(started["phase"], "running");
    assert_eq!(started["keys"].as_array().unwrap().len(), 3);
    assert_eq!(started["keys"][0]["key_index"], 1);
    assert_eq!(started["result"], Value::Null);

    // The fast and the revoked key are probed while the slow key still waits.
    let job = wait_for_job(&client, &url, &cookie, |job| {
        job["keys"][1]["state"] == "answered" && job["keys"][2]["state"] == "failed"
    })
    .await;
    assert_eq!(job["phase"], "running");
    assert_eq!(job["keys"][0]["state"], "running");
    assert_eq!(job["keys"][1]["models"], 1);
    assert_eq!(
        job["keys"][2]["error"],
        "provider returned HTTP 401 Unauthorized: invalid api key"
    );

    // A second request attaches to the running job instead of starting another.
    let again = client
        .post(&url)
        .header("cookie", &cookie)
        .send()
        .await
        .unwrap();
    assert_eq!(again.status(), axum::http::StatusCode::ACCEPTED);
    let again: Value = again.json().await.unwrap();
    assert_eq!(again["started_at"], started["started_at"]);

    // Neither starting a job nor joining it commits a catalog.
    assert_eq!(store.config_version().await.unwrap(), version);
    // Cancelling ends the job and leaves the catalog untouched.
    let cancelled = client
        .delete(&url)
        .header("cookie", &cookie)
        .send()
        .await
        .unwrap();
    assert_eq!(cancelled.status(), axum::http::StatusCode::ACCEPTED);
    let job = wait_for_job(&client, &url, &cookie, |job| job["phase"] == "cancelled").await;
    assert_eq!(job["phase"], "cancelled");
    assert_eq!(store.config_version().await.unwrap(), version);
    assert_eq!(job["keys"][0]["state"], "cancelled");
    assert_eq!(job["result"], Value::Null);
    assert_eq!(
        store.provider(provider.id).await.unwrap().models,
        ["old-model"]
    );
    assert_eq!(
        store
            .provider_model_sync_state(provider.id)
            .await
            .unwrap()
            .2,
        "model sync cancelled"
    );
    // Nothing is running any more: there is nothing left to cancel.
    let again = client
        .delete(&url)
        .header("cookie", &cookie)
        .send()
        .await
        .unwrap();
    assert_eq!(again.status(), axum::http::StatusCode::CONFLICT);
    release.notify_one();

    // Left to finish, the job applies the union of the keys that answered.
    let response = client
        .post(&url)
        .header("cookie", &cookie)
        .send()
        .await
        .unwrap();
    assert_eq!(response.status(), axum::http::StatusCode::ACCEPTED);
    let second: Value = response.json().await.unwrap();
    assert_ne!(second["started_at"], started["started_at"]);
    wait_for_job(&client, &url, &cookie, |job| {
        job["keys"][1]["state"] == "answered"
    })
    .await;
    release.notify_one();
    let job = wait_for_job(&client, &url, &cookie, |job| job["phase"] == "done").await;
    assert_eq!(job["error"], Value::Null);
    assert_eq!(job["keys"][0]["state"], "answered");
    assert_eq!(job["result"]["added_models"], 2);
    assert_eq!(job["result"]["removed_models"], 1);
    assert_eq!(job["result"]["keys_checked"], 3);
    assert_eq!(
        job["result"]["key_errors"],
        json!([{
            "key_index": 3,
            "message": "provider returned HTTP 401 Unauthorized: invalid api key"
        }])
    );
    assert_eq!(
        job["result"]["status"],
        json!({"kind":"partial","answered":2,"total":3,"failed":[3]})
    );
    let mut stored = store.provider(provider.id).await.unwrap().models;
    stored.sort();
    assert_eq!(stored, ["fast-model", "slow-model"]);
    assert_eq!(store.config_version().await.unwrap(), version + 1);
    // The finished job stays readable.
    let finished: Value = client
        .get(&url)
        .header("cookie", &cookie)
        .send()
        .await
        .unwrap()
        .json()
        .await
        .unwrap();
    assert_eq!(finished["phase"], "done");
}
#[tokio::test]
async fn concurrent_syncs_of_one_provider_probe_its_keys_once() {
    use std::sync::{
        Arc,
        atomic::{AtomicUsize, Ordering},
    };
    let probes = Arc::new(AtomicUsize::new(0));
    let upstream_probes = probes.clone();
    let upstream = serve(Router::new().route(
        "/v1/models",
        get(move || {
            let probes = upstream_probes.clone();
            async move {
                probes.fetch_add(1, Ordering::SeqCst);
                Json(json!({"data":[{"id":"synced-model"}]}))
            }
        }),
    ))
    .await;
    let directory = tempfile::tempdir().unwrap();
    let store = Store::connect(&directory.path().join("model-sync-concurrent-starts.db"))
        .await
        .unwrap();
    let provider = store
        .create_provider(
            NewProvider {
                name: "concurrent".into(),
                protocol: ProviderProtocol::OpenAI,
                endpoint: format!("http://{upstream}/v1"),
                models: vec!["synced-model".into()],
                plugin_id: None,
                mode: "single".into(),
                rewrite: Default::default(),
            },
            "concurrent-key",
            &[],
            &KeyStore::testing(),
        )
        .await
        .unwrap();
    let state = AppState::for_testing(store.clone()).await;
    // Started together, as the hourly sweep and a manual sync that both find
    // no running job: one of them probes, the other waits for that job.
    let (first, second) = tokio::join!(
        sepia_gateway::model_sync::sync_provider(&state, provider.id),
        sepia_gateway::model_sync::sync_provider(&state, provider.id),
    );
    first.unwrap();
    second.unwrap();
    assert_eq!(probes.load(Ordering::SeqCst), 1);
}
