use carrier_core::ports::{ChatMessage, ChatRole, ToolCall, ToolSpec, Usage};
use carrier_core::{json, Value};

use super::*;
use crate::testing::{clients, Api, FixedToken, Secrets};

const KEY: &str = "llm-secret-key";

fn llms(api: &Api, kind: LlmApi) -> Llms {
    let endpoint = LlmEndpoint {
        name: "Main".into(),
        base_url: api.url(),
        default_model: "model-1".into(),
        api: kind,
        credential: LlmCredential::Key("MAIN_API_KEY".into()),
        allowed_models: Vec::new(),
    };
    let secrets = Secrets([("MAIN_API_KEY".to_owned(), KEY.to_owned())].into());
    let clients =
        LlmClients { http: clients().trusted, secrets: Arc::new(secrets), google: Some(Arc::new(FixedToken)) };
    Llms::new(vec![endpoint], &["ANTHROPIC_API_KEY"], Some("main".into()), clients)
}

/// A conversation with a parallel tool call, asking for JSON.
fn conversation(call_ids: [&str; 2]) -> ChatRequest {
    let call = |id: &str, name: &str| ToolCall { id: id.into(), name: name.into(), arguments: json!({"q": 1}) };
    let result = |id: &str| ChatMessage { tool_call_id: Some(id.into()), ..ChatMessage::new(ChatRole::Tool, "found") };
    ChatRequest {
        messages: vec![
            ChatMessage::new(ChatRole::System, "Be brief."),
            ChatMessage::new(ChatRole::User, "Look it up."),
            ChatMessage {
                tool_calls: vec![call(call_ids[0], "search"), call(call_ids[1], "read")],
                ..ChatMessage::new(ChatRole::Assistant, "")
            },
            result(call_ids[0]),
            result(call_ids[1]),
        ],
        tools: vec![ToolSpec {
            name: "search".into(),
            description: "Searches".into(),
            input_schema: json!({"type": "object"}),
        }],
        response_schema: Some(json!({"type": "object", "properties": {"a": {"type": "string"}}})),
        max_tokens: Some(100),
        ..Default::default()
    }
}

async fn ask(api: &Api, kind: LlmApi, request: ChatRequest) -> Result<ChatResponse> {
    llms(api, kind).get(None).unwrap().chat(request).await
}

fn hello() -> ChatRequest {
    ChatRequest { messages: vec![ChatMessage::new(ChatRole::User, "Hi")], ..Default::default() }
}

fn usage(input: u64, output: u64, read: u64, write: u64) -> Usage {
    Usage {
        input_tokens: input,
        output_tokens: output,
        cache_read_tokens: read,
        cache_write_tokens: write,
        cost_usd: 0.0,
    }
}

#[tokio::test]
async fn anthropic_messages() {
    let api = Api::start().await;
    api.on("POST /v1/messages", 200, json!({
        "model": "model-1-x", "stop_reason": "tool_use",
        "content": [
            {"type": "thinking", "thinking": "", "signature": "s"},
            {"type": "text", "text": "Let me see"},
            {"type": "tool_use", "id": "t3", "name": "search", "input": {"q": 2}},
        ],
        "usage": {"input_tokens": 5, "output_tokens": 6, "cache_read_input_tokens": 7, "cache_creation_input_tokens": 8},
    }));
    let answer = ask(&api, LlmApi::Anthropic, conversation(["t1", "t2"])).await.unwrap();
    assert_eq!(answer.message.content, "Let me see");
    assert_eq!(
        answer.message.tool_calls,
        [ToolCall { id: "t3".into(), name: "search".into(), arguments: json!({"q": 2}) }]
    );
    assert_eq!((answer.model.as_str(), answer.usage), ("model-1-x", usage(5, 6, 7, 8)));
    let request = api.requests().await.remove(0);
    assert_eq!(request.headers["x-api-key"], KEY);
    assert_eq!(request.headers["anthropic-version"], "2023-06-01");
    assert_eq!(
        request.body_json::<Value>().unwrap(),
        json!({
            "model": "model-1", "max_tokens": 100, "system": "Be brief.",
            "messages": [
                {"role": "user", "content": [{"type": "text", "text": "Look it up."}]},
                {"role": "assistant", "content": [
                    {"type": "tool_use", "id": "t1", "name": "search", "input": {"q": 1}},
                    {"type": "tool_use", "id": "t2", "name": "read", "input": {"q": 1}}]},
                {"role": "user", "content": [
                    {"type": "tool_result", "tool_use_id": "t1", "content": "found"},
                    {"type": "tool_result", "tool_use_id": "t2", "content": "found"}]},
            ],
            "tools": [{"name": "search", "description": "Searches", "input_schema": {"type": "object"}}],
            "output_config": {"format": {"type": "json_schema", "schema": {
                "type": "object", "properties": {"a": {"type": "string"}}, "additionalProperties": false}}},
        })
    );
}

#[tokio::test]
async fn openai_chat_completions() {
    let api = Api::start().await;
    api.on(
        "POST /chat/completions",
        200,
        json!({
            "model": "m2",
            "choices": [{"finish_reason": "tool_calls", "message": {"content": null, "tool_calls": [
                {"id": "c3", "type": "function", "function": {"name": "search", "arguments": "{\"q\": 2}"}}]}}],
            "usage": {"prompt_tokens": 10, "completion_tokens": 3, "prompt_tokens_details": {"cached_tokens": 4}},
        }),
    );
    let answer = ask(&api, LlmApi::OpenAi, conversation(["c1", "c2"])).await.unwrap();
    assert_eq!(answer.message.tool_calls[0].arguments, json!({"q": 2}));
    assert_eq!(answer.usage, usage(6, 3, 4, 0));
    let request = api.requests().await.remove(0);
    assert_eq!(request.headers["authorization"], format!("Bearer {KEY}"));
    let call = |id: &str, name: &str| json!({"id": id, "type": "function", "function": {"name": name, "arguments": "{\"q\":1}"}});
    assert_eq!(
        request.body_json::<Value>().unwrap(),
        json!({
            "model": "model-1", "max_tokens": 100,
            "messages": [
                {"role": "system", "content": "Be brief."},
                {"role": "user", "content": "Look it up."},
                {"role": "assistant", "content": "", "tool_calls": [call("c1", "search"), call("c2", "read")]},
                {"role": "tool", "content": "found", "tool_call_id": "c1"},
                {"role": "tool", "content": "found", "tool_call_id": "c2"},
            ],
            "tools": [{"type": "function", "function": {
                "name": "search", "description": "Searches", "parameters": {"type": "object"}}}],
            "response_format": {"type": "json_schema", "json_schema": {
                "name": "response", "schema": {"type": "object", "properties": {"a": {"type": "string"}}}}},
        })
    );
}

#[tokio::test]
async fn gemini_generate_content() {
    let api = Api::start().await;
    api.on(
        "POST /models/model-1:generateContent",
        200,
        json!({
            "modelVersion": "g-1",
            "candidates": [{"finishReason": "STOP", "content": {"role": "model", "parts": [
                {"text": "hidden", "thought": true}, {"text": "Hm"},
                {"functionCall": {"name": "search", "args": {"q": 2}}, "thoughtSignature": "sig"}]}}],
            "usageMetadata": {"promptTokenCount": 9, "candidatesTokenCount": 2, "thoughtsTokenCount": 3,
                              "cachedContentTokenCount": 1},
        }),
    );
    let answer = ask(&api, LlmApi::Gemini, conversation(["g1|sig-a", "g2"])).await.unwrap();
    assert_eq!((answer.message.content.as_str(), answer.usage), ("Hm", usage(8, 5, 1, 0)));
    assert_eq!(answer.message.tool_calls[0].id, "call-0|sig");
    let request = api.requests().await.remove(0);
    assert_eq!(request.headers["x-goog-api-key"], KEY);
    let response =
        |id: &str, name: &str| json!({"functionResponse": {"id": id, "name": name, "response": {"result": "found"}}});
    assert_eq!(
        request.body_json::<Value>().unwrap(),
        json!({
            "systemInstruction": {"parts": [{"text": "Be brief."}]},
            "contents": [
                {"role": "user", "parts": [{"text": "Look it up."}]},
                {"role": "model", "parts": [
                    {"functionCall": {"id": "g1", "name": "search", "args": {"q": 1}}, "thoughtSignature": "sig-a"},
                    {"functionCall": {"id": "g2", "name": "read", "args": {"q": 1}}}]},
                {"role": "user", "parts": [response("g1", "search"), response("g2", "read")]},
            ],
            "tools": [{"functionDeclarations": [
                {"name": "search", "description": "Searches", "parametersJsonSchema": {"type": "object"}}]}],
            "generationConfig": {
                "maxOutputTokens": 100, "responseMimeType": "application/json",
                "responseJsonSchema": {"type": "object", "properties": {"a": {"type": "string"}}}},
        })
    );
}

#[tokio::test]
async fn errors_tell_quota_overload_and_mistakes_apart() {
    type Kind = fn(&Error) -> bool;
    let exhausted: Kind = |e| matches!(e, Error::Exhausted(_));
    let unavailable: Kind = |e| matches!(e, Error::Unavailable(_));
    let invalid: Kind = |e| matches!(e, Error::Invalid(_));
    let cases: [(u16, Value, Kind, usize); 6] = [
        (429, json!({"error": {"type": "rate_limit_error", "message": "slow down"}}), exhausted, 3),
        (429, json!({"error": {"code": "insufficient_quota", "message": "pay"}}), exhausted, 1),
        (402, json!({"error": {"type": "billing_error", "message": "pay"}}), exhausted, 1),
        (
            400,
            json!({"error": {"type": "invalid_request_error", "message": "Your credit balance is too low"}}),
            exhausted,
            1,
        ),
        (529, json!({"error": {"type": "overloaded_error", "message": "busy"}}), unavailable, 3),
        (400, json!({"error": {"type": "invalid_request_error", "message": format!("bad {KEY}")}}), invalid, 1),
    ];
    for (status, body, kind, requests) in cases {
        let api = Api::start().await;
        api.on("POST /v1/messages", status, body.clone());
        let error = ask(&api, LlmApi::Anthropic, hello()).await.unwrap_err();
        assert!(kind(&error), "{status} {body}: {error:?}");
        assert!(error.to_string().contains("'Main' (model-1)") && !error.to_string().contains(KEY), "{error}");
        assert_eq!(api.requests().await.len(), requests, "{status} {body}");
    }
    let api = Api::start().await;
    let ok = json!({"choices": [{"message": {"content": "Hello"}}]});
    api.on("POST /chat/completions", 503, json!({})).then("POST /chat/completions", 200, ok);
    assert_eq!(ask(&api, LlmApi::OpenAi, hello()).await.unwrap().message.content, "Hello");
}

#[tokio::test]
async fn unusable_answers_are_errors() {
    for (kind, path, body, text) in [
        (LlmApi::Anthropic, "/v1/messages", json!({"stop_reason": "refusal", "content": []}), "declined"),
        (LlmApi::Anthropic, "/v1/messages", json!({"stop_reason": "schema_enforcement_failed"}), "schema"),
        (
            LlmApi::Anthropic,
            "/v1/messages",
            json!({"stop_reason": "max_tokens", "content": [{"type": "tool_use", "id": "1", "name": "x", "input": {}}]}),
            "max_tokens",
        ),
        (LlmApi::OpenAi, "/chat/completions", json!({"error": {"message": "upstream broke"}}), "upstream broke"),
        (
            LlmApi::OpenAi,
            "/chat/completions",
            json!({"choices": [{"message": {"tool_calls": [{"function": {"name": "f", "arguments": "{"}}]}}]}),
            "'f' are not JSON",
        ),
        (
            LlmApi::Gemini,
            "/models/model-1:generateContent",
            json!({"promptFeedback": {"blockReason": "SAFETY"}}),
            "SAFETY",
        ),
        (
            LlmApi::Gemini,
            "/models/model-1:generateContent",
            json!({"candidates": [{"finishReason": "RECITATION"}]}),
            "RECITATION",
        ),
    ] {
        let api = Api::start().await;
        api.on(&format!("POST {path}"), 200, body);
        let error = ask(&api, kind, hello()).await.unwrap_err().to_string();
        assert!(error.contains(text), "{error}");
    }
}

#[tokio::test]
async fn google_tokens_go_to_google_only() {
    let clients =
        LlmClients { google: Some(Arc::new(FixedToken)), ..llms(&Api::start().await, LlmApi::OpenAi).clients };
    let vertex = "https://aiplatform.eu.rep.googleapis.com/v1/projects/p/locations/eu/endpoints/openapi";
    let adc = LlmCredential::GoogleAdc;
    assert_eq!(clients.credential(&adc, "vertex", vertex).await.unwrap(), "adc-token");
    assert!(clients.credential(&adc, "x", "https://evil.example").await.is_err());
    let without = LlmClients { google: None, ..clients };
    assert!(without.credential(&adc, "vertex", vertex).await.unwrap_err().to_string().contains("vertex"));
    let missing = without.credential(&LlmCredential::Key("NOPE".into()), "x", "").await;
    assert!(missing.unwrap_err().to_string().contains("set NOPE"));
}

#[tokio::test]
async fn providers_are_found_by_name_then_default_then_key() {
    let llms = llms(&Api::start().await, LlmApi::OpenAi);
    let found = |name| llms.find(name).map(|e| e.name.clone());
    assert_eq!(found(None).unwrap(), "Main");
    assert_eq!(found(Some("MAIN")).unwrap(), "Main");
    assert_eq!(found(Some("anthropic")).unwrap(), "anthropic");
    let error = found(Some("openai")).unwrap_err().to_string();
    assert!(error.contains("'openai'") && error.contains("LLM_INTEGRATIONS"), "{error}");
    assert_eq!(llms.names(), ["Main", "anthropic"]);
    assert_eq!(
        json!(llms.describe().await),
        json!({
            "providers": [{"name": "Main", "default_model": "model-1", "configured": true, "auth": "api_key"}],
            "default_provider": "main",
        })
    );
}

#[test]
fn a_declaration_becomes_an_endpoint() {
    let endpoint = |more: Value| {
        let mut declared = json!({"name": "open-router", "base_url": "https://o/v1", "default_model": "m"});
        declared.as_object_mut().unwrap().extend(more.as_object().unwrap().clone());
        LlmEndpoint::from(&serde_json::from_value::<LlmIntegration>(declared).unwrap())
    };
    let plain = endpoint(json!({}));
    assert_eq!((plain.api, plain.credential), (LlmApi::OpenAi, LlmCredential::Key("OPEN_ROUTER_API_KEY".into())));
    assert_eq!(plain.allowed_models, ["*"]);
    let anthropic = endpoint(json!({"base_url": "https://api.anthropic.com", "api_key_env": "K"}));
    assert_eq!((anthropic.api, anthropic.credential), (LlmApi::Anthropic, LlmCredential::Key("K".into())));
    let google = endpoint(json!({"auth": "google_adc", "api_style": "anthropic"}));
    assert_eq!((google.api, google.credential), (LlmApi::Anthropic, LlmCredential::GoogleAdc));
}
