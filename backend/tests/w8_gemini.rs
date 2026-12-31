use axum::{
    Json, Router,
    body::Bytes,
    extract::State,
    http::{StatusCode, Uri},
    response::{IntoResponse, Response},
};
use sepia_gateway::{
    KeyStore, NewProvider, NewRoute, ProviderProtocol, Store, UpsertClientKey, probe,
    protocol::{
        ChatRequest, FinishReason, Protocol, SseDecoder, SseEncoder, StreamEvent, ToolChoice,
        decode_request, decode_response, decode_sse, encode_request, encode_response,
    },
    rewrite::{
        ParamDefaultRule, ParamReplaceRule, RewriteConfig, apply_params, effective_model_for,
    },
    server::{AppState, app},
    store::PluginRecord,
};
use serde_json::{Value, json};
use std::{
    collections::VecDeque,
    net::SocketAddr,
    sync::{Arc, Mutex},
    time::Duration,
};
use tokio::net::TcpListener;

fn replace(pattern: &str, replacement: &str) -> ParamReplaceRule {
    ParamReplaceRule {
        field: "model".into(),
        pattern: pattern.into(),
        replacement: replacement.into(),
    }
}

fn empty_rewrite() -> RewriteConfig {
    RewriteConfig {
        param_replace: vec![replace("^.+$", "")],
        ..Default::default()
    }
}

#[test]
fn effective_model_falls_back_only_after_chain() {
    let mut config = empty_rewrite();
    assert_eq!(effective_model_for("alias-x", &config), "alias-x");
    config.param_replace.push(replace("^$", "next"));
    assert_eq!(effective_model_for("alias-x", &config), "next");
    config.param_replace = vec![
        replace("^other-", "unused"),
        replace("[", "invalid"),
        ParamReplaceRule {
            field: "user".into(),
            ..replace(".+", "unrelated")
        },
        replace("^alias-", ""),
    ];
    assert_eq!(effective_model_for("alias-x", &config), "x");
    config.param_replace = vec![replace("^.+$", " ")];
    assert_eq!(effective_model_for("alias-x", &config), " ");
}

const CANDIDATE: &str = "alias-x";
const GENERATE: &str = "/v1beta/models/route:generateContent";
const STREAM: &str = "/v1beta/models/route:streamGenerateContent";

fn prompt() -> Value {
    json!({"contents":[{"role":"user","parts":[{"text":"hello"}]}]})
}

fn answer(text: &str) -> Value {
    json!({"candidates":[{"content":{"role":"model","parts":[{"text":text}]},"finishReason":"STOP"}]})
}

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

#[derive(Default)]
struct Upstream {
    hits: Vec<(String, Bytes)>,
    replies: VecDeque<Response>,
}

async fn capture(State(state): State<Arc<Mutex<Upstream>>>, uri: Uri, body: Bytes) -> Response {
    let mut upstream = state.lock().unwrap();
    upstream.hits.push((uri.path().into(), body));
    upstream
        .replies
        .pop_front()
        .unwrap_or_else(|| StatusCode::NOT_FOUND.into_response())
}

#[derive(Clone, Copy)]
enum Target {
    Gemini,
    Chat,
    Plugin,
}

struct Gateway {
    directory: tempfile::TempDir,
    state: AppState,
    address: SocketAddr,
    client: reqwest::Client,
    access: String,
    upstream: Arc<Mutex<Upstream>>,
}

impl Gateway {
    async fn new(targets: &[Target], budget: i64, rewrite: RewriteConfig) -> Self {
        let upstream = Arc::new(Mutex::new(Upstream::default()));
        let address = serve(Router::new().fallback(capture).with_state(upstream.clone())).await;
        let directory = tempfile::tempdir().unwrap();
        let store = Store::connect(&directory.path().join("gateway.db"))
            .await
            .unwrap();
        let mut candidates = Vec::new();
        for (index, target) in targets.iter().enumerate() {
            let (protocol, endpoint, plugin_id) = match target {
                Target::Gemini => (
                    ProviderProtocol::Gemini,
                    format!("http://{address}/v1beta"),
                    None,
                ),
                Target::Chat => (
                    ProviderProtocol::OpenAIChatOnly,
                    format!("http://{address}/v1"),
                    None,
                ),
                Target::Plugin => {
                    install_plugin(&store).await;
                    (
                        ProviderProtocol::Gemini,
                        "plugin://native".into(),
                        Some("native".into()),
                    )
                }
            };
            let provider = store
                .create_provider(
                    NewProvider {
                        name: format!("candidate-{index}"),
                        protocol,
                        endpoint,
                        models: vec![CANDIDATE.into()],
                        plugin_id,
                        mode: "single".into(),
                        rewrite: rewrite.clone(),
                    },
                    &uuid::Uuid::new_v4().to_string(),
                    &[],
                    &KeyStore::testing(),
                )
                .await
                .unwrap();
            candidates.push((provider.id, CANDIDATE.into()));
        }
        let route = store
            .create_route(NewRoute {
                slug: "route".into(),
                name: "route".into(),
                description: String::new(),
                patterns: vec!["route".into()],
                provider_id: candidates[0].0,
                model: CANDIDATE.into(),
                is_default: true,
                list_members: false,
                candidates,
                rewrite: Default::default(),
            })
            .await
            .unwrap();
        store
            .set_route_strategy(route.id, "priority", &[])
            .await
            .unwrap();
        store
            .set_route_max_attempts(route.id, Some(budget))
            .await
            .unwrap();
        let access = store
            .create_client_key(UpsertClientKey {
                name: "gemini".into(),
                models: vec!["*".into()],
                token_limit: 100_000,
                max_amount_micros: 0,
                rpm: 0,
                tpm: 0,
                expires_at: None,
                secret: None,
            })
            .await
            .unwrap()
            .plaintext;
        let state = AppState::for_testing(store.clone()).await;
        state.plugins.reload_from_store(&store).await.unwrap();
        let address = serve(app(state.clone())).await;
        Self {
            directory,
            state,
            address,
            client: reqwest::Client::builder()
                .timeout(Duration::from_secs(15))
                .build()
                .unwrap(),
            access,
            upstream,
        }
    }

    fn post(&self, path: &str) -> reqwest::RequestBuilder {
        let request = self.client.post(format!("http://{}{path}", self.address));
        if path.starts_with("/v1beta/") {
            request.header("x-goog-api-key", &self.access)
        } else {
            request.bearer_auth(&self.access)
        }
    }

    fn reply(&self, response: impl IntoResponse) {
        self.upstream
            .lock()
            .unwrap()
            .replies
            .push_back(response.into_response());
    }

    fn hits(&self) -> Vec<(String, Bytes)> {
        self.upstream.lock().unwrap().hits.clone()
    }
}

// A provider.fetch guest with a fixed native response. Offset zero is reserved
// for the result; the host writes its input at offset 1024.
async fn install_plugin(store: &Store) {
    let payload = json!({"body":answer("plugin")}).to_string();
    let marker =
        json!({"capability":"kv.set","payload":{"key":"fetch","value":"called"}}).to_string();
    let wasm = wat::parse_str(format!(
        r#"(module
            (import "env" "host_call" (func $host (param i32 i32) (result i64)))
            (memory (export "memory") 1)
            (data (i32.const 0) {payload:?})
            (data (i32.const 512) {marker:?})
            (func (export "handle") (param i32 i32) (result i64)
                (drop (call $host (i32.const 512) (i32.const {})))
                i64.const {}))"#,
        marker.len(),
        payload.len()
    ))
    .unwrap();
    let now = chrono::Utc::now().to_rfc3339();
    store
        .insert_plugin(
            &PluginRecord {
                id: "native".into(),
                name: "Native".into(),
                version: "1.0.0".into(),
                enabled: true,
                status: "enabled".into(),
                manifest: serde_json::from_value(json!({
                    "id":"native","name":"Native","version":"1.0.0",
                    "events":["provider.fetch"],"permissions":["provider","kv"]
                }))
                .unwrap(),
                config: json!({}),
                wasm,
                ui_bundle: json!({}),
                sha256: String::new(),
                installed_at: now.clone(),
                updated_at: now,
            },
            false,
        )
        .await
        .unwrap();
}

#[tokio::test]
async fn gemini_empty_rewrite_preserves_candidate_path() {
    let gateway = Gateway::new(&[Target::Gemini], 1, empty_rewrite()).await;
    for (index, path) in [GENERATE, STREAM].into_iter().enumerate() {
        let reply = answer("ok");
        if path == STREAM {
            gateway.reply((
                [("content-type", "text/event-stream")],
                format!("data: {reply}\n\n"),
            ));
        } else {
            gateway.reply(Json(reply));
        }
        let response = gateway.post(path).json(&prompt()).send().await.unwrap();
        assert_eq!(response.status(), 200);
        assert!(response.text().await.unwrap().contains("ok"));
        let hits = gateway.hits();
        assert_eq!(hits.len(), index + 1);
        assert_eq!(hits[index].0, path.replace("route", CANDIDATE));
        let body: Value = serde_json::from_slice(&hits[index].1).unwrap();
        assert!(body.get("model").is_none());
    }
    let records = gateway.state.store.requests().await.unwrap();
    assert_eq!(records.len(), 2);
    assert!(
        records
            .iter()
            .all(|row| row.model == CANDIDATE && row.requested_model == "route")
    );
}

#[tokio::test]
async fn probe_and_multipart_keep_original_model() {
    let gateway = Gateway::new(&[Target::Gemini, Target::Plugin], 1, empty_rewrite()).await;
    gateway.reply(Json(answer("http")));
    let providers = gateway.state.store.providers().await.unwrap();
    assert_eq!(providers.len(), 2);
    for provider in providers {
        let result = probe::probe_route_candidate(
            &gateway.state,
            &provider,
            CANDIDATE,
            &RewriteConfig::default(),
        )
        .await
        .unwrap();
        assert!(result.ok, "{:?}", result.error);
        assert_eq!(result.effective_model, CANDIDATE);
        assert_eq!(
            result.reply.unwrap(),
            if provider.plugin_id.is_some() {
                "plugin"
            } else {
                "http"
            }
        );
    }
    let hits = gateway.hits();
    assert_eq!(hits.len(), 1);
    assert_eq!(hits[0].0, GENERATE.replace("route", CANDIDATE));

    let gateway = Gateway::new(&[Target::Chat], 1, empty_rewrite()).await;
    gateway.reply(Json(json!({"text":"ok"})));
    let response = gateway
        .post("/v1/audio/transcriptions")
        .multipart(
            reqwest::multipart::Form::new()
                .text("model", "route")
                .text("language", "en"),
        )
        .send()
        .await
        .unwrap();
    assert_eq!(response.status(), 200);
    let hits = gateway.hits();
    assert_eq!(hits.len(), 1);
    let body = std::str::from_utf8(&hits[0].1).unwrap();
    assert!(body.contains(&format!("name=\"model\"\r\n\r\n{CANDIDATE}\r\n")));
}

const OTHER_PROTOCOLS: [Protocol; 3] = [
    Protocol::OpenAI,
    Protocol::OpenAIResponses,
    Protocol::Anthropic,
];

fn native(body: Value) -> Result<ChatRequest, String> {
    decode_request(Protocol::Gemini, body, Some("route"))
}

fn gemini(request: &ChatRequest) -> Value {
    encode_request(Protocol::Gemini, request, CANDIDATE).unwrap()
}

fn configured(config: Value) -> Value {
    let mut body = prompt();
    body["generationConfig"] = config;
    body
}

fn generation() -> Value {
    json!({
        "maxOutputTokens":64,"temperature":0.5,"topP":0.75,"stopSequences":["end"],
        "topK":7,"seed":0,"presencePenalty":0.25,"candidateCount":1,
        "responseMimeType":"application/json",
        "responseSchema":{"type":"OBJECT","properties":{"x":{"type":"STRING"}},"required":["x"]},
        "thinkingConfig":{"thinkingBudget":128,"includeThoughts":false}
    })
}

#[test]
fn generation_extra_survives_native_roundtrip() {
    for config in [
        generation(),
        json!({
            "responseJsonSchema":{"const":{"thinkingConfig":null,"thinking_config":null}},
            "future":null
        }),
        json!({
            "responseJsonSchema":{"type":"array","items":{"anyOf":[{"type":"number"},{"type":"null"}]}},
            "future":{"enabled":false,"values":[0,null,{"nested":true}]}
        }),
    ] {
        let request = native(configured(config.clone())).unwrap();
        assert!(request.passthrough.is_empty());
        let wire = gemini(&request);
        assert_eq!(wire["generationConfig"], config);
        assert_eq!(gemini(&native(wire.clone()).unwrap()), wire);
    }
}

#[test]
fn generation_override_clear_then_defaults() {
    let mut request = native(configured(generation())).unwrap();
    request.temperature = Some(0.125);
    request.max_tokens = None;
    request.stop.clear();
    request
        .passthrough
        .insert("generationConfig".into(), json!({"seed":42}));
    for key in ["maxOutputTokens", "temperature", "topP", "stopSequences"] {
        assert!(!request.gemini_generation_extra.contains_key(key));
        request
            .gemini_generation_extra
            .insert(key.into(), json!("stale"));
    }
    let mut first = gemini(&request);
    let defaults = RewriteConfig {
        param_defaults: vec![
            ParamDefaultRule {
                field: "max_tokens".into(),
                value: json!(128),
            },
            ParamDefaultRule {
                field: "temperature".into(),
                value: json!(0.9),
            },
        ],
        ..Default::default()
    };
    apply_params(&mut first, &defaults, Protocol::Gemini);
    let mut expected = generation();
    expected["temperature"] = json!(0.125);
    expected["maxOutputTokens"] = json!(128);
    expected.as_object_mut().unwrap().remove("stopSequences");
    assert_eq!(first["generationConfig"], expected);
    expected.as_object_mut().unwrap().remove("maxOutputTokens");
    let second = encode_request(Protocol::Gemini, &request, "other").unwrap();
    assert_eq!(second["generationConfig"], expected);
}

#[test]
fn generation_scope_and_validation() {
    for body in [
        prompt(),
        configured(Value::Null),
        configured(json!({"candidateCount":null})),
    ] {
        assert_eq!(
            gemini(&native(body).unwrap())["generationConfig"],
            json!({})
        );
    }
    for count in [json!(0), json!(2), json!(-1), json!("1"), json!(1.5)] {
        assert!(native(configured(json!({"candidateCount":count}))).is_err());
    }
    for invalid in [
        json!([]),
        json!({"maxOutputTokens":0}),
        json!({"maxOutputTokens":"1"}),
        json!({"temperature":false}),
        json!({"topP":[]}),
        json!({"stopSequences":[3]}),
    ] {
        assert!(native(configured(invalid)).is_err());
    }
    let mut request = native(configured(generation())).unwrap();
    // Responses rejects stop sequences independently of native extensions.
    request.stop.clear();
    for protocol in OTHER_PROTOCOLS {
        let wire = encode_request(protocol, &request, CANDIDATE).unwrap();
        for key in [
            "generationConfig",
            "thinkingConfig",
            "responseSchema",
            "topK",
            "seed",
            "responseMimeType",
            "candidateCount",
            "presencePenalty",
        ] {
            assert!(wire.get(key).is_none(), "{protocol:?}: {key}");
        }
        assert_eq!(wire["temperature"], 0.5);
        assert_eq!(wire["top_p"], 0.75);
    }
    request.source_protocol = Protocol::OpenAI;
    let wire = gemini(&request);
    assert!(wire["generationConfig"].get("seed").is_none());
    assert_eq!(wire["generationConfig"]["maxOutputTokens"], 64);
}

#[test]
fn generation_aliases_share_validation_and_defaults() {
    let schema =
        json!({"properties":{"candidate_count":{"const":2},"thinkingConfig":{"default":null}}});
    let mut body = prompt();
    body["generation_config"] = json!({
        "candidate_count":1,"max_output_tokens":64,"top_p":0.5,"stop_sequences":["end"],
        "responseJsonSchema":schema
    });
    let mut request = native(body.clone()).unwrap();
    assert!(request.passthrough.is_empty());
    assert_eq!(request.max_tokens, Some(64));
    assert_eq!(request.top_p, Some(0.5));
    assert_eq!(request.stop, ["end"]);
    assert_eq!(
        json!(request.gemini_generation_extra),
        json!({"candidateCount":1,"responseJsonSchema":schema})
    );
    let wire = gemini(&request);
    assert!(wire.get("generation_config").is_none());
    assert_eq!(
        wire["generationConfig"],
        json!({
            "candidateCount":1,"maxOutputTokens":64,"topP":0.5,"stopSequences":["end"],
            "responseJsonSchema":schema
        })
    );
    request.stop.clear();
    for protocol in OTHER_PROTOCOLS {
        let wire = encode_request(protocol, &request, CANDIDATE).unwrap();
        assert!(wire.get("generationConfig").is_none());
        assert!(wire.get("generation_config").is_none());
        assert!(wire.get("responseJsonSchema").is_none());
    }

    body["generationConfig"] = json!({"candidateCount":1,"temperature":0.25});
    body["generation_config"]["max_output_tokens"] = Value::Null;
    let mut wire = gemini(&native(body.clone()).unwrap());
    let defaults = RewriteConfig {
        param_defaults: vec![ParamDefaultRule {
            field: "max_tokens".into(),
            value: json!(128),
        }],
        ..Default::default()
    };
    apply_params(&mut wire, &defaults, Protocol::Gemini);
    assert!(wire.get("generation_config").is_none());
    assert_eq!(
        wire["generationConfig"],
        json!({
            "candidateCount":1,"temperature":0.25,"maxOutputTokens":128,"topP":0.5,
            "stopSequences":["end"],"responseJsonSchema":schema
        })
    );
    body["generationConfig"]["topP"] = json!(0.25);
    assert!(native(body).is_err());
}

#[tokio::test]
async fn generation_aliases_reject_invalid_controls_before_routing() {
    for field in ["generationConfig", "generation_config"] {
        for (config, reason) in [
            (
                json!({"candidate_count":2}),
                "unsupported_feature: multiple candidates",
            ),
            (
                json!({"max_output_tokens":0}),
                "max_tokens must be a positive integer",
            ),
        ] {
            let mut body = prompt();
            body[field] = config;
            assert_inbound_error(body, reason).await;
        }
    }
    for config in [
        json!({"top_p":[]}),
        json!({"stop_sequences":[3]}),
        json!({"candidateCount":1,"candidate_count":2}),
        json!({"maxOutputTokens":32,"max_output_tokens":64}),
        json!({"topP":0.5,"top_p":0.25}),
        json!({"stopSequences":["a"],"stop_sequences":["b"]}),
    ] {
        assert!(native(configured(config)).is_err());
    }
}

const PROJECTION_ERROR: &str = "unsupported plugin request projection";

async fn plugin_fallback(path: &str, body: Value) -> Value {
    let gateway = Gateway::new(&[Target::Plugin, Target::Gemini], 1, Default::default()).await;
    gateway.reply(Json(answer("http")));
    let response = gateway.post(path).json(&body).send().await.unwrap();
    assert_eq!(response.status(), 200);
    assert!(response.text().await.unwrap().contains("http"));
    let store = &gateway.state.store;
    assert_eq!(store.plugin_kv_get("native", "fetch").await.unwrap(), None);
    let records = store.requests().await.unwrap();
    let attempts = store.attempts(&records[0].id).await.unwrap();
    assert_eq!(attempts.len(), 2);
    assert!(
        attempts[0]
            .error
            .as_deref()
            .unwrap()
            .ends_with(PROJECTION_ERROR)
    );
    assert_eq!(attempts[1].status, "success");
    let hits = gateway.hits();
    assert_eq!(hits.len(), 1);
    serde_json::from_slice(&hits[0].1).unwrap()
}

#[tokio::test]
async fn generation_projection_skips_only_incompatible_plugins() {
    let wire = plugin_fallback(GENERATE, configured(generation())).await;
    assert_eq!(wire["generationConfig"], generation());

    let gateway = Gateway::new(&[Target::Plugin], 1, Default::default()).await;
    let response = gateway
        .post(GENERATE)
        .json(&configured(generation()))
        .send()
        .await
        .unwrap();
    assert_eq!(response.status(), 503);
    let store = &gateway.state.store;
    assert_eq!(store.plugin_kv_get("native", "fetch").await.unwrap(), None);
    let response = gateway.post(GENERATE).json(&prompt()).send().await.unwrap();
    assert_eq!(response.status(), 200);
    assert_eq!(
        response.json::<Value>().await.unwrap()["candidates"][0]["content"]["parts"][0]["text"],
        "plugin"
    );
    assert_eq!(
        store
            .plugin_kv_get("native", "fetch")
            .await
            .unwrap()
            .as_deref(),
        Some("called")
    );
}

#[tokio::test]
async fn null_thinking_config_allows_ordinary_plugin_calls() {
    for outer in ["generationConfig", "generation_config"] {
        for config in [
            json!({}),
            json!({"thinkingConfig":null}),
            json!({"thinking_config":null}),
        ] {
            let mut body = prompt();
            body[outer] = config;
            let request = native(body.clone()).unwrap();
            assert!(request.gemini_generation_extra.is_empty(), "{body}");
            assert_eq!(gemini(&request)["generationConfig"], json!({}));
            let gateway = Gateway::new(&[Target::Plugin], 1, Default::default()).await;
            let response = gateway.post(GENERATE).json(&body).send().await.unwrap();
            assert_eq!(response.status(), 200, "{body}");
            assert_eq!(
                gateway
                    .state
                    .store
                    .plugin_kv_get("native", "fetch")
                    .await
                    .unwrap()
                    .as_deref(),
                Some("called")
            );
        }
    }
    let config = json!({"thinkingConfig":null,"thinking_config":null,"candidateCount":1});
    let wire = plugin_fallback(GENERATE, configured(config)).await;
    assert_eq!(wire["generationConfig"], json!({"candidateCount":1}));
}

#[tokio::test]
async fn non_null_thinking_config_requires_native_projection() {
    for outer in ["generationConfig", "generation_config"] {
        for inner in ["thinkingConfig", "thinking_config"] {
            for value in [json!({}), json!({"thinkingBudget":128})] {
                let mut body = prompt();
                body[outer] = json!({(inner):value});
                let wire = plugin_fallback(GENERATE, body.clone()).await;
                assert_eq!(wire["generationConfig"], body[outer], "{body}");
            }
        }
    }
}

const CHAT: &str = "/v1/chat/completions";
const UNRESOLVED: &str = "unsupported_feature: unresolved Gemini functionResponse.name";

fn chat_history() -> Value {
    json!({"model":"route","messages":[
        {"role":"assistant","content":null,"tool_calls":[
            {"type":"function","id":"a","function":{"name":"weather","arguments":"{\"city\":\"NY\"}"}},
            {"type":"function","id":"b","function":{"name":"time","arguments":"{}"}}
        ]},
        {"role":"tool","tool_call_id":"b","content":"noon"},
        {"role":"tool","tool_call_id":"a","content":"sunny"}
    ]})
}

fn orphan() -> Value {
    json!({"model":"route","messages":[{"role":"tool","tool_call_id":"missing","content":"sunny"}]})
}

fn two_chat_turns() -> Value {
    json!({"model":"route","messages":[
        {"role":"assistant","content":null,"tool_calls":[
            {"type":"function","id":"a","function":{"name":"weather","arguments":"{}"}}
        ]},
        {"role":"tool","tool_call_id":"a","content":"sunny"},
        {"role":"assistant","content":null,"tool_calls":[
            {"type":"function","id":"b","function":{"name":"time","arguments":"{}"}}
        ]},
        {"role":"tool","tool_call_id":"b","content":"noon"}
    ]})
}

fn results(wire: &Value) -> Vec<Value> {
    wire["contents"]
        .as_array()
        .unwrap()
        .iter()
        .flat_map(|message| message["parts"].as_array().unwrap())
        .filter_map(|part| part.get("functionResponse").cloned())
        .collect()
}

#[test]
fn function_response_names_by_id() {
    let anthropic = json!({"model":"route","max_tokens":128,"messages":[
        {"role":"assistant","content":[
            {"type":"tool_use","id":"a","name":"weather","input":{"city":"NY"}},
            {"type":"tool_use","id":"b","name":"time","input":{}}
        ]},
        {"role":"user","content":[
            {"type":"tool_result","tool_use_id":"b","content":"noon"},
            {"type":"text","text":"between"},
            {"type":"tool_result","tool_use_id":"a","content":"sunny"}
        ]}
    ]});
    let responses = json!({"model":"route","input":[
        {"type":"function_call","call_id":"a","name":"weather","arguments":"{\"city\":\"NY\"}"},
        {"type":"reasoning","summary":[]},
        {"type":"function_call","call_id":"b","name":"time","arguments":"{}"},
        {"type":"function_call_output","call_id":"b","output":"noon"},
        {"type":"function_call_output","call_id":"a","output":"sunny"}
    ]});
    for mut request in [
        decode_request(Protocol::OpenAI, chat_history(), None).unwrap(),
        decode_request(Protocol::Anthropic, anthropic, None).unwrap(),
        sepia_gateway::responses::decode_request(responses).unwrap(),
    ] {
        request.passthrough.insert("contents".into(), json!([]));
        let wire = gemini(&request);
        assert_eq!(wire["contents"][0]["role"], "model");
        assert_eq!(
            wire["contents"][0]["parts"][0]["functionCall"]["args"]["city"],
            "NY"
        );
        assert_eq!(
            results(&wire),
            vec![
                json!({"id":"b","name":"time","response":{"result":"noon"}}),
                json!({"id":"a","name":"weather","response":{"result":"sunny"}})
            ]
        );
        if request.source_protocol == Protocol::Anthropic {
            assert_eq!(wire["contents"][1]["parts"][1]["text"], "between");
        }
        if request.source_protocol == Protocol::OpenAIResponses {
            assert_eq!(wire["contents"].as_array().unwrap().len(), 4);
        }
    }
    let mut same = chat_history();
    same["messages"][0]["tool_calls"][1]["function"]["name"] = json!("weather");
    let request = decode_request(Protocol::OpenAI, same, None).unwrap();
    let output = results(&gemini(&request));
    assert_eq!(output.len(), 2);
    assert!(output.iter().all(|result| result["name"] == "weather"));
}

#[test]
fn function_response_name_rejection_is_target_local() {
    let call = |id: &str, name: &str| json!({"role":"model","parts":[{"functionCall":{"id":id,"name":name}}]});
    let result = |id: &str, name: Value| {
        json!({"role":"user","parts":[
            {"functionResponse":{"id":id,"name":name,"response":{"result":{"temp":15}}}}
        ]})
    };
    let valid = call("a", "weather");
    let unnamed = result("a", Value::Null);
    let named = result("a", json!("weather"));
    for contents in [
        json!([unnamed]),
        json!([unnamed, valid]),
        json!([valid, valid, unnamed]),
        json!([valid, call("a", "time"), valid, named]),
        json!([call("a", " "), named]),
        json!([call("a", ""), unnamed]),
        json!([call(" ", "weather"), result(" ", Value::Null)]),
        json!([call(" a", "weather"), unnamed]),
        json!([valid, result("a", json!("time"))]),
        json!([result("a", json!(" "))]),
        json!([{"role":"user","parts":valid["parts"]},unnamed]),
    ] {
        let request = native(json!({"contents":contents})).unwrap();
        assert_eq!(
            encode_request(Protocol::Gemini, &request, CANDIDATE).unwrap_err(),
            UNRESOLVED
        );
        assert_eq!(
            encode_request(Protocol::Gemini, &request, "").unwrap_err(),
            "upstream model is required"
        );
    }
    for contents in [
        json!([valid, named]),
        json!([named]),
        json!([valid, result("a", json!(" "))]),
        json!([valid, unnamed, valid]),
    ] {
        let request = native(json!({"contents":contents})).unwrap();
        assert_eq!(
            results(&gemini(&request)),
            vec![json!({"name":"weather","id":"a","response":{"result":{"temp":15}}})]
        );
    }
    let request = native(json!({"contents":[{"parts":[
        {"functionResponse":{"name":"weather","response":{"result":true}}}
    ]}]}))
    .unwrap();
    assert_eq!(
        results(&gemini(&request)),
        vec![json!({"name":"weather","id":"","response":{"result":true}})]
    );
    let request = decode_request(Protocol::OpenAI, orphan(), None).unwrap();
    for protocol in OTHER_PROTOCOLS {
        encode_request(protocol, &request, CANDIDATE).unwrap();
    }
}

impl Gateway {
    async fn database(&self) -> sqlx::SqlitePool {
        let options = sqlx::sqlite::SqliteConnectOptions::new()
            .filename(self.directory.path().join("gateway.db"));
        sqlx::SqlitePool::connect_with(options).await.unwrap()
    }

    async fn assert_settled(&self, status: &str, input: i64, output: i64) {
        let records = self.state.store.requests().await.unwrap();
        assert_eq!(records.len(), 1);
        assert_eq!(records[0].status, status);
        assert_eq!(
            (records[0].input_tokens, records[0].output_tokens),
            (input, output)
        );
        let reservations: i64 = sqlx::query_scalar("SELECT COUNT(*) FROM quota_reservations")
            .fetch_one(&self.database().await)
            .await
            .unwrap();
        assert_eq!(reservations, 0);
    }
}

async fn assert_gemini_name_error(body: &Value) {
    for budget in [1, 0] {
        let gateway = Gateway::new(&[Target::Gemini], budget, Default::default()).await;
        let mut events = gateway.state.events.subscribe();
        let response = gateway.post(CHAT).json(body).send().await.unwrap();
        assert_eq!(response.status(), 400);
        assert_eq!(
            response.json::<Value>().await.unwrap()["error"]["message"],
            UNRESOLVED
        );
        assert!(gateway.hits().is_empty());
        gateway.assert_settled("invalid", 0, 0).await;
        let store = &gateway.state.store;
        let records = store.requests().await.unwrap();
        let attempts = store.attempts(&records[0].id).await.unwrap();
        assert_eq!(attempts.len(), 1);
        assert_eq!(attempts[0].status, "failed");
        assert!(attempts[0].error.as_deref().unwrap().ends_with(UNRESOLVED));
        let finished = std::iter::from_fn(|| events.try_recv().ok())
            .filter(|domains| domains.as_slice() == sepia_gateway::events::REQUESTS_CHANGED)
            .count();
        assert_eq!(finished, 1);
    }

    let gateway = Gateway::new(&[Target::Gemini, Target::Chat], 1, Default::default()).await;
    gateway.reply(Json(json!({
        "id":"reply","model":CANDIDATE,
        "choices":[{"message":{"role":"assistant","content":"recovered"},"finish_reason":"stop"}],
        "usage":{"prompt_tokens":3,"completion_tokens":2}
    })));
    let response = gateway.post(CHAT).json(body).send().await.unwrap();
    assert_eq!(response.status(), 200);
    assert_eq!(
        response.json::<Value>().await.unwrap()["choices"][0]["message"]["content"],
        "recovered"
    );
    let hits = gateway.hits();
    assert_eq!(hits.len(), 1);
    assert_eq!(hits[0].0, CHAT);
    gateway.assert_settled("success", 3, 2).await;
    let store = &gateway.state.store;
    let records = store.requests().await.unwrap();
    let attempts = store.attempts(&records[0].id).await.unwrap();
    assert_eq!(attempts.len(), 2);
    assert_eq!(attempts[0].status, "failed");
    assert_eq!(attempts[1].status, "success");
}

#[tokio::test]
async fn gemini_name_error_fallback_and_reservation() {
    assert_gemini_name_error(&orphan()).await;
}

#[tokio::test]
async fn completed_chat_calls_cannot_name_another_result() {
    let mut body = two_chat_turns();
    let request = decode_request(Protocol::OpenAI, body.clone(), None).unwrap();
    let output = results(&gemini(&request));
    assert_eq!(output[0]["name"], "weather");
    assert_eq!(output[1]["name"], "time");

    body["messages"][3]["tool_call_id"] = json!("a");
    assert_gemini_name_error(&body).await;
    let mut adjacent = body.clone();
    adjacent["messages"].as_array_mut().unwrap().remove(2);
    assert_gemini_name_error(&adjacent).await;

    body["messages"][1]["name"] = json!("weather");
    let request = decode_request(Protocol::OpenAI, body.clone(), None).unwrap();
    assert_eq!(
        encode_request(Protocol::Gemini, &request, CANDIDATE).unwrap_err(),
        UNRESOLVED
    );
    body["messages"][2]["tool_calls"][0]["id"] = json!("a");
    let request = decode_request(Protocol::OpenAI, body, None).unwrap();
    assert_eq!(
        encode_request(Protocol::Gemini, &request, CANDIDATE).unwrap_err(),
        UNRESOLVED
    );
}

#[tokio::test]
async fn gemini_conversion_does_not_hide_other_failures() {
    for budget in [1, 2] {
        let gateway =
            Gateway::new(&[Target::Chat, Target::Gemini], budget, Default::default()).await;
        gateway.reply(StatusCode::BAD_GATEWAY);
        let response = gateway.post(CHAT).json(&orphan()).send().await.unwrap();
        assert_eq!(response.status(), 503);
        let body = response.json::<Value>().await.unwrap();
        let message = body["error"]["message"].as_str().unwrap();
        if budget == 1 {
            assert!(message.starts_with("attempt budget exhausted"));
        } else {
            assert_eq!(message, "all 1 upstream attempt(s) failed");
            let records = gateway.state.store.requests().await.unwrap();
            assert!(
                records[0]
                    .errors
                    .iter()
                    .any(|error| error.ends_with(UNRESOLVED))
            );
        }
        assert_eq!(gateway.hits().len(), 1);
        gateway.assert_settled("failed", 0, 0).await;
    }

    let gateway = Gateway::new(&[Target::Gemini, Target::Chat], 1, Default::default()).await;
    sqlx::query("UPDATE provider_keys SET disabled = 1 WHERE provider_id IN (SELECT id FROM providers WHERE name = 'candidate-1')")
        .execute(&gateway.database().await).await.unwrap();
    let response = gateway.post(CHAT).json(&orphan()).send().await.unwrap();
    assert_eq!(response.status(), 503);
    assert!(gateway.hits().is_empty());
    gateway.assert_settled("failed", 0, 0).await;

    let gateway = Gateway::new(&[Target::Gemini], 1, Default::default()).await;
    let mut over_limit = orphan();
    over_limit["max_tokens"] = json!(100_001);
    let response = gateway.post(CHAT).json(&over_limit).send().await.unwrap();
    assert_eq!(response.status(), 429);
    assert!(gateway.hits().is_empty());
    gateway.assert_settled("quota_denied", 0, 0).await;
}

#[tokio::test]
async fn gemini_conversion_settlement_failure_is_internal() {
    let gateway = Gateway::new(&[Target::Gemini], 1, Default::default()).await;
    sqlx::query(
        "CREATE TRIGGER fail_settle BEFORE DELETE ON quota_reservations
                 BEGIN SELECT RAISE(ABORT, 'forced settlement failure'); END",
    )
    .execute(&gateway.database().await)
    .await
    .unwrap();
    let response = gateway.post(CHAT).json(&orphan()).send().await.unwrap();
    assert_eq!(response.status(), 500);
    assert_eq!(
        response.json::<Value>().await.unwrap()["error"]["message"],
        "request settlement unavailable"
    );
    assert!(gateway.hits().is_empty());
}

#[tokio::test]
async fn gemini_resolves_names_before_plugin_projection() {
    let wire = plugin_fallback(CHAT, chat_history()).await;
    assert_eq!(results(&wire)[0]["name"], "time");
    let gateway = Gateway::new(&[Target::Plugin], 1, Default::default()).await;
    let response = gateway.post(CHAT).json(&orphan()).send().await.unwrap();
    assert_eq!(response.status(), 400);
    assert_eq!(
        response.json::<Value>().await.unwrap()["error"]["message"],
        UNRESOLVED
    );
    assert_eq!(
        gateway
            .state
            .store
            .plugin_kv_get("native", "fetch")
            .await
            .unwrap(),
        None
    );
}

#[tokio::test]
async fn cancellation_after_local_conversion_still_wins() {
    let gateway = Gateway::new(&[Target::Gemini, Target::Chat], 1, Default::default()).await;
    // Cancel between the first local rejection and the fallback leg.
    sqlx::query(
        "CREATE TRIGGER cancel_on_rejection AFTER INSERT ON attempts
                 WHEN NEW.status = 'failed'
                 BEGIN UPDATE api_responses SET cancel_requested = TRUE; END",
    )
    .execute(&gateway.database().await)
    .await
    .unwrap();
    let response = gateway
        .post("/v1/responses")
        .json(&json!({"model":"route","store":true,"input":[
            {"type":"function_call_output","call_id":"missing","output":"sunny"}
        ]}))
        .send()
        .await
        .unwrap();
    assert_eq!(response.status(), 409);
    assert!(gateway.hits().is_empty());
    gateway.assert_settled("cancelled", 0, 0).await;
}

const INVALID_AUTO: &str = "invalid AUTO allowedFunctionNames";

fn with_tools(config: Value) -> Value {
    let mut input = prompt();
    input["tools"] = json!([{"functionDeclarations":[{"name":"a"},{"name":"b"},{"name":"c"}]}]);
    input["toolConfig"] = json!({"functionCallingConfig":config});
    input
}

fn auto(names: Value) -> Value {
    with_tools(json!({"mode":"AUTO","allowedFunctionNames":names}))
}

fn declared(wire: &Value, protocol: Protocol) -> Vec<&str> {
    let (declarations, pointer) = match protocol {
        Protocol::Gemini => (&wire["tools"][0]["functionDeclarations"], "/name"),
        Protocol::OpenAI => (&wire["tools"], "/function/name"),
        _ => (&wire["tools"], "/name"),
    };
    declarations
        .as_array()
        .unwrap()
        .iter()
        .map(|tool| tool.pointer(pointer).unwrap().as_str().unwrap())
        .collect()
}

fn assert_optional(request: &ChatRequest, expected: &[&str]) {
    for protocol in OTHER_PROTOCOLS {
        let wire = encode_request(protocol, request, CANDIDATE).unwrap();
        assert_eq!(declared(&wire, protocol), expected);
        assert!(wire.get("tool_choice").is_none());
        assert!(wire.get("toolConfig").is_none());
    }
}

#[test]
fn auto_allowlist_native_and_cross_protocol() {
    for (names, expected) in [
        (json!(["c", "a"]), vec!["a", "c"]),
        (json!(["b"]), vec!["b"]),
    ] {
        let request = native(auto(names.clone())).unwrap();
        let wire = gemini(&request);
        assert_eq!(declared(&wire, Protocol::Gemini), expected);
        assert_eq!(
            wire["toolConfig"]["functionCallingConfig"],
            json!({
                "mode":"AUTO","allowedFunctionNames":names
            })
        );
        assert_optional(&request, &expected);
        assert_eq!(gemini(&native(wire.clone()).unwrap()), wire);
    }
    let mut request = native(auto(json!(["b"]))).unwrap();
    request.source_protocol = Protocol::OpenAI;
    let wire = encode_request(Protocol::OpenAI, &request, CANDIDATE).unwrap();
    assert_eq!(declared(&wire, Protocol::OpenAI), ["a", "b", "c"]);
    assert_eq!(wire["tool_choice"]["function"]["name"], "b");
}

#[test]
fn auto_aliases_and_invalid_names() {
    for mode in [None, Some("AUTO"), Some("MODE_UNSPECIFIED")] {
        for outer in ["toolConfig", "tool_config"] {
            for inner in ["functionCallingConfig", "function_calling_config"] {
                for list in ["allowedFunctionNames", "allowed_function_names"] {
                    let mut input = with_tools(json!({}));
                    input.as_object_mut().unwrap().remove("toolConfig");
                    let mut config = json!({list:["c","a","c"]});
                    if let Some(mode) = mode {
                        config["mode"] = json!(mode);
                    }
                    input[outer] = json!({inner:config});
                    let request = native(input).unwrap();
                    assert_eq!(request.allowed_tools, ["c", "a"]);
                    assert_optional(&request, &["a", "c"]);
                }
            }
        }
    }
    let mut equal = auto(json!(["b"]));
    equal["toolConfig"]["functionCallingConfig"]["allowed_function_names"] = json!(["b"]);
    equal["toolConfig"]["function_calling_config"] =
        equal["toolConfig"]["functionCallingConfig"].clone();
    equal["tool_config"] = equal["toolConfig"].clone();
    assert_eq!(native(equal).unwrap().allowed_tools, ["b"]);
    for input in [
        auto(Value::Null),
        auto(json!([])),
        with_tools(json!({"mode":"AUTO"})),
    ] {
        let wire = gemini(&native(input).unwrap());
        assert!(wire.get("toolConfig").is_none());
        assert_eq!(declared(&wire, Protocol::Gemini), ["a", "b", "c"]);
    }
    for invalid in [
        json!("a"),
        json!({}),
        json!([1]),
        json!(["a", null]),
        json!([" "]),
        json!([""]),
        json!(["unknown"]),
        json!([" a"]),
    ] {
        assert_eq!(native(auto(invalid)).unwrap_err(), INVALID_AUTO);
    }
    let mut duplicate = auto(json!(["a"]));
    duplicate["tools"][0]["functionDeclarations"][1]["name"] = json!("a");
    assert_eq!(native(duplicate).unwrap_err(), INVALID_AUTO);
    let mut outer = auto(json!(["a"]));
    outer["tool_config"] = json!({});
    let mut inner = auto(json!(["a"]));
    inner["toolConfig"]["function_calling_config"] = json!({"allowedFunctionNames":["b"]});
    let mut list = auto(json!(["a"]));
    list["toolConfig"]["functionCallingConfig"]["allowed_function_names"] = Value::Null;
    for conflict in [outer, inner, list] {
        assert_eq!(native(conflict).unwrap_err(), INVALID_AUTO);
    }
}

#[test]
fn validated_and_other_gemini_modes_keep_their_contract() {
    for (mode, choice, chat, anthropic) in [
        ("AUTO", ToolChoice::Auto, None, None),
        ("NONE", ToolChoice::None, Some("none"), Some("none")),
        ("ANY", ToolChoice::Required, Some("required"), Some("any")),
        ("VALIDATED", ToolChoice::Validated, None, None),
    ] {
        let request = native(with_tools(json!({"mode":mode}))).unwrap();
        assert_eq!(request.tool_choice, choice);
        let wire = gemini(&request);
        if mode == "AUTO" {
            assert!(wire.get("toolConfig").is_none());
        } else {
            assert_eq!(wire["toolConfig"]["functionCallingConfig"]["mode"], mode);
        }
        for protocol in OTHER_PROTOCOLS {
            let wire = encode_request(protocol, &request, CANDIDATE).unwrap();
            let expected = if protocol == Protocol::Anthropic {
                anthropic.map(|name| json!({"type":name}))
            } else {
                chat.map(Value::from)
            };
            assert_eq!(wire.get("tool_choice").cloned(), expected);
        }
    }
    let request = native(json!({
        "contents":[{"parts":[{"text":"hello"}]}],
        "tools":[{"function_declarations":[{"name":"a"},{"name":"b"}]}],
        "tool_config":{"function_calling_config":{"mode":"VALIDATED","allowed_function_names":["b"]}}
    })).unwrap();
    let wire = gemini(&request);
    assert_eq!(declared(&wire, Protocol::Gemini), ["a", "b"]);
    assert_eq!(
        wire["toolConfig"]["functionCallingConfig"],
        json!({
            "mode":"VALIDATED","allowedFunctionNames":["b"]
        })
    );
    assert_optional(&request, &["b"]);
}

async fn assert_inbound_error(body: Value, expected: &str) {
    let gateway = Gateway::new(&[Target::Gemini], 1, Default::default()).await;
    let response = gateway.post(GENERATE).json(&body).send().await.unwrap();
    assert_eq!(response.status(), 400);
    assert_eq!(
        response.json::<Value>().await.unwrap()["error"]["message"],
        expected
    );
    assert!(gateway.hits().is_empty());
    gateway.assert_settled("invalid", 0, 0).await;
    let store = &gateway.state.store;
    let records = store.requests().await.unwrap();
    assert!(store.attempts(&records[0].id).await.unwrap().is_empty());
}

#[tokio::test]
async fn auto_http_validation_and_plugin_projection() {
    assert_inbound_error(auto(json!(["missing"])), INVALID_AUTO).await;
    let wire = plugin_fallback(GENERATE, auto(json!(["b"]))).await;
    assert_eq!(declared(&wire, Protocol::Gemini), ["b"]);
    assert_eq!(wire["toolConfig"]["functionCallingConfig"]["mode"], "AUTO");
}

#[tokio::test]
async fn auto_text_tool_normalization_respects_names() {
    let gateway = Gateway::new(&[Target::Gemini], 1, Default::default()).await;
    let store = &gateway.state.store;
    store
        .set_setting("normalize_text_tool_calls", &json!(true))
        .await
        .unwrap();
    gateway.state.snapshots.refresh(store).await.unwrap();
    let body = auto(json!(["b"]));
    for name in ["a", "b"] {
        let text = format!(r#"<tool_call>{{"name":"{name}","arguments":{{}}}}</tool_call>"#);
        let reply = answer(&text);
        gateway.reply(Json(reply.clone()));
        let response = gateway.post(GENERATE).json(&body).send().await.unwrap();
        assert_eq!(response.status(), 200);
        let wire = response.json::<Value>().await.unwrap();
        let part = &wire["candidates"][0]["content"]["parts"][0];
        if name == "b" {
            assert_eq!(part["functionCall"]["name"], name);
        } else {
            assert_eq!(part["text"], text);
            assert!(part.get("functionCall").is_none());
        }
        gateway.reply((
            [("content-type", "text/event-stream")],
            format!("data: {reply}\n\n"),
        ));
        let response = gateway.post(STREAM).json(&body).send().await.unwrap();
        assert_eq!(response.status(), 200);
        let events = decode_sse(Protocol::Gemini, &response.text().await.unwrap()).unwrap();
        let calls = events
            .iter()
            .filter_map(|event| match event {
                StreamEvent::ToolCallStart { name, .. } => Some(name.as_str()),
                _ => None,
            })
            .collect::<Vec<_>>();
        if name == "b" {
            assert_eq!(calls, ["b"]);
        } else {
            assert!(calls.is_empty());
            assert!(events.contains(&StreamEvent::Delta(text)));
        }
    }
    assert_eq!(gateway.hits().len(), 4);
}

const SIGNED: &str = "unsupported_feature: thoughtSignature";
const THINKING: &str = "unsupported_feature: thinking";

fn candidate(part: Value) -> Value {
    json!({"candidates":[{"content":{"role":"model","parts":[part]}}]})
}

#[test]
fn signed_parts_are_rejected_before_projection() {
    for part in [
        json!({"text":"answer"}),
        json!({"inlineData":{"data":"YQ==","mimeType":"image/png"}}),
        json!({"file_data":{"file_uri":"https://example.test/doc"}}),
        json!({"functionCall":{"id":"a","name":"weather","args":{}}}),
        json!({"functionResponse":{"id":"a","name":"weather","response":{"result":true}}}),
    ] {
        for key in ["thoughtSignature", "thought_signature"] {
            for sentinel in [json!(""), json!(false), json!({}), json!(0)] {
                let mut signed = part.clone();
                signed[key] = sentinel;
                let request = json!({"contents":[{"role":"model","parts":[signed]}]});
                assert_eq!(native(request).unwrap_err(), SIGNED);
                let response = candidate(signed);
                assert_eq!(
                    decode_response(Protocol::Gemini, response.clone()).unwrap_err(),
                    SIGNED
                );
                let frame = format!("data: {response}\n\n");
                assert_eq!(decode_sse(Protocol::Gemini, &frame).unwrap_err(), SIGNED);
            }
        }
    }
    for (part, reason) in [
        (json!({"text":"note","thought":true}), THINKING),
        (
            json!({"text":"note","thought":true,"thoughtSignature":false}),
            THINKING,
        ),
        (
            json!({"text":"note","thought":false,"thought_signature":[]}),
            SIGNED,
        ),
        (
            json!({"text":"note","thoughtSignature":null,"thought_signature":false}),
            SIGNED,
        ),
    ] {
        let mut input = prompt();
        input["systemInstruction"] = json!({"parts":[{"text":"first"},part]});
        assert_eq!(native(input).unwrap_err(), reason);
        assert_eq!(
            native(json!({"contents":[{"parts":[part]}]})).unwrap_err(),
            reason
        );
        let response = candidate(part);
        assert_eq!(
            decode_response(Protocol::Gemini, response.clone()).unwrap_err(),
            reason
        );
        assert_eq!(
            decode_sse(Protocol::Gemini, &format!("data: {response}\n\n")).unwrap_err(),
            reason
        );
    }
}

#[test]
fn system_instruction_aliases_check_only_part_metadata() {
    for field in ["systemInstruction", "system_instruction"] {
        for signature in ["thoughtSignature", "thought_signature"] {
            let mut body = prompt();
            body[field] = json!({"parts":[{"text":"first"},{"text":"second"}]});
            body[field]["parts"][1][signature] = json!(false);
            assert_eq!(native(body.clone()).unwrap_err(), SIGNED);
            body[field]["parts"][1]["thought"] = json!(true);
            assert_eq!(native(body).unwrap_err(), THINKING);
        }
        let mut body = prompt();
        body[field] = Value::Null;
        let request = native(body).unwrap();
        assert!(request.system.is_none() && request.passthrough.is_empty());
    }

    let mut body = prompt();
    body["system_instruction"] = json!({"parts":[{"text":"note","thought_signature":null}]});
    let args = json!({"thoughtSignature":true,"thought_signature":false});
    body["contents"] =
        json!([{"role":"model","parts":[{"functionCall":{"id":"a","name":"f","args":args}}]}]);
    for duplicate in [false, true] {
        if duplicate {
            body["systemInstruction"] = body["system_instruction"].clone();
        }
        let mut request = native(body.clone()).unwrap();
        assert_eq!(request.system.as_deref(), Some("note"));
        assert!(request.passthrough.is_empty());
        for field in ["systemInstruction", "system_instruction"] {
            request.passthrough.insert(
                field.into(),
                json!({"parts":[{"text":"other","thoughtSignature":false}]}),
            );
        }
        let wire = gemini(&request);
        assert!(wire.get("system_instruction").is_none());
        assert_eq!(
            wire["systemInstruction"],
            json!({"parts":[{"text":"note"}]})
        );
        assert_eq!(
            wire["contents"][0]["parts"][0]["functionCall"]["args"],
            args
        );
    }
    body["systemInstruction"]["parts"][0]["text"] = json!("different");
    assert_eq!(
        native(body).unwrap_err(),
        "conflicting systemInstruction and system_instruction"
    );
}

#[test]
fn unsigned_parts_keep_existing_behavior() {
    let mut input = prompt();
    input["contents"][0]["parts"][0]["thought"] = json!(false);
    input["contents"][0]["parts"][0]["thoughtSignature"] = Value::Null;
    input["systemInstruction"] = json!({"parts":[{"text":"note","thought_signature":null}]});
    let request = native(input).unwrap();
    assert_eq!(request.system.as_deref(), Some("note"));
    assert_eq!(gemini(&request)["contents"], prompt()["contents"]);
    let reply = decode_response(Protocol::Gemini, answer("ok")).unwrap();
    assert_eq!(reply.text, "ok");
    assert_eq!(reply.finish_reason, FinishReason::Stop);

    let mut decoder = SseDecoder::new(Protocol::Gemini);
    let mut encoder = SseEncoder::new(Protocol::Gemini);
    for (index, id) in ["a", "b"].into_iter().enumerate() {
        let reply = candidate(json!({
            "functionCall":{"id":id,"name":"weather","args":{"index":index}},
            "thought":false,"thought_signature":null
        }));
        let events = decoder.decode(&format!("data: {reply}\n\n")).unwrap();
        assert!(events.contains(&StreamEvent::ToolCallStart {
            index,
            id: id.into(),
            name: "weather".into()
        }));
        let (end, rest) = events.split_last().unwrap();
        assert_eq!(end, &StreamEvent::ToolCallEnd { index });
        assert!(encoder.encode(rest).is_empty());
        let frame = encoder.encode(std::slice::from_ref(end));
        let wire: Value =
            serde_json::from_str(frame.trim().strip_prefix("data: ").unwrap()).unwrap();
        let call = &wire["candidates"][0]["content"]["parts"][0]["functionCall"];
        assert_eq!(call["id"], id);
        assert_eq!(call["args"]["index"], index);
    }
    let finish = json!({"candidates":[{"finishReason":"STOP"}]});
    let events = decoder.decode(&format!("data: {finish}\n\n")).unwrap();
    assert_eq!(events, [StreamEvent::Stop(FinishReason::ToolUse)]);
}

#[tokio::test]
async fn signed_input_fails_before_routing() {
    let signed = json!({"text":"note","thoughtSignature":false});
    let mut input = prompt();
    input["systemInstruction"] = json!({"parts":[signed]});
    assert_inbound_error(input, SIGNED).await;
    let mut alias = prompt();
    alias["system_instruction"] = json!({"parts":[{"text":"note","thought_signature":false}]});
    assert_inbound_error(alias.clone(), SIGNED).await;
    alias["systemInstruction"] = json!({"parts":[{"text":"note"}]});
    assert_inbound_error(alias, SIGNED).await;
    assert_inbound_error(json!({"contents":[{"parts":[signed]}]}), SIGNED).await;
    let thinking =
        json!({"contents":[{"parts":[{"text":"note","thought":true,"thought_signature":false}]}]});
    assert_inbound_error(thinking, THINKING).await;
}

fn reply_gemini(gateway: &Gateway, path: &str, body: &Value) {
    if path == STREAM {
        gateway.reply((
            [("content-type", "text/event-stream")],
            format!("data: {body}\n\n"),
        ));
    } else {
        gateway.reply(Json(body.clone()));
    }
}

#[tokio::test]
async fn signed_upstream_json_and_stream_fail_at_the_correct_stage() {
    let rejected = candidate(json!({"text":"withheld","thoughtSignature":false}));
    for (path, budget) in [(GENERATE, 0), (STREAM, 0), (GENERATE, 1), (STREAM, 1)] {
        let gateway = Gateway::new(&[Target::Gemini], budget, Default::default()).await;
        reply_gemini(&gateway, path, &rejected);
        reply_gemini(&gateway, path, &rejected);
        // Stay below the five-second inter-round delay. A timeout must fail the test.
        let response = gateway
            .post(path)
            .timeout(Duration::from_secs(4))
            .json(&prompt())
            .send()
            .await
            .unwrap();
        assert_eq!(response.status(), 503);
        assert_eq!(
            response.json::<Value>().await.unwrap()["error"]["message"],
            "all 1 upstream attempt(s) failed"
        );
        assert_eq!(gateway.hits().len(), 1);
        gateway.assert_settled("failed", 0, 0).await;
        let store = &gateway.state.store;
        let records = store.requests().await.unwrap();
        assert!(
            records[0]
                .errors
                .iter()
                .any(|message| message.contains(SIGNED))
        );
        let attempts = store.attempts(&records[0].id).await.unwrap();
        assert_eq!(attempts.len(), 1);
        assert_eq!(attempts[0].status, "failed");
        assert!(attempts[0].error.as_deref().unwrap().contains(SIGNED));
    }

    let gateway = Gateway::new(&[Target::Gemini], 1, Default::default()).await;
    let first = candidate(json!({"text":"visible"}));
    let last = answer("unreachable");
    gateway.reply((
        [("content-type", "text/event-stream")],
        format!("data: {first}\n\ndata: {rejected}\n\ndata: {last}\n\n"),
    ));
    let response = gateway.post(STREAM).json(&prompt()).send().await.unwrap();
    assert_eq!(response.status(), 200);
    let body = response.text().await.unwrap();
    assert!(body.contains("visible"));
    assert!(body.contains("server_error") && body.contains(SIGNED));
    assert!(!body.contains("withheld") && !body.contains("unreachable"));
    assert!(!body.contains("finishReason"));
    gateway.assert_settled("failed", 0, 0).await;
}

#[tokio::test]
async fn signed_upstream_allows_same_round_fallback() {
    let rejected = candidate(json!({"text":"withheld","thought_signature":false}));
    for path in [GENERATE, STREAM] {
        let gateway = Gateway::new(&[Target::Gemini, Target::Gemini], 2, Default::default()).await;
        reply_gemini(&gateway, path, &rejected);
        reply_gemini(&gateway, path, &answer("recovered"));
        let response = gateway
            .post(path)
            .timeout(Duration::from_secs(4))
            .json(&prompt())
            .send()
            .await
            .unwrap();
        assert_eq!(response.status(), 200);
        let body = response.text().await.unwrap();
        assert!(body.contains("recovered") && !body.contains("withheld"));
        assert_eq!(gateway.hits().len(), 2);
        gateway.assert_settled("success", 0, 0).await;
        let store = &gateway.state.store;
        let records = store.requests().await.unwrap();
        let attempts = store.attempts(&records[0].id).await.unwrap();
        assert_eq!(attempts.len(), 2);
        assert_ne!(attempts[0].provider_id, attempts[1].provider_id);
        assert_eq!(attempts[0].status, "failed");
        assert!(attempts[0].error.as_deref().unwrap().contains(SIGNED));
        assert_eq!(attempts[1].status, "success");
    }
}

#[test]
fn gemini_usage_counts_tool_prompts_once_and_splits_thoughts() {
    for (tool_prompt, thoughts, input) in [(None, 0, 16), (Some(7), 0, 23), (Some(7), 5, 23)] {
        let mut usage = json!({
            "promptTokenCount":16, "cachedContentTokenCount":4,
            "candidatesTokenCount":2, "thoughtsTokenCount":thoughts
        });
        if let Some(count) = tool_prompt {
            usage["toolUsePromptTokenCount"] = json!(count);
        }
        let native = json!({"usageMetadata":usage});
        let reply = decode_response(Protocol::Gemini, native.clone()).unwrap();
        assert!(reply.content.is_empty());
        assert_eq!(reply.input_tokens, input);
        assert_eq!(reply.cached_tokens, 4);
        assert_eq!(reply.output_tokens, 2 + thoughts);
        assert_eq!(reply.reasoning_tokens, thoughts);
        let wire = encode_response(Protocol::Gemini, &reply);
        let usage = &wire["usageMetadata"];
        assert_eq!(usage["promptTokenCount"], input);
        assert_eq!(usage["candidatesTokenCount"], 2);
        assert_eq!(usage["thoughtsTokenCount"], thoughts);
        assert_eq!(usage["totalTokenCount"], input + 2 + thoughts);
        assert!(usage.get("toolUsePromptTokenCount").is_none());
        assert_eq!(decode_response(Protocol::Gemini, wire).unwrap(), reply);
        let events = decode_sse(Protocol::Gemini, &format!("data: {native}\n\n")).unwrap();
        assert!(events.contains(&StreamEvent::Usage {
            input_tokens: input,
            output_tokens: 2 + thoughts,
            cached_tokens: 4,
            cache_write_tokens: 0,
            reasoning_tokens: thoughts,
        }));
        let frame = SseEncoder::new(Protocol::Gemini).encode(&events);
        let wire: Value =
            serde_json::from_str(frame.trim().strip_prefix("data: ").unwrap()).unwrap();
        assert_eq!(
            wire["usageMetadata"]["totalTokenCount"],
            input + 2 + thoughts
        );
    }
    for count in [json!(-1), json!("7"), json!(i64::MAX), json!(u64::MAX)] {
        let reply =
            json!({"usageMetadata":{"promptTokenCount":16,"toolUsePromptTokenCount":count}});
        assert!(decode_response(Protocol::Gemini, reply.clone()).is_err());
        assert!(decode_sse(Protocol::Gemini, &format!("data: {reply}\n\n")).is_err());
    }
}

#[test]
fn gemini_file_mime_fallback_preserves_explicit_types_and_data() {
    let request = decode_request(
        Protocol::Anthropic,
        json!({"model":"route","max_tokens":64,"messages":[{"role":"user","content":[
            {"type":"document","source":{"type":"url","url":"https://example.test/file"}},
            {"type":"document","source":{"type":"base64","data":"YQ==","media_type":" "}},
            {"type":"document","source":{"type":"base64","data":"Yg==","media_type":""}},
            {"type":"document","source":{"type":"url","url":"https://example.test/doc","media_type":"application/pdf"}}
        ]}]}),
        None,
    ).unwrap();
    let wire = gemini(&request);
    let parts = &wire["contents"][0]["parts"];
    assert_eq!(parts[0]["fileData"]["fileUri"], "https://example.test/file");
    assert_eq!(parts[0]["fileData"]["mimeType"], "application/octet-stream");
    for (index, data) in [(1, "YQ=="), (2, "Yg==")] {
        assert_eq!(parts[index]["inlineData"]["data"], data);
        assert_eq!(
            parts[index]["inlineData"]["mimeType"],
            "application/octet-stream"
        );
    }
    assert_eq!(parts[3]["fileData"]["mimeType"], "application/pdf");
}
