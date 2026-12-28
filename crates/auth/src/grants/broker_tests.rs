use super::*;
use crate::testing::{joined, vectors};
use async_trait::async_trait;
use carrier_store::MemoryStore;

fn authority(store: &MemoryStore, key: &str) -> GrantAuthority {
    GrantAuthority::new(Some(GrantKey::Hmac(key.into())), Duration::from_secs(3600), Arc::new(store.repository()))
}

fn grant() -> AgentGrant {
    AgentGrant {
        run_id: "r".into(),
        scope: "r:s:1".into(),
        mcp: BTreeMap::from([("github".into(), vec!["get_*".into()])]),
        llm: BTreeMap::from([("anthropic".into(), vec!["claude-*".into()])]),
        ..AgentGrant::default()
    }
}

async fn refusal(authority: &GrantAuthority, token: &str) -> String {
    match authority.verify(token).await {
        Err(Error::Unauthorized(why)) => why,
        other => panic!("{other:?}"),
    }
}

#[tokio::test]
async fn verifies_a_grant_of_the_python_implementation() {
    let store = MemoryStore::new();
    let grant = authority(&store, "hmac-key").verify(&joined(&vectors()["agent"])).await.unwrap();
    assert_eq!((grant.v, grant.jti.as_str(), grant.scope.as_str()), (2, "j1", "r:s:1"));
    assert!(grant.tool_allowed("github", "get_file"));
    assert!(!grant.tool_allowed("github", "get_issue"), "a layer narrows");
    assert!(!grant.tool_allowed("slack", "get_file"));
    assert!(grant.model_allowed("anthropic", "claude-x"));
    assert!(!grant.model_allowed("anthropic", "gpt"));
    assert!(!grant.model_allowed("openai", "claude-x"));
}

#[tokio::test]
async fn minting_sets_version_and_caps_the_lifetime() {
    let store = MemoryStore::new();
    let authority = authority(&store, "k");
    let token = authority.mint(grant(), Some(Duration::from_secs(999_999))).await.unwrap();
    assert!(GrantAuthority::looks_like(&token));
    let verified = authority.verify(&token).await.unwrap();
    assert_eq!((verified.v, verified.exp - verified.iat), (1, 3600));
    assert!(!verified.jti.is_empty());

    let opts = BTreeMap::from([("github".to_owned(), serde_json::from_value(json!({"git_read": false})).unwrap())]);
    let token = authority.mint(AgentGrant { mcp_opts: opts, ..grant() }, None).await.unwrap();
    assert_eq!(authority.verify(&token).await.unwrap().v, 2);
}

#[tokio::test]
async fn refuses_what_is_not_a_valid_grant() {
    let store = MemoryStore::new();
    let own = authority(&store, "k");
    let sign = |typ: &str, claims: Value| {
        let input = jws::signing_input(&json!({"alg": "HS256", "typ": typ}), &claims);
        jws::attach(&input, &jws::hmac_sha256(b"k", input.as_bytes()))
    };
    let far = Utc::now().timestamp() + 1000;
    let unsigned = jws::signing_input(&json!({"alg": "none", "typ": TYP}), &json!({"iss": "carrier"}));
    let foreign = authority(&store, "other").mint(grant(), None).await.unwrap();
    for (token, why) in [
        ("junk".to_owned(), "not a grant"),
        (sign("JWT", json!({"iss": "carrier"})), "not a grant of this deployment"),
        (format!("{unsigned}."), "bad signature"),
        (foreign, "bad signature"),
        (sign(TYP, json!({"iss": "x", "v": 1, "jti": "j", "iat": 1, "exp": far})), "wrong issuer"),
        (sign(TYP, json!({"iss": "carrier", "v": 1, "jti": "j", "iat": 1, "exp": 2})), "expired"),
        (sign(TYP, json!({"iss": "carrier", "v": 1, "jti": "j", "iat": 1})), "expired"),
        (sign(TYP, json!({"iss": "carrier", "v": 3, "jti": "j", "iat": 1, "exp": far})), "unsupported grant version"),
        (sign(TYP, json!({"iss": "carrier", "v": 1, "jti": "j", "iat": 1, "exp": far, "mcp": []})), "schema"),
    ] {
        let refusal = refusal(&own, &token).await;
        assert!(refusal.contains(why), "{refusal} / {why}");
    }
}

#[tokio::test]
async fn a_deployment_without_a_key_grants_nothing() {
    let store = MemoryStore::new();
    for key in [None, Some(GrantKey::Hmac("  ".into()))] {
        let authority = GrantAuthority::new(key, Duration::from_secs(60), Arc::new(store.repository()));
        assert!(!authority.configured());
        assert!(matches!(authority.mint(grant(), None).await, Err(Error::Unavailable(_))));
        assert!(matches!(authority.verify("a.b.c").await, Err(Error::Unavailable(_))));
    }
}

#[tokio::test]
async fn a_revocation_ends_the_grants_of_an_attempt_or_a_run_on_every_replica() {
    let store = MemoryStore::new();
    let (here, there) = (authority(&store, "k"), authority(&store, "k"));
    let token = here.mint(grant(), None).await.unwrap();
    let retry = here.mint(AgentGrant { scope: "r:s:2".into(), ..grant() }, None).await.unwrap();
    here.revoke_scope("r:s:1").await.unwrap();
    assert_eq!(refusal(&here, &token).await, "grant revoked");
    assert_eq!(refusal(&there, &token).await, "grant revoked");
    here.verify(&retry).await.unwrap();
    here.revoke_run("r").await.unwrap();
    assert_eq!(refusal(&here, &retry).await, "grant revoked");
}

/// A store that is down.
struct Down;

#[async_trait]
impl Repository<GrantRevocation> for Down {
    async fn get(&self, _: &str) -> Result<Option<GrantRevocation>> {
        Err(Error::Unavailable("down".into()))
    }
    async fn list(&self) -> Result<Vec<GrantRevocation>> {
        Err(Error::Unavailable("down".into()))
    }
    async fn find(&self, _: Object) -> Result<Vec<GrantRevocation>> {
        Err(Error::Unavailable("down".into()))
    }
    async fn insert(&self, _: &GrantRevocation) -> Result<()> {
        Err(Error::Unavailable("down".into()))
    }
    async fn put(&self, _: &GrantRevocation) -> Result<()> {
        Err(Error::Unavailable("down".into()))
    }
    async fn replace_if(&self, _: &GrantRevocation, _: &str, _: &Value) -> Result<bool> {
        Err(Error::Unavailable("down".into()))
    }
    async fn delete(&self, _: &str) -> Result<bool> {
        Err(Error::Unavailable("down".into()))
    }
}

#[tokio::test]
async fn no_grant_passes_while_revocations_cannot_be_read() {
    let authority = GrantAuthority::new(Some(GrantKey::Hmac("k".into())), Duration::from_secs(60), Arc::new(Down));
    let token = authority.mint(grant(), None).await.unwrap();
    assert_eq!(refusal(&authority, &token).await, "grant revoked");
}
