use carrier_core::json;

use super::*;
use crate::testing::{credentials, FakeVault};

fn bearer(value: Value) -> DataSourceAuth {
    serde_json::from_value(value).unwrap()
}

#[tokio::test]
async fn config_keys_are_inlined_only_for_their_hosts() {
    let creds = credentials(SecretStorage::Plaintext);
    let raw = json!({"type": "bearer", "from_config": "CRM_TOKEN"});
    let auth = creds.accept(&raw, "https://api.crm.example/v1", None).await.unwrap();
    assert_eq!(serde_json::to_value(&auth).unwrap()["token"], "sk-unit-test-crm");
    assert_eq!(auth.secret().unwrap().refs.from_config, None);

    for (raw, url, expected) in [
        (raw, "https://attacker.example", "'CRM_TOKEN' may only be sent to crm.example, not to attacker.example"),
        (
            json!({"type": "bearer", "from_config": "UNBOUND"}),
            "https://x.example",
            "'UNBOUND' is not bound to any host",
        ),
        (
            json!({"type": "bearer", "from_config": "NOPE"}),
            "https://x.example",
            "config key 'NOPE' is not set on this backend",
        ),
        (json!({"type": "bearer", "from_config": " "}), "https://x.example", "auth.from_config must name a config key"),
        (
            json!({"type": "none", "from_config": "CRM_TOKEN"}),
            "https://x.example",
            "auth type 'none' has no secret that can come from config",
        ),
        (
            json!({"type": "bearer", "token": "********"}),
            "https://x.example",
            "auth.token must be a real secret value, not '********'",
        ),
        (
            json!({"type": "bearer", "secret_ref": "crm"}),
            "https://crm.example",
            "auth.secret_ref needs DATASOURCE_SECRET_STORAGE=protected",
        ),
        (
            json!({"type": "google", "impersonate_subject": "other@x.example"}),
            "https://sheets.googleapis.com",
            "auth.impersonate_subject must be 'sheets@unit.example'",
        ),
    ] {
        let error = creds.accept(&raw, url, None).await.unwrap_err();
        assert!(matches!(&error, Error::Invalid(m) if m.contains(expected)), "{raw}: {error}");
    }
}

#[tokio::test]
async fn a_caller_cannot_choose_the_binding_or_a_ciphertext() {
    let creds = credentials(SecretStorage::Plaintext);
    let raw = json!({"type": "bearer", "token": "sk-unit-test", "bound_host": "evil.example", "secret_enc": "kms1:x"});
    let auth = creds.accept(&raw, "https://a.example", None).await.unwrap();
    assert_eq!(auth.secret().unwrap().refs, &SecretRefs::default());
}

#[tokio::test]
async fn the_placeholder_keeps_the_stored_secret_and_its_host() {
    let creds = credentials(SecretStorage::Plaintext);
    let stored = bearer(json!({"type": "bearer", "token": "sk-unit-test-1", "bound_host": "a.example"}));
    let raw = json!({"type": "bearer", "token": "********"});
    let mut kept = creds.accept(&raw, "https://attacker.example", Some(&stored)).await.unwrap();
    assert_eq!(kept, stored);
    creds.protect(&mut kept, "https://attacker.example").await.unwrap();
    let refused = creds.attach(&kept, "https://attacker.example/x").await.err().unwrap();
    assert!(matches!(refused, Error::Forbidden(m) if m.contains("was entered for a.example")));
    assert!(creds
        .accept(&json!({"type": "header", "header_name": "X", "value": "********"}), "https://a.example", Some(&stored))
        .await
        .is_err());
}

#[tokio::test]
async fn protected_storage_never_keeps_a_usable_secret() {
    let creds = credentials(SecretStorage::Protected);
    let url = "https://api.crm.example";
    let mut typed = creds.accept(&json!({"type": "bearer", "token": "sk-unit-test-typed"}), url, None).await.unwrap();
    creds.protect(&mut typed, url).await.unwrap();
    let slot = typed.secret().unwrap();
    assert_eq!(slot.value, "");
    assert_eq!(
        slot.refs.secret_enc.as_deref(),
        Some(FakeVault::sealed("sk-unit-test-typed", "carrier-ds:api.crm.example").as_str())
    );
    assert_eq!(creds.attach(&typed, url).await.unwrap().header.unwrap().1, "Bearer sk-unit-test-typed");

    for raw in
        [json!({"type": "bearer", "from_config": "CRM_TOKEN"}), json!({"type": "bearer", "secret_ref": "crm-ref"})]
    {
        let mut auth = creds.accept(&raw, url, None).await.unwrap();
        creds.protect(&mut auth, url).await.unwrap();
        assert_eq!(auth.secret().unwrap().value, "");
        assert_eq!(creds.attach(&auth, url).await.unwrap().header.unwrap().1, "Bearer sk-unit-test-crm");
        // Rewriting the stored host does not help: the operator's binding is checked per request.
        auth.secret_mut().unwrap().1.bound_host = None;
        assert!(creds.attach(&auth, "https://attacker.example").await.is_err());
    }
}

#[tokio::test]
async fn every_kind_is_attached_where_it_belongs() {
    let creds = credentials(SecretStorage::Plaintext);
    let url = "https://api.crm.example/x";
    for (auth, header, query) in [
        (json!({"type": "none"}), None, None),
        (json!({"type": "bearer", "token": "sk-unit-test-b"}), Some(("Authorization", "Bearer sk-unit-test-b")), None),
        (json!({"type": "basic", "username": "u", "password": "p"}), Some(("Authorization", "Basic dTpw")), None),
        (
            json!({"type": "header", "header_name": "X-Key", "value": "sk-unit-test-h"}),
            Some(("X-Key", "sk-unit-test-h")),
            None,
        ),
        (
            json!({"type": "query", "param_name": "key", "value": "sk-unit-test-q"}),
            None,
            Some(("key", "sk-unit-test-q")),
        ),
        (json!({"type": "service_identity", "identity": "crm"}), Some(("Authorization", "Bearer identity:crm")), None),
        (json!({"type": "service_identity"}), Some(("Authorization", "Bearer identity:default")), None),
    ] {
        let attached = creds.attach(&bearer(auth), url).await.unwrap();
        let own = |pair: Option<(&str, &str)>| pair.map(|(k, v)| (k.to_owned(), v.to_owned()));
        assert_eq!((attached.header, attached.query), (own(header), own(query)));
    }
}

#[tokio::test]
async fn minted_tokens_stay_on_their_hosts_and_scopes() {
    let creds = credentials(SecretStorage::Plaintext);
    let google = bearer(json!({"type": "google", "scopes": [DRIVE_METADATA_SCOPE, "https://mail.google.com/"]}));
    let attached = creds.attach(&google, "https://sheets.googleapis.com/v4").await.unwrap();
    assert_eq!(attached.header.unwrap().1, format!("Bearer workspace:{DRIVE_METADATA_SCOPE}"));
    assert!(creds.attach(&google, "https://attacker.example").await.is_err());
    let identity = bearer(json!({"type": "service_identity"}));
    assert!(creds.attach(&identity, "https://attacker.example").await.is_err());
}
