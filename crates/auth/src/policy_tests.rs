use super::*;
use carrier_core::json;

const CUSTOMER_ROLES: [&str; 3] = ["CLIENT", "CLIENT_ADMIN", "ORG_USER_MANAGER"];

fn names(names: &[&str]) -> Vec<String> {
    names.iter().map(|n| (*n).to_owned()).collect()
}

fn roles(roles: &[&str]) -> BTreeSet<String> {
    names(roles).into_iter().collect()
}

fn config() -> PolicyConfig {
    PolicyConfig {
        enforce: true,
        access: names(&[" STAFF ", ""]),
        read: names(&["STAFF"]),
        write: names(&["AUTHOR"]),
        delete: names(&["OWNER"]),
        admin: names(&["PLATFORM_ADMIN"]),
        deny: names(&CUSTOMER_ROLES),
        ..PolicyConfig::default()
    }
}

#[test]
fn roles_are_read_from_every_shape_of_claim() {
    let project = |id: &str| format!("urn:zitadel:iam:org:project:{id}:roles");
    for (claims, id, expected) in [
        (json!({"roles": ["STAFF", "AUTHOR"]}), None, roles(&["STAFF", "AUTHOR"])),
        (json!({"roles": {"STAFF": {"orgid": "x"}, "AUTHOR": {}}}), None, roles(&["STAFF", "AUTHOR"])),
        (json!({"roles": "STAFF AUTHOR"}), None, roles(&["STAFF", "AUTHOR"])),
        (json!({project("1"): {"SERVICE": {}}}), Some("1"), roles(&["SERVICE"])),
        (json!({project("9"): ["STAFF"]}), None, roles(&["STAFF"])),
        (json!({"roles": ["FLAT"], project("1"): ["PROJECT"]}), Some("1"), roles(&["FLAT"])),
        (json!({project("1"): ["OWN"], project("2"): ["OTHER"]}), Some("1"), roles(&["OWN"])),
        (json!({}), None, roles(&[])),
        (json!({"roles": null}), None, roles(&[])),
        (json!({"roles": 42}), None, roles(&[])),
        (json!({"roles": [1, null]}), None, roles(&[])),
        (json!({"sub": "u", "email": "a@b.c"}), None, roles(&[])),
    ] {
        let policy = AuthorizationPolicy::new(&PolicyConfig { project_id: id.map(str::to_owned), ..config() });
        assert_eq!(policy.roles_of(claims.as_object().unwrap()), expected, "{claims}");
    }
}

#[test]
fn permissions_follow_roles_behind_the_access_gate() {
    use Permission::{Access, Admin, Read, SuperAdmin, Write};
    let cases: [(&[&str], &[Permission]); 9] = [
        (&["CUSTOMER_VIEWER"], &[]),
        (&["AUTHOR"], &[]),
        (&[], &[]),
        (&["STAFF"], &[Access, Read]),
        (&["STAFF", "AUTHOR"], &[Access, Read, Write]),
        (&["STAFF", "PLATFORM_ADMIN"], &[Access, Read, Admin, SuperAdmin]),
        (&["STAFF", "AUTHOR", "OWNER", "PLATFORM_ADMIN"], &ALL),
        (&["STAFF", "PLATFORM_ADMIN", "CLIENT"], &[]),
        (&["CLIENT_ADMIN"], &[]),
    ];
    let enforced = AuthorizationPolicy::new(&config());
    let shadow = AuthorizationPolicy::new(&PolicyConfig { enforce: false, ..config() });
    for (held, expected) in cases {
        let expected: BTreeSet<_> = expected.iter().copied().collect();
        let verdict = enforced.evaluate(&roles(held));
        assert_eq!(verdict, Verdict { permissions: expected.clone(), strict: expected.clone() }, "{held:?}");
        // Shadow mode admits everyone and predicts what enforcing would do.
        let verdict = shadow.evaluate(&roles(held));
        assert_eq!(verdict, Verdict { permissions: ALL.into(), strict: expected }, "{held:?}");
    }
}

#[test]
fn enforcing_without_access_roles_rejects_everyone() {
    let policy = AuthorizationPolicy::new(&PolicyConfig { access: vec![], ..config() });
    assert!(policy.evaluate(&roles(&["STAFF", "PLATFORM_ADMIN"])).permissions.is_empty());
}

#[test]
fn a_denied_role_on_an_allow_list_still_denies() {
    let policy = AuthorizationPolicy::new(&PolicyConfig { access: names(&["CLIENT"]), ..config() });
    assert!(policy.evaluate(&roles(&["CLIENT"])).permissions.is_empty());
    assert_eq!(policy.denied(&roles(&["CLIENT", "STAFF"])), roles(&["CLIENT"]));
}

/// Also in shadow mode, where everybody may do everything else.
#[test]
fn chat_sessions_take_a_listed_role() {
    for enforce in [true, false] {
        let policy = PolicyConfig { enforce, chat_sessions: names(&["DEV", "CLIENT"]), ..config() };
        let policy = AuthorizationPolicy::new(&policy);
        let may = |held: &[&str]| policy.evaluate(&roles(held)).permissions.contains(&Permission::ChatSessions);
        assert!(may(&["STAFF", "AUTHOR", "OWNER", "DEV"]));
        assert!(!may(&["STAFF", "AUTHOR", "OWNER", "PLATFORM_ADMIN"]));
        assert!(!may(&["STAFF", "AUTHOR", "OWNER", "DEV", "CLIENT"]));
        for lacking in [["STAFF", "AUTHOR", "DEV"], ["STAFF", "OWNER", "DEV"]] {
            assert_eq!(may(&lacking), !enforce, "a shell can write and delete");
            assert!(!policy.evaluate(&roles(&lacking)).strict.contains(&Permission::ChatSessions));
        }
        assert_eq!(may(&["DEV"]), !enforce, "without access there is nothing");
        assert!(!policy.api_key_caller().has(Permission::ChatSessions));
    }
}

#[test]
fn super_admin_can_be_a_role_of_its_own() {
    let policy = AuthorizationPolicy::new(&PolicyConfig { super_admin: names(&["ROOT"]), ..config() });
    let strict = |held: &[&str]| policy.evaluate(&roles(held)).strict;
    assert!(!strict(&["STAFF", "PLATFORM_ADMIN"]).contains(&Permission::SuperAdmin));
    assert!(strict(&["STAFF", "ROOT"]).contains(&Permission::SuperAdmin));
}

#[test]
fn the_api_key_never_administrates() {
    for enforce in [true, false] {
        let caller = AuthorizationPolicy::new(&PolicyConfig { enforce, ..config() }).api_key_caller();
        for permission in ALL {
            assert_eq!(caller.has(permission), permission < Permission::Admin, "{permission:?}");
        }
    }
}

#[test]
fn a_method_needs_its_permission() {
    for (method, permission) in [
        ("GET", Permission::Read),
        ("get", Permission::Read),
        ("HEAD", Permission::Read),
        ("OPTIONS", Permission::Read),
        ("POST", Permission::Write),
        ("PUT", Permission::Write),
        ("PATCH", Permission::Write),
        ("DELETE", Permission::Delete),
        ("TRACE", Permission::Write),
    ] {
        assert_eq!(permission_for_method(method), permission, "{method}");
    }
}

#[test]
fn storing_generated_code_needs_an_administrator() {
    let key = AuthorizationPolicy::new(&config()).api_key_caller();
    let error = require_generated_code(&key, "a generated transform").unwrap_err();
    assert!(matches!(&error, Error::Forbidden(m) if m.starts_with("Storing a generated transform requires admin")));
    require_generated_code(&Caller::System, "x").unwrap();
}
