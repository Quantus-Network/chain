// Copyright 2019-2021 Parity Technologies (UK) Ltd.
//
// Permission is hereby granted, free of charge, to any
// person obtaining a copy of this software and associated
// documentation files (the "Software"), to deal in the
// Software without restriction, including without
// limitation the rights to use, copy, modify, merge,
// publish, distribute, sublicense, and/or sell copies of
// the Software, and to permit persons to whom the Software
// is furnished to do so, subject to the following
// conditions:
//
// The above copyright notice and this permission notice
// shall be included in all copies or substantial portions
// of the Software.
//
// THE SOFTWARE IS PROVIDED "AS IS", WITHOUT WARRANTY OF
// ANY KIND, EXPRESS OR IMPLIED, INCLUDING BUT NOT LIMITED
// TO THE WARRANTIES OF MERCHANTABILITY, FITNESS FOR A
// PARTICULAR PURPOSE AND NONINFRINGEMENT. IN NO EVENT
// SHALL THE AUTHORS OR COPYRIGHT HOLDERS BE LIABLE FOR ANY
// CLAIM, DAMAGES OR OTHER LIABILITY, WHETHER IN AN ACTION
// OF CONTRACT, TORT OR OTHERWISE, ARISING FROM, OUT OF OR
// IN CONNECTION WITH THE SOFTWARE OR THE USE OR OTHER
// DEALINGS IN THE SOFTWARE.

use std::collections::HashMap;
use std::future::Future;
use std::pin::Pin;
use std::sync::atomic::{AtomicBool, Ordering};
use std::sync::{Arc, Mutex};
use std::task::{Context, Poll};
use std::time::Duration;

use crate::{HttpBody, HttpRequest, LOG_TARGET};

use hyper_util::rt::{TokioExecutor, TokioIo, TokioTimer};
use jsonrpsee_core::BoxError;
use pin_project::pin_project;
use tokio::io::{AsyncRead, AsyncWrite, ReadBuf};
use tokio::sync::Notify;
use tower::util::Oneshot;
use tower::ServiceExt;

/// Default maximum number of concurrent in-flight WebSocket RPC calls per connection.
pub(crate) const DEFAULT_MAX_IN_FLIGHT_WS_CALLS_PER_CONN: u32 = 4;

/// Default maximum number of concurrent HTTP/2 streams per connection (RFC 7540 recommends >= 100).
pub(crate) const DEFAULT_HTTP2_MAX_CONCURRENT_STREAMS: u32 = 100;

/// Default timeout for stalled HTTP writes and request body reads.
pub(crate) const DEFAULT_HTTP_WRITE_TIMEOUT: Duration = Duration::from_secs(30);

const HTTP1_HEADER_READ_TIMEOUT: Duration = Duration::from_secs(30);
const HTTP2_KEEP_ALIVE_INTERVAL: Duration = Duration::from_secs(30);
const HTTP2_KEEP_ALIVE_TIMEOUT: Duration = Duration::from_secs(60);
const HTTP_GRACEFUL_SHUTDOWN_TIMEOUT: Duration = Duration::from_secs(5);

fn http_connection_builder(http2_max_concurrent_streams: u32) -> hyper_util::server::conn::auto::Builder<TokioExecutor> {
	let mut builder = hyper_util::server::conn::auto::Builder::new(TokioExecutor::new());
	builder.http1().timer(TokioTimer::new()).header_read_timeout(HTTP1_HEADER_READ_TIMEOUT);
	builder
		.http2()
		.timer(TokioTimer::new())
		.max_concurrent_streams(http2_max_concurrent_streams.max(1))
		.keep_alive_interval(HTTP2_KEEP_ALIVE_INTERVAL)
		.keep_alive_timeout(HTTP2_KEEP_ALIVE_TIMEOUT);
	builder
}

/// IO wrapper that enforces a write-stall timeout while `enabled` is true.
///
/// Disabled automatically upon HTTP 101 WebSocket upgrade so WebSocket write timeouts remain
/// governed solely by `PingConfig`.
struct TimeoutWriteIo<I> {
	inner: I,
	write_timeout: Duration,
	enabled: Arc<AtomicBool>,
	write_deadline: Option<Pin<Box<tokio::time::Sleep>>>,
}

impl<I> TimeoutWriteIo<I> {
	fn new(inner: I, write_timeout: Duration) -> (Self, Arc<AtomicBool>) {
		let enabled = Arc::new(AtomicBool::new(true));
		(Self { inner, write_timeout, enabled: enabled.clone(), write_deadline: None }, enabled)
	}

	fn poll_stall_timeout(&mut self, cx: &mut Context<'_>) -> Poll<std::io::Result<()>> {
		if !self.enabled.load(Ordering::Relaxed) {
			self.write_deadline = None;
			return Poll::Pending;
		}
		let sleep = self.write_deadline.get_or_insert_with(|| Box::pin(tokio::time::sleep(self.write_timeout)));
		if sleep.as_mut().poll(cx).is_ready() {
			self.write_deadline = None;
			return Poll::Ready(Err(std::io::Error::new(
				std::io::ErrorKind::TimedOut,
				"HTTP response write stalled past timeout",
			)));
		}
		Poll::Pending
	}
}

impl<I: AsyncRead + Unpin> AsyncRead for TimeoutWriteIo<I> {
	fn poll_read(mut self: Pin<&mut Self>, cx: &mut Context<'_>, buf: &mut ReadBuf<'_>) -> Poll<std::io::Result<()>> {
		Pin::new(&mut self.inner).poll_read(cx, buf)
	}
}

impl<I: AsyncWrite + Unpin> AsyncWrite for TimeoutWriteIo<I> {
	fn poll_write(mut self: Pin<&mut Self>, cx: &mut Context<'_>, buf: &[u8]) -> Poll<std::io::Result<usize>> {
		match Pin::new(&mut self.inner).poll_write(cx, buf) {
			Poll::Ready(res) => {
				self.write_deadline = None;
				Poll::Ready(res)
			}
			Poll::Pending => match self.poll_stall_timeout(cx) {
				Poll::Ready(Err(err)) => Poll::Ready(Err(err)),
				_ => Poll::Pending,
			},
		}
	}

	fn poll_write_vectored(
		mut self: Pin<&mut Self>,
		cx: &mut Context<'_>,
		bufs: &[std::io::IoSlice<'_>],
	) -> Poll<std::io::Result<usize>> {
		match Pin::new(&mut self.inner).poll_write_vectored(cx, bufs) {
			Poll::Ready(res) => {
				self.write_deadline = None;
				Poll::Ready(res)
			}
			Poll::Pending => match self.poll_stall_timeout(cx) {
				Poll::Ready(Err(err)) => Poll::Ready(Err(err)),
				_ => Poll::Pending,
			},
		}
	}

	fn is_write_vectored(&self) -> bool {
		self.inner.is_write_vectored()
	}

	fn poll_flush(mut self: Pin<&mut Self>, cx: &mut Context<'_>) -> Poll<std::io::Result<()>> {
		match Pin::new(&mut self.inner).poll_flush(cx) {
			Poll::Ready(res) => {
				self.write_deadline = None;
				Poll::Ready(res)
			}
			Poll::Pending => self.poll_stall_timeout(cx),
		}
	}

	fn poll_shutdown(mut self: Pin<&mut Self>, cx: &mut Context<'_>) -> Poll<std::io::Result<()>> {
		match Pin::new(&mut self.inner).poll_shutdown(cx) {
			Poll::Ready(res) => {
				self.write_deadline = None;
				Poll::Ready(res)
			}
			Poll::Pending => self.poll_stall_timeout(cx),
		}
	}
}

struct ResponseTrackerInner {
	next_id: u64,
	deadlines: HashMap<u64, tokio::time::Instant>,
}

/// Tracks per-response body-drain deadlines across an HTTP connection so
/// responses stalled on HTTP/2 flow control (`SendStream::poll_capacity`) still
/// time out even when the TCP socket is writable and keep-alive pings succeed.
#[derive(Clone)]
struct ConnectionResponseTracker {
	timeout: Duration,
	enabled: Arc<AtomicBool>,
	inner: Arc<Mutex<ResponseTrackerInner>>,
	notify: Arc<Notify>,
}

struct ActiveResponseGuard {
	id: u64,
	tracker: ConnectionResponseTracker,
}

impl ActiveResponseGuard {
	fn refresh(&self) {
		self.tracker.refresh(self.id);
	}
}

impl Drop for ActiveResponseGuard {
	fn drop(&mut self) {
		self.tracker.unregister(self.id);
	}
}

impl ConnectionResponseTracker {
	fn new(timeout: Duration, enabled: Arc<AtomicBool>) -> Self {
		Self {
			timeout,
			enabled,
			inner: Arc::new(Mutex::new(ResponseTrackerInner { next_id: 0, deadlines: HashMap::new() })),
			notify: Arc::new(Notify::new()),
		}
	}

	fn register(&self) -> Option<ActiveResponseGuard> {
		if !self.enabled.load(Ordering::Relaxed) {
			return None;
		}
		let deadline = tokio::time::Instant::now() + self.timeout;
		let id = {
			let mut inner = self.inner.lock().unwrap_or_else(|e| e.into_inner());
			if !self.enabled.load(Ordering::Relaxed) {
				return None;
			}
			let id = inner.next_id;
			inner.next_id = inner.next_id.wrapping_add(1);
			let was_earlier = inner.deadlines.values().min().map_or(true, |&min| deadline < min);
			inner.deadlines.insert(id, deadline);
			if was_earlier {
				self.notify.notify_one();
			}
			id
		};
		Some(ActiveResponseGuard { id, tracker: self.clone() })
	}

	fn refresh(&self, id: u64) {
		if !self.enabled.load(Ordering::Relaxed) {
			return;
		}
		let deadline = tokio::time::Instant::now() + self.timeout;
		let mut inner = self.inner.lock().unwrap_or_else(|e| e.into_inner());
		if let Some(entry) = inner.deadlines.get_mut(&id) {
			*entry = deadline;
		}
	}

	fn unregister(&self, id: u64) {
		let mut inner = self.inner.lock().unwrap_or_else(|e| e.into_inner());
		inner.deadlines.remove(&id);
	}

	fn disable(&self) {
		self.enabled.store(false, Ordering::Relaxed);
		let mut inner = self.inner.lock().unwrap_or_else(|e| e.into_inner());
		inner.deadlines.clear();
		self.notify.notify_one();
	}

	async fn wait_for_expired_response(&self) {
		loop {
			if !self.enabled.load(Ordering::Relaxed) {
				std::future::pending::<()>().await;
			}

			let notified = self.notify.notified();
			tokio::pin!(notified);
			notified.as_mut().enable();

			let earliest = {
				let inner = self.inner.lock().unwrap_or_else(|e| e.into_inner());
				inner.deadlines.values().copied().min()
			};

			match earliest {
				None => {
					notified.await;
				}
				Some(deadline) => {
					if tokio::time::Instant::now() >= deadline {
						if self.enabled.load(Ordering::Relaxed) {
							return;
						}
						continue;
					}
					tokio::select! {
						_ = tokio::time::sleep_until(deadline) => {
							if !self.enabled.load(Ordering::Relaxed) {
								continue;
							}
							let now = tokio::time::Instant::now();
							let still_expired = {
								let inner = self.inner.lock().unwrap_or_else(|e| e.into_inner());
								inner.deadlines.values().any(|&d| now >= d)
							};
							if still_expired {
								return;
							}
						}
						_ = notified => {}
					}
				}
			}
		}
	}
}

#[pin_project]
struct DeadlineTrackedBody<B> {
	#[pin]
	inner: B,
	guard: Option<ActiveResponseGuard>,
}

impl<B> DeadlineTrackedBody<B> {
	fn untracked(inner: B) -> Self {
		Self { inner, guard: None }
	}

	fn tracked(inner: B, tracker: &ConnectionResponseTracker) -> Self {
		Self { inner, guard: tracker.register() }
	}
}

impl<B: http_body::Body> http_body::Body for DeadlineTrackedBody<B> {
	type Data = B::Data;
	type Error = B::Error;

	fn poll_frame(
		self: Pin<&mut Self>,
		cx: &mut Context<'_>,
	) -> Poll<Option<Result<http_body::Frame<Self::Data>, Self::Error>>> {
		let this = self.project();
		match this.inner.poll_frame(cx) {
			Poll::Ready(Some(Ok(frame))) => {
				if let Some(guard) = this.guard.as_ref() {
					if frame.data_ref().map_or(true, hyper::body::Buf::has_remaining) {
						guard.refresh();
					}
				}
				Poll::Ready(Some(Ok(frame)))
			}
			other => other,
		}
	}

	fn is_end_stream(&self) -> bool {
		self.inner.is_end_stream()
	}

	fn size_hint(&self) -> http_body::SizeHint {
		self.inner.size_hint()
	}
}

#[derive(Clone)]
struct UpgradeAwareHyperService<S> {
	service: S,
	response_tracker: ConnectionResponseTracker,
}

impl<S> UpgradeAwareHyperService<S> {
	fn new(service: S, response_tracker: ConnectionResponseTracker) -> Self {
		Self { service, response_tracker }
	}
}

#[pin_project]
struct UpgradeAwareHyperServiceFuture<F> {
	#[pin]
	future: F,
	response_tracker: ConnectionResponseTracker,
}

impl<F, B, E> Future for UpgradeAwareHyperServiceFuture<F>
where
	F: Future<Output = Result<http::Response<B>, E>>,
	B: http_body::Body,
{
	type Output = Result<http::Response<DeadlineTrackedBody<B>>, E>;

	fn poll(self: Pin<&mut Self>, cx: &mut Context<'_>) -> Poll<Self::Output> {
		let this = self.project();
		match this.future.poll(cx) {
			Poll::Ready(Ok(resp)) => {
				if resp.status() == http::StatusCode::SWITCHING_PROTOCOLS {
					this.response_tracker.disable();
					return Poll::Ready(Ok(resp.map(DeadlineTrackedBody::untracked)));
				}
				let tracker = this.response_tracker;
				Poll::Ready(Ok(resp.map(|body| {
					if body.is_end_stream() {
						DeadlineTrackedBody::untracked(body)
					} else {
						DeadlineTrackedBody::tracked(body, tracker)
					}
				})))
			}
			Poll::Ready(Err(err)) => Poll::Ready(Err(err)),
			Poll::Pending => Poll::Pending,
		}
	}
}

impl<S, Req, B> hyper::service::Service<Req> for UpgradeAwareHyperService<S>
where
	S: hyper::service::Service<Req, Response = http::Response<B>>,
	B: http_body::Body,
{
	type Response = http::Response<DeadlineTrackedBody<B>>;
	type Error = S::Error;
	type Future = UpgradeAwareHyperServiceFuture<S::Future>;

	fn call(&self, req: Req) -> Self::Future {
		UpgradeAwareHyperServiceFuture {
			future: self.service.call(req),
			response_tracker: self.response_tracker.clone(),
		}
	}
}

#[derive(Debug, Copy, Clone)]
pub(crate) struct TowerToHyperService<S> {
	service: S,
}

impl<S> TowerToHyperService<S> {
	pub(crate) fn new(service: S) -> Self {
		Self { service }
	}
}

impl<S> hyper::service::Service<HttpRequest<hyper::body::Incoming>> for TowerToHyperService<S>
where
	S: tower::Service<HttpRequest> + Clone,
{
	type Response = S::Response;
	type Error = S::Error;
	type Future = TowerToHyperServiceFuture<S, HttpRequest>;

	fn call(&self, req: HttpRequest<hyper::body::Incoming>) -> Self::Future {
		let req = req.map(HttpBody::new);
		TowerToHyperServiceFuture { future: self.service.clone().oneshot(req) }
	}
}

#[pin_project]
pub(crate) struct TowerToHyperServiceFuture<S, R>
where
	S: tower::Service<R>,
{
	#[pin]
	future: Oneshot<S, R>,
}

impl<S, R> std::future::Future for TowerToHyperServiceFuture<S, R>
where
	S: tower::Service<R>,
{
	type Output = Result<S::Response, S::Error>;

	#[inline]
	fn poll(self: Pin<&mut Self>, cx: &mut Context<'_>) -> Poll<Self::Output> {
		self.project().future.poll(cx)
	}
}

pub(crate) async fn serve_hyper_connection_with_graceful_shutdown<S, B, I>(
	io: I,
	service: S,
	http2_max_concurrent_streams: u32,
	write_timeout: Duration,
	stopped: impl Future<Output = ()>,
) -> Result<(), BoxError>
where
	S: hyper::service::Service<HttpRequest<hyper::body::Incoming>, Response = http::Response<B>> + Clone + Send + 'static,
	S::Future: Send + 'static,
	S::Error: Into<BoxError>,
	B: http_body::Body<Data = hyper::body::Bytes> + Send + 'static,
	B::Error: Into<BoxError>,
	I: tokio::io::AsyncRead + tokio::io::AsyncWrite + Send + Unpin + 'static,
{
	let (io, write_timeout_enabled) = TimeoutWriteIo::new(io, write_timeout);
	let response_tracker = ConnectionResponseTracker::new(write_timeout, write_timeout_enabled);
	let service = UpgradeAwareHyperService::new(service, response_tracker.clone());
	let io = TokioIo::new(io);

	let builder = http_connection_builder(http2_max_concurrent_streams);
	let conn = builder.serve_connection_with_upgrades(io, service);

	tokio::pin!(stopped, conn);

	tokio::select! {
		res = &mut conn => res,
		_ = response_tracker.wait_for_expired_response() => {
			Err(Box::new(std::io::Error::new(
				std::io::ErrorKind::TimedOut,
				"HTTP response stalled past timeout",
			)))
		}
		_ = stopped => {
			conn.as_mut().graceful_shutdown();
			tokio::select! {
				res = &mut conn => res,
				_ = response_tracker.wait_for_expired_response() => {
					Err(Box::new(std::io::Error::new(
						std::io::ErrorKind::TimedOut,
						"HTTP response stalled past timeout during shutdown",
					)))
				}
				_ = tokio::time::sleep(HTTP_GRACEFUL_SHUTDOWN_TIMEOUT) => {
					tracing::debug!(
						target: LOG_TARGET,
						"HTTP graceful shutdown drain timed out after {:?}",
						HTTP_GRACEFUL_SHUTDOWN_TIMEOUT,
					);
					Ok(())
				}
			}
		}
	}
}

/// Serve a service over a TCP connection without graceful shutdown.
/// This means that pending requests will be dropped when the server is stopped.
///
/// If you want to gracefully shutdown the server, use [`serve_with_graceful_shutdown`] instead.
pub async fn serve<S, B, I>(io: I, service: S) -> Result<(), BoxError>
where
	S: tower::Service<http::Request<hyper::body::Incoming>, Response = http::Response<B>> + Clone + Send + 'static,
	S::Future: Send,
	S::Response: Send,
	S::Error: Into<BoxError>,
	B: http_body::Body<Data = hyper::body::Bytes> + Send + 'static,
	B::Error: Into<BoxError>,
	I: tokio::io::AsyncRead + tokio::io::AsyncWrite + Send + Unpin + 'static,
{
	serve_hyper_connection_with_graceful_shutdown(
		io,
		hyper_util::service::TowerToHyperService::new(service),
		DEFAULT_HTTP2_MAX_CONCURRENT_STREAMS,
		DEFAULT_HTTP_WRITE_TIMEOUT,
		std::future::pending(),
	)
	.await
}

/// Serve a service over a TCP connection with graceful shutdown.
/// This means that pending requests will be completed before the server is stopped.
pub async fn serve_with_graceful_shutdown<S, B, I>(
	io: I,
	service: S,
	stopped: impl Future<Output = ()>,
) -> Result<(), BoxError>
where
	S: tower::Service<http::Request<hyper::body::Incoming>, Response = http::Response<B>> + Clone + Send + 'static,
	S::Future: Send,
	S::Response: Send,
	S::Error: Into<BoxError>,
	B: http_body::Body<Data = hyper::body::Bytes> + Send + 'static,
	B::Error: Into<BoxError>,
	I: tokio::io::AsyncRead + tokio::io::AsyncWrite + Send + Unpin + 'static,
{
	serve_hyper_connection_with_graceful_shutdown(
		io,
		hyper_util::service::TowerToHyperService::new(service),
		DEFAULT_HTTP2_MAX_CONCURRENT_STREAMS,
		DEFAULT_HTTP_WRITE_TIMEOUT,
		stopped,
	)
	.await
}

/// Helpers to deserialize a request with extensions.
pub(crate) mod deserialize {
	/// Helper to deserialize a request with extensions.
	pub(crate) fn from_slice_with_extensions(
		data: &[u8],
		extensions: http::Extensions,
	) -> Result<jsonrpsee_types::Request<'_>, serde_json::Error> {
		let mut req: jsonrpsee_types::Request = serde_json::from_slice(data)?;
		*req.extensions_mut() = extensions;
		Ok(req)
	}

	/// Helper to deserialize a request with extensions.
	pub(crate) fn from_str_with_extensions(
		data: &str,
		extensions: http::Extensions,
	) -> Result<jsonrpsee_types::Request<'_>, serde_json::Error> {
		let mut req: jsonrpsee_types::Request = serde_json::from_str(data)?;
		*req.extensions_mut() = extensions;
		Ok(req)
	}
}
