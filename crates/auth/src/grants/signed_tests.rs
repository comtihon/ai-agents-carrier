use super::*;
use crate::testing::vectors;
use carrier_core::json;

const HOUR: Duration = Duration::from_secs(3600);

fn sign(prefix: &str, payload: &Value, key: &str) -> String {
    let body = jws::encode(payload.to_string());
    format!("{prefix}.{body}.{}", jws::encode(jws::hmac_sha256(key.as_bytes(), body.as_bytes())))
}

fn crm() -> DatasourceGrant {
    DatasourceGrant {
        envelope: Envelope { run_id: "run-ü".into(), agent_id: "a".into(), ..Envelope::default() },
        grants: BTreeMap::from([("crm".into(), vec!["list".into(), "get".into()])]),
    }
}

#[test]
fn tokens_equal_those_of_the_python_implementation() {
    let vectors = vectors();
    let text = |name: &str| vectors[name].as_str().unwrap().to_owned();
    fn check<G: SignedGrant>(token: &str) -> G {
        let grant = G::verify(token, Some("key")).unwrap();
        let again = G::verify(token, Some("key")).unwrap();
        assert_eq!(again.mint(Some("key"), HOUR).as_deref(), Some(token));
        grant
    }

    let grant: DatasourceGrant = check(&text("datasource"));
    assert_eq!((grant.envelope.run_id.as_str(), &grant.grants), ("run-ü", &crm().grants));
    assert_eq!(Value::from(grant.envelope.cnf), json!({"kind": "runner", "runners": {"r1": "thumb"}}));

    let grant: BrainGrant = check(&text("brain"));
    assert_eq!((grant.access, grant.team_id.as_str()), (GrantedBrain::Write, "t"));
    assert_eq!(grant.write_prefixes, ["a/b/"]);

    let grant: CallbackGrant = check(&text("callback"));
    assert!(grant.allows("r", CallbackKind::Output));
    assert!(!grant.allows("r", CallbackKind::Question), "only the kinds listed");
    assert!(!grant.allows("other", CallbackKind::Output), "only its own run");
}

#[test]
fn a_minted_grant_verifies_until_it_expires() {
    let token = crm().mint(Some(" key "), HOUR).unwrap();
    let grant = DatasourceGrant::verify(&token, Some("key")).unwrap();
    let left = grant.envelope.expires_at - Utc::now().timestamp();
    assert!((3590..=3600).contains(&left), "{left}");
    assert!(grant.allows("crm", "list"));
    assert!(!grant.allows("crm", "delete"));
    assert!(!grant.allows("other", "list"));
}

#[test]
fn nothing_is_minted_or_verified_without_a_key() {
    let token = crm().mint(Some("key"), HOUR).unwrap();
    for key in [None, Some(""), Some("  ")] {
        assert_eq!(crm().mint(key, HOUR), None);
        assert_eq!(DatasourceGrant::verify(&token, key), None);
    }
    // Not even one signed with the empty key.
    let far = Utc::now().timestamp() + 1000;
    assert_eq!(DatasourceGrant::verify(&sign("dsg1", &json!({"expires_at": far, "grants": {}}), ""), Some("")), None);
}

#[test]
fn whatever_cannot_be_vouched_for_is_refused() {
    let token = crm().mint(Some("key"), HOUR).unwrap();
    let parts: Vec<_> = token.split('.').collect();
    let far = Utc::now().timestamp() + 1000;
    let widened = jws::encode(json!({"version": 1, "expires_at": far, "grants": {"crm": ["delete"]}}).to_string());
    let cases = [
        ("another key", crm().mint(Some("other"), HOUR).unwrap()),
        ("tampered", format!("dsg1.{widened}.{}", parts[2])),
        ("self-signed", sign("dsg1", &json!({"expires_at": far, "grants": {}}), "mine")),
        ("no signature", format!("dsg1.{}.", parts[1])),
        ("no body", format!("dsg1..{}", parts[2])),
        ("non-ASCII signature", format!("dsg1.{}.ÿþ", parts[1])),
        ("another kind", token.replacen("dsg1", "brg1", 1)),
        ("expired", sign("dsg1", &json!({"expires_at": Utc::now().timestamp() - 1, "grants": {}}), "key")),
        ("no expiry", sign("dsg1", &json!({"version": 1, "grants": {}}), "key")),
        ("later version", sign("dsg1", &json!({"version": 2, "expires_at": far, "grants": {}}), "key")),
        ("not an object", sign("dsg1", &json!([1]), "key")),
        ("wrong types", sign("dsg1", &json!({"expires_at": far, "grants": "all"}), "key")),
        ("empty", String::new()),
        ("junk", "junk".into()),
        ("too many parts", format!("{token}.x")),
    ];
    for (why, token) in cases {
        assert_eq!(DatasourceGrant::verify(&token, Some("key")), None, "{why}");
    }
    let valid = sign("dsg1", &json!({"expires_at": far, "grants": {}}), "key");
    assert!(DatasourceGrant::verify(&valid, Some("key")).unwrap().is_empty(), "an empty grant allows nothing");
}

#[test]
fn one_kind_never_passes_as_another() {
    let token = CallbackGrant::default().mint(Some("key"), HOUR).unwrap();
    assert!(CallbackGrant::looks_like(&token));
    assert!(!DatasourceGrant::looks_like(&token) && !BrainGrant::looks_like(&token));
    assert_eq!(BrainGrant::verify(&token, Some("key")), None);
    assert!(!DatasourceGrant::looks_like("dsg1x.a.b"));
}

#[test]
fn a_relabelled_token_is_refused() {
    // The signature does not cover the prefix and all kinds may share a key.
    let tokens = [
        crm().mint(Some("key"), HOUR).unwrap(),
        BrainGrant::default().mint(Some("key"), HOUR).unwrap(),
        CallbackGrant::default().mint(Some("key"), HOUR).unwrap(),
    ];
    for token in &tokens {
        let rest = &token[4..];
        let accepted = [
            DatasourceGrant::verify(&format!("dsg1{rest}"), Some("key")).map(|_| "dsg1"),
            BrainGrant::verify(&format!("brg1{rest}"), Some("key")).map(|_| "brg1"),
            CallbackGrant::verify(&format!("cbg1{rest}"), Some("key")).map(|_| "cbg1"),
        ];
        assert_eq!(accepted.into_iter().flatten().collect::<Vec<_>>(), [&token[..4]]);
    }
}
