//! What a child process that runs user or agent code inherits from carrier.

use std::collections::BTreeMap;

use crate::mask::is_secret_name;

const ALLOWED: [&str; 31] = [
    "PATH",
    "HOME",
    "USER",
    "LOGNAME",
    "SHELL",
    "LANG",
    "LANGUAGE",
    "TZ",
    "TMPDIR",
    "TEMP",
    "TMP",
    "TERM",
    "PYTHONUNBUFFERED",
    "PYTHONIOENCODING",
    "SSL_CERT_FILE",
    "SSL_CERT_DIR",
    "REQUESTS_CA_BUNDLE",
    "NODE_EXTRA_CA_CERTS",
    "HTTP_PROXY",
    "HTTPS_PROXY",
    "NO_PROXY",
    "http_proxy",
    "https_proxy",
    "no_proxy",
    "NODE_PATH",
    "NODE_ENV",
    "NODE_OPTIONS",
    // Windows processes do not start without these.
    "SystemRoot",
    "SYSTEMROOT",
    "PATHEXT",
    "COMSPEC",
];

/// Allow-listed basics of `environ` plus `extra`. Everything else, the
/// database URI and every key and token above all, stays behind; a child that
/// needs a credential is given it in `extra`.
pub fn child_env(
    environ: impl IntoIterator<Item = (String, String)>,
    extra: impl IntoIterator<Item = (String, String)>,
) -> BTreeMap<String, String> {
    let mut env: BTreeMap<String, String> = environ
        .into_iter()
        .filter(|(k, _)| (ALLOWED.contains(&k.as_str()) || k.starts_with("LC_")) && !is_secret_name(k))
        .collect();
    env.extend(extra);
    env
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn leaves_credentials_behind() {
        let vars =
            |items: &[(&str, &str)]| items.iter().map(|(k, v)| ((*k).to_owned(), (*v).to_owned())).collect::<Vec<_>>();
        let env = child_env(
            vars(&[("PATH", "/bin"), ("LC_ALL", "C"), ("MONGODB_URI", "x"), ("A_TOKEN", "x"), ("LC_TOKEN", "x")]),
            vars(&[("MY_TOKEN", "given")]),
        );
        assert_eq!(env.keys().collect::<Vec<_>>(), ["LC_ALL", "MY_TOKEN", "PATH"]);
    }
}
