use std::error::Error as StdError;
use std::fmt;
use std::net::{IpAddr, SocketAddr};
use std::sync::Arc;
use std::time::Duration;

use carrier_core::{Error, Result};
use futures_util::future::BoxFuture;
use reqwest::dns::{Addrs, Name, Resolve, Resolving};
use reqwest::header::{HeaderValue, CONTENT_LENGTH};
use reqwest::{redirect, Method};
use url::Url;

use crate::egress::EgressPolicy;
use crate::proxy::ProxyRules;

/// Transport settings of an [`HttpClient`]; per-request timeouts go on the
/// `RequestBuilder`.
#[derive(Debug, Clone)]
pub struct HttpOptions {
    pub connect_timeout: Duration,
    /// Longest silence between two reads. Streams may last longer than this,
    /// they just may not stall.
    pub read_timeout: Duration,
    /// Limit for a whole request, body included. `None`: no limit.
    pub timeout: Option<Duration>,
    /// Redirects to follow. 0, the default, returns the redirect response: a
    /// followed one carries every custom header, API keys too, to the new host.
    pub max_redirects: usize,
    /// PEM certificate of a private CA (the Kubernetes API server's).
    pub root_ca_pem: Option<Vec<u8>>,
}

impl Default for HttpOptions {
    fn default() -> Self {
        Self {
            connect_timeout: Duration::from_secs(10),
            read_timeout: Duration::from_secs(300),
            timeout: None,
            max_redirects: 0,
            root_ca_pem: None,
        }
    }
}

/// An HTTP client that refuses metadata servers and private addresses, also
/// after DNS resolution and on every redirect.
///
/// Name resolution happens inside the client: the addresses that were checked
/// are the ones connected to, so an answer that changes in between has no
/// effect.
#[derive(Clone)]
pub struct HttpClient {
    inner: reqwest::Client,
    guard: Option<Arc<Guard>>,
    /// See [`HttpClient::detoured`].
    #[cfg(any(test, feature = "test-server"))]
    detour: Option<Url>,
}

impl fmt::Debug for HttpClient {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        f.debug_struct("HttpClient").field("policy", &self.guard.as_ref().map(|g| &g.policy)).finish()
    }
}

impl HttpClient {
    pub fn new(policy: EgressPolicy) -> Result<Self> {
        Self::with_options(policy, HttpOptions::default())
    }

    pub fn with_options(policy: EgressPolicy, options: HttpOptions) -> Result<Self> {
        Self::guarded(policy, options, Arc::new(SystemLookup))
    }

    /// A client without the egress policy, for endpoints named by the
    /// deployment's configuration (identity provider, Kubernetes API, Google
    /// metadata server). Never use it for a URL that comes from a definition.
    ///
    /// Public hosts are reached through the proxy the environment names
    /// (`HTTPS_PROXY` and so on). Metadata servers and anything inside the
    /// cluster or a private network never are.
    pub fn trusted(options: HttpOptions) -> Result<Self> {
        Self::trusted_through(ProxyRules::from_lookup(|name| std::env::var(name).ok())?, options)
    }

    fn trusted_through(proxies: ProxyRules, options: HttpOptions) -> Result<Self> {
        let redirects = match options.max_redirects {
            // `limited(0)` would turn a redirect into an error.
            0 => redirect::Policy::none(),
            max => redirect::Policy::limited(max),
        };
        let inner = build(&options, |b| {
            // Also keeps reqwest from reading the environment itself.
            let direct = b.redirect(redirects).no_proxy();
            if proxies.is_empty() {
                return direct;
            }
            direct.proxy(reqwest::Proxy::custom(move |target| proxies.proxy_for(target)))
        })?;
        Ok(Self::of(inner, None))
    }

    pub(crate) fn guarded(policy: EgressPolicy, options: HttpOptions, lookup: Arc<dyn Lookup>) -> Result<Self> {
        let guard = Arc::new(Guard { policy, lookup });
        let on_redirect = Arc::clone(&guard);
        let max = options.max_redirects;
        let redirects = redirect::Policy::custom(move |attempt| {
            if max == 0 {
                return attempt.stop();
            }
            if attempt.previous().len() > max {
                return attempt.error(Refused(Error::Upstream(format!("more than {max} redirects"))));
            }
            // Names are checked by the resolver; it never sees literal addresses.
            match on_redirect.policy.check_url_text(attempt.url()) {
                Ok(()) => attempt.follow(),
                Err(e) => attempt.error(Refused(e)),
            }
        });
        // A proxy would resolve the name itself, behind the check's back.
        let inner = build(&options, |b| b.redirect(redirects).no_proxy().dns_resolver(Arc::clone(&guard)))?;
        Ok(Self::of(inner, Some(guard)))
    }

    fn of(inner: reqwest::Client, guard: Option<Arc<Guard>>) -> Self {
        Self {
            inner,
            guard,
            #[cfg(any(test, feature = "test-server"))]
            detour: None,
        }
    }

    /// For tests of definitions with the addresses they have in production: a
    /// guarded client that sends every request to `server`, one for
    /// `https://api.example.com/a` as `/api.example.com/a`. Every name counts
    /// as public, and none is looked up.
    #[cfg(any(test, feature = "test-server"))]
    pub fn detoured(server: &str) -> Result<Self> {
        struct Public;
        impl Lookup for Public {
            fn lookup(&self, _: String) -> BoxFuture<'static, std::io::Result<Vec<IpAddr>>> {
                Box::pin(async { Ok(vec![IpAddr::from([8, 8, 8, 8])]) })
            }
        }
        let server = Url::parse(server).map_err(Error::internal)?;
        let client = Self::guarded(EgressPolicy::default(), HttpOptions::default(), Arc::new(Public))?;
        Ok(Self { detour: Some(server), ..client })
    }

    /// Start building a request; execute it with [`Self::send`].
    pub fn request(&self, method: reqwest::Method, url: &str) -> reqwest::RequestBuilder {
        self.inner.request(method, url)
    }

    /// [`Error::Forbidden`] for a blocked target, [`Error::Unavailable`] when
    /// it cannot be reached. An HTTP error status is not an `Err`.
    pub async fn send(&self, request: reqwest::RequestBuilder) -> Result<reqwest::Response> {
        // Always sent by this client, whichever one the builder came from.
        let mut request = request.build().map_err(|e| Error::Invalid(format!("invalid request: {}", describe(&e))))?;
        state_empty_length(&mut request);
        if let Some(guard) = &self.guard {
            guard.policy.check_url_text(request.url())?;
        }
        #[cfg(any(test, feature = "test-server"))]
        if let Some(server) = &self.detour {
            let meant = request.url().clone();
            let url = request.url_mut();
            url.clone_from(server);
            url.set_path(&format!("/{}{}", meant.host_str().unwrap_or_default(), meant.path()));
            url.set_query(meant.query());
        }
        self.inner.execute(request).await.map_err(into_error)
    }

    /// Validate a URL up front, resolving its name. For a clear message when a
    /// definition is saved; [`Self::send`] checks again.
    pub async fn check_url(&self, url: &str) -> Result<()> {
        let Some(guard) = &self.guard else { return Ok(()) };
        let url = Url::parse(url).map_err(|e| Error::Invalid(format!("invalid URL: {e}")))?;
        guard.policy.check_url_text(&url)?;
        match url.host() {
            Some(url::Host::Domain(name)) => guard.resolve_checked(name).await.map(drop),
            _ => Ok(()),
        }
    }

    /// Why a data source's `base_url` can never be reached, if so. A templated
    /// URL and a name that does not resolve yet are left to request time.
    pub async fn definition_url_error(&self, base_url: &str) -> Option<String> {
        let url = base_url.trim();
        if url.is_empty() || url.contains('{') {
            return None;
        }
        match self.check_url(url).await {
            Err(Error::Forbidden(why)) => Some(format!("base_url refused by the egress policy: {why}")),
            _ => None,
        }
    }
}

/// An empty body gets no `Content-Length` by itself; some servers, Google's
/// among them, refuse a write without one (411).
fn state_empty_length(request: &mut reqwest::Request) {
    let writes = matches!(*request.method(), Method::POST | Method::PUT | Method::PATCH);
    let empty = request.body().is_none_or(|body| body.as_bytes().is_some_and(<[u8]>::is_empty));
    if writes && empty {
        request.headers_mut().entry(CONTENT_LENGTH).or_insert(HeaderValue::from_static("0"));
    }
}

fn build(
    options: &HttpOptions,
    configure: impl FnOnce(reqwest::ClientBuilder) -> reqwest::ClientBuilder,
) -> Result<reqwest::Client> {
    let mut builder =
        reqwest::Client::builder().connect_timeout(options.connect_timeout).read_timeout(options.read_timeout);
    if let Some(timeout) = options.timeout {
        builder = builder.timeout(timeout);
    }
    if let Some(pem) = &options.root_ca_pem {
        let certificate = reqwest::Certificate::from_pem(pem)
            .map_err(|e| Error::internal(format!("invalid CA certificate: {}", describe(&e))))?;
        builder = builder.add_root_certificate(certificate);
    }
    configure(builder).build().map_err(|e| Error::internal(describe(&e)))
}

/// Carries a refusal through reqwest's boxed errors.
#[derive(Debug)]
struct Refused(Error);

impl fmt::Display for Refused {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        self.0.fmt(f)
    }
}

impl StdError for Refused {}

fn chain(error: &reqwest::Error) -> impl Iterator<Item = &(dyn StdError + 'static)> {
    std::iter::successors(error.source(), |e: &&(dyn StdError + 'static)| (*e).source())
}

/// The error and its causes, without the URL: its query may hold a secret.
fn describe(error: &reqwest::Error) -> String {
    let mut parts = vec![if error.is_timeout() {
        "request timed out".to_owned()
    } else if error.is_connect() {
        "could not connect".to_owned()
    } else if error.is_builder() {
        "malformed request".to_owned()
    } else {
        "request failed".to_owned()
    }];
    // reqwest prints the URL only in its own Display, not in its sources.
    parts.extend(chain(error).filter(|e| !e.is::<reqwest::Error>()).map(ToString::to_string));
    parts.dedup();
    crate::mask::mask_text(&parts.join(": "))
}

fn into_error(error: reqwest::Error) -> Error {
    match chain(&error).find_map(|e| e.downcast_ref::<Refused>()) {
        Some(Refused(refusal)) => refusal.clone(),
        None => Error::Unavailable(describe(&error)),
    }
}

/// Turns a name into addresses.
pub(crate) trait Lookup: Send + Sync {
    fn lookup(&self, host: String) -> BoxFuture<'static, std::io::Result<Vec<IpAddr>>>;
}

struct SystemLookup;

impl Lookup for SystemLookup {
    fn lookup(&self, host: String) -> BoxFuture<'static, std::io::Result<Vec<IpAddr>>> {
        Box::pin(async move { Ok(tokio::net::lookup_host((host, 0)).await?.map(|a| a.ip()).collect()) })
    }
}

struct Guard {
    policy: EgressPolicy,
    lookup: Arc<dyn Lookup>,
}

impl Guard {
    async fn resolve_checked(&self, host: &str) -> Result<Vec<IpAddr>> {
        let unresolved = |why: String| Error::Unavailable(format!("could not resolve {host}: {why}"));
        let ips = self.lookup.lookup(host.to_owned()).await.map_err(|e| unresolved(e.to_string()))?;
        if ips.is_empty() {
            return Err(unresolved("no addresses".into()));
        }
        self.policy.check_all(&ips, host)?;
        Ok(ips)
    }
}

/// `Resolve` needs a type that owns itself for the length of the lookup.
impl Resolve for Guard {
    fn resolve(&self, name: Name) -> Resolving {
        let guard = Self { policy: self.policy.clone(), lookup: Arc::clone(&self.lookup) };
        Box::pin(async move {
            let ips = guard.resolve_checked(name.as_str()).await.map_err(Refused)?;
            // reqwest puts the URL's port in place of 0.
            Ok(Box::new(ips.into_iter().map(|ip| SocketAddr::new(ip, 0))) as Addrs)
        })
    }
}

#[cfg(test)]
mod tests {
    use std::collections::HashMap;
    use std::sync::Mutex;

    use tokio::io::{AsyncReadExt, AsyncWriteExt};
    use tokio::net::TcpListener;

    use super::*;

    /// Answers names from a table; each lookup consumes an answer until one is left.
    struct Table(Mutex<HashMap<&'static str, Vec<Vec<&'static str>>>>);

    impl Lookup for Table {
        fn lookup(&self, host: String) -> BoxFuture<'static, std::io::Result<Vec<IpAddr>>> {
            let answer = self.0.lock().unwrap().get_mut(host.as_str()).map(|answers| {
                if answers.len() > 1 {
                    answers.remove(0)
                } else {
                    answers[0].clone()
                }
            });
            Box::pin(async move {
                let ips = answer.ok_or_else(|| std::io::Error::other("unknown host"))?;
                Ok(ips.iter().map(|ip| ip.parse().unwrap()).collect())
            })
        }
    }

    fn client(table: &[(&'static str, &[&[&'static str]])], allowed: &[&str], max_redirects: usize) -> HttpClient {
        let table = table.iter().map(|(h, answers)| (*h, answers.iter().map(|a| a.to_vec()).collect())).collect();
        let policy = EgressPolicy { allowed_internal_hosts: allowed.iter().map(|h| (*h).to_owned()).collect() };
        HttpClient::guarded(
            policy,
            HttpOptions { max_redirects, ..HttpOptions::default() },
            Arc::new(Table(Mutex::new(table))),
        )
        .unwrap()
    }

    /// A server on loopback; returns its port and the request heads it saw.
    async fn server(response: &'static str) -> (u16, Arc<Mutex<Vec<String>>>) {
        let listener = TcpListener::bind("127.0.0.1:0").await.unwrap();
        let port = listener.local_addr().unwrap().port();
        let seen = Arc::new(Mutex::new(Vec::new()));
        let log = Arc::clone(&seen);
        tokio::spawn(async move {
            while let Ok((mut socket, _)) = listener.accept().await {
                let mut buffer = vec![0; 4096];
                let n = socket.read(&mut buffer).await.unwrap();
                log.lock().unwrap().push(String::from_utf8_lossy(&buffer[..n]).into_owned());
                socket.write_all(response.as_bytes()).await.unwrap();
            }
        });
        (port, seen)
    }

    #[tokio::test]
    async fn a_detour_keeps_the_rules_for_the_address_that_was_meant() {
        let (port, seen) = server("HTTP/1.1 200 OK\r\ncontent-length: 0\r\n\r\n").await;
        let client = HttpClient::detoured(&format!("http://127.0.0.1:{port}")).unwrap();
        let get = |url: &str| client.send(client.request(Method::GET, url));
        assert_eq!(get("https://api.example.com/a%20b?q=1%2B1").await.unwrap().status(), 200);
        assert!(seen.lock().unwrap()[0].starts_with("GET /api.example.com/a%20b?q=1%2B1 HTTP"), "{seen:?}");
        for internal in ["http://127.0.0.1/", "http://metadata.google.internal/"] {
            assert!(matches!(get(internal).await, Err(Error::Forbidden(_))), "{internal}");
        }
        assert_eq!(seen.lock().unwrap().len(), 1);
    }

    const OK: &str = "HTTP/1.1 200 OK\r\nContent-Length: 2\r\nConnection: close\r\n\r\nhi";

    async fn get(client: &HttpClient, url: &str) -> Result<reqwest::Response> {
        client.send(client.request(Method::GET, url)).await
    }

    #[tokio::test]
    async fn blocks_names_that_resolve_to_blocked_addresses() {
        let c = client(
            &[("evil.example", &[&["169.254.169.254"]]), ("rebind.example", &[&["93.184.216.34", "10.1.2.3"]])],
            &[],
            5,
        );
        for url in ["http://evil.example/", "https://rebind.example/", "http://127.0.0.1:1/", "http://metadata/"] {
            let refused = get(&c, url).await.unwrap_err();
            assert!(matches!(refused, Error::Forbidden(_)), "{url}: {refused:?}");
        }
        let unknown = get(&c, "http://nowhere.example/").await.unwrap_err();
        assert_eq!(unknown, Error::Unavailable("could not resolve nowhere.example: unknown host".into()));
    }

    #[tokio::test]
    async fn connects_to_the_checked_address_under_the_original_name() {
        let (port, seen) = server(OK).await;
        let c = client(&[("app.svc.local", &[&["127.0.0.1"]])], &["svc.local"], 0);
        let response = get(&c, &format!("http://app.svc.local:{port}/x?y=1")).await.unwrap();
        assert_eq!(response.text().await.unwrap(), "hi");
        let head = seen.lock().unwrap()[0].to_lowercase();
        assert!(head.starts_with("get /x?y=1 "), "{head}");
        assert!(head.contains(&format!("host: app.svc.local:{port}")), "{head}");
    }

    #[tokio::test]
    async fn a_second_lookup_is_checked_again() {
        let c = client(&[("flip.example", &[&["93.184.216.34"], &["10.0.0.1"]])], &[], 0);
        c.check_url("http://flip.example/").await.unwrap();
        assert!(matches!(get(&c, "http://flip.example/").await, Err(Error::Forbidden(_))));
    }

    #[tokio::test]
    async fn checks_every_redirect() {
        for (location, table) in [
            ("http://169.254.169.254/computeMetadata/v1/", "unused.example"),
            ("http://metadata.google.internal/", "unused.example"),
            ("http://evil.example/", "evil.example"),
        ] {
            let response: &'static str = Box::leak(
                format!("HTTP/1.1 302 Found\r\nLocation: {location}\r\nContent-Length: 0\r\nConnection: close\r\n\r\n")
                    .into_boxed_str(),
            );
            let (port, seen) = server(response).await;
            let hosts: &[(&'static str, &[&[&'static str]])] =
                &[("app.svc.local", &[&["127.0.0.1"]]), (table, &[&["10.0.0.9"]])];
            let url = format!("http://app.svc.local:{port}/");

            let following = client(hosts, &["svc.local"], 5);
            assert!(matches!(get(&following, &url).await, Err(Error::Forbidden(_))), "{location}");
            assert_eq!(seen.lock().unwrap().len(), 1);

            let not_following = client(hosts, &["svc.local"], 0);
            assert_eq!(get(&not_following, &url).await.unwrap().status(), 302);
        }
    }

    #[tokio::test]
    async fn a_builder_of_another_client_is_still_guarded() {
        let (port, seen) = server(OK).await;
        let guarded = client(&[], &[], 0);
        let foreign = reqwest::Client::new().get(format!("http://127.0.0.1:{port}/"));
        assert!(matches!(guarded.send(foreign).await, Err(Error::Forbidden(_))));
        assert!(seen.lock().unwrap().is_empty());
    }

    #[tokio::test]
    async fn without_redirects_the_response_itself_is_returned() {
        let (port, _) = server("HTTP/1.1 302 Found\r\nLocation: /x\r\nContent-Length: 0\r\n\r\n").await;
        let trusted = HttpClient::trusted(HttpOptions::default()).unwrap();
        assert_eq!(get(&trusted, &format!("http://127.0.0.1:{port}/")).await.unwrap().status(), 302);
    }

    #[tokio::test]
    async fn only_public_hosts_are_reached_through_the_proxy() {
        let (port, proxied) = server(OK).await;
        let (internal, direct) = server(
            "HTTP/1.1 302 Found\r\nLocation: http://idp.example/2\r\nContent-Length: 0\r\nConnection: close\r\n\r\n",
        )
        .await;
        let rules =
            ProxyRules::from_lookup(|name| (name == "HTTP_PROXY").then(|| format!("http://u:p@127.0.0.1:{port}")));
        let options = HttpOptions { max_redirects: 1, ..HttpOptions::default() };
        let c = HttpClient::trusted_through(rules.unwrap(), options).unwrap();

        get(&c, "http://idp.example/1").await.unwrap();
        let head = proxied.lock().unwrap()[0].clone();
        assert!(head.starts_with("GET http://idp.example/1 "), "{head}");
        assert!(head.to_lowercase().contains("proxy-authorization: basic dtpw"), "{head}");

        // Decided anew for the target of a redirect.
        get(&c, &format!("http://127.0.0.1:{internal}/token")).await.unwrap();
        let head = direct.lock().unwrap()[0].clone();
        assert!(head.starts_with("GET /token ") && !head.to_lowercase().contains("proxy-auth"), "{head}");
        assert_eq!(proxied.lock().unwrap().len(), 2);
    }

    /// Google's front ends answer 411 to a write without a length.
    #[tokio::test]
    async fn a_write_without_content_says_so() {
        let (port, seen) = server(OK).await;
        let c = HttpClient::trusted(HttpOptions::default()).unwrap();
        let url = format!("http://127.0.0.1:{port}/");
        let lengths = |head: String| head.to_lowercase().matches("content-length: 0\r\n").count();
        for method in [Method::POST, Method::PUT, Method::PATCH] {
            for request in [c.request(method.clone(), &url), c.request(method.clone(), &url).body("")] {
                c.send(request).await.unwrap();
                assert_eq!(lengths(seen.lock().unwrap().pop().unwrap()), 1, "{method}");
            }
        }
        c.send(c.request(Method::POST, &url).body("hi")).await.unwrap();
        assert!(seen.lock().unwrap().pop().unwrap().to_lowercase().contains("content-length: 2\r\n"));
        get(&c, &url).await.unwrap();
        assert_eq!(lengths(seen.lock().unwrap().pop().unwrap()), 0);
    }

    #[tokio::test]
    async fn errors_do_not_quote_the_url() {
        let c = HttpClient::trusted(HttpOptions::default()).unwrap();
        let error = get(&c, "http://127.0.0.1:1/?key=topsecretvalue").await.unwrap_err();
        assert!(matches!(error, Error::Unavailable(_)));
        assert!(!error.to_string().contains("topsecret"), "{error}");
    }

    #[tokio::test]
    async fn explains_unreachable_definitions() {
        let c = client(&[("evil.example", &[&["10.0.0.1"]]), ("ok.example", &[&["93.184.216.34"]])], &[], 0);
        let why = c.definition_url_error("http://evil.example/").await.unwrap();
        assert!(why.starts_with("base_url refused by the egress policy: "), "{why}");
        for url in ["", "https://{host}/", "http://later.example", "nonsense", "https://ok.example"] {
            assert_eq!(c.definition_url_error(url).await, None, "{url}");
        }
    }
}
