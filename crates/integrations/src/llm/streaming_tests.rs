use carrier_core::ports::{ChatEvent, ChatMessage, ChatRole, Usage};
use carrier_core::{json, Value};
use futures::StreamExt;

use super::*;
use crate::testing::{clients, Api, FixedToken, Secrets};

const KEY: &str = "llm-secret-key";

/// What a caller sees: the pieces of text, then the answer or the error.
async fn watch(api: &Api, kind: LlmApi) -> (Vec<String>, Result<ChatResponse>) {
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
    let llm = Llms::new(vec![endpoint], &[], Some("main".into()), clients).get(None).unwrap();
    let request = ChatRequest { messages: vec![ChatMessage::new(ChatRole::User, "Hi")], ..Default::default() };
    let mut events = match llm.chat_stream(request).await {
        Ok(events) => events,
        Err(error) => return (Vec::new(), Err(error)),
    };
    let mut texts = Vec::new();
    while let Some(event) = events.next().await {
        match event {
            Ok(ChatEvent::Text(text)) => texts.push(text),
            Ok(ChatEvent::Done(answer)) => {
                assert!(events.next().await.is_none(), "the answer is the last event");
                return (texts, Ok(answer));
            }
            Err(error) => return (texts, Err(error)),
        }
    }
    panic!("the stream ended without an answer")
}

fn path(kind: LlmApi) -> &'static str {
    match kind {
        LlmApi::Anthropic => "POST /v1/messages",
        LlmApi::OpenAi => "POST /chat/completions",
        LlmApi::Gemini => "POST /models/model-1:streamGenerateContent?alt=sse",
    }
}

fn sse(events: &[Value]) -> String {
    let event = |event: &Value| match event["type"].as_str() {
        Some(name) => format!("event: {name}\ndata: {event}\n\n"),
        None => format!("data: {event}\n\n"),
    };
    format!("text/event-stream\n{}", events.iter().map(event).collect::<String>())
}

async fn stream(kind: LlmApi, body: String) -> (Vec<String>, Result<ChatResponse>) {
    let api = Api::start().await;
    api.on(path(kind), 200, body.into());
    watch(&api, kind).await
}

fn usage(input: u64, output: u64, read: u64) -> Usage {
    Usage { input_tokens: input, output_tokens: output, cache_read_tokens: read, ..Usage::default() }
}

fn call(id: &str, name: &str, arguments: Value) -> carrier_core::ports::ToolCall {
    carrier_core::ports::ToolCall { id: id.into(), name: name.into(), arguments }
}

fn block(index: u64, block: Value) -> Value {
    json!({"type": "content_block_start", "index": index, "content_block": block})
}

fn delta(index: u64, delta: Value) -> Value {
    json!({"type": "content_block_delta", "index": index, "delta": delta})
}

fn message_start() -> Value {
    json!({"type": "message_start", "message": {"model": "m-x", "content": [], "stop_reason": null,
        "usage": {"input_tokens": 5, "output_tokens": 1, "cache_read_input_tokens": 7}}})
}

#[tokio::test]
async fn anthropic_events() {
    let api = Api::start().await;
    let events = [
        message_start(),
        block(0, json!({"type": "thinking", "thinking": "", "signature": ""})),
        delta(0, json!({"type": "thinking_delta", "thinking": "hidden"})),
        delta(0, json!({"type": "signature_delta", "signature": "s"})),
        json!({"type": "content_block_stop", "index": 0}),
        json!({"type": "ping"}),
        block(1, json!({"type": "text", "text": ""})),
        delta(1, json!({"type": "text_delta", "text": "Let me "})),
        delta(1, json!({"type": "text_delta", "text": "sée"})),
        block(2, json!({"type": "tool_use", "id": "t1", "name": "search", "input": {}})),
        delta(2, json!({"type": "input_json_delta", "partial_json": ""})),
        block(3, json!({"type": "tool_use", "id": "t2", "name": "now", "input": {}})),
        delta(2, json!({"type": "input_json_delta", "partial_json": "{\"q\": \"a"})),
        delta(3, json!({"type": "input_json_delta", "partial_json": ""})),
        delta(2, json!({"type": "input_json_delta", "partial_json": "b\"}"})),
        json!({"type": "something_new"}),
        json!({"type": "message_delta", "delta": {"stop_reason": "tool_use"}, "usage": {"output_tokens": 9}}),
        json!({"type": "message_stop"}),
    ];
    api.on(path(LlmApi::Anthropic), 200, sse(&events).into());
    let (texts, answer) = watch(&api, LlmApi::Anthropic).await;
    let answer = answer.unwrap();
    assert_eq!(texts, ["Let me ", "sée"]);
    assert_eq!(answer.message.content, "Let me sée");
    assert_eq!(answer.message.tool_calls, [call("t1", "search", json!({"q": "ab"})), call("t2", "now", json!({}))]);
    assert_eq!((answer.model.as_str(), answer.usage), ("m-x", usage(5, 9, 7)));
    let request = api.requests().await.remove(0);
    assert_eq!(request.headers["x-api-key"], KEY);
    assert_eq!(request.body_json::<Value>().unwrap()["stream"], true);
}

fn chunk(delta: Value, finish: Value) -> Value {
    json!({"model": "m2", "usage": null, "choices": [{"index": 0, "delta": delta, "finish_reason": finish}]})
}

fn piece(index: Value, id: Value, name: Value, arguments: Value) -> Value {
    let piece = json!({"index": index, "id": id, "function": {"name": name, "arguments": arguments}});
    chunk(json!({"tool_calls": [piece]}), Value::Null)
}

#[tokio::test]
async fn openai_chunks() {
    let api = Api::start().await;
    let chunks = [
        chunk(json!({"role": "assistant", "content": ""}), Value::Null),
        chunk(json!({"content": "Hel"}), Value::Null),
        chunk(json!({"content": "lo"}), Value::Null),
        piece(json!(0), json!("c1"), json!("search"), json!("")),
        piece(json!(1), json!("c2"), json!("read"), json!("{\"n\"")),
        piece(json!(0), Value::Null, Value::Null, json!("{\"q\":")),
        piece(json!(0), Value::Null, Value::Null, json!(" 2}")),
        piece(json!(1), Value::Null, Value::Null, json!(": 1}")),
        chunk(json!({}), json!("tool_calls")),
        json!({"model": "m2", "choices": [], "usage": {
            "prompt_tokens": 10, "completion_tokens": 3, "prompt_tokens_details": {"cached_tokens": 4}}}),
    ];
    let body = sse(&chunks).replacen("data: ", ": OPENROUTER PROCESSING\n\ndata: ", 2) + "data: [DONE]\n\n";
    api.on(path(LlmApi::OpenAi), 200, body.into());
    let (texts, answer) = watch(&api, LlmApi::OpenAi).await;
    let answer = answer.unwrap();
    assert_eq!((texts.concat(), texts.len()), ("Hello".into(), 2));
    assert_eq!(answer.message.tool_calls, [call("c1", "search", json!({"q": 2})), call("c2", "read", json!({"n": 1}))]);
    assert_eq!((answer.model.as_str(), answer.usage), ("m2", usage(6, 3, 4)));
    let request = api.requests().await.remove(0);
    assert_eq!(request.headers["authorization"], format!("Bearer {KEY}"));
    let body = request.body_json::<Value>().unwrap();
    assert_eq!((&body["stream"], &body["stream_options"]), (&json!(true), &json!({"include_usage": true})));
}

/// Copies of the API differ in how they number the calls.
#[tokio::test]
async fn tool_calls_of_openai_copies_are_told_apart() {
    let (zero, none) = (json!(0), Value::Null);
    for (index, arguments) in [(&zero, json!("{}")), (&none, json!("{}")), (&none, json!({}))] {
        let chunks = [
            piece(index.clone(), json!("a"), json!("one"), arguments.clone()),
            piece(index.clone(), json!("b"), json!("two"), arguments.clone()),
            chunk(json!({}), json!("tool_calls")),
        ];
        let (_, answer) = stream(LlmApi::OpenAi, sse(&chunks)).await;
        let calls = answer.unwrap().message.tool_calls;
        assert_eq!(calls, [call("a", "one", json!({})), call("b", "two", json!({}))], "{index} {arguments}");
    }
}

#[tokio::test]
async fn gemini_chunks() {
    let part = |parts: Value| json!({"candidates": [{"content": {"role": "model", "parts": parts}}]});
    let chunks = [
        part(json!([{"text": "hidden", "thought": true}, {"text": "Hm"}])),
        part(json!([{"text": ", ok"}])),
        part(json!([{"functionCall": {"name": "search", "args": {"q": 2}}, "thoughtSignature": "sig"}])),
        json!({"modelVersion": "g-1", "candidates": [{"finishReason": "STOP", "content": {"parts": [{"text": ""}]}}],
            "usageMetadata": {"promptTokenCount": 9, "candidatesTokenCount": 2, "thoughtsTokenCount": 3,
                              "cachedContentTokenCount": 1}}),
    ];
    let (texts, answer) = stream(LlmApi::Gemini, sse(&chunks)).await;
    let answer = answer.unwrap();
    assert_eq!((texts, answer.message.content.as_str()), (vec!["Hm".into(), ", ok".into()], "Hm, ok"));
    assert_eq!(answer.message.tool_calls[0].arguments, json!({"q": 2}));
    assert_eq!((answer.model.as_str(), answer.usage), ("g-1", usage(8, 5, 1)));
}

#[tokio::test]
async fn a_broken_stream_is_an_error() {
    type Kind = fn(&Error) -> bool;
    let unavailable: Kind = |e| matches!(e, Error::Unavailable(_));
    let exhausted: Kind = |e| matches!(e, Error::Exhausted(_));
    let upstream: Kind = |e| matches!(e, Error::Upstream(_));
    let hello = || [message_start(), block(0, json!({"type": "text", "text": "Hi"}))].to_vec();
    let with = |more: &[Value]| [hello(), more.to_vec()].concat();
    let failed = |kind: &str| json!({"type": "error", "error": {"type": kind, "message": format!("no {KEY}")}});
    let tool = block(1, json!({"type": "tool_use", "id": "t", "name": "rm", "input": {}}));
    let half = delta(1, json!({"type": "input_json_delta", "partial_json": "{\"path\": \"/tm"}));
    let stop = |why: &str| json!({"type": "message_delta", "delta": {"stop_reason": why}});
    let end = json!({"type": "message_stop"});
    let hi = || chunk(json!({"content": "Hi"}), Value::Null);
    let cases = [
        (LlmApi::Anthropic, hello(), unavailable, "before its end"),
        (LlmApi::Anthropic, with(&[failed("overloaded_error")]), unavailable, "overloaded_error"),
        (LlmApi::Anthropic, with(&[failed("rate_limit_error")]), exhausted, "rate_limit_error"),
        (
            LlmApi::Anthropic,
            with(&[tool.clone(), half.clone(), stop("max_tokens"), end.clone()]),
            upstream,
            "max_tokens",
        ),
        (LlmApi::Anthropic, with(&[tool.clone(), stop("end_turn"), end.clone()]), upstream, "end_turn"),
        (LlmApi::Anthropic, with(&[tool, half, stop("tool_use"), end.clone()]), upstream, "'rm' are not JSON"),
        (LlmApi::Anthropic, with(&[stop("refusal"), end]), upstream, "declined"),
        (LlmApi::OpenAi, vec![hi()], unavailable, "before its end"),
        (
            LlmApi::OpenAi,
            vec![hi(), json!({"error": {"code": 502, "message": "down"}, "choices": [{"finish_reason": "error"}]})],
            unavailable,
            "down",
        ),
        (
            LlmApi::Gemini,
            vec![
                json!({"candidates": [{"content": {"parts": [{"text": "Hi"}]}}]}),
                json!({"error": {"code": 429, "status": "RESOURCE_EXHAUSTED", "message": "quota"}}),
            ],
            exhausted,
            "quota",
        ),
    ];
    for (api, events, kind, text) in cases {
        let (texts, answer) = stream(api, sse(&events)).await;
        let error = answer.unwrap_err();
        assert_eq!(texts, ["Hi"], "{error}");
        assert!(kind(&error) && error.to_string().contains(text), "{text}: {error:?}");
        assert!(error.to_string().contains("'Main' (model-1)") && !error.to_string().contains(KEY), "{error}");
    }
}

/// Before the first byte nothing is lost by asking again.
#[tokio::test]
async fn a_refused_stream_is_asked_for_again() {
    let api = Api::start().await;
    let ok = [chunk(json!({"content": "Hello"}), json!("stop"))];
    api.on(path(LlmApi::OpenAi), 503, json!({})).then(path(LlmApi::OpenAi), 200, sse(&ok).into());
    assert_eq!(watch(&api, LlmApi::OpenAi).await.1.unwrap().message.content, "Hello");
    assert_eq!(api.requests().await.len(), 2);
}

#[tokio::test]
async fn a_gateway_that_does_not_stream_is_read_as_a_whole() {
    let api = Api::start().await;
    api.on(path(LlmApi::OpenAi), 200, json!({"choices": [{"message": {"content": "Hello"}}]}));
    let (texts, answer) = watch(&api, LlmApi::OpenAi).await;
    assert_eq!((texts.concat(), answer.unwrap().message.content), ("Hello".into(), "Hello".into()));
}

/// The provider must notice that nobody reads any more.
#[tokio::test]
async fn dropping_the_stream_closes_the_connection() {
    use tokio::io::{AsyncReadExt, AsyncWriteExt};
    let listener = tokio::net::TcpListener::bind("127.0.0.1:0").await.unwrap();
    let endpoint = LlmEndpoint {
        name: "Main".into(),
        base_url: format!("http://{}", listener.local_addr().unwrap()),
        default_model: "m".into(),
        api: LlmApi::OpenAi,
        credential: LlmCredential::Key("K".into()),
        allowed_models: Vec::new(),
    };
    let secrets = Arc::new(Secrets([("K".to_owned(), KEY.to_owned())].into()));
    let clients = LlmClients { http: clients().trusted, secrets, google: None };
    let llm = Llms::new(vec![endpoint], &[], Some("main".into()), clients).get(None).unwrap();
    let server = async {
        let (mut socket, _) = listener.accept().await.unwrap();
        let mut buffer = [0; 4096];
        assert!(socket.read(&mut buffer).await.unwrap() > 0);
        let event = format!("data: {}\n\n", chunk(json!({"content": "Hi"}), Value::Null));
        let head = "HTTP/1.1 200 OK\r\ncontent-type: text/event-stream\r\ntransfer-encoding: chunked\r\n\r\n";
        let answer = format!("{head}{:x}\r\n{event}\r\n", event.len());
        socket.write_all(answer.as_bytes()).await.unwrap();
        // Until the other side hangs up.
        while socket.read(&mut buffer).await.is_ok_and(|read| read > 0) {}
    };
    let client = async {
        let request = ChatRequest { messages: vec![ChatMessage::new(ChatRole::User, "Hi")], ..Default::default() };
        let mut events = llm.chat_stream(request).await.unwrap();
        assert!(matches!(events.next().await, Some(Ok(ChatEvent::Text(text))) if text == "Hi"));
    };
    tokio::time::timeout(std::time::Duration::from_secs(20), futures::future::join(server, client)).await.unwrap();
}
