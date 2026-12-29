use std::sync::Mutex;

use async_trait::async_trait;
use carrier_core::ports::{ChatResponse, Usage};

use super::*;

fn script(id: &str, name: &str, description: &str, code: &str) -> ScriptDefinition {
    ScriptDefinition {
        id: id.into(),
        name: name.into(),
        description: Some(description.into()),
        code: code.into(),
        ..ScriptDefinition::default()
    }
}

fn shelf() -> Vec<ScriptDefinition> {
    vec![
        script("tidy", "Tidy", "Sorts rows", "import csv\nrows = load_invoices()\n"),
        script("invoices", "Invoices", "Sums what is open", "total = 0"),
        script("mail", "Mail", "Sends invoices", "send()"),
    ]
}

#[test]
fn every_word_has_to_be_somewhere_and_names_come_first() {
    let ids = |query: &str| -> Vec<String> { search(shelf(), query).into_iter().map(|(s, _)| s.id).collect() };
    assert_eq!(ids("invoices"), ["invoices", "mail", "tidy"]);
    assert_eq!(ids("INVOICES rows"), ["tidy"]);
    assert_eq!(ids("nothing"), Vec::<String>::new());
    assert_eq!(ids("  "), ["tidy", "invoices", "mail"]);
    let found = search(shelf(), "invoices").pop().unwrap().1.unwrap();
    assert_eq!(found, Match { fields: vec!["code"], line: Some(2), excerpt: "rows = load_invoices()".into() });
}

struct Says(&'static str, Mutex<Vec<ChatRequest>>);

#[async_trait]
impl Llm for Says {
    async fn chat(&self, request: ChatRequest) -> Result<ChatResponse> {
        self.1.lock().unwrap().push(request);
        let message = ChatMessage::new(ChatRole::Assistant, self.0);
        Ok(ChatResponse { message, usage: Usage::default(), model: "m".into() })
    }
}

fn asks(text: &str) -> Vec<Turn> {
    vec![Turn { role: TurnRole::User, content: text.into() }]
}

#[tokio::test]
async fn a_model_can_only_name_scripts_it_was_given() {
    let answer = r#"```json
{"answer": "Two.", "scripts": [{"id": "mail", "why": "sends"}, {"id": "secret"}, {"id": "mail"}]}
```"#;
    let llm = Says(answer, Mutex::default());
    let found = ask(&llm, Some("small".into()), shelf(), &asks("who sends invoices?")).await.unwrap();
    assert_eq!(found.answer, "Two.");
    assert_eq!(found.scripts.iter().map(|(s, why)| (&*s.id, &**why)).collect::<Vec<_>>(), [("mail", "sends")]);
    let request = llm.1.lock().unwrap().pop().unwrap();
    assert_eq!((request.model.as_deref(), request.messages.len()), (Some("small"), 2));
    assert!(request.messages[0].content.contains("load_invoices"));
}

#[tokio::test]
async fn prose_is_an_answer_and_no_question_is_none() {
    let llm = Says("There is none.", Mutex::default());
    let found = ask(&llm, None, shelf(), &asks("x")).await.unwrap();
    assert_eq!((found.answer.as_str(), found.scripts.len()), ("There is none.", 0));
    assert!(matches!(ask(&llm, None, shelf(), &[]).await, Err(Error::Invalid(_))));
}

#[test]
fn a_large_library_is_cut_to_what_fits() {
    let many: Vec<_> = (0..300).map(|i| script(&format!("s{i}"), "n", "d", &"x".repeat(5_000))).collect();
    let mut many = many;
    many.push(script("wanted", "Payroll", "d", "y"));
    let text = library(&many, "payroll please");
    assert!(text.len() <= LIBRARY_CHARS && text.starts_with(r#"{"id":"wanted""#), "{}", text.len());
}
