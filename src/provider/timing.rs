//! Measure the actual provider future. No probe connections, payloads or URLs.
//! Tokio task-local scopes follow polls across threads and isolate concurrent spans.
use rustls::client::{KeyShareSelection, KeyShareSelector};
use rustls::crypto::SupportedKxGroup;
use serde::Serialize;
use std::cell::{Cell, RefCell};
use std::future::Future;
use std::sync::Arc;
use std::time::Instant;

#[derive(Debug, Clone, Serialize)]
pub(crate) struct Connection {
    // DNS + TCP + any tunnel setup before the ClientHello.
    pub connect_ms: u64,
    pub tls_ms: Option<u64>,
    outcome: &'static str,
}

#[derive(Debug, Clone, Serialize)]
pub(crate) struct Attempt {
    pub duration_ms: u64,
    pub first_event_ms: Option<u64>,
    pub error: Option<&'static str>,
    pub backoff_ms: u64,
    pub connections: Vec<Connection>,
}

tokio::task_local! {
    static CONNECTIONS: RefCell<Vec<Connection>>;
    static TLS_START: Cell<Option<Instant>>;
}

pub(super) async fn measure<T>(f: impl Future<Output = T>) -> (T, Vec<Connection>) {
    CONNECTIONS
        .scope(RefCell::default(), async {
            let result = f.await;
            (result, CONNECTIONS.with(RefCell::take))
        })
        .await
}

struct Dial {
    start: Instant,
    tls: Option<Instant>,
    outcome: &'static str,
}
impl Drop for Dial {
    fn drop(&mut self) {
        let end = Instant::now();
        let _ = CONNECTIONS.try_with(|rows| {
            rows.borrow_mut().push(Connection {
                connect_ms: (self.tls.unwrap_or(end) - self.start).as_millis() as u64,
                tls_ms: self.tls.map(|t| (end - t).as_millis() as u64),
                outcome: self.outcome,
            })
        });
    }
}

pub(super) async fn dial<T, E>(future: impl Future<Output = Result<T, E>>) -> Result<T, E> {
    let mut dial = Dial {
        start: Instant::now(),
        tls: None,
        outcome: "cancelled",
    };
    // The marker belongs to this connector, even if two connects race.
    tokio::pin!(future);
    let result = std::future::poll_fn(|cx| {
        TLS_START.sync_scope(Cell::new(dial.tls), || {
            let poll = future.as_mut().poll(cx);
            dial.tls = TLS_START.with(Cell::get);
            poll
        })
    })
    .await;
    dial.outcome = if result.is_ok() { "ok" } else { "error" };
    result
}

#[derive(Clone)]
struct Timed<S>(S);
impl<S, R> tower::Service<R> for Timed<S>
where
    S: tower::Service<R>,
    S::Future: Send + 'static,
    S::Response: 'static,
    S::Error: 'static,
{
    type Response = S::Response;
    type Error = S::Error;
    type Future = std::pin::Pin<Box<dyn Future<Output = Result<S::Response, S::Error>> + Send>>;
    fn poll_ready(
        &mut self,
        cx: &mut std::task::Context<'_>,
    ) -> std::task::Poll<Result<(), S::Error>> {
        self.0.poll_ready(cx)
    }
    fn call(&mut self, req: R) -> Self::Future {
        Box::pin(dial(self.0.call(req)))
    }
}

// rustls constructs ClientHello after the socket is established. Preserve the
// library's exact selection, recording only the time of its first callback.
// No session material or certificate data is inspected or stored.
#[derive(Debug)]
struct Hello(&'static dyn KeyShareSelector);
impl KeyShareSelector for Hello {
    fn select_key_shares(
        &self,
        hint: Option<usize>,
        supported: &[&'static dyn SupportedKxGroup],
    ) -> KeyShareSelection {
        let _ = TLS_START.try_with(|t| {
            if t.get().is_none() {
                t.set(Some(Instant::now()))
            }
        });
        self.0.select_key_shares(hint, supported)
    }
}

pub(super) fn tls_config() -> rustls::ClientConfig {
    static HELLO: std::sync::OnceLock<Hello> = std::sync::OnceLock::new();
    #[allow(deprecated)]
    let provider = rustls::crypto::CryptoProvider::get_default()
        .cloned()
        .unwrap_or_else(|| Arc::new(rustls::crypto::ring::default_provider()));
    let mut cfg = rustls::ClientConfig::builder_with_provider(provider)
        .with_safe_default_protocol_versions()
        .expect("valid default TLS versions")
        .with_root_certificates(rustls::RootCertStore {
            roots: webpki_roots::TLS_SERVER_ROOTS.to_vec(),
        })
        .with_no_client_auth();
    cfg.kx_selector = HELLO.get_or_init(|| Hello(cfg.kx_selector));
    cfg
}

pub(super) fn http() -> reqwest::ClientBuilder {
    let mut cfg = tls_config();
    // Same as reqwest with this crate's HTTP/1-only features.
    cfg.alpn_protocols = vec![b"http/1.1".to_vec()];
    reqwest::Client::builder()
        .use_preconfigured_tls(cfg)
        .connector_layer(tower::layer::layer_fn(Timed))
}

#[cfg(test)]
mod tests {
    use super::*;
    use std::time::Duration;
    use tokio::io::{AsyncReadExt, AsyncWriteExt};
    use tokio::net::TcpListener;

    #[tokio::test]
    async fn tls_failure_and_pooled_http_are_isolated() {
        let client = http()
            .no_proxy()
            .timeout(Duration::from_secs(5))
            .build()
            .unwrap();
        let tls = TcpListener::bind("127.0.0.1:0").await.unwrap();
        let plain = TcpListener::bind("127.0.0.1:0").await.unwrap();
        let https = format!("https://{}/", tls.local_addr().unwrap());
        let url = format!("http://{}/", plain.local_addr().unwrap());
        let tls_server = tokio::spawn(async move {
            let (mut s, _) = tls.accept().await.unwrap();
            let mut buf = [0; 4096];
            assert!(s.read(&mut buf).await.unwrap() > 0);
            tokio::time::sleep(Duration::from_millis(30)).await;
            // Reject the handshake before any HTTP response.
            s.write_all(&[21, 3, 3, 0, 2, 2, 40]).await.unwrap();
        });
        let server = tokio::spawn(async move {
            let (mut s, _) = plain.accept().await.unwrap();
            for _ in 0..2 {
                let mut req = Vec::new();
                while !req.ends_with(b"\r\n\r\n") {
                    req.push(s.read_u8().await.unwrap());
                }
                s.write_all(b"HTTP/1.1 204 No Content\r\n\r\n")
                    .await
                    .unwrap();
            }
        });
        let ((failed, t), (ok, h)) = tokio::join!(
            measure(client.head(https).send()),
            measure(client.head(&url).send())
        );
        assert!(failed.is_err());
        assert_eq!(t.len(), 1);
        assert_eq!(t[0].outcome, "error");
        assert!(t[0].tls_ms.unwrap() >= 25);
        assert_eq!(ok.unwrap().status(), 204);
        assert_eq!(h.len(), 1);
        assert_eq!(h[0].tls_ms, None);
        let (second, reused) = measure(client.head(url).send()).await;
        assert_eq!(second.unwrap().status(), 204);
        assert!(reused.is_empty());
        server.await.unwrap();
        tls_server.await.unwrap();
    }

    #[tokio::test]
    async fn cancelled_dial_is_timed() {
        let (result, rows) = measure(tokio::time::timeout(
            Duration::from_millis(10),
            dial(std::future::pending::<Result<(), ()>>()),
        ))
        .await;
        assert!(result.is_err());
        assert_eq!(rows[0].outcome, "cancelled");
    }
}
