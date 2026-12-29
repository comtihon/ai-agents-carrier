//! What counts as a credential in a definition. The samples are made up, and
//! put together here so that no scanner takes this file for a leak.

use super::super::leak::find;
use super::*;

fn at(document: Value) -> Option<String> {
    find(document.as_object().unwrap())
}

#[test]
fn finds_credentials_and_names_the_place() {
    let value = ["s3cr", "3tV4lue"].concat();
    for (document, place) in [
        (json!({"steps": [{"config": {"api_key": value}}]}), "steps[0].config.api_key"),
        (json!({"headers": {"Authorization": format!("Bearer {value}")}}), "headers.Authorization"),
        (json!({"env": {"DB_PASSWORD": value}}), "env.DB_PASSWORD"),
        (json!({"code": format!("a = 1\n\nTOKEN = \"{value}\"\n")}), "code, line 3"),
        (json!({"code": format!("call(api_key='{value}')")}), "code"),
        (json!({"code": format!("h = {{\"Authorization\": \"Bearer {value}\"}}")}), "code"),
        (json!({"url": format!("https://example.com/?page=&token={value}")}), "url"),
        (json!({"text": (["glp", "at-", &"a1".repeat(12)].concat())}), "text"),
        (json!({"text": (["-----BEGIN ", "PRIVATE KEY-----"].concat())}), "text"),
    ] {
        let found = at(document.clone());
        assert_eq!(found.as_deref(), Some(place), "{document}");
        assert!(!found.unwrap().contains(&value));
    }
}

#[test]
fn leaves_references_alone() {
    for document in [
        json!({"api_key": "{{ config.api_key }}"}),
        json!({"token": "${GITHUB_TOKEN}"}),
        json!({"secret": "GITHUB_TOKEN"}),
        json!({"password_field": "the password goes here, see the documentation"}),
        json!({"credentials": "from_config"}),
        json!({"max_tokens": 4096, "tokens": "12 per minute"}),
        json!({"code": "token = os.environ['GITHUB_TOKEN']\nkey = config[\"api_key\"]\n"}),
        json!({"code": "headers = {'Authorization': f'Bearer {token}'}"}),
        json!({"code": "password = ''\nsecret = \"my-secret-name\"\n"}),
        json!({"prompt": "Never print a token: say 'token: hidden' instead."}),
        json!({"url": "https://example.com/callback?token={{ token }}"}),
        json!({"url": "https://example.com/?key={{ key }}&token=${TOKEN}&page=2"}),
        json!({"code": "get('https://example.com/?key=' + key)\nget(f'https://example.com/?token={token}')"}),
        json!({"code": "client(token=token, api_key=config.key, password=os.getenv('DB_PASSWORD'))"}),
    ] {
        assert_eq!(at(document.clone()), None, "{document}");
    }
}
