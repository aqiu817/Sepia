use sepia_gateway::{
    Store, UpsertClientKey,
    server::{AppState, app},
};
use serde_json::{Value, json};
use std::net::SocketAddr;
use std::path::{Path, PathBuf};
use tokio::net::TcpListener;

/// An empty gateway with its HTTP interface up. The caller keeps the
/// directory: dropping it removes the database while the gateway runs.
async fn harness() -> (tempfile::TempDir, String, Store, PathBuf) {
    let directory = tempfile::tempdir().unwrap();
    let database = directory.path().join("key-login.db");
    let store = Store::connect(&database).await.unwrap();
    let state = AppState::for_testing(store.clone()).await;
    let listener = TcpListener::bind("127.0.0.1:0").await.unwrap();
    let address = listener.local_addr().unwrap();
    tokio::spawn(
        axum::serve(
            listener,
            app(state).into_make_service_with_connect_info::<SocketAddr>(),
        )
        .into_future(),
    );
    (directory, format!("http://{address}"), store, database)
}

/// A second connection to the gateway's database, to seed rows directly.
async fn seed(database: &Path) -> sqlx::SqlitePool {
    sqlx::sqlite::SqlitePoolOptions::new()
        .max_connections(1)
        .connect(&format!("sqlite://{}", database.display()))
        .await
        .unwrap()
}

fn key(name: &str, models: &[&str]) -> UpsertClientKey {
    UpsertClientKey {
        name: name.into(),
        models: models.iter().map(|model| (*model).to_string()).collect(),
        token_limit: 1_000_000,
        max_amount_micros: 2_000_000,
        rpm: 60,
        tpm: 10_000,
        expires_at: Some("2999-01-01T00:00:00+00:00".into()),
        secret: None,
    }
}

/// A sign-in whose client address the proxy forwards (`X-Forwarded-For`).
async fn sign_in_forwarded(base: &str, token: &str, client: &str) -> (reqwest::StatusCode, Value) {
    let response = reqwest::Client::new()
        .get(format!("{base}/api/v1/auth/key"))
        .header("authorization", format!("Bearer {token}"))
        .header("x-forwarded-for", client)
        .send()
        .await
        .unwrap();
    let status = response.status();
    (status, response.json().await.unwrap())
}

async fn sign_in(base: &str, token: &str) -> (reqwest::StatusCode, Value) {
    let response = reqwest::Client::new()
        .get(format!("{base}/api/v1/auth/key"))
        .header("authorization", format!("Bearer {token}"))
        .send()
        .await
        .unwrap();
    let status = response.status();
    (status, response.json().await.unwrap())
}

#[tokio::test]
async fn a_client_key_signs_in_without_a_console_session_and_sees_its_own_usage() {
    let (_directory, base, store, database) = harness().await;
    let pool = seed(&database).await;
    let mine = store
        .create_client_key_with_mcp(key("team key", &["route-a", "vendor/model-x"]), None, None)
        .await
        .unwrap();
    let other = store
        .create_client_key_with_mcp(key("other key", &["*"]), None, None)
        .await
        .unwrap();
    let now = chrono::Utc::now()
        .format("%Y-%m-%dT%H:%M:%S+00:00")
        .to_string();
    for (id, key_id, status, input, output, cost) in [
        ("k-1", mine.id, "success", 100, 40, 250),
        ("k-2", mine.id, "success", 200, 10, 125),
        ("k-3", mine.id, "failed", 50, 0, 0),
        ("k-4", mine.id, "cancelled", 7, 0, 0),
        ("k-5", other.id, "success", 999, 999, 999),
    ] {
        sqlx::query(
            "INSERT INTO requests (id, client_key_id, protocol, model, status, input_tokens, output_tokens, cost_micros, created_at) VALUES (?, ?, 'openai', 'route-a', ?, ?, ?, ?, ?)",
        )
        .bind(id)
        .bind(key_id)
        .bind(status)
        .bind(input)
        .bind(output)
        .bind(cost)
        .bind(&now)
        .execute(&pool)
        .await
        .unwrap();
    }
    let day = chrono::Utc::now().format("%Y%m%d").to_string();
    let minute = chrono::Utc::now().format("%Y%m%d%H%M").to_string();
    for (period, requests, tokens, amount) in [
        (minute.as_str(), 3, 400, 0),
        (day.as_str(), 5, 900, 250_000),
        ("20261201", 2, 100, 0),
    ] {
        sqlx::query(
            "INSERT INTO quota_usage (client_key_id, period, requests, tokens, amount_micros) VALUES (?, ?, ?, ?, ?)",
        )
        .bind(mine.id)
        .bind(period)
        .bind(requests)
        .bind(tokens)
        .bind(amount)
        .execute(&pool)
        .await
        .unwrap();
    }

    let (status, panel) = sign_in(&base, &mine.plaintext).await;
    assert_eq!(status, reqwest::StatusCode::OK, "{panel}");
    assert_eq!(
        panel,
        json!({
            "key": {
                "id": mine.id,
                "name": "team key",
                // The gateway stores the expiry in its own RFC 3339 shape.
                "expires_at": "2999-01-01T00:00:00.000Z",
                "models": ["route-a", "vendor/model-x"],
                "token_limit": 1_000_000,
                "max_amount_micros": 2_000_000,
                "rpm": 60,
                "tpm": 10_000,
            },
            // Cancelled requests are not part of a key's usage, like every
            // other key grouping.
            "usage": {
                "requests": 3,
                "successful": 2,
                "input_tokens": 350,
                "output_tokens": 50,
                "cost_micros": 375,
                "avg_first_byte_ms": null,
                "last_active": now,
                // 0: the gateway keeps its request history forever.
                "retention_days": 0,
            },
            "quota": {
                "token_limit_used": 1_400,
                "amount_used_today_micros": 250_000,
                "rpm_used": 3,
                "tpm_used": 400,
            },
        })
    );
    assert!(!panel.to_string().contains("other key"));
    assert!(!panel.to_string().contains(&mine.plaintext));

    // The other key answers with its own figures.
    let (status, panel) = sign_in(&base, &other.plaintext).await;
    assert_eq!(status, reqwest::StatusCode::OK, "{panel}");
    assert_eq!(panel["key"]["name"], "other key");
    assert_eq!(panel["key"]["models"], json!(["*"]));
    assert_eq!(panel["usage"]["requests"], 1);
    assert_eq!(panel["quota"]["token_limit_used"], 0);
}

#[tokio::test]
async fn unknown_disabled_and_expired_keys_are_rejected_alike_and_the_ip_whitelist_applies() {
    let (_directory, base, store, database) = harness().await;
    let pool = seed(&database).await;
    let disabled = store
        .create_client_key_with_mcp(key("disabled", &["m"]), None, None)
        .await
        .unwrap();
    // An expiry has to lie in the future when a key is created; it passes
    // afterwards, as for any key that outlives its expiry.
    let expired = store
        .create_client_key_with_mcp(key("expired", &["m"]), None, None)
        .await
        .unwrap();
    let whitelisted = store
        .create_client_key_with_mcp(key("whitelisted", &["m"]), None, None)
        .await
        .unwrap();
    sqlx::query("UPDATE client_keys SET enabled = 0 WHERE id = ?")
        .bind(disabled.id)
        .execute(&pool)
        .await
        .unwrap();
    sqlx::query("UPDATE client_keys SET expires_at = '2000-01-01T00:00:00+00:00' WHERE id = ?")
        .bind(expired.id)
        .execute(&pool)
        .await
        .unwrap();
    sqlx::query("INSERT INTO client_key_policies (client_key_id, ip_whitelist) VALUES (?, ?)")
        .bind(whitelisted.id)
        .bind(r#"["203.0.113.5"]"#)
        .execute(&pool)
        .await
        .unwrap();

    // An unknown, a disabled and an expired key are not told apart — nor is
    // the valid key used from an address outside its whitelist.
    for token in [
        "sk-unknown".to_string(),
        disabled.plaintext.clone(),
        expired.plaintext.clone(),
        whitelisted.plaintext,
    ] {
        let (status, body) = sign_in(&base, &token).await;
        assert_eq!(status, reqwest::StatusCode::UNAUTHORIZED, "{body}");
        assert_eq!(
            body,
            json!({"error":{"message":"invalid API key","code":"invalid_key"}})
        );
    }

    // A request without a key did not try to sign in.
    let response = reqwest::Client::new()
        .get(format!("{base}/api/v1/auth/key"))
        .send()
        .await
        .unwrap();
    assert_eq!(response.status(), reqwest::StatusCode::UNAUTHORIZED);
}

#[tokio::test]
async fn behind_a_trusted_proxy_the_whitelist_sees_the_forwarded_client_address() {
    let directory = tempfile::tempdir().unwrap();
    let database = directory.path().join("key-login-proxy.db");
    let store = Store::connect(&database).await.unwrap();
    let mut state = AppState::for_testing(store.clone()).await;
    state.trusted_proxy = true;
    let listener = TcpListener::bind("127.0.0.1:0").await.unwrap();
    let base = format!("http://{}", listener.local_addr().unwrap());
    tokio::spawn(
        axum::serve(
            listener,
            app(state).into_make_service_with_connect_info::<SocketAddr>(),
        )
        .into_future(),
    );
    let pool = seed(&database).await;
    let whitelisted = store
        .create_client_key_with_mcp(key("whitelisted", &["m"]), None, None)
        .await
        .unwrap();
    sqlx::query("INSERT INTO client_key_policies (client_key_id, ip_whitelist) VALUES (?, ?)")
        .bind(whitelisted.id)
        .bind(r#"["203.0.113.5"]"#)
        .execute(&pool)
        .await
        .unwrap();
    let sign_in_from =
        |client: &'static str| sign_in_forwarded(&base, &whitelisted.plaintext, client);
    // The proxy's own address is nowhere near the whitelist; the address it
    // forwards for is what the whitelist judges, as for an inference call.
    let (status, panel) = sign_in_from("203.0.113.5").await;
    assert_eq!(status, reqwest::StatusCode::OK, "{panel}");
    let (status, body) = sign_in_from("198.51.100.9").await;
    // Refused as an unknown key is: the answer does not say the key exists.
    assert_eq!(status, reqwest::StatusCode::UNAUTHORIZED, "{body}");
    assert_eq!(body["error"]["code"], "invalid_key");
}

#[tokio::test]
async fn the_panel_names_the_retention_window_its_figures_cover() {
    let (_directory, base, store, _database) = harness().await;
    store
        .set_setting("body_retention_days", &json!(30))
        .await
        .unwrap();
    let valid = store
        .create_client_key_with_mcp(key("valid", &["m"]), None, None)
        .await
        .unwrap();
    let (status, panel) = sign_in(&base, &valid.plaintext).await;
    assert_eq!(status, reqwest::StatusCode::OK, "{panel}");
    // The usage figures come from the retained request history.
    assert_eq!(panel["usage"]["retention_days"], 30);
}

#[tokio::test]
async fn failed_sign_ins_are_limited_per_address_and_a_success_does_not_clear_them() {
    let (_directory, base, store, _database) = harness().await;
    let valid = store
        .create_client_key_with_mcp(key("valid", &["m"]), None, None)
        .await
        .unwrap();
    // The limit is the administrator's setting; five when nothing is stored.
    for attempt in 1..=4 {
        let (status, _) = sign_in(&base, "sk-wrong").await;
        assert_eq!(
            status,
            reqwest::StatusCode::UNAUTHORIZED,
            "attempt {attempt}"
        );
    }
    // A valid key still signs in, and its success leaves the address's
    // failures where they are: one more wrong key reaches the limit.
    assert_eq!(
        sign_in(&base, &valid.plaintext).await.0,
        reqwest::StatusCode::OK
    );
    assert_eq!(
        sign_in(&base, "sk-wrong").await.0,
        reqwest::StatusCode::UNAUTHORIZED
    );
    // A blocked address is refused before its key is judged, even for a
    // valid key, and the refusal names its reason.
    let (status, body) = sign_in(&base, &valid.plaintext).await;
    assert_eq!(status, reqwest::StatusCode::TOO_MANY_REQUESTS, "{body}");
    assert_eq!(
        body,
        json!({"error":{"message":"too many key login attempts","code":"key_login_blocked"}})
    );
}

#[tokio::test]
async fn the_limit_is_the_administrator_s_setting_and_is_validated() {
    let (_directory, base, store, _database) = harness().await;
    let valid = store
        .create_client_key_with_mcp(key("valid", &["m"]), None, None)
        .await
        .unwrap();
    store
        .set_setting("key_login_max_failed", &json!(2))
        .await
        .unwrap();
    for _ in 0..2 {
        assert_eq!(
            sign_in(&base, "sk-wrong").await.0,
            reqwest::StatusCode::UNAUTHORIZED
        );
    }
    let (status, body) = sign_in(&base, &valid.plaintext).await;
    assert_eq!(status, reqwest::StatusCode::TOO_MANY_REQUESTS, "{body}");
    assert_eq!(body["error"]["code"], "key_login_blocked");

    // The limit is validated where every workspace setting is.
    for rejected in [json!(0), json!(101), json!("many")] {
        assert!(
            store
                .set_setting("key_login_max_failed", &rejected)
                .await
                .is_err()
        );
    }
    // A raised limit admits the address again without waiting for its
    // failures to age out.
    store
        .set_setting("key_login_max_failed", &json!(100))
        .await
        .unwrap();
    assert_eq!(
        sign_in(&base, &valid.plaintext).await.0,
        reqwest::StatusCode::OK
    );
}

#[tokio::test]
async fn the_key_panel_grants_no_console_access() {
    let (_directory, base, store, _database) = harness().await;
    let valid = store
        .create_client_key_with_mcp(key("valid", &["*"]), None, None)
        .await
        .unwrap();
    assert_eq!(
        sign_in(&base, &valid.plaintext).await.0,
        reqwest::StatusCode::OK
    );
    // The key is an inference credential: the management API still wants a
    // console session.
    for path in ["/api/v1/keys", "/api/v1/settings", "/api/v1/requests"] {
        let response = reqwest::Client::new()
            .get(format!("{base}{path}"))
            .header("authorization", format!("Bearer {}", valid.plaintext))
            .send()
            .await
            .unwrap();
        assert_eq!(
            response.status(),
            reqwest::StatusCode::UNAUTHORIZED,
            "{path}"
        );
    }
}

/// A read of one of the key panel's own endpoints, the key as the credential.
async fn read_key(base: &str, path: &str, token: &str) -> (reqwest::StatusCode, Value) {
    let response = reqwest::Client::new()
        .get(format!("{base}{path}"))
        .header("authorization", format!("Bearer {token}"))
        .send()
        .await
        .unwrap();
    let status = response.status();
    (status, response.json().await.unwrap())
}

#[tokio::test]
async fn recent_requests_show_only_the_key_s_own_rows_without_upstream_or_client_details() {
    let (_directory, base, store, database) = harness().await;
    let pool = seed(&database).await;
    let mine = store
        .create_client_key_with_mcp(key("team key", &["route-a"]), None, None)
        .await
        .unwrap();
    let other = store
        .create_client_key_with_mcp(key("other key", &["*"]), None, None)
        .await
        .unwrap();
    sqlx::query(
        "INSERT INTO providers (name, protocol, endpoint) VALUES ('secret-upstream', 'openai', 'http://127.0.0.1:9')",
    )
    .execute(&pool)
    .await
    .unwrap();
    let provider_id: i64 =
        sqlx::query_scalar("SELECT id FROM providers WHERE name = 'secret-upstream'")
            .fetch_one(&pool)
            .await
            .unwrap();
    let now = chrono::Utc::now();
    let at = |minutes: i64| {
        (now - chrono::Duration::minutes(minutes))
            .format("%Y-%m-%dT%H:%M:%S+00:00")
            .to_string()
    };
    for (id, key_id, status, model, minutes, input, output, cost, latency) in [
        ("r-new", mine.id, "success", "route-a", 0, 100, 40, 250, 120),
        ("r-failed", mine.id, "failed", "route-a", 1, 50, 0, 0, 30),
        ("r-pending", mine.id, "pending", "", 2, 0, 0, 0, 0),
        (
            "r-other", other.id, "success", "route-a", 0, 999, 999, 999, 999,
        ),
    ] {
        sqlx::query(
            "INSERT INTO requests (id, client_key_id, protocol, model, status, input_tokens, output_tokens, cost_micros, latency_ms, created_at, client_ip, user_agent) VALUES (?, ?, 'openai', ?, ?, ?, ?, ?, ?, ?, '198.51.100.7', 'secret-agent/1.0')",
        )
        .bind(id)
        .bind(key_id)
        .bind(model)
        .bind(status)
        .bind(input)
        .bind(output)
        .bind(cost)
        .bind(latency)
        .bind(at(minutes))
        .execute(&pool)
        .await
        .unwrap();
    }
    // The failed request's attempt carries the upstream error; the pending
    // request's streaming attempt carries the serving model.
    sqlx::query(
        "INSERT INTO attempts (request_id, provider_id, model, status, error, created_at) VALUES ('r-failed', ?, 'route-a', 'failed', 'upstream exploded', ?)",
    )
    .bind(provider_id)
    .bind(at(1))
    .execute(&pool)
    .await
    .unwrap();
    sqlx::query(
        "INSERT INTO attempts (request_id, provider_id, model, status, created_at) VALUES ('r-pending', ?, 'served-model', 'streaming', ?)",
    )
    .bind(provider_id)
    .bind(at(2))
    .execute(&pool)
    .await
    .unwrap();

    let (status, body) = read_key(&base, "/api/v1/auth/key/requests", &mine.plaintext).await;
    assert_eq!(status, reqwest::StatusCode::OK, "{body}");
    let rows = body["requests"].as_array().unwrap();
    let ids: Vec<&str> = rows.iter().map(|row| row["id"].as_str().unwrap()).collect();
    // Newest first, the key's own rows only — the other key's row is absent.
    assert_eq!(ids, ["r-new", "r-failed", "r-pending"]);
    for row in rows {
        let mut fields: Vec<&str> = row
            .as_object()
            .unwrap()
            .keys()
            .map(String::as_str)
            .collect();
        fields.sort_unstable();
        assert_eq!(
            fields,
            [
                "cost_micros",
                "created_at",
                "id",
                "input_tokens",
                "latency_ms",
                "model",
                "output_tokens",
                "status"
            ]
        );
    }
    assert_eq!(rows[0]["model"], "route-a");
    assert_eq!(rows[0]["status"], "success");
    assert_eq!(rows[0]["latency_ms"], 120);
    assert_eq!(rows[0]["input_tokens"], 100);
    assert_eq!(rows[0]["output_tokens"], 40);
    assert_eq!(rows[0]["cost_micros"], 250);
    assert_eq!(rows[0]["created_at"], at(0));
    // A request that never decoded a model shows the serving attempt's.
    assert_eq!(rows[2]["model"], "served-model");
    assert_eq!(rows[2]["status"], "pending");
    let text = body.to_string();
    for secret in [
        "secret-upstream",
        "198.51.100.7",
        "secret-agent",
        "upstream exploded",
        "team key",
        "other key",
        "r-other",
        &mine.plaintext,
    ] {
        assert!(!text.contains(secret), "{secret} leaked: {text}");
    }

    // The other key sees only its own row.
    let (status, body) = read_key(&base, "/api/v1/auth/key/requests", &other.plaintext).await;
    assert_eq!(status, reqwest::StatusCode::OK, "{body}");
    assert_eq!(body["requests"].as_array().unwrap().len(), 1);
    assert_eq!(body["requests"][0]["id"], "r-other");
}

#[tokio::test]
async fn the_requests_and_series_reads_pass_the_same_sign_in_gate() {
    let (_directory, base, store, database) = harness().await;
    let pool = seed(&database).await;
    let valid = store
        .create_client_key_with_mcp(key("valid", &["m"]), None, None)
        .await
        .unwrap();
    let disabled = store
        .create_client_key_with_mcp(key("disabled", &["m"]), None, None)
        .await
        .unwrap();
    let expired = store
        .create_client_key_with_mcp(key("expired", &["m"]), None, None)
        .await
        .unwrap();
    let whitelisted = store
        .create_client_key_with_mcp(key("whitelisted", &["m"]), None, None)
        .await
        .unwrap();
    sqlx::query("UPDATE client_keys SET enabled = 0 WHERE id = ?")
        .bind(disabled.id)
        .execute(&pool)
        .await
        .unwrap();
    sqlx::query("UPDATE client_keys SET expires_at = '2000-01-01T00:00:00+00:00' WHERE id = ?")
        .bind(expired.id)
        .execute(&pool)
        .await
        .unwrap();
    sqlx::query("INSERT INTO client_key_policies (client_key_id, ip_whitelist) VALUES (?, ?)")
        .bind(whitelisted.id)
        .bind(r#"["203.0.113.5"]"#)
        .execute(&pool)
        .await
        .unwrap();
    // Room for every rejection below before the address limit interferes.
    store
        .set_setting("key_login_max_failed", &json!(100))
        .await
        .unwrap();
    let paths = [
        "/api/v1/auth/key/requests",
        "/api/v1/auth/key/series?period=24%20hours",
    ];
    // A valid key reads both endpoints; a key without traffic answers empty.
    for path in paths {
        let (status, body) = read_key(&base, path, &valid.plaintext).await;
        assert_eq!(status, reqwest::StatusCode::OK, "{path} {body}");
    }
    // Unknown, disabled, expired and out-of-whitelist keys are not told
    // apart, exactly as at sign-in.
    for path in paths {
        for token in [
            "sk-unknown".to_string(),
            disabled.plaintext.clone(),
            expired.plaintext.clone(),
            whitelisted.plaintext.clone(),
        ] {
            let (status, body) = read_key(&base, path, &token).await;
            assert_eq!(status, reqwest::StatusCode::UNAUTHORIZED, "{path} {body}");
            assert_eq!(
                body,
                json!({"error":{"message":"invalid API key","code":"invalid_key"}})
            );
        }
        // A request without a key did not try to sign in.
        let response = reqwest::Client::new()
            .get(format!("{base}{path}"))
            .send()
            .await
            .unwrap();
        assert_eq!(response.status(), reqwest::StatusCode::UNAUTHORIZED);
    }
    // The rejections above count against the address on the SAME limiter as
    // sign-in: at the default limit of five the valid key is blocked on
    // every key-panel endpoint, the sign-in included.
    store
        .set_setting("key_login_max_failed", &json!(5))
        .await
        .unwrap();
    for path in [
        "/api/v1/auth/key",
        "/api/v1/auth/key/requests",
        "/api/v1/auth/key/series?period=24%20hours",
    ] {
        let (status, body) = read_key(&base, path, &valid.plaintext).await;
        assert_eq!(
            status,
            reqwest::StatusCode::TOO_MANY_REQUESTS,
            "{path} {body}"
        );
        assert_eq!(body["error"]["code"], "key_login_blocked");
    }
    // A raised limit admits the reads again, and a success leaves the
    // failures where they are: one more wrong key reaches the limit again.
    store
        .set_setting("key_login_max_failed", &json!(9))
        .await
        .unwrap();
    for path in paths {
        assert_eq!(
            read_key(&base, path, &valid.plaintext).await.0,
            reqwest::StatusCode::OK,
            "{path}"
        );
    }
    assert_eq!(
        read_key(&base, "/api/v1/auth/key/requests", "sk-wrong")
            .await
            .0,
        reqwest::StatusCode::UNAUTHORIZED
    );
    for path in paths {
        assert_eq!(
            read_key(&base, path, &valid.plaintext).await.0,
            reqwest::StatusCode::TOO_MANY_REQUESTS,
            "{path}"
        );
    }
}

#[tokio::test]
async fn the_series_covers_only_the_key_s_own_buckets_and_strips_its_identity() {
    let (_directory, base, store, database) = harness().await;
    let pool = seed(&database).await;
    let mine = store
        .create_client_key_with_mcp(key("team key", &["route-a"]), None, None)
        .await
        .unwrap();
    let other = store
        .create_client_key_with_mcp(key("other key", &["*"]), None, None)
        .await
        .unwrap();
    let now = chrono::Utc::now();
    let at = |hours: i64| {
        (now - chrono::Duration::hours(hours))
            .format("%Y-%m-%dT%H:%M:%S+00:00")
            .to_string()
    };
    for (id, key_id, status, hours, input, output, cost) in [
        ("s-1", mine.id, "success", 1, 100, 40, 250),
        ("s-2", mine.id, "success", 2, 50, 10, 100),
        // Cancelled traffic is not part of a key's usage, like every other
        // key grouping.
        ("s-3", mine.id, "cancelled", 1, 7, 0, 0),
        ("s-other", other.id, "success", 1, 999, 999, 999),
    ] {
        sqlx::query(
            "INSERT INTO requests (id, client_key_id, protocol, model, status, input_tokens, output_tokens, cost_micros, created_at) VALUES (?, ?, 'openai', 'route-a', ?, ?, ?, ?, ?)",
        )
        .bind(id)
        .bind(key_id)
        .bind(status)
        .bind(input)
        .bind(output)
        .bind(cost)
        .bind(at(hours))
        .execute(&pool)
        .await
        .unwrap();
    }
    for (period, bucket_seconds) in [("24 hours", 3600), ("7 days", 86400), ("30 days", 86400)] {
        let path = format!(
            "/api/v1/auth/key/series?period={}",
            period.replace(' ', "%20")
        );
        let (status, body) = read_key(&base, &path, &mine.plaintext).await;
        assert_eq!(status, reqwest::StatusCode::OK, "{body}");
        assert_eq!(body["period"], period);
        assert_eq!(body["window"]["bucket_seconds"], bucket_seconds);
        assert!(body["window"]["from"].is_string());
        assert!(body["window"]["to"].is_string());
        let rows = body["series"].as_array().unwrap();
        assert!(!rows.is_empty());
        let (mut requests, mut input, mut output, mut cost) = (0, 0, 0, 0);
        for row in rows {
            let mut fields: Vec<&str> = row
                .as_object()
                .unwrap()
                .keys()
                .map(String::as_str)
                .collect();
            fields.sort_unstable();
            assert_eq!(
                fields,
                [
                    "cost_micros",
                    "input_tokens",
                    "output_tokens",
                    "requests",
                    "time"
                ]
            );
            requests += row["requests"].as_i64().unwrap();
            input += row["input_tokens"].as_i64().unwrap();
            output += row["output_tokens"].as_i64().unwrap();
            cost += row["cost_micros"].as_i64().unwrap();
        }
        // Only the key's own two successful requests, never the other
        // key's traffic nor the cancelled row.
        assert_eq!((requests, input, output, cost), (2, 150, 50, 350));
        let text = body.to_string();
        assert!(!text.contains("team key"), "{text}");
        assert!(!text.contains("client_key_id"), "{text}");
        assert!(!text.contains("999"), "{text}");
    }
    // The other key's series covers only its own row.
    let (status, body) = read_key(
        &base,
        "/api/v1/auth/key/series?period=24%20hours",
        &other.plaintext,
    )
    .await;
    assert_eq!(status, reqwest::StatusCode::OK, "{body}");
    let rows = body["series"].as_array().unwrap();
    assert_eq!(rows.len(), 1);
    assert_eq!(rows[0]["requests"], 1);
    assert_eq!(rows[0]["input_tokens"], 999);
    // A key without traffic answers an empty series, not an error.
    let idle = store
        .create_client_key_with_mcp(key("idle", &["m"]), None, None)
        .await
        .unwrap();
    let (status, body) = read_key(
        &base,
        "/api/v1/auth/key/series?period=24%20hours",
        &idle.plaintext,
    )
    .await;
    assert_eq!(status, reqwest::StatusCode::OK, "{body}");
    assert_eq!(body["series"], json!([]));
}

#[tokio::test]
async fn an_invalid_period_or_limit_is_rejected_and_the_limit_is_clamped() {
    let (_directory, base, store, database) = harness().await;
    let pool = seed(&database).await;
    let valid = store
        .create_client_key_with_mcp(key("valid", &["m"]), None, None)
        .await
        .unwrap();
    // A bad period is judged before the key: even an unknown key gets 400,
    // and the attempt counts against no address.
    for bad in ["banana", "90 days", "custom", "today"] {
        let response = reqwest::Client::new()
            .get(format!(
                "{base}/api/v1/auth/key/series?period={}",
                bad.replace(' ', "%20")
            ))
            .header("authorization", "Bearer sk-unknown")
            .send()
            .await
            .unwrap();
        assert_eq!(response.status(), reqwest::StatusCode::BAD_REQUEST, "{bad}");
    }
    // A limit that is no integer is a bad request, likewise before the key.
    let response = reqwest::Client::new()
        .get(format!("{base}/api/v1/auth/key/requests?limit=many"))
        .header("authorization", "Bearer sk-unknown")
        .send()
        .await
        .unwrap();
    assert_eq!(response.status(), reqwest::StatusCode::BAD_REQUEST);
    // Without a period the series reads the last 24 hours.
    let (status, body) = read_key(&base, "/api/v1/auth/key/series", &valid.plaintext).await;
    assert_eq!(status, reqwest::StatusCode::OK, "{body}");
    assert_eq!(body["period"], "24 hours");

    let now = chrono::Utc::now();
    for i in 0..51 {
        let created = (now - chrono::Duration::minutes(i))
            .format("%Y-%m-%dT%H:%M:%S+00:00")
            .to_string();
        sqlx::query(
            "INSERT INTO requests (id, client_key_id, protocol, model, status, created_at) VALUES (?, ?, 'openai', 'm', 'success', ?)",
        )
        .bind(format!("req-{i:02}"))
        .bind(valid.id)
        .bind(&created)
        .execute(&pool)
        .await
        .unwrap();
    }
    // The default page is the newest 20; an out-of-range integer limit is
    // clamped to 1–50 instead of refused.
    for (query, expected, first) in [
        ("", 20usize, "req-00"),
        ("?limit=0", 1, "req-00"),
        ("?limit=-5", 1, "req-00"),
        ("?limit=1", 1, "req-00"),
        ("?limit=50", 50, "req-00"),
        ("?limit=500", 50, "req-00"),
    ] {
        let (status, body) = read_key(
            &base,
            &format!("/api/v1/auth/key/requests{query}"),
            &valid.plaintext,
        )
        .await;
        assert_eq!(status, reqwest::StatusCode::OK, "{query} {body}");
        let rows = body["requests"].as_array().unwrap();
        assert_eq!(rows.len(), expected, "{query}");
        assert_eq!(rows[0]["id"], first, "{query}");
    }
    let (status, body) = read_key(
        &base,
        "/api/v1/auth/key/requests?limit=50",
        &valid.plaintext,
    )
    .await;
    assert_eq!(status, reqwest::StatusCode::OK, "{body}");
    let rows = body["requests"].as_array().unwrap();
    assert_eq!(rows[49]["id"], "req-49");
}
