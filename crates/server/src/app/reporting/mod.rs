//! Carrier's own errors and request times, sent to a Sentry project
//! (`SENTRY_DSN`). Off without one.
//!
//! A report has what the log line has, masked by [`scrub`], and nothing else:
//! no headers, bodies, addresses or people.

mod scrub;

use std::borrow::Cow;
use std::cell::Cell;
use std::fmt;
use std::sync::{Arc, OnceLock};
use std::time::{Duration, SystemTime};

use carrier_config::settings::ErrorReporting;
use carrier_core::Object;
use sentry::protocol::{Context, Envelope, Event, SpanStatus, TraceContext, Transaction};
use sentry::transports::DefaultTransportFactory;
use sentry::types::Dsn;
use sentry::{Client, ClientOptions, Level, TransportFactory};
use tracing::field::{Field, Visit};
use tracing::Subscriber;
use tracing_subscriber::layer::{Context as LayerContext, Layer};

/// Logging starts before the settings are read, and the log cannot be handed
/// around: hence one per process.
static REPORTER: OnceLock<Reporter> = OnceLock::new();

/// Start reporting if the settings name a project. One that cannot be used is
/// a warning: reporting never stops carrier.
pub(super) fn install(settings: &ErrorReporting) {
    match Reporter::new(settings, Arc::new(DefaultTransportFactory)) {
        Ok(None) => {}
        Ok(Some(reporter)) => {
            if REPORTER.set(reporter).is_ok() {
                tracing::info!(environment = settings.environment, "errors are reported to Sentry");
            }
        }
        Err(why) => tracing::warn!("SENTRY_DSN {why}: errors are not reported"),
    }
}

/// The part of the log that reports errors, for [`install`] to switch on.
pub(crate) fn layer<S: Subscriber>() -> impl Layer<S> {
    Errors(&REPORTER)
}

/// Report one answered request, or the sampled part of them. `route` is the
/// pattern: real paths and queries carry single-use tokens.
pub(crate) fn request(method: &str, route: &str, status: u16, took: Duration) {
    if let Some(reporter) = REPORTER.get() {
        reporter.request(method, route, status, took);
    }
}

/// Send what is waiting. Blocks for two seconds at most.
pub(crate) fn finish() {
    if let Some(reporter) = REPORTER.get() {
        reporter.client.close(Some(Duration::from_secs(2)));
    }
}

struct Reporter {
    client: Client,
    traces_sample_rate: f32,
}

impl Reporter {
    /// `None` without a DSN; the error is what is wrong with it.
    fn new(settings: &ErrorReporting, transport: Arc<dyn TransportFactory>) -> Result<Option<Self>, &'static str> {
        let Some(dsn) = &settings.dsn else { return Ok(None) };
        // The parser's own message may quote the key.
        let dsn: Dsn = dsn.expose().trim().parse().map_err(|_| "is not a valid DSN")?;
        let release = settings.release.clone().map_or(Cow::Borrowed(env!("CARGO_PKG_VERSION")), Cow::Owned);
        let mut options = ClientOptions::new()
            .release(release)
            .environment(settings.environment.clone())
            .default_integrations(false)
            .send_default_pii(false)
            .before_send(scrub::event);
        // Both are set directly: the builder takes neither a parsed DSN nor a
        // shared factory.
        options.dsn = Some(dsn);
        options.transport = Some(transport);
        let client = Client::with_options(options);
        Ok(Some(Self { client, traces_sample_rate: settings.traces_sample_rate as f32 }))
    }

    fn error(&self, logger: &str, fields: Fields) {
        let event = Event {
            level: Level::Error,
            logger: Some(logger.to_owned()),
            message: Some(fields.message),
            extra: fields.extra.into_iter().collect(),
            ..Event::default()
        };
        self.client.capture_event(event, None);
    }

    fn request(&self, method: &str, route: &str, status: u16, took: Duration) {
        if !self.client.sample_should_send(self.traces_sample_rate) {
            return;
        }
        let end = SystemTime::now();
        let trace = TraceContext {
            op: Some("http.server".into()),
            status: Some(outcome(status)),
            data: [("http.response.status_code".to_owned(), status.into())].into_iter().collect(),
            ..TraceContext::default()
        };
        let options = self.client.options();
        let transaction = Transaction {
            name: Some(format!("{method} {route}")),
            release: options.release.clone(),
            environment: options.environment.clone(),
            start_timestamp: end.checked_sub(took).unwrap_or(end),
            timestamp: Some(end),
            contexts: [("trace".to_owned(), Context::from(trace))].into_iter().collect(),
            ..Transaction::default()
        };
        let mut envelope = Envelope::new();
        envelope.add_item(transaction);
        self.client.send_envelope(envelope);
    }
}

fn outcome(status: u16) -> SpanStatus {
    match status {
        ..=399 => SpanStatus::Ok,
        401 => SpanStatus::Unauthenticated,
        403 => SpanStatus::PermissionDenied,
        404 => SpanStatus::NotFound,
        409 => SpanStatus::AlreadyExists,
        429 => SpanStatus::ResourceExhausted,
        400..=499 => SpanStatus::InvalidArgument,
        503 => SpanStatus::Unavailable,
        504 => SpanStatus::DeadlineExceeded,
        _ => SpanStatus::InternalError,
    }
}

thread_local! {
    /// Set while this thread reports: an error of the reporting itself, a panic
    /// included, must not be reported again.
    static REPORTING: Cell<bool> = const { Cell::new(false) };
}

struct Done;

impl Drop for Done {
    fn drop(&mut self) {
        REPORTING.set(false);
    }
}

/// Reports every event of level `ERROR`.
struct Errors(&'static OnceLock<Reporter>);

impl<S: Subscriber> Layer<S> for Errors {
    fn on_event(&self, event: &tracing::Event<'_>, _: LayerContext<'_, S>) {
        let Some(reporter) = self.0.get().filter(|_| *event.metadata().level() == tracing::Level::ERROR) else {
            return;
        };
        if REPORTING.replace(true) {
            return;
        }
        let _done = Done;
        let mut fields = Fields::default();
        event.record(&mut fields);
        reporter.error(event.metadata().target(), fields);
    }
}

#[derive(Default)]
struct Fields {
    message: String,
    extra: Object,
}

impl Fields {
    fn put(&mut self, field: &Field, value: String) {
        if field.name() == "message" {
            self.message = value;
        } else {
            self.extra.insert(field.name().to_owned(), value.into());
        }
    }
}

impl Visit for Fields {
    fn record_str(&mut self, field: &Field, value: &str) {
        self.put(field, value.to_owned());
    }

    fn record_debug(&mut self, field: &Field, value: &dyn fmt::Debug) {
        self.put(field, format!("{value:?}"));
    }
}

#[cfg(test)]
mod tests {
    use carrier_config::Settings;
    use carrier_core::{json, Value};
    use sentry::test::TestTransport;
    use tracing_subscriber::layer::SubscriberExt;
    use wiremock::matchers::{method, path};
    use wiremock::{Mock, MockServer, ResponseTemplate};

    use super::*;

    const DSN: (&str, &str) = ("SENTRY_DSN", "https://publickey@o0.ingest.example.test/7");

    fn settings(vars: &[(&str, &str)]) -> ErrorReporting {
        let vars = vars.iter().map(|(name, value)| ((*name).to_owned(), (*value).to_owned()));
        Settings::from_vars(vars).unwrap().error_reporting
    }

    fn reporter(vars: &[(&str, &str)]) -> (&'static OnceLock<Reporter>, Arc<TestTransport>) {
        let transport = TestTransport::new();
        let reporter = Reporter::new(&settings(vars), Arc::new(Arc::clone(&transport))).ok().flatten().unwrap();
        let slot: &'static OnceLock<Reporter> = Box::leak(Box::default());
        assert!(slot.set(reporter).is_ok());
        (slot, transport)
    }

    /// The JSON of each item that was sent.
    fn sent(transport: &TestTransport) -> Vec<Value> {
        let text = |envelope: Envelope| {
            let mut bytes = Vec::new();
            envelope.to_writer(&mut bytes).unwrap();
            serde_json::from_str(String::from_utf8(bytes).unwrap().lines().nth(2).unwrap()).unwrap()
        };
        transport.fetch_and_clear_envelopes().into_iter().map(text).collect()
    }

    #[test]
    fn reporting_is_off_without_a_usable_dsn() {
        let new = |vars: &[(&str, &str)]| Reporter::new(&settings(vars), Arc::new(TestTransport::new()));
        assert!(matches!(new(&[]), Ok(None)) && matches!(new(&[("SENTRY_DSN", "  ")]), Ok(None)));
        assert_eq!(new(&[("SENTRY_DSN", "unit-test-no-dsn")]).err(), Some("is not a valid DSN"));
    }

    #[test]
    fn errors_are_reported_without_secrets() {
        const SECRET: &str = "sk-unit-test-error-reporting-0123456789";
        carrier_net::mask::masker().add(SECRET);
        let (slot, transport) = reporter(&[DSN, ("SENTRY_ENVIRONMENT", "staging")]);
        tracing::subscriber::with_default(tracing_subscriber::registry().with(Errors(slot)), || {
            tracing::warn!("not an error");
            let error = format!("401 for https://api.example.test/v1?api_key={} using {SECRET}", "x".repeat(20));
            tracing::error!(%error, api_key = "short-one", attempt = 2, "call with {SECRET} failed");
        });
        let events = sent(&transport);
        assert_eq!(events.len(), 1);
        let (event, text) = (&events[0], events[0].to_string());
        for secret in [SECRET, "short-one", &"x".repeat(20)] {
            assert!(!text.contains(secret), "{text}");
        }
        assert!(event["message"].as_str().unwrap().ends_with(" failed"), "{text}");
        assert_eq!(event["extra"]["attempt"], json!("2"));
        assert_eq!((&event["environment"], &event["release"]), (&json!("staging"), &json!(env!("CARGO_PKG_VERSION"))));
        for absent in ["request", "user", "server_name"] {
            assert_eq!(event.get(absent), None, "{text}");
        }
    }

    #[test]
    fn requests_are_reported_only_when_sampled() {
        let took = Duration::from_millis(1500);
        let (none, transport) = reporter(&[DSN]);
        none.get().unwrap().request("GET", "/runs/{id}", 200, took);
        assert!(sent(&transport).is_empty());

        let (all, transport) = reporter(&[DSN, ("SENTRY_TRACES_SAMPLE_RATE", "1"), ("SENTRY_RELEASE", "carrier@9")]);
        all.get().unwrap().request("GET", "/runs/{id}", 404, took);
        let sent = sent(&transport);
        let trace = &sent[0]["contexts"]["trace"];
        assert_eq!((&sent[0]["transaction"], &sent[0]["release"]), (&json!("GET /runs/{id}"), &json!("carrier@9")));
        assert_eq!((&trace["op"], &trace["status"]), (&json!("http.server"), &json!("not_found")));
        assert_eq!(trace["data"], json!({"http.response.status_code": 404}));
    }

    #[tokio::test]
    async fn reports_reach_the_project() {
        let server = MockServer::start().await;
        let project = Mock::given(method("POST")).and(path("/api/7/envelope/"));
        project.respond_with(ResponseTemplate::new(200)).expect(1).mount(&server).await;
        let dsn = server.uri().replace("http://", "http://publickey@") + "/7";
        let reporter = Reporter::new(&settings(&[("SENTRY_DSN", &dsn)]), Arc::new(DefaultTransportFactory));
        let reporter = reporter.ok().flatten().unwrap();
        reporter.error("carrier", Fields { message: "broken".into(), ..Fields::default() });
        let done = tokio::task::spawn_blocking(move || reporter.client.close(Some(Duration::from_secs(5))));
        assert!(done.await.unwrap());
        let sent = &server.received_requests().await.unwrap()[0];
        assert!(String::from_utf8_lossy(&sent.body).contains("broken"));
    }
}
