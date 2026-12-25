//! Bounded HTTP/1 connection lifetime and negotiated JSON compression.
use axum::{
    body::{Body, HttpBody},
    extract::Request,
    http::header,
    middleware::Next,
    response::Response,
    serve::Listener,
};
use socket2::{SockRef, TcpKeepalive};
use std::{
    io::{self, Write},
    pin::Pin,
    sync::Arc,
    task::{Context, Poll},
    time::Duration,
};
use tokio::{
    io::{AsyncRead, AsyncWrite, ReadBuf},
    net::{TcpListener, TcpStream},
    sync::{OwnedSemaphorePermit, Semaphore},
    time::{Instant, Sleep},
};
const IDLE: Duration = Duration::from_secs(300);
const MAX_AGE: Duration = Duration::from_secs(3600);
const PING: Duration = Duration::from_secs(30);
pub struct Limited(TcpListener, Arc<Semaphore>);
impl Limited {
    pub fn new(socket: TcpListener) -> Self {
        Self(socket, Arc::new(Semaphore::new(16)))
    }
}
pub struct Connection {
    io: TcpStream,
    _slot: OwnedSemaphorePermit,
    timeout: Pin<Box<Sleep>>,
    end: Instant,
    upgraded: bool,
}
impl Listener for Limited {
    type Io = Connection;
    type Addr = std::net::SocketAddr;
    async fn accept(&mut self) -> (Connection, Self::Addr) {
        let permit = self.1.clone().acquire_owned().await.unwrap();
        let (io, addr) = Listener::accept(&mut self.0).await;
        let _ = io.set_nodelay(true);
        let _ = SockRef::from(&io)
            .set_tcp_keepalive(&TcpKeepalive::new().with_time(PING).with_interval(PING));
        (
            Connection {
                io,
                _slot: permit,
                timeout: Box::pin(tokio::time::sleep(IDLE)),
                end: Instant::now() + MAX_AGE,
                upgraded: false,
            },
            addr,
        )
    }
    fn local_addr(&self) -> io::Result<Self::Addr> {
        self.0.local_addr()
    }
}
impl Connection {
    fn reset(&mut self) {
        let idle = Instant::now() + IDLE;
        self.timeout.as_mut().reset(if self.upgraded {
            idle
        } else {
            idle.min(self.end)
        });
    }
    fn expired(&mut self, cx: &mut Context<'_>) -> bool {
        self.timeout.as_mut().poll(cx).is_ready()
    }
}
impl AsyncRead for Connection {
    fn poll_read(
        mut self: Pin<&mut Self>,
        cx: &mut Context<'_>,
        buf: &mut ReadBuf<'_>,
    ) -> Poll<io::Result<()>> {
        if self.expired(cx) {
            return Poll::Ready(Err(io::ErrorKind::TimedOut.into()));
        }
        let old = buf.filled().len();
        let status = Pin::new(&mut self.io).poll_read(cx, buf);
        if buf.filled().len() > old {
            self.reset();
        }
        status
    }
}
impl AsyncWrite for Connection {
    fn poll_write(
        mut self: Pin<&mut Self>,
        cx: &mut Context<'_>,
        buf: &[u8],
    ) -> Poll<io::Result<usize>> {
        if self.expired(cx) {
            return Poll::Ready(Err(io::ErrorKind::TimedOut.into()));
        }
        let status = Pin::new(&mut self.io).poll_write(cx, buf);
        if let Poll::Ready(Ok(n)) = status
            && n > 0
        {
            // After upgrade the agent link has its own heartbeat and expiry.
            if buf.starts_with(b"HTTP/1.1 101 ") {
                self.upgraded = true;
            }
            self.reset();
        }
        status
    }
    fn poll_flush(mut self: Pin<&mut Self>, cx: &mut Context<'_>) -> Poll<io::Result<()>> {
        Pin::new(&mut self.io).poll_flush(cx)
    }
    fn poll_shutdown(mut self: Pin<&mut Self>, cx: &mut Context<'_>) -> Poll<io::Result<()>> {
        Pin::new(&mut self.io).poll_shutdown(cx)
    }
}
fn accepts(s: &str) -> bool {
    s.split(',').any(|part| {
        let mut fields = part.split(';');
        fields.next().unwrap().trim().eq_ignore_ascii_case("gzip")
            && fields.all(|q| {
                let Some((k, v)) = q.split_once('=') else {
                    return false;
                };
                k.trim().eq_ignore_ascii_case("q")
                    && v.trim().parse::<f32>().is_ok_and(|v| v > 0.0 && v <= 1.0)
            })
    })
}
fn compress(bytes: &[u8]) -> Option<Vec<u8>> {
    let mut encoder = flate2::write::GzEncoder::new(Vec::new(), flate2::Compression::fast());
    encoder.write_all(bytes).ok()?;
    encoder.finish().ok().filter(|v| v.len() < bytes.len())
}
pub async fn gzip(request: Request, next: Next) -> Response {
    let enabled = matches!(request.uri().path(), "/mcp" | "/pin/mcp")
        && request
            .headers()
            .get(header::ACCEPT_ENCODING)
            .and_then(|v| v.to_str().ok())
            .is_some_and(accepts);
    let response = next.run(request).await;
    if !enabled
        || !response.status().is_success()
        || response.headers().contains_key(header::CONTENT_ENCODING)
        || !response
            .headers()
            .get(header::CONTENT_TYPE)
            .is_some_and(|h| h.as_bytes().starts_with(b"application/json"))
        || !matches!(response.body().size_hint().exact(), Some(4096..=33554432))
    {
        return response;
    }
    let (mut parts, body) = response.into_parts();
    let Ok(bytes) = axum::body::to_bytes(body, 33554432).await else {
        return Response::builder().status(500).body(Body::empty()).unwrap();
    };
    let input = bytes.clone();
    if let Ok(Some(output)) = tokio::task::spawn_blocking(move || compress(&input)).await {
        parts.headers.remove(header::CONTENT_LENGTH);
        parts.headers.insert(
            header::CONTENT_ENCODING,
            header::HeaderValue::from_static("gzip"),
        );
        parts.headers.append(
            header::VARY,
            header::HeaderValue::from_static("Accept-Encoding"),
        );
        return Response::from_parts(parts, Body::from(output));
    }
    Response::from_parts(parts, Body::from(bytes))
}

#[cfg(test)]
mod tests {
    use super::*;
    use std::io::Read;
    use tokio::io::{AsyncReadExt, AsyncWriteExt};
    #[tokio::test]
    async fn negotiated_gzip_reuse_and_deadline() {
        assert!(!accepts("br,gzip;q=0"));
        let data = serde_json::to_vec(
            &crate::tools::TOOLS
                .iter()
                .map(|t| t.schema())
                .collect::<Vec<_>>(),
        )
        .unwrap();
        let payload = data.clone();
        let app = axum::Router::new()
            .route(
                "/mcp",
                axum::routing::post(move || async move {
                    ([(header::CONTENT_TYPE, "application/json")], payload)
                }),
            )
            .layer(axum::middleware::from_fn(gzip));
        let listener = Limited::new(TcpListener::bind("127.0.0.1:0").await.unwrap());
        let addr = listener.local_addr().unwrap();
        let server = tokio::spawn(async move { axum::serve(listener, app).await.unwrap() });
        let client = reqwest::Client::builder().no_proxy().build().unwrap();

        for (mode, close) in [("identity", true), ("identity", false), ("gzip", false)] {
            let mut timings = vec![];
            let mut size = 0;
            for _ in 0..7 {
                let t = Instant::now();
                let mut req = client
                    .post(format!("http://{addr}/mcp"))
                    .header("Accept-Encoding", mode);
                if close {
                    req = req.header("Connection", "close");
                }
                let res = req.send().await.unwrap();
                let zip = res.headers().get(header::CONTENT_ENCODING).is_some();
                let bytes = res.bytes().await.unwrap();
                size = bytes.len();
                timings.push(t.elapsed().as_micros());
                assert_eq!(zip, mode == "gzip");
                if zip {
                    let mut decoded = Vec::new();
                    flate2::read::GzDecoder::new(&bytes[..])
                        .read_to_end(&mut decoded)
                        .unwrap();
                    assert_eq!(decoded, data);
                } else {
                    assert_eq!(&bytes[..], &data)
                }
            }
            timings.sort();
            eprintln!(
                "loopback {mode} close={close} bytes={size} p50={}us",
                timings[3]
            );
        }
        server.abort();
        let mut l = Limited::new(TcpListener::bind("127.0.0.1:0").await.unwrap());
        let mut peer = TcpStream::connect(l.local_addr().unwrap()).await.unwrap();
        let (mut c, addr) = l.accept().await;
        assert_eq!(addr, peer.local_addr().unwrap());
        assert_eq!(l.1.available_permits(), 15);
        c.timeout
            .as_mut()
            .reset(Instant::now() + Duration::from_millis(120));
        peer.write_all(b"hi").await.unwrap();
        let mut b = [0; 2];
        c.read_exact(&mut b).await.unwrap();
        assert!(c.timeout.deadline() > Instant::now() + Duration::from_secs(295));
        c.timeout
            .as_mut()
            .reset(Instant::now() + Duration::from_millis(20));
        assert_eq!(
            c.read(&mut b).await.unwrap_err().kind(),
            io::ErrorKind::TimedOut
        );
        drop(c);
        assert_eq!(l.1.available_permits(), 16);
        let mut open = Vec::new();
        for _ in 0..16 {
            let peer = TcpStream::connect(l.local_addr().unwrap()).await.unwrap();
            open.push((peer, l.accept().await.0));
        }
        let extra = TcpStream::connect(l.local_addr().unwrap()).await.unwrap();
        assert!(
            tokio::time::timeout(Duration::from_millis(20), l.accept())
                .await
                .is_err()
        );
        open.pop();
        let (mut aged, addr) = l.accept().await;
        assert_eq!(addr, extra.local_addr().unwrap());
        aged.end = Instant::now() + Duration::from_millis(25);
        aged.reset();
        assert_eq!(aged.timeout.deadline(), aged.end);
        assert_eq!(
            aged.read(&mut b).await.unwrap_err().kind(),
            io::ErrorKind::TimedOut
        );
        drop(aged);
        drop(open);
        assert_eq!(l.1.available_permits(), 16);
    }
}
