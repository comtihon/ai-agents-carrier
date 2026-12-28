//! Variables of earlier versions that nothing reads.

use crate::env::Vars;

/// The variable, and what a deployment that sets it should know. A name that
/// ends in `*` stands for all that begin so.
const UNUSED: &[(&str, &str)] = &[
    ("APP_NAME", "it was the title of the generated API page, which is gone"),
    ("ENVIRONMENT", "nothing depends on it; SENTRY_ENVIRONMENT names the environment of reported errors"),
    ("DEBUG", "RUST_LOG selects what is logged"),
    ("RUN_OWNERSHIP_ENABLED", "a run always has one owner"),
    ("RUN_ACQUIRE_WAIT_S", "a run is resumed by the replica that owns it, without waiting for another"),
    ("STREAM_GCS_PROJECT", "the bucket name alone identifies the bucket"),
    (
        "GOOGLE_APPLICATION_CREDENTIALS_JSON",
        "put the key into a file named by GOOGLE_APPLICATION_CREDENTIALS, or use the identity of the service",
    ),
    ("LLM_MODEL", "set default_model in LLM_INTEGRATIONS or the model of the step"),
    ("STATE_DIVERGENCE_PROBE", "there is only one copy of the state"),
    ("LANGCHAIN_*", "runs are not traced to LangSmith"),
];

/// One warning per variable that is set to something.
pub(super) fn warnings(vars: &Vars) -> Vec<String> {
    let reason = |name: &str| {
        let name = name.to_uppercase();
        let named = |unused: &str| match unused.strip_suffix('*') {
            Some(prefix) => name.starts_with(prefix),
            None => name == unused,
        };
        UNUSED.iter().find(|(unused, _)| named(unused)).map(|(_, why)| *why)
    };
    let set = vars.iter().filter(|(_, value)| !value.trim().is_empty());
    set.filter_map(|(name, _)| Some(format!("{name} has no effect: {}", reason(name)?))).collect()
}
