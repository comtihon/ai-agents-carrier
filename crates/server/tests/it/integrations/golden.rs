//! Regenerate the answers with `python/golden.py` after a change of the script.

use super::api;
use crate::golden::compare_script;

/// Places in answers that are not compared: request, pointer, why.
const DIFFERENT: &[(&str, &str, &str)] = &[
    ("github policy, default", "/revision", NEW),
    ("github policy, read", "/revision", NEW),
    ("github policy", "/detail", WORDING),
    ("github policy, bad rule", "/detail", WORDING),
    ("gbrain bad url", "/detail", WORDING),
    ("repo no url", "/detail", "two fields are missing, and another one is named first"),
    ("repo bad body", "/detail", WORDING),
    ("callback approve", "/status", GOES_ON),
    ("callback reject", "/status", GOES_ON),
];

const NEW: &str = "the Python app has no such field";
const WORDING: &str = "says the same without the names of Python types";
const GOES_ON: &str = "answered at once, not when the rest of the workflow is done";

#[tokio::test]
async fn answers_are_those_of_the_python_app() {
    let script = include_str!("../../fixtures/golden/integrations.json");
    let answers = include_str!("../../fixtures/golden/integrations_answers.json");
    let api = api(&[("OPENAI_API_KEY", "sk-unit-test-openai")]).await;
    compare_script(&api, script, answers, DIFFERENT).await;
}
