use std::collections::VecDeque;
use std::sync::Arc;
use std::time::{Duration, Instant};

use crate::future::{IntervalStream, SessionClose};
use crate::middleware::rpc::{RpcService, RpcServiceBuilder, RpcServiceCfg, RpcServiceT};
use crate::server::{handle_rpc_call, ConnectionState, ServerConfig};
use crate::utils::MAX_IN_FLIGHT_CALLS_PER_CONN;
use crate::{HttpBody, HttpRequest, HttpResponse, PingConfig, LOG_TARGET};

use futures_util::io::{BufReader, BufWriter};
use futures_util::{Future, StreamExt, TryStreamExt};
use hyper::upgrade::Upgraded;
use hyper_util::rt::TokioIo;
use jsonrpsee_core::server::{BoundedSubscriptions, MethodSink, Methods};
use jsonrpsee_types::error::{reject_too_big_request, ErrorCode};
use jsonrpsee_types::Id;
use soketto::connection::Error as SokettoError;
use soketto::data::ByteSlice125;

use tokio::sync::{mpsc, oneshot, watch, OwnedSemaphorePermit, Semaphore};
use tokio::time::{interval_at, MissedTickBehavior};
use tokio_stream::wrappers::ReceiverStream;
use tokio_util::compat::{Compat, TokioAsyncReadCompatExt};

const POST_STOP_DRAIN_TIMEOUT: Duration = Duration::from_secs(5);
const CLOSE_FRAME_TIMEOUT: Duration = Duration::from_secs(1);

pub(crate) type Sender = soketto::Sender<BufReader<BufWriter<Compat<TokioIo<Upgraded>>>>>;
pub(crate) type Receiver = soketto::Receiver<BufReader<BufWriter<Compat<TokioIo<Upgraded>>>>>;

pub use soketto::handshake::http::is_upgrade_request;

enum Incoming {
	Data(Vec<u8>),
	Pong,
}

pub(crate) async fn send_message(sender: &mut Sender, response: String) -> Result<(), SokettoError> {
	sender.send_text_owned(response).await?;
	sender.flush().await.map_err(Into::into)
}

pub(crate) async fn send_ping(sender: &mut Sender) -> Result<(), SokettoError> {
	tracing::debug!(target: LOG_TARGET, "Send ping");
	// Submit empty slice as "optional" parameter.
	let slice: &[u8] = &[];
	// Byte slice fails if the provided slice is larger than 125 bytes.
	let byte_slice = ByteSlice125::try_from(slice).expect("Empty slice should fit into ByteSlice125");
	sender.send_ping(byte_slice).await?;
	sender.flush().await.map_err(Into::into)
}

pub(crate) struct BackgroundTaskParams<S> {
	pub(crate) server_cfg: ServerConfig,
	pub(crate) conn: ConnectionState,
	pub(crate) ws_sender: Sender,
	pub(crate) ws_receiver: Receiver,
	pub(crate) rpc_service: S,
	pub(crate) sink: MethodSink,
	pub(crate) rx: mpsc::Receiver<String>,
	pub(crate) pending_calls_completed: mpsc::Receiver<()>,
	pub(crate) on_session_close: Option<SessionClose>,
	pub(crate) extensions: http::Extensions,
}

pub(crate) async fn background_task<S>(params: BackgroundTaskParams<S>)
where
	for<'a> S: RpcServiceT<'a> + Send + Sync + 'static,
{
	let BackgroundTaskParams {
		server_cfg,
		conn,
		ws_sender,
		ws_receiver,
		rpc_service,
		sink,
		rx,
		pending_calls_completed,
		mut on_session_close,
		extensions,
	} = params;
	let ServerConfig {
		ping_config,
		batch_requests_config,
		max_request_body_size,
		max_response_body_size,
		message_buffer_capacity,
		..
	} = server_cfg;

	let (conn_tx, conn_rx) = oneshot::channel();
	let (backpressured_tx, mut backpressured_rx) = watch::channel(false);

	// Spawn another task that sends out the responses on the Websocket.
	let send_task_handle = tokio::spawn(send_task(SendTaskParams {
		rx,
		ws_sender,
		ping_config,
		server_stopped: conn.stop_handle.clone().shutdown(),
		stop: conn_rx,
		max_buffered_messages: message_buffer_capacity as usize,
		max_buffered_bytes: max_response_body_size as usize,
		backpressured_tx,
	}));

	let max_in_flight = (message_buffer_capacity as usize).clamp(1, MAX_IN_FLIGHT_CALLS_PER_CONN);
	let in_flight = Arc::new(Semaphore::new(max_in_flight));

	let stopped = conn.stop_handle.clone().shutdown();
	let rpc_service = Arc::new(rpc_service);

	tokio::pin!(stopped);

	let ws_stream = futures_util::stream::unfold(ws_receiver, |mut receiver| async {
		let mut data = Vec::new();
		match receiver.receive(&mut data).await {
			Ok(soketto::Incoming::Data(_)) => Some((Ok(Incoming::Data(data)), receiver)),
			Ok(soketto::Incoming::Pong(_)) => Some((Ok(Incoming::Pong), receiver)),
			Ok(soketto::Incoming::Closed(_)) | Err(SokettoError::Closed) => None,
			// The closing reason is already logged by `soketto` trace log level.
			// Return the `Closed` error to avoid logging unnecessary warnings on clean shutdown.
			Err(e) => Some((Err(e), receiver)),
		}
	})
	.fuse();

	tokio::pin!(ws_stream);
	let mut monitor = ReadMonitor::new(
		ws_stream,
		ping_config,
		message_buffer_capacity as usize,
		max_request_body_size as usize,
	);

	let result = loop {
		let permit =
			match wait_for_read_capacity(&in_flight, &sink, &mut backpressured_rx, &mut stopped, &mut monitor).await {
				ReadCapacity::Ready(permit) => permit,
				ReadCapacity::ConnectionClosed => break Ok(Shutdown::ConnectionClosed),
				ReadCapacity::Stopped => break Ok(Shutdown::Stopped),
				ReadCapacity::Err(err) => {
					tracing::debug!(target: LOG_TARGET, "WS error: {}; terminate connection: {}", err, conn.conn_id);
					break Err(err);
				}
			};

		let data = match try_recv(&sink, &mut stopped, &mut monitor).await {
			Receive::ConnectionClosed => break Ok(Shutdown::ConnectionClosed),
			Receive::Stopped => break Ok(Shutdown::Stopped),
			Receive::Ok(data) => data,
			Receive::Err(err) => {
				match err {
					SokettoError::Closed => {
						break Ok(Shutdown::ConnectionClosed);
					}
					SokettoError::MessageTooLarge { current, maximum } => {
						tracing::debug!(
							target: LOG_TARGET,
							"WS recv error: message too large current={}/max={}",
							current,
							maximum
						);
						drop(permit);
						let send_err = sink.send_error(Id::Null, reject_too_big_request(max_request_body_size));
						tokio::select! {
							res = send_err => {
								if res.is_err() {
									break Ok(Shutdown::ConnectionClosed);
								}
							}
							_ = &mut stopped => break Ok(Shutdown::Stopped),
						}

						continue;
					}
					err => {
						tracing::debug!(target: LOG_TARGET, "WS error: {}; terminate connection: {}", err, conn.conn_id);
						break Err(err);
					}
				};
			}
		};

		let rpc_service = rpc_service.clone();
		let sink = sink.clone();
		let extensions = extensions.clone();

		tokio::spawn(async move {
			let _permit = permit;
			let first_non_whitespace = data.iter().enumerate().take(128).find(|(_, byte)| !byte.is_ascii_whitespace());

			let (idx, is_single) = match first_non_whitespace {
				Some((start, b'{')) => (start, true),
				Some((start, b'[')) => (start, false),
				_ => {
					_ = sink.send_error(Id::Null, ErrorCode::ParseError.into()).await;
					return;
				}
			};

			if let Some(rp) = handle_rpc_call(
				&data[idx..],
				is_single,
				batch_requests_config,
				max_response_body_size,
				&*rpc_service,
				extensions,
			)
			.await
			{
				if !rp.is_subscription() {
					let is_success = rp.is_success();
					let (serialized_rp, mut on_close) = rp.into_parts();

					// The connection is closed, just quit.
					if sink.send(serialized_rp).await.is_err() {
						return;
					}

					// Notify that the message has been sent out to the internal
					// WebSocket buffer.
					if let Some(n) = on_close.take() {
						n.notify(is_success);
					}
				}
			}
		});
	};

	// Drive all running methods to completion.
	// **NOTE** Do not return early in this function. This `await` needs to run to guarantee
	// proper drop behaviour.
	drop(rpc_service);
	graceful_shutdown(result, pending_calls_completed, monitor.ws_stream, conn_tx, send_task_handle).await;

	drop(conn);

	if let Some(c) = on_session_close.take() {
		c.close();
	}
}

struct ReadMonitor<T> {
	ws_stream: T,
	inactivity_check: IntervalStream,
	ping_config: Option<PingConfig>,
	last_active: Instant,
	missed_pings: usize,
	pending_frames: VecDeque<Result<Vec<u8>, SokettoError>>,
	pending_bytes: usize,
	max_pending_frames: usize,
	max_pending_bytes: usize,
	read_paused_since: Option<tokio::time::Instant>,
}

impl<T> ReadMonitor<T> {
	fn new(
		ws_stream: T,
		ping_config: Option<PingConfig>,
		max_pending_frames: usize,
		max_pending_bytes: usize,
	) -> Self {
		let inactivity_check = match ping_config {
			Some(p) => {
				let mut ticker = interval_at(tokio::time::Instant::now() + p.ping_interval, p.ping_interval);
				ticker.set_missed_tick_behavior(MissedTickBehavior::Delay);
				IntervalStream::new(ticker)
			}
			None => IntervalStream::pending(),
		};

		Self {
			ws_stream,
			inactivity_check,
			ping_config,
			last_active: Instant::now(),
			missed_pings: 0,
			pending_frames: VecDeque::new(),
			pending_bytes: 0,
			max_pending_frames: max_pending_frames.max(1),
			max_pending_bytes: max_pending_bytes.max(1),
			read_paused_since: None,
		}
	}

	fn can_read_more(&self) -> bool {
		self.pending_frames.len() < self.max_pending_frames && self.pending_bytes < self.max_pending_bytes
	}

	fn sync_read_pause(&mut self) -> (bool, Option<tokio::time::Instant>) {
		if self.can_read_more() {
			if self.read_paused_since.take().is_some() {
				self.last_active = Instant::now();
			}
			(true, None)
		} else {
			let paused_since = *self.read_paused_since.get_or_insert_with(tokio::time::Instant::now);
			let deadline = self.ping_config.map(|p| paused_since + p.inactive_limit.max(p.ping_interval));
			(false, deadline)
		}
	}

	fn push_pending(&mut self, frame: Result<Vec<u8>, SokettoError>) {
		if let Ok(data) = &frame {
			self.pending_bytes = self.pending_bytes.saturating_add(data.len());
		}
		self.pending_frames.push_back(frame);
	}

	fn pop_pending(&mut self) -> Option<Result<Vec<u8>, SokettoError>> {
		let frame = self.pending_frames.pop_front()?;
		if let Ok(data) = &frame {
			self.pending_bytes = self.pending_bytes.saturating_sub(data.len());
		}
		if self.read_paused_since.is_some() {
			if self.can_read_more() {
				self.read_paused_since = None;
				self.last_active = Instant::now();
			} else {
				self.read_paused_since = Some(tokio::time::Instant::now());
			}
		}
		Some(frame)
	}

	fn inactivity_exceeded(&mut self) -> bool {
		let Some(p) = self.ping_config else {
			return false;
		};
		if self.last_active.elapsed() > p.inactive_limit {
			self.missed_pings += 1;

			if self.missed_pings >= p.max_failures {
				tracing::debug!(
					target: LOG_TARGET,
					"WS ping/pong inactivity limit `{}` exceeded; closing connection",
					p.max_failures,
				);
				return true;
			}
		}
		false
	}
}

enum ReadCapacity {
	Ready(OwnedSemaphorePermit),
	ConnectionClosed,
	Stopped,
	Err(SokettoError),
}

async fn acquire_read_capacity(
	in_flight: &Arc<Semaphore>,
	sink: &MethodSink,
	backpressured: &mut watch::Receiver<bool>,
) -> Option<OwnedSemaphorePermit> {
	let permit = tokio::select! {
		biased;
		_ = sink.closed() => return None,
		res = in_flight.clone().acquire_owned() => res.ok()?,
	};

	loop {
		if *backpressured.borrow_and_update() {
			if backpressured.changed().await.is_err() {
				return None;
			}
			continue;
		}

		if sink.has_capacity().await.is_err() {
			return None;
		}

		if !*backpressured.borrow_and_update() {
			return Some(permit);
		}
	}
}

async fn wait_for_read_capacity<T, S>(
	in_flight: &Arc<Semaphore>,
	sink: &MethodSink,
	backpressured: &mut watch::Receiver<bool>,
	stopped: &mut S,
	monitor: &mut ReadMonitor<T>,
) -> ReadCapacity
where
	S: Future<Output = ()> + Unpin,
	T: StreamExt<Item = Result<Incoming, SokettoError>> + Unpin,
{
	let capacity_fut = acquire_read_capacity(in_flight, sink, backpressured);
	tokio::pin!(capacity_fut);

	loop {
		let (can_read, pause_deadline) = monitor.sync_read_pause();
		let pause_sleep = async {
			match pause_deadline {
				Some(deadline) => tokio::time::sleep_until(deadline).await,
				None => std::future::pending().await,
			}
		};

		tokio::select! {
			biased;
			_ = &mut *stopped => return ReadCapacity::Stopped,
			maybe_permit = &mut capacity_fut => match maybe_permit {
				Some(permit) => return ReadCapacity::Ready(permit),
				None => return ReadCapacity::ConnectionClosed,
			},
			_ = pause_sleep, if pause_deadline.is_some() => {
				tracing::debug!(
					target: LOG_TARGET,
					"WS ingress queue stayed full past read-pause deadline; closing connection",
				);
				return ReadCapacity::ConnectionClosed;
			}
			item = monitor.ws_stream.next(), if can_read => match item {
				None | Some(Err(SokettoError::Closed)) => return ReadCapacity::ConnectionClosed,
				Some(Ok(Incoming::Pong)) => {
					monitor.last_active = Instant::now();
				}
				Some(Ok(Incoming::Data(data))) => {
					monitor.last_active = Instant::now();
					monitor.push_pending(Ok(data));
				}
				Some(Err(err @ SokettoError::MessageTooLarge { .. })) => {
					monitor.last_active = Instant::now();
					monitor.push_pending(Err(err));
				}
				Some(Err(err)) => return ReadCapacity::Err(err),
			},
			_ = monitor.inactivity_check.next(), if can_read && monitor.ping_config.is_some() => {
				if monitor.inactivity_exceeded() {
					return ReadCapacity::ConnectionClosed;
				}
			}
		}
	}
}

fn update_backpressure(
	backpressured_tx: &watch::Sender<bool>,
	queue_len: usize,
	buffered_bytes: usize,
	max_buffered_messages: usize,
	max_buffered_bytes: usize,
) {
	let is_backpressured = queue_len >= max_buffered_messages || buffered_bytes >= max_buffered_bytes;
	backpressured_tx.send_if_modified(|current| {
		if *current != is_backpressured {
			*current = is_backpressured;
			true
		} else {
			false
		}
	});
}

enum SendTaskShutdown {
	Drain,
	Abort,
}

struct SendTaskParams<S> {
	rx: mpsc::Receiver<String>,
	ws_sender: Sender,
	ping_config: Option<PingConfig>,
	server_stopped: S,
	stop: oneshot::Receiver<SendTaskShutdown>,
	max_buffered_messages: usize,
	max_buffered_bytes: usize,
	backpressured_tx: watch::Sender<bool>,
}

fn compute_write_deadline(
	stall_timeout: Option<Duration>,
	shutdown_deadline: Option<tokio::time::Instant>,
) -> Option<tokio::time::Instant> {
	let stall_deadline = stall_timeout.map(|d| tokio::time::Instant::now() + d);
	match (stall_deadline, shutdown_deadline) {
		(Some(a), Some(b)) => Some(a.min(b)),
		(Some(a), None) => Some(a),
		(None, Some(b)) => Some(b),
		(None, None) => None,
	}
}

/// Sends a WebSocket ping while honoring stop, shutdown, and stall deadlines.
/// Returns `false` if the send task should abort.
async fn send_ping_guarded<S>(
	ws_sender: &mut Sender,
	stop: &mut oneshot::Receiver<SendTaskShutdown>,
	server_stopped: &mut std::pin::Pin<&mut S>,
	server_stopped_fired: &mut bool,
	shutdown_deadline: &mut Option<tokio::time::Instant>,
	stall_timeout: Option<Duration>,
) -> bool
where
	S: Future<Output = ()> + Send,
{
	let ping_fut = send_ping(ws_sender);
	let write_deadline = compute_write_deadline(stall_timeout, *shutdown_deadline)
		.unwrap_or_else(|| tokio::time::Instant::now() + POST_STOP_DRAIN_TIMEOUT);
	let stall_sleep = tokio::time::sleep_until(write_deadline);
	tokio::pin!(ping_fut, stall_sleep);

	loop {
		tokio::select! {
			biased;
			_ = &mut *stop => return false,
			res = &mut ping_fut => {
				if let Err(err) = res {
					tracing::debug!(target: LOG_TARGET, "WS send ping error: {}", err);
					return false;
				}
				return true;
			}
			_ = server_stopped.as_mut(), if !*server_stopped_fired => {
				*server_stopped_fired = true;
				let deadline = *shutdown_deadline
					.get_or_insert_with(|| tokio::time::Instant::now() + POST_STOP_DRAIN_TIMEOUT);
				if deadline < stall_sleep.deadline() {
					stall_sleep.as_mut().reset(deadline);
				}
			}
			_ = &mut stall_sleep => {
				tracing::debug!(target: LOG_TARGET, "WS ping stalled past deadline; closing connection");
				return false;
			}
		}
	}
}

/// A task that waits for new messages via the `rx` handoff channel and sends them out on the
/// WebSocket, buffering at most `max_buffered_messages` messages and `max_buffered_bytes` bytes.
async fn send_task<S>(params: SendTaskParams<S>)
where
	S: Future<Output = ()> + Send,
{
	let SendTaskParams {
		mut rx,
		mut ws_sender,
		ping_config,
		server_stopped,
		mut stop,
		max_buffered_messages,
		max_buffered_bytes,
		backpressured_tx,
	} = params;

	// Emit an initial ping immediately to stay in sync with the receive task, which starts
	// measuring peer activity as soon as the connection starts.
	let mut next_ping_at = ping_config.map(|_| tokio::time::Instant::now());
	let stall_timeout = ping_config.map(|p| p.inactive_limit.max(p.ping_interval));
	let max_buffered_messages = max_buffered_messages.max(1);
	let max_buffered_bytes = max_buffered_bytes.max(1);

	let mut queue: VecDeque<String> = VecDeque::new();
	let mut buffered_bytes: usize = 0;
	let mut rx_closed = false;
	let mut drain_requested = false;
	let mut server_stopped_fired = false;
	let mut shutdown_deadline: Option<tokio::time::Instant> = None;
	let mut clean_close = true;

	tokio::pin!(server_stopped);

	'outer: loop {
		if !drain_requested && next_ping_at.is_some_and(|due| tokio::time::Instant::now() >= due) {
			if !send_ping_guarded(
				&mut ws_sender,
				&mut stop,
				&mut server_stopped,
				&mut server_stopped_fired,
				&mut shutdown_deadline,
				stall_timeout,
			)
			.await
			{
				clean_close = false;
				break 'outer;
			}
			next_ping_at = ping_config.map(|p| tokio::time::Instant::now() + p.ping_interval);
		}

		let next_message = if let Some(queued) = queue.pop_front() {
			update_backpressure(&backpressured_tx, queue.len(), buffered_bytes, max_buffered_messages, max_buffered_bytes);
			queued
		} else if drain_requested {
			match rx.try_recv() {
				Ok(message) => {
					buffered_bytes = buffered_bytes.saturating_add(message.len());
					message
				}
				Err(_) => break,
			}
		} else if rx_closed {
			break;
		} else {
			loop {
				let ping_sleep = async {
					match next_ping_at {
						Some(due) => tokio::time::sleep_until(due).await,
						None => std::future::pending().await,
					}
				};
				tokio::select! {
					biased;
					res = &mut stop => match res {
						Ok(SendTaskShutdown::Abort) => {
							clean_close = false;
							break 'outer;
						}
						Ok(SendTaskShutdown::Drain) | Err(_) => {
							drain_requested = true;
							shutdown_deadline
								.get_or_insert_with(|| tokio::time::Instant::now() + POST_STOP_DRAIN_TIMEOUT);
							if let Ok(message) = rx.try_recv() {
								buffered_bytes = buffered_bytes.saturating_add(message.len());
								break message;
							}
							break 'outer;
						}
					},
					_ = &mut server_stopped, if !server_stopped_fired => {
						server_stopped_fired = true;
						shutdown_deadline
							.get_or_insert_with(|| tokio::time::Instant::now() + POST_STOP_DRAIN_TIMEOUT);
					}
					_ = ping_sleep, if next_ping_at.is_some() => {
						if !send_ping_guarded(
							&mut ws_sender,
							&mut stop,
							&mut server_stopped,
							&mut server_stopped_fired,
							&mut shutdown_deadline,
							stall_timeout,
						)
						.await
						{
							clean_close = false;
							break 'outer;
						}
						next_ping_at = ping_config.map(|p| tokio::time::Instant::now() + p.ping_interval);
					}
					msg = rx.recv() => match msg {
						Some(message) => {
							buffered_bytes = buffered_bytes.saturating_add(message.len());
							update_backpressure(
								&backpressured_tx,
								queue.len(),
								buffered_bytes,
								max_buffered_messages,
								max_buffered_bytes,
							);
							break message;
						}
						None => break 'outer,
					},
				}
			}
		};

		if shutdown_deadline.is_some_and(|deadline| tokio::time::Instant::now() >= deadline) {
			clean_close = false;
			break 'outer;
		}

		let message_len = next_message.len();
		let send_fut = send_message(&mut ws_sender, next_message);
		let write_deadline = compute_write_deadline(stall_timeout, shutdown_deadline);
		let stall_sleep = tokio::time::sleep_until(
			write_deadline.unwrap_or_else(|| tokio::time::Instant::now() + POST_STOP_DRAIN_TIMEOUT),
		);
		let mut timeout_enabled = write_deadline.is_some();
		tokio::pin!(send_fut, stall_sleep);

		loop {
			let can_buffer = !rx_closed
				&& !drain_requested
				&& queue.len() < max_buffered_messages
				&& buffered_bytes < max_buffered_bytes;

			tokio::select! {
				biased;
				res = &mut stop, if !drain_requested => match res {
					Ok(SendTaskShutdown::Abort) => {
						clean_close = false;
						break 'outer;
					}
					Ok(SendTaskShutdown::Drain) | Err(_) => {
						drain_requested = true;
						let deadline = *shutdown_deadline
							.get_or_insert_with(|| tokio::time::Instant::now() + POST_STOP_DRAIN_TIMEOUT);
						if !timeout_enabled || deadline < stall_sleep.deadline() {
							stall_sleep.as_mut().reset(deadline);
							timeout_enabled = true;
						}
					}
				},
				res = &mut send_fut => {
					buffered_bytes = buffered_bytes.saturating_sub(message_len);
					if let Err(err) = res {
						tracing::debug!(target: LOG_TARGET, "WS send error: {}", err);
						clean_close = false;
						break 'outer;
					}
					update_backpressure(
						&backpressured_tx,
						queue.len(),
						buffered_bytes,
						max_buffered_messages,
						max_buffered_bytes,
					);
					break;
				}
				msg = rx.recv(), if can_buffer => match msg {
					Some(queued) => {
						buffered_bytes = buffered_bytes.saturating_add(queued.len());
						queue.push_back(queued);
						update_backpressure(
							&backpressured_tx,
							queue.len(),
							buffered_bytes,
							max_buffered_messages,
							max_buffered_bytes,
						);
					}
					None => {
						rx_closed = true;
					}
				},
				_ = &mut server_stopped, if !server_stopped_fired => {
					server_stopped_fired = true;
					let deadline = *shutdown_deadline
						.get_or_insert_with(|| tokio::time::Instant::now() + POST_STOP_DRAIN_TIMEOUT);
					if !timeout_enabled || deadline < stall_sleep.deadline() {
						stall_sleep.as_mut().reset(deadline);
						timeout_enabled = true;
					}
				}
				_ = &mut stall_sleep, if timeout_enabled => {
					tracing::debug!(target: LOG_TARGET, "WS send stalled past deadline; closing connection");
					clean_close = false;
					break 'outer;
				}
			}
		}
	}

	drop(queue);
	rx.close();
	if clean_close {
		let _ = tokio::time::timeout(CLOSE_FRAME_TIMEOUT, ws_sender.close()).await;
	}
}

enum Receive {
	ConnectionClosed,
	Stopped,
	Err(SokettoError),
	Ok(Vec<u8>),
}

/// Attempts to read data from WebSocket; stops if the server shuts down or the connection closes.
async fn try_recv<T, S>(sink: &MethodSink, stopped: &mut S, monitor: &mut ReadMonitor<T>) -> Receive
where
	S: Future<Output = ()> + Unpin,
	T: StreamExt<Item = Result<Incoming, SokettoError>> + Unpin,
{
	if let Some(pending) = monitor.pop_pending() {
		return match pending {
			Ok(data) => Receive::Ok(data),
			Err(err) => Receive::Err(err),
		};
	}

	let _ = monitor.sync_read_pause();

	loop {
		tokio::select! {
			biased;
			_ = &mut *stopped => break Receive::Stopped,
			_ = sink.closed() => break Receive::ConnectionClosed,
			item = monitor.ws_stream.next() => match item {
				None => break Receive::ConnectionClosed,
				Some(Ok(Incoming::Data(data))) => {
					monitor.last_active = Instant::now();
					break Receive::Ok(data);
				}
				Some(Ok(Incoming::Pong)) => {
					monitor.last_active = Instant::now();
				}
				Some(Err(err)) => break Receive::Err(err),
			},
			_ = monitor.inactivity_check.next(), if monitor.ping_config.is_some() => {
				if monitor.inactivity_exceeded() {
					break Receive::ConnectionClosed;
				}
			}
		}
	}
}

#[derive(Debug, Copy, Clone)]
pub(crate) enum Shutdown {
	Stopped,
	ConnectionClosed,
}

/// Enforce a graceful shutdown.
///
/// This will return once the connection has been terminated or all pending calls have been executed.
async fn graceful_shutdown<S>(
	result: Result<Shutdown, SokettoError>,
	pending_calls: mpsc::Receiver<()>,
	ws_stream: S,
	mut conn_tx: oneshot::Sender<SendTaskShutdown>,
	send_task_handle: tokio::task::JoinHandle<()>,
) where
	S: StreamExt<Item = Result<Incoming, SokettoError>> + Unpin,
{
	let pending_calls = ReceiverStream::new(pending_calls);

	let shutdown_mode = if let Ok(Shutdown::Stopped) = result {
		let graceful_shutdown = pending_calls.for_each(|_| async {});
		let disconnect = ws_stream.try_for_each(|_| async { Ok(()) });

		tokio::select! {
			_ = graceful_shutdown => SendTaskShutdown::Drain,
			res = disconnect => {
				if let Err(err) = res {
					tracing::warn!(target: LOG_TARGET, "Graceful shutdown terminated because of error: `{err}`");
				}
				SendTaskShutdown::Abort
			}
			_ = conn_tx.closed() => SendTaskShutdown::Abort,
		}
	} else {
		SendTaskShutdown::Abort
	};

	// Send a message to close down the "send task".
	_ = conn_tx.send(shutdown_mode);
	// Ensure that send task has been closed.
	_ = send_task_handle.await;
}

/// Low-level API that tries to upgrade the HTTP connection to a WebSocket connection.
///
/// Returns `Ok((http_response, conn_fut))` if the WebSocket connection was successfully established
/// otherwise `Err(http_response)`.
///
/// `conn_fut` is a future that drives the WebSocket connection
/// and if it's dropped the connection will be closed.
///
/// Because this API depends on [`hyper`] the response needs to be sent
/// to complete the HTTP request.
///
/// ```no_run
/// use jsonrpsee_server::{ws, ServerConfig, Methods, ConnectionState, HttpRequest, HttpResponse};
/// use jsonrpsee_server::middleware::rpc::{RpcServiceBuilder, RpcServiceT, RpcService};
///
/// async fn handle_websocket_conn<L>(
///     req: HttpRequest,
///     server_cfg: ServerConfig,
///     methods: impl Into<Methods> + 'static,
///     conn: ConnectionState,
///     rpc_middleware: RpcServiceBuilder<L>,
///     mut disconnect: tokio::sync::mpsc::Receiver<()>
/// ) -> HttpResponse
/// where
///     L: for<'a> tower::Layer<RpcService> + 'static,
///     <L as tower::Layer<RpcService>>::Service: Send + Sync + 'static,
///     for<'a> <L as tower::Layer<RpcService>>::Service: RpcServiceT<'a> + 'static,
/// {
///   match ws::connect(req, server_cfg, methods, conn, rpc_middleware).await {
///     Ok((rp, conn_fut)) => {
///         tokio::spawn(async move {
///             // Keep the connection alive until
///             // a close signal is sent.
///             tokio::select! {
///                 _ = conn_fut => (),
///                 _ = disconnect.recv() => (),
///             }
///         });
///         rp
///     }
///     Err(rp) => rp,
///   }
/// }
/// ```
pub async fn connect<L, B>(
	req: HttpRequest<B>,
	server_cfg: ServerConfig,
	methods: impl Into<Methods>,
	conn: ConnectionState,
	rpc_middleware: RpcServiceBuilder<L>,
) -> Result<(HttpResponse, impl Future<Output = ()>), HttpResponse>
where
	L: for<'a> tower::Layer<RpcService>,
	<L as tower::Layer<RpcService>>::Service: Send + Sync + 'static,
	for<'a> <L as tower::Layer<RpcService>>::Service: RpcServiceT<'a>,
{
	let mut server = soketto::handshake::http::Server::new();

	match server.receive_request(&req) {
		Ok(response) => {
			let (tx, rx) = mpsc::channel::<String>(1);
			let sink = MethodSink::new(tx);

			// On each method call the `pending_calls` is cloned
			// then when all pending_calls are dropped
			// a graceful shutdown can has occur.
			let (pending_calls, pending_calls_completed) = mpsc::channel::<()>(1);

			let rpc_service_cfg = RpcServiceCfg::CallsAndSubscriptions {
				bounded_subscriptions: BoundedSubscriptions::new(server_cfg.max_subscriptions_per_connection),
				id_provider: server_cfg.id_provider.clone(),
				sink: sink.clone(),
				_pending_calls: pending_calls,
			};

			let rpc_service = RpcService::new(
				methods.into(),
				server_cfg.max_response_body_size as usize,
				conn.conn_id.into(),
				rpc_service_cfg,
			);

			let rpc_service = rpc_middleware.service(rpc_service);

			// Note: This can't possibly be fulfilled until the HTTP response
			// is returned below, so that's why it's a separate async block
			let fut = async move {
				let extensions = req.extensions().clone();

				let upgraded = match hyper::upgrade::on(req).await {
					Ok(upgraded) => upgraded,
					Err(e) => {
						tracing::debug!(target: LOG_TARGET, "WS upgrade handshake failed: {}", e);
						return;
					}
				};

				let io = TokioIo::new(upgraded);

				let stream = BufReader::new(BufWriter::new(io.compat()));
				let mut ws_builder = server.into_builder(stream);
				ws_builder.set_max_message_size(server_cfg.max_response_body_size as usize);
				let (sender, receiver) = ws_builder.finish();

				let params = BackgroundTaskParams {
					server_cfg,
					conn,
					ws_sender: sender,
					ws_receiver: receiver,
					rpc_service,
					sink,
					rx,
					pending_calls_completed,
					on_session_close: None,
					extensions,
				};

				background_task(params).await;
			};

			Ok((response.map(|()| HttpBody::default()), fut))
		}
		Err(e) => {
			tracing::debug!(target: LOG_TARGET, "WS upgrade handshake failed: {}", e);
			Err(HttpResponse::new(HttpBody::from(format!("WS upgrade handshake failed: {e}"))))
		}
	}
}
