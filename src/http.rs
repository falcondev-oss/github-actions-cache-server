//! HTTP error responses, request logging and the connection listener.

use std::io;
use std::net::SocketAddr;
use std::pin::Pin;
use std::task::{Context, Poll};
use std::time::Duration;

use axum::extract::Request;
use axum::http::StatusCode;
use axum::middleware::Next;
use axum::response::{IntoResponse, Response};
use axum::serve::Listener;
use tokio::io::{AsyncRead, AsyncWrite, ReadBuf};
use tokio::net::{TcpListener, TcpStream};
use tokio::time::Sleep;

use crate::error::Failure;

/// An error answered with an HTTP status and a JSON body.
#[derive(Debug)]
pub(crate) struct HttpError {
    status: StatusCode,
    message: String,
}

impl HttpError {
    pub(crate) fn new(status: StatusCode, message: impl Into<String>) -> Self {
        Self {
            status,
            message: message.into(),
        }
    }

    pub(crate) fn bad_request(message: impl Into<String>) -> Self {
        Self::new(StatusCode::BAD_REQUEST, message)
    }
}

impl From<Failure> for HttpError {
    fn from(failure: Failure) -> Self {
        tracing::error!(error = %failure, "request failed");
        Self::new(StatusCode::INTERNAL_SERVER_ERROR, "Internal Server Error")
    }
}

impl IntoResponse for HttpError {
    fn into_response(self) -> Response {
        let body = serde_json::json!({
            "statusCode": self.status.as_u16(),
            "statusMessage": self.status.canonical_reason().unwrap_or_default(),
            "message": self.message,
        });
        (self.status, axum::Json(body)).into_response()
    }
}

/// Logs every request and its response status at debug level.
pub(crate) async fn log_requests(request: Request, next: Next) -> Response {
    let (method, path) = (request.method().clone(), request.uri().path().to_owned());
    tracing::debug!("Request: {method} {path}");
    let response = next.run(request).await;
    tracing::debug!("Response: {method} {path} > {}", response.status().as_u16());
    response
}

/// Accepts connections that are closed once a response has waited `timeout` for the client to
/// read. The HTTP server has no such timeout and stops polling a response body while its writes
/// are blocked, so without it a client that stops reading but keeps the connection open holds a
/// download's storage read, its Storage Reader Lease and, on a first restore, the Merge it paces
/// forever. Bytes moving at any rate keep the connection alive.
#[derive(Debug)]
pub(crate) struct StalledClientListener {
    pub(crate) listener: TcpListener,
    /// `None` waits forever.
    pub(crate) timeout: Option<Duration>,
}

impl Listener for StalledClientListener {
    type Addr = SocketAddr;
    type Io = WriteTimeoutStream;

    async fn accept(&mut self) -> (Self::Io, Self::Addr) {
        let (stream, address) = Listener::accept(&mut self.listener).await;
        let stream = WriteTimeoutStream {
            inner: stream,
            timeout: self.timeout,
            stall: None,
            armed: false,
        };
        (stream, address)
    }

    fn local_addr(&self) -> io::Result<Self::Addr> {
        self.listener.local_addr()
    }
}

/// A connection whose writes fail once the client has not taken a byte for `timeout`. The timer
/// runs only while a write waits on the socket, so writes the socket takes at once cost nothing.
#[derive(Debug)]
pub(crate) struct WriteTimeoutStream {
    inner: TcpStream,
    timeout: Option<Duration>,
    /// Kept between stalls to reuse its allocation.
    stall: Option<Pin<Box<Sleep>>>,
    /// Whether `stall` times the write waiting now.
    armed: bool,
}

impl WriteTimeoutStream {
    /// Disarms the timer when a write made progress, and fails a write that has waited too long.
    fn watch<T>(&mut self, cx: &mut Context<'_>, poll: Poll<io::Result<T>>) -> Poll<io::Result<T>> {
        let (Poll::Pending, Some(timeout)) = (&poll, self.timeout) else {
            self.armed = false;
            return poll;
        };
        if !self.armed {
            // A timeout too long to represent never fires.
            let Some(deadline) = tokio::time::Instant::now().checked_add(timeout) else {
                return Poll::Pending;
            };
            match &mut self.stall {
                Some(sleep) => sleep.as_mut().reset(deadline),
                None => self.stall = Some(Box::pin(tokio::time::sleep_until(deadline))),
            }
            self.armed = true;
        }
        match self.stall.as_mut().map(|sleep| sleep.as_mut().poll(cx)) {
            Some(Poll::Ready(())) => Poll::Ready(Err(io::Error::new(
                io::ErrorKind::TimedOut,
                "client stopped reading",
            ))),
            Some(Poll::Pending) | None => Poll::Pending,
        }
    }
}

impl AsyncRead for WriteTimeoutStream {
    fn poll_read(
        mut self: Pin<&mut Self>,
        cx: &mut Context<'_>,
        buf: &mut ReadBuf<'_>,
    ) -> Poll<io::Result<()>> {
        Pin::new(&mut self.inner).poll_read(cx, buf)
    }
}

impl AsyncWrite for WriteTimeoutStream {
    fn poll_write(
        mut self: Pin<&mut Self>,
        cx: &mut Context<'_>,
        buf: &[u8],
    ) -> Poll<io::Result<usize>> {
        let poll = Pin::new(&mut self.inner).poll_write(cx, buf);
        self.watch(cx, poll)
    }

    fn poll_write_vectored(
        mut self: Pin<&mut Self>,
        cx: &mut Context<'_>,
        bufs: &[io::IoSlice<'_>],
    ) -> Poll<io::Result<usize>> {
        let poll = Pin::new(&mut self.inner).poll_write_vectored(cx, bufs);
        self.watch(cx, poll)
    }

    fn is_write_vectored(&self) -> bool {
        self.inner.is_write_vectored()
    }

    fn poll_flush(mut self: Pin<&mut Self>, cx: &mut Context<'_>) -> Poll<io::Result<()>> {
        let poll = Pin::new(&mut self.inner).poll_flush(cx);
        self.watch(cx, poll)
    }

    fn poll_shutdown(mut self: Pin<&mut Self>, cx: &mut Context<'_>) -> Poll<io::Result<()>> {
        let poll = Pin::new(&mut self.inner).poll_shutdown(cx);
        self.watch(cx, poll)
    }
}
