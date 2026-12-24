use axum::body::Body;
use axum::http::{header, HeaderMap, Request, StatusCode};
use carrier_core::Value;
use carrier_server::app::{App, Foundation, Plugin};
use tower::ServiceExt;

pub struct Api {
    pub app: App,
}

pub struct Reply {
    pub status: StatusCode,
    pub headers: HeaderMap,
    pub bytes: Vec<u8>,
}

impl Reply {
    /// The JSON body; `null` when there is none.
    pub fn json(&self) -> Value {
        if self.bytes.is_empty() {
            return Value::Null;
        }
        serde_json::from_slice(&self.bytes)
            .unwrap_or_else(|e| panic!("{e}: {:?}", String::from_utf8_lossy(&self.bytes)))
    }

    #[track_caller]
    pub fn expect(self, status: u16) -> Value {
        assert_eq!(self.status.as_u16(), status, "{}", String::from_utf8_lossy(&self.bytes));
        self.json()
    }
}

impl Api {
    pub async fn new(vars: &[(&str, &str)]) -> Self {
        Self::from(Foundation::memory(vars).unwrap(), Vec::new()).await
    }

    pub async fn from(foundation: Foundation, plugins: Vec<Box<dyn Plugin>>) -> Self {
        Self { app: App::build(foundation, plugins).await.unwrap() }
    }

    pub async fn send(&self, request: Request<Body>) -> Reply {
        let response = self.app.router().oneshot(request).await.unwrap();
        let (head, body) = response.into_parts();
        let bytes = axum::body::to_bytes(body, usize::MAX).await.unwrap().to_vec();
        Reply { status: head.status, headers: head.headers, bytes }
    }

    pub async fn call(&self, method: &str, path: &str, body: Option<&Value>) -> Reply {
        let request = Request::builder().method(method).uri(path);
        let request = match body {
            Some(body) => {
                request.header(header::CONTENT_TYPE, "application/json").body(Body::from(body.to_string())).unwrap()
            }
            None => request.body(Body::empty()).unwrap(),
        };
        self.send(request).await
    }

    pub async fn get(&self, path: &str) -> Reply {
        self.call("GET", path, None).await
    }

    pub async fn post(&self, path: &str, body: Value) -> Reply {
        self.call("POST", path, Some(&body)).await
    }

    /// The answer once `field` of it is `wanted`.
    pub async fn until(&self, path: &str, field: &str, wanted: &str) -> Value {
        for _ in 0..500 {
            let value = self.get(path).await.expect(200);
            if value.pointer(field).and_then(Value::as_str) == Some(wanted) {
                return value;
            }
            tokio::time::sleep(std::time::Duration::from_millis(5)).await;
        }
        panic!("{path}: {field} never became {wanted}: {}", self.get(path).await.json());
    }
}
