//! A one-answer HTTP server for tests. Enabled for other crates' tests by the
//! `test-server` feature.

use std::sync::{Arc, Mutex, PoisonError};

use carrier_core::Value;
use tokio::io::{AsyncReadExt, AsyncWriteExt};
use tokio::net::{TcpListener, TcpStream};
use tokio::task::JoinHandle;

type Handler = Arc<dyn Fn(&str) -> (u16, Value) + Send + Sync>;

/// Serves on loopback until dropped and records every request as text.
pub struct TestServer {
    port: u16,
    seen: Arc<Mutex<Vec<String>>>,
    task: JoinHandle<()>,
}

impl TestServer {
    /// Always answers 200 with `body`.
    pub async fn json(body: Value) -> Self {
        Self::status(200, body).await
    }

    pub async fn status(status: u16, body: Value) -> Self {
        Self::with(move |_| (status, body.clone())).await
    }

    /// `handler` gets the whole request, head and body.
    #[allow(clippy::expect_used)]
    pub async fn with(handler: impl Fn(&str) -> (u16, Value) + Send + Sync + 'static) -> Self {
        let handler: Handler = Arc::new(handler);
        let listener = TcpListener::bind("127.0.0.1:0").await.expect("bind a loopback port");
        let port = listener.local_addr().expect("bound address").port();
        let seen = Arc::new(Mutex::new(Vec::new()));
        let log = Arc::clone(&seen);
        let task = tokio::spawn(async move {
            while let Ok((socket, _)) = listener.accept().await {
                tokio::spawn(answer(socket, Arc::clone(&handler), Arc::clone(&log)));
            }
        });
        Self { port, seen, task }
    }

    pub fn url(&self) -> String {
        format!("http://127.0.0.1:{}", self.port)
    }

    pub fn requests(&self) -> Vec<String> {
        self.seen.lock().unwrap_or_else(PoisonError::into_inner).clone()
    }
}

impl Drop for TestServer {
    fn drop(&mut self) {
        self.task.abort();
    }
}

async fn read_request(socket: &mut TcpStream) -> std::io::Result<String> {
    let mut data = Vec::new();
    let mut chunk = [0; 4096];
    loop {
        let text = String::from_utf8_lossy(&data).into_owned();
        if let Some((head, body)) = text.split_once("\r\n\r\n") {
            let length = head.lines().find_map(|line| {
                let (name, value) = line.split_once(':')?;
                name.eq_ignore_ascii_case("content-length").then(|| value.trim().parse::<usize>().ok())?
            });
            if body.len() >= length.unwrap_or(0) {
                return Ok(text);
            }
        }
        match socket.read(&mut chunk).await? {
            0 => return Ok(text),
            n => data.extend_from_slice(&chunk[..n]),
        }
    }
}

async fn answer(mut socket: TcpStream, handler: Handler, log: Arc<Mutex<Vec<String>>>) {
    let Ok(request) = read_request(&mut socket).await else { return };
    let (status, body) = handler(&request);
    log.lock().unwrap_or_else(PoisonError::into_inner).push(request);
    let body = body.to_string();
    let head = format!(
        "HTTP/1.1 {status} Status\r\nContent-Type: application/json\r\nContent-Length: {}\r\nConnection: close\r\n\r\n",
        body.len()
    );
    // The client may be gone already.
    let _ = socket.write_all(format!("{head}{body}").as_bytes()).await;
}
