use std::collections::VecDeque;
use std::sync::Arc;
use std::time::Duration;

use crate::future::{IntervalStream, SessionClose};
use crate::middleware::rpc::{RpcService, RpcServiceBuilder, RpcServiceCfg, RpcServiceT};
use crate::server::{handle_rpc_call, ConnectionState, ServerConfig};
use crate::{BatchRequestConfig, HttpBody, HttpRequest, HttpResponse, PingConfig, LOG_TARGET};

use futures_util::io::{BufReader, BufWriter};
use futures_util::{Future, StreamExt, TryStreamExt};
use hyper::upgrade::Upgraded;
use hyper_util::rt::TokioIo;
use jsonrpsee_core::server::{BoundedSubscriptions, MethodCallback, MethodSink, Methods};
use jsonrpsee_core::JsonRawValue;
use jsonrpsee_types::error::{reject_too_big_request, ErrorCode};
use jsonrpsee_types::{ErrorObject, Id, Response, ResponsePayload};
use soketto::connection::Error as SokettoError;
use soketto::data::ByteSlice125;

use tokio::sync::{mpsc, oneshot, watch, OwnedSemaphorePermit, Semaphore};
use tokio::time::{interval_at, Instant, MissedTickBehavior};
use tokio_stream::wrappers::ReceiverStream;
use tokio_util::compat::{Compat, TokioAsyncReadCompatExt};

const MAX_SUBSCRIPTION_SINK_CAPACITY: usize = 8;
const MAX_CONCURRENT_UNSUBSCRIBES: usize = 16;
const POST_STOP_DRAIN_TIMEOUT: Duration = Duration::from_secs(5);
const CLOSE_FRAME_TIMEOUT: Duration = Duration::from_secs(1);

pub(crate) type Sender = soketto::Sender<BufReader<BufWriter<Compat<TokioIo<Upgraded>>>>>;
pub(crate) type Receiver = soketto::Receiver<BufReader<BufWriter<Compat<TokioIo<Upgraded>>>>>;

pub use soketto::handshake::http::is_upgrade_request;

pub(crate) fn subscription_sink_capacity(message_buffer_capacity: u32) -> usize {
	(message_buffer_capacity as usize).clamp(1, MAX_SUBSCRIPTION_SINK_CAPACITY)
}

enum Incoming {
	Data(Vec<u8>),
	Pong,
}

fn serialize_error(id: Id<'_>, err: ErrorObject<'_>) -> String {
	serde_json::to_string(&Response::new(ResponsePayload::<()>::error_borrowed(err), id))
		.expect("JSON-RPC error serialization is infallible; qed")
}

fn is_single_unsubscribe(req: &jsonrpsee_types::Request<'_>, methods: &Methods) -> bool {
	matches!(methods.method_with_name(&req.method), Some((_, MethodCallback::Unsubscription(_))))
}

fn is_unsubscribe_request(data: &[u8], methods: &Methods, batch_requests_config: BatchRequestConfig) -> bool {
	let Some((idx, first_byte)) = data.iter().enumerate().take(128).find(|(_, byte)| !byte.is_ascii_whitespace()) else {
		return false;
	};

	match first_byte {
		b'{' => {
			let Ok(req) = serde_json::from_slice::<jsonrpsee_types::Request<'_>>(&data[idx..]) else {
				return false;
			};
			is_single_unsubscribe(&req, methods)
		}
		b'[' => {
			let max_len = match batch_requests_config {
				BatchRequestConfig::Disabled => return false,
				BatchRequestConfig::Limit(limit) => limit as usize,
				BatchRequestConfig::Unlimited => usize::MAX,
			};
			let Ok(batch) = serde_json::from_slice::<Vec<&JsonRawValue>>(&data[idx..]) else {
				return false;
			};
			if batch.is_empty() || batch.len() > max_len {
				return false;
			}
			batch.into_iter().all(|call| match serde_json::from_str::<jsonrpsee_types::Request<'_>>(call.get()) {
				Ok(req) => is_single_unsubscribe(&req, methods),
				Err(_) => false,
			})
		}
		_ => false,
	}
}

fn total_inactivity_budget(p: PingConfig) -> Duration {
	p.inactive_limit
		.max(p.ping_interval)
		.saturating_add(p.ping_interval.saturating_mul(p.max_failures.saturating_sub(1) as u32))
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
	pub(crate) methods: Methods,
	pub(crate) sink: MethodSink,
	pub(crate) rx: mpsc::Receiver<String>,
	pub(crate) pending_calls_completed: mpsc::Receiver<()>,
	pub(crate) on_session_close: Option<SessionClose>,
	pub(crate) extensions: http::Extensions,
}

#[allow(clippy::too_many_arguments)]
fn spawn_ws_call<S>(
	data: Vec<u8>,
	permit: OwnedSemaphorePermit,
	batch_requests_config: BatchRequestConfig,
	max_response_body_size: u32,
	rpc_service: Arc<S>,
	response_tx: mpsc::Sender<String>,
	extensions: http::Extensions,
) where
	for<'a> S: RpcServiceT<'a> + Send + Sync + 'static,
{
	tokio::spawn(async move {
		let _permit = permit;
		let first_non_whitespace = data.iter().enumerate().take(128).find(|(_, byte)| !byte.is_ascii_whitespace());

		let (idx, is_single) = match first_non_whitespace {
			Some((start, b'{')) => (start, true),
			Some((start, b'[')) => (start, false),
			_ => {
				_ = response_tx.send(serialize_error(Id::Null, ErrorCode::ParseError.into())).await;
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
				if response_tx.send(serialized_rp).await.is_err() {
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
		methods,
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
		max_in_flight_ws_calls_per_connection,
		..
	} = server_cfg;

	let max_in_flight =
		(max_in_flight_ws_calls_per_connection as usize).clamp(1, (message_buffer_capacity as usize).max(1));
	let in_flight = Arc::new(Semaphore::new(max_in_flight));
	let unsub_in_flight = Arc::new(Semaphore::new(MAX_CONCURRENT_UNSUBSCRIBES));

	let (conn_tx, conn_rx) = oneshot::channel();
	let (rpc_backpressured_tx, mut rpc_backpressured_rx) = watch::channel(false);
	let (rpc_tx, rpc_rx) = mpsc::channel::<String>(max_in_flight);
	let (unsub_tx, unsub_rx) = mpsc::channel::<String>(MAX_CONCURRENT_UNSUBSCRIBES);

	// Spawn another task that sends out the responses on the Websocket.
	let send_task_handle = tokio::spawn(send_task(SendTaskParams {
		sub_rx: rx,
		rpc_rx,
		unsub_rx,
		ws_sender,
		ping_config,
		server_stopped: conn.stop_handle.clone().shutdown(),
		stop: conn_rx,
		max_buffered_messages: message_buffer_capacity as usize,
		max_buffered_bytes: max_response_body_size as usize,
		rpc_backpressured_tx,
	}));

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
		(max_request_body_size as usize) / 4,
	);

	let result = loop {
		let permit = match wait_for_read_capacity(
			&in_flight,
			&unsub_in_flight,
			&rpc_tx,
			&mut rpc_backpressured_rx,
			&methods,
			batch_requests_config,
			&mut stopped,
			&mut monitor,
		)
		.await
		{
			ReadCapacity::Ready(permit) => permit,
			ReadCapacity::ReadyUnsubscribe(unsub_permit, data) => {
				spawn_ws_call(
					data,
					unsub_permit,
					batch_requests_config,
					max_response_body_size,
					rpc_service.clone(),
					unsub_tx.clone(),
					extensions.clone(),
				);
				continue;
			}
			ReadCapacity::ConnectionClosed => break Ok(Shutdown::ConnectionClosed),
			ReadCapacity::Stopped => break Ok(Shutdown::Stopped),
			ReadCapacity::Err(err) => {
				tracing::debug!(target: LOG_TARGET, "WS error: {}; terminate connection: {}", err, conn.conn_id);
				break Err(err);
			}
		};

		let data = match try_recv(&rpc_tx, &mut stopped, &mut monitor).await {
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
						let send_err =
							rpc_tx.send(serialize_error(Id::Null, reject_too_big_request(max_request_body_size)));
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

		if is_unsubscribe_request(&data, &methods, batch_requests_config) {
			if let Ok(unsub_permit) = unsub_in_flight.clone().try_acquire_owned() {
				drop(permit);
				spawn_ws_call(
					data,
					unsub_permit,
					batch_requests_config,
					max_response_body_size,
					rpc_service.clone(),
					unsub_tx.clone(),
					extensions.clone(),
				);
				continue;
			}
		}

		spawn_ws_call(
			data,
			permit,
			batch_requests_config,
			max_response_body_size,
			rpc_service.clone(),
			rpc_tx.clone(),
			extensions.clone(),
		);
	};

	// Drive all running methods to completion.
	// **NOTE** Do not return early in this function. This `await` needs to run to guarantee
	// proper drop behaviour.
	drop(rpc_service);
	drop(rpc_tx);
	drop(unsub_tx);
	drop(sink);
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
				let mut ticker = interval_at(Instant::now() + p.ping_interval, p.ping_interval);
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
		}
	}

	fn record_activity(&mut self) {
		self.last_active = Instant::now();
		self.missed_pings = 0;
	}

	fn can_read_more(&self) -> bool {
		self.pending_frames.len() < self.max_pending_frames
			&& (self.pending_bytes == 0 || self.pending_bytes < self.max_pending_bytes)
	}

	fn read_pause_state(&self) -> (bool, Option<Instant>) {
		if self.can_read_more() {
			(true, None)
		} else {
			let deadline = self.ping_config.map(|p| self.last_active + total_inactivity_budget(p));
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
		Some(frame)
	}

	fn take_pending_unsubscribe(&mut self, methods: &Methods, batch_requests_config: BatchRequestConfig) -> Option<Vec<u8>> {
		let idx = self.pending_frames.iter().position(|frame| match frame {
			Ok(data) => is_unsubscribe_request(data, methods, batch_requests_config),
			Err(_) => false,
		})?;
		let Some(Ok(data)) = self.pending_frames.remove(idx) else {
			return None;
		};
		self.pending_bytes = self.pending_bytes.saturating_sub(data.len());
		Some(data)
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
	ReadyUnsubscribe(OwnedSemaphorePermit, Vec<u8>),
	ConnectionClosed,
	Stopped,
	Err(SokettoError),
}

async fn acquire_read_capacity(
	in_flight: &Arc<Semaphore>,
	rpc_tx: &mpsc::Sender<String>,
	rpc_backpressured: &mut watch::Receiver<bool>,
) -> Option<OwnedSemaphorePermit> {
	let permit = tokio::select! {
		biased;
		_ = rpc_tx.closed() => return None,
		res = in_flight.clone().acquire_owned() => res.ok()?,
	};

	loop {
		if *rpc_backpressured.borrow_and_update() {
			if rpc_backpressured.changed().await.is_err() {
				return None;
			}
			continue;
		}

		if rpc_tx.reserve().await.is_err() {
			return None;
		}

		if !*rpc_backpressured.borrow_and_update() {
			return Some(permit);
		}
	}
}

#[allow(clippy::too_many_arguments)]
async fn wait_for_read_capacity<T, S>(
	in_flight: &Arc<Semaphore>,
	unsub_in_flight: &Arc<Semaphore>,
	rpc_tx: &mpsc::Sender<String>,
	rpc_backpressured: &mut watch::Receiver<bool>,
	methods: &Methods,
	batch_requests_config: BatchRequestConfig,
	stopped: &mut S,
	monitor: &mut ReadMonitor<T>,
) -> ReadCapacity
where
	S: Future<Output = ()> + Unpin,
	T: StreamExt<Item = Result<Incoming, SokettoError>> + Unpin,
{
	if !rpc_tx.is_closed() {
		if let Ok(unsub_permit) = unsub_in_flight.clone().try_acquire_owned() {
			if let Some(data) = monitor.take_pending_unsubscribe(methods, batch_requests_config) {
				return ReadCapacity::ReadyUnsubscribe(unsub_permit, data);
			}
		}
	}

	let capacity_fut = acquire_read_capacity(in_flight, rpc_tx, rpc_backpressured);
	tokio::pin!(capacity_fut);

	loop {
		let (can_read, pause_deadline) = monitor.read_pause_state();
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
					"WS ingress queue stayed full past inactivity budget; closing connection",
				);
				return ReadCapacity::ConnectionClosed;
			}
			item = monitor.ws_stream.next(), if can_read => match item {
				None | Some(Err(SokettoError::Closed)) => return ReadCapacity::ConnectionClosed,
				Some(Ok(Incoming::Pong)) => {
					monitor.record_activity();
				}
				Some(Ok(Incoming::Data(data))) => {
					monitor.record_activity();
					if is_unsubscribe_request(&data, methods, batch_requests_config) {
						if let Ok(unsub_permit) = unsub_in_flight.clone().try_acquire_owned() {
							return ReadCapacity::ReadyUnsubscribe(unsub_permit, data);
						}
					}
					monitor.push_pending(Ok(data));
				}
				Some(Err(err @ SokettoError::MessageTooLarge { .. })) => {
					monitor.record_activity();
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

#[derive(Copy, Clone, Eq, PartialEq)]
enum MessageKind {
	Unsub,
	Rpc,
	Sub,
}

struct SendTaskParams<S> {
	sub_rx: mpsc::Receiver<String>,
	rpc_rx: mpsc::Receiver<String>,
	unsub_rx: mpsc::Receiver<String>,
	ws_sender: Sender,
	ping_config: Option<PingConfig>,
	server_stopped: S,
	stop: oneshot::Receiver<SendTaskShutdown>,
	max_buffered_messages: usize,
	max_buffered_bytes: usize,
	rpc_backpressured_tx: watch::Sender<bool>,
}

fn compute_write_deadline(stall_timeout: Option<Duration>, shutdown_deadline: Option<Instant>) -> Option<Instant> {
	let stall_deadline = stall_timeout.map(|d| Instant::now() + d);
	match (stall_deadline, shutdown_deadline) {
		(Some(a), Some(b)) => Some(a.min(b)),
		(Some(a), None) => Some(a),
		(None, Some(b)) => Some(b),
		(None, None) => None,
	}
}

/// Sends a WebSocket ping while honoring stop, shutdown, and stall deadlines.
/// Transitions into drain mode on `SendTaskShutdown::Drain` so queued responses are not dropped.
/// Returns `false` if the send task should abort.
#[allow(clippy::too_many_arguments)]
async fn send_ping_guarded<S>(
	ws_sender: &mut Sender,
	stop: &mut oneshot::Receiver<SendTaskShutdown>,
	drain_requested: &mut bool,
	server_stopped: &mut std::pin::Pin<&mut S>,
	server_stopped_fired: &mut bool,
	shutdown_deadline: &mut Option<Instant>,
	stall_timeout: Option<Duration>,
) -> bool
where
	S: Future<Output = ()> + Send,
{
	let ping_fut = send_ping(ws_sender);
	let write_deadline = compute_write_deadline(stall_timeout, *shutdown_deadline)
		.unwrap_or_else(|| Instant::now() + POST_STOP_DRAIN_TIMEOUT);
	let stall_sleep = tokio::time::sleep_until(write_deadline);
	tokio::pin!(ping_fut, stall_sleep);

	loop {
		tokio::select! {
			biased;
			res = &mut *stop, if !*drain_requested => match res {
				Ok(SendTaskShutdown::Abort) => return false,
				Ok(SendTaskShutdown::Drain) | Err(_) => {
					*drain_requested = true;
					let deadline = *shutdown_deadline
						.get_or_insert_with(|| Instant::now() + POST_STOP_DRAIN_TIMEOUT);
					if deadline < stall_sleep.deadline() {
						stall_sleep.as_mut().reset(deadline);
					}
				}
			},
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
					.get_or_insert_with(|| Instant::now() + POST_STOP_DRAIN_TIMEOUT);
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

fn pop_next_queued(
	unsub_queue: &mut VecDeque<String>,
	rpc_queue: &mut VecDeque<String>,
	sub_queue: &mut VecDeque<String>,
	last_sent_was_rpc: &mut bool,
) -> Option<(MessageKind, String)> {
	if let Some(msg) = unsub_queue.pop_front() {
		return Some((MessageKind::Unsub, msg));
	}
	match (!rpc_queue.is_empty(), !sub_queue.is_empty()) {
		(true, true) => {
			if *last_sent_was_rpc {
				*last_sent_was_rpc = false;
				sub_queue.pop_front().map(|msg| (MessageKind::Sub, msg))
			} else {
				*last_sent_was_rpc = true;
				rpc_queue.pop_front().map(|msg| (MessageKind::Rpc, msg))
			}
		}
		(true, false) => {
			*last_sent_was_rpc = true;
			rpc_queue.pop_front().map(|msg| (MessageKind::Rpc, msg))
		}
		(false, true) => {
			*last_sent_was_rpc = false;
			sub_queue.pop_front().map(|msg| (MessageKind::Sub, msg))
		}
		(false, false) => None,
	}
}

fn drain_next_from_channels(
	unsub_rx: &mut mpsc::Receiver<String>,
	rpc_rx: &mut mpsc::Receiver<String>,
	sub_rx: &mut mpsc::Receiver<String>,
	rpc_buffered_bytes: &mut usize,
	sub_buffered_bytes: &mut usize,
) -> Option<(MessageKind, String)> {
	if let Ok(msg) = unsub_rx.try_recv() {
		return Some((MessageKind::Unsub, msg));
	}
	if let Ok(msg) = rpc_rx.try_recv() {
		*rpc_buffered_bytes = rpc_buffered_bytes.saturating_add(msg.len());
		return Some((MessageKind::Rpc, msg));
	}
	if let Ok(msg) = sub_rx.try_recv() {
		*sub_buffered_bytes = sub_buffered_bytes.saturating_add(msg.len());
		return Some((MessageKind::Sub, msg));
	}
	None
}

/// A task that sends WebSocket messages from three isolated channels (`unsub_rx`, `rpc_rx`,
/// `sub_rx`), bounding each queue by message count and `max_buffered_bytes` while guaranteeing
/// that subscription backpressure never starves incoming RPC calls or unsubscribes.
async fn send_task<S>(params: SendTaskParams<S>)
where
	S: Future<Output = ()> + Send,
{
	let SendTaskParams {
		mut sub_rx,
		mut rpc_rx,
		mut unsub_rx,
		mut ws_sender,
		ping_config,
		server_stopped,
		mut stop,
		max_buffered_messages,
		max_buffered_bytes,
		rpc_backpressured_tx,
	} = params;

	// Emit an initial ping immediately to stay in sync with the receive task, which starts
	// measuring peer activity as soon as the connection starts.
	let mut next_ping_at = ping_config.map(|_| Instant::now());
	let stall_timeout = ping_config.map(total_inactivity_budget);
	let max_buffered_messages = max_buffered_messages.max(1);
	let max_buffered_bytes = max_buffered_bytes.max(1);

	let mut unsub_queue: VecDeque<String> = VecDeque::new();
	let mut rpc_queue: VecDeque<String> = VecDeque::new();
	let mut sub_queue: VecDeque<String> = VecDeque::new();
	let mut rpc_buffered_bytes: usize = 0;
	let mut sub_buffered_bytes: usize = 0;
	let mut last_sent_was_rpc = false;
	let mut unsub_rx_closed = false;
	let mut rpc_rx_closed = false;
	let mut sub_rx_closed = false;
	let mut drain_requested = false;
	let mut server_stopped_fired = false;
	let mut shutdown_deadline: Option<Instant> = None;
	let mut clean_close = true;

	tokio::pin!(server_stopped);

	'outer: loop {
		if !drain_requested && next_ping_at.is_some_and(|due| Instant::now() >= due) {
			if !send_ping_guarded(
				&mut ws_sender,
				&mut stop,
				&mut drain_requested,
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
			if drain_requested {
				unsub_rx.close();
				rpc_rx.close();
				sub_rx.close();
			} else {
				next_ping_at = ping_config.map(|p| Instant::now() + p.ping_interval);
			}
		}

		// Promote ready unsubscribe and RPC replies so they never wait behind a full subscription queue.
		if !drain_requested {
			while !unsub_rx_closed && unsub_queue.len() < MAX_CONCURRENT_UNSUBSCRIBES {
				match unsub_rx.try_recv() {
					Ok(msg) => unsub_queue.push_back(msg),
					Err(mpsc::error::TryRecvError::Empty) => break,
					Err(mpsc::error::TryRecvError::Disconnected) => {
						unsub_rx_closed = true;
						break;
					}
				}
			}
			if rpc_queue.is_empty() && !rpc_rx_closed && rpc_buffered_bytes < max_buffered_bytes {
				match rpc_rx.try_recv() {
					Ok(msg) => {
						rpc_buffered_bytes = rpc_buffered_bytes.saturating_add(msg.len());
						rpc_queue.push_back(msg);
						update_backpressure(
							&rpc_backpressured_tx,
							rpc_queue.len(),
							rpc_buffered_bytes,
							max_buffered_messages,
							max_buffered_bytes,
						);
					}
					Err(mpsc::error::TryRecvError::Empty) => {}
					Err(mpsc::error::TryRecvError::Disconnected) => {
						rpc_rx_closed = true;
					}
				}
			}
		}

		let (kind, next_message) = if let Some((kind, queued)) =
			pop_next_queued(&mut unsub_queue, &mut rpc_queue, &mut sub_queue, &mut last_sent_was_rpc)
		{
			if kind == MessageKind::Rpc {
				update_backpressure(
					&rpc_backpressured_tx,
					rpc_queue.len(),
					rpc_buffered_bytes,
					max_buffered_messages,
					max_buffered_bytes,
				);
			}
			(kind, queued)
		} else if drain_requested {
			match drain_next_from_channels(
				&mut unsub_rx,
				&mut rpc_rx,
				&mut sub_rx,
				&mut rpc_buffered_bytes,
				&mut sub_buffered_bytes,
			) {
				Some(next) => next,
				None => break 'outer,
			}
		} else if unsub_rx_closed && rpc_rx_closed && sub_rx_closed {
			break 'outer;
		} else {
			loop {
				if unsub_rx_closed && rpc_rx_closed && sub_rx_closed {
					break 'outer;
				}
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
							unsub_rx.close();
							rpc_rx.close();
							sub_rx.close();
							shutdown_deadline
								.get_or_insert_with(|| Instant::now() + POST_STOP_DRAIN_TIMEOUT);
							match drain_next_from_channels(
								&mut unsub_rx,
								&mut rpc_rx,
								&mut sub_rx,
								&mut rpc_buffered_bytes,
								&mut sub_buffered_bytes,
							) {
								Some(next) => break next,
								None => break 'outer,
							}
						}
					},
					_ = &mut server_stopped, if !server_stopped_fired => {
						server_stopped_fired = true;
						shutdown_deadline
							.get_or_insert_with(|| Instant::now() + POST_STOP_DRAIN_TIMEOUT);
					}
					_ = ping_sleep, if next_ping_at.is_some() => {
						if !send_ping_guarded(
							&mut ws_sender,
							&mut stop,
							&mut drain_requested,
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
						if drain_requested {
							unsub_rx.close();
							rpc_rx.close();
							sub_rx.close();
							match drain_next_from_channels(
								&mut unsub_rx,
								&mut rpc_rx,
								&mut sub_rx,
								&mut rpc_buffered_bytes,
								&mut sub_buffered_bytes,
							) {
								Some(next) => break next,
								None => break 'outer,
							}
						}
						next_ping_at = ping_config.map(|p| Instant::now() + p.ping_interval);
					}
					msg = unsub_rx.recv(), if !unsub_rx_closed => match msg {
						Some(message) => break (MessageKind::Unsub, message),
						None => {
							unsub_rx_closed = true;
						}
					},
					msg = rpc_rx.recv(), if !rpc_rx_closed => match msg {
						Some(message) => {
							rpc_buffered_bytes = rpc_buffered_bytes.saturating_add(message.len());
							update_backpressure(
								&rpc_backpressured_tx,
								rpc_queue.len(),
								rpc_buffered_bytes,
								max_buffered_messages,
								max_buffered_bytes,
							);
							last_sent_was_rpc = true;
							break (MessageKind::Rpc, message);
						}
						None => {
							rpc_rx_closed = true;
						}
					},
					msg = sub_rx.recv(), if !sub_rx_closed => match msg {
						Some(message) => {
							sub_buffered_bytes = sub_buffered_bytes.saturating_add(message.len());
							last_sent_was_rpc = false;
							break (MessageKind::Sub, message);
						}
						None => {
							sub_rx_closed = true;
						}
					},
				}
			}
		};

		if shutdown_deadline.is_some_and(|deadline| Instant::now() >= deadline) {
			clean_close = false;
			break 'outer;
		}

		let message_len = next_message.len();
		let send_fut = send_message(&mut ws_sender, next_message);
		let write_deadline = compute_write_deadline(stall_timeout, shutdown_deadline);
		let stall_sleep = tokio::time::sleep_until(
			write_deadline.unwrap_or_else(|| Instant::now() + POST_STOP_DRAIN_TIMEOUT),
		);
		let mut timeout_enabled = write_deadline.is_some();
		tokio::pin!(send_fut, stall_sleep);

		loop {
			let can_buffer_unsub = !unsub_rx_closed && !drain_requested && unsub_queue.len() < MAX_CONCURRENT_UNSUBSCRIBES;
			let can_buffer_rpc = !rpc_rx_closed
				&& !drain_requested
				&& rpc_queue.len() < max_buffered_messages
				&& rpc_buffered_bytes < max_buffered_bytes;
			let can_buffer_sub = !sub_rx_closed
				&& !drain_requested
				&& sub_queue.len() < max_buffered_messages
				&& sub_buffered_bytes < max_buffered_bytes;

			tokio::select! {
				biased;
				res = &mut stop, if !drain_requested => match res {
					Ok(SendTaskShutdown::Abort) => {
						clean_close = false;
						break 'outer;
					}
					Ok(SendTaskShutdown::Drain) | Err(_) => {
						drain_requested = true;
						unsub_rx.close();
						rpc_rx.close();
						sub_rx.close();
						let deadline = *shutdown_deadline
							.get_or_insert_with(|| Instant::now() + POST_STOP_DRAIN_TIMEOUT);
						if !timeout_enabled || deadline < stall_sleep.deadline() {
							stall_sleep.as_mut().reset(deadline);
							timeout_enabled = true;
						}
					}
				},
				res = &mut send_fut => {
					match kind {
						MessageKind::Rpc => {
							rpc_buffered_bytes = rpc_buffered_bytes.saturating_sub(message_len);
							update_backpressure(
								&rpc_backpressured_tx,
								rpc_queue.len(),
								rpc_buffered_bytes,
								max_buffered_messages,
								max_buffered_bytes,
							);
						}
						MessageKind::Sub => {
							sub_buffered_bytes = sub_buffered_bytes.saturating_sub(message_len);
						}
						MessageKind::Unsub => {}
					}
					if let Err(err) = res {
						tracing::debug!(target: LOG_TARGET, "WS send error: {}", err);
						clean_close = false;
						break 'outer;
					}
					break;
				}
				msg = unsub_rx.recv(), if can_buffer_unsub => match msg {
					Some(queued) => unsub_queue.push_back(queued),
					None => {
						unsub_rx_closed = true;
					}
				},
				msg = rpc_rx.recv(), if can_buffer_rpc => match msg {
					Some(queued) => {
						rpc_buffered_bytes = rpc_buffered_bytes.saturating_add(queued.len());
						rpc_queue.push_back(queued);
						update_backpressure(
							&rpc_backpressured_tx,
							rpc_queue.len(),
							rpc_buffered_bytes,
							max_buffered_messages,
							max_buffered_bytes,
						);
					}
					None => {
						rpc_rx_closed = true;
					}
				},
				msg = sub_rx.recv(), if can_buffer_sub => match msg {
					Some(queued) => {
						sub_buffered_bytes = sub_buffered_bytes.saturating_add(queued.len());
						sub_queue.push_back(queued);
					}
					None => {
						sub_rx_closed = true;
					}
				},
				_ = &mut server_stopped, if !server_stopped_fired => {
					server_stopped_fired = true;
					let deadline = *shutdown_deadline
						.get_or_insert_with(|| Instant::now() + POST_STOP_DRAIN_TIMEOUT);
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

	drop(unsub_queue);
	drop(rpc_queue);
	drop(sub_queue);
	unsub_rx.close();
	rpc_rx.close();
	sub_rx.close();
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
async fn try_recv<T, S>(rpc_tx: &mpsc::Sender<String>, stopped: &mut S, monitor: &mut ReadMonitor<T>) -> Receive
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

	loop {
		tokio::select! {
			biased;
			_ = &mut *stopped => break Receive::Stopped,
			_ = rpc_tx.closed() => break Receive::ConnectionClosed,
			item = monitor.ws_stream.next() => match item {
				None => break Receive::ConnectionClosed,
				Some(Ok(Incoming::Data(data))) => {
					monitor.record_activity();
					break Receive::Ok(data);
				}
				Some(Ok(Incoming::Pong)) => {
					monitor.record_activity();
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
			let methods: Methods = methods.into();
			let sink_capacity = subscription_sink_capacity(server_cfg.message_buffer_capacity);
			let (tx, rx) = mpsc::channel::<String>(sink_capacity);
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
				methods.clone(),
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
					methods,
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
