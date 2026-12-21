use std::collections::VecDeque;
use std::sync::Arc;
use std::time::{Duration, Instant};

use crate::future::{IntervalStream, SessionClose};
use crate::middleware::rpc::{RpcService, RpcServiceBuilder, RpcServiceCfg, RpcServiceT};
use crate::server::{handle_rpc_call, ConnectionState, ServerConfig};
use crate::utils::MAX_IN_FLIGHT_CALLS_PER_CONN;
use crate::{HttpBody, HttpRequest, HttpResponse, PingConfig, LOG_TARGET};

use futures_util::future::Either;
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
use tokio::time::{interval, interval_at};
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
	let send_task_handle = tokio::spawn(send_task(
		rx,
		ws_sender,
		ping_config,
		conn_rx,
		message_buffer_capacity as usize,
		max_response_body_size as usize,
		backpressured_tx,
	));

	let max_in_flight = (message_buffer_capacity as usize).clamp(1, MAX_IN_FLIGHT_CALLS_PER_CONN);
	let in_flight = Arc::new(Semaphore::new(max_in_flight));

	let stopped = conn.stop_handle.clone().shutdown();
	let rpc_service = Arc::new(rpc_service);
	let mut missed_pings = 0;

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

	let result = loop {
		let permit = match wait_for_read_capacity(&in_flight, &sink, &mut backpressured_rx, &mut stopped).await {
			ReadCapacity::Ready(permit) => permit,
			ReadCapacity::ConnectionClosed => break Ok(Shutdown::ConnectionClosed),
			ReadCapacity::Stopped => break Ok(Shutdown::Stopped),
		};

		let data = match try_recv(&mut ws_stream, &mut stopped, ping_config, &mut missed_pings).await {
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
	graceful_shutdown(result, pending_calls_completed, ws_stream, conn_tx, send_task_handle).await;

	drop(conn);

	if let Some(c) = on_session_close.take() {
		c.close();
	}
}

enum ReadCapacity {
	Ready(OwnedSemaphorePermit),
	ConnectionClosed,
	Stopped,
}

async fn wait_for_read_capacity<S>(
	in_flight: &Arc<Semaphore>,
	sink: &MethodSink,
	backpressured: &mut watch::Receiver<bool>,
	stopped: &mut S,
) -> ReadCapacity
where
	S: Future<Output = ()> + Unpin,
{
	let permit = tokio::select! {
		biased;
		_ = &mut *stopped => return ReadCapacity::Stopped,
		_ = sink.closed() => return ReadCapacity::ConnectionClosed,
		res = in_flight.clone().acquire_owned() => match res {
			Ok(permit) => permit,
			Err(_) => return ReadCapacity::ConnectionClosed,
		},
	};

	loop {
		if *backpressured.borrow_and_update() {
			tokio::select! {
				biased;
				_ = &mut *stopped => return ReadCapacity::Stopped,
				res = backpressured.changed() => {
					if res.is_err() {
						return ReadCapacity::ConnectionClosed;
					}
				}
			}
			continue;
		}

		tokio::select! {
			biased;
			_ = &mut *stopped => return ReadCapacity::Stopped,
			res = sink.has_capacity() => {
				if res.is_err() {
					return ReadCapacity::ConnectionClosed;
				}
			}
		}

		if !*backpressured.borrow_and_update() {
			return ReadCapacity::Ready(permit);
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

/// A task that waits for new messages via the `rx` handoff channel and sends them out on the
/// WebSocket, buffering at most `max_buffered_messages` messages and `max_buffered_bytes` bytes.
async fn send_task(
	mut rx: mpsc::Receiver<String>,
	mut ws_sender: Sender,
	ping_config: Option<PingConfig>,
	mut stop: oneshot::Receiver<()>,
	max_buffered_messages: usize,
	max_buffered_bytes: usize,
	backpressured_tx: watch::Sender<bool>,
) {
	let ping_interval = match ping_config {
		None => IntervalStream::pending(),
		// NOTE: we are emitted a tick here immediately to sync
		// with how the receive task work because it starts measuring the pong
		// when it starts up.
		Some(p) => IntervalStream::new(interval(p.ping_interval)),
	};
	let stall_timeout = ping_config.map(|p| p.inactive_limit.max(p.ping_interval));
	let max_buffered_messages = max_buffered_messages.max(1);
	let max_buffered_bytes = max_buffered_bytes.max(1);

	let mut queue: VecDeque<String> = VecDeque::new();
	let mut buffered_bytes: usize = 0;
	let mut rx_closed = false;
	let mut stop_received = false;
	let mut clean_close = true;

	tokio::pin!(ping_interval);

	'outer: loop {
		let next_message = if let Some(queued) = queue.pop_front() {
			update_backpressure(&backpressured_tx, queue.len(), buffered_bytes, max_buffered_messages, max_buffered_bytes);
			queued
		} else if stop_received {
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
				tokio::select! {
					biased;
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
						None => {
							rx_closed = true;
							break 'outer;
						}
					},
					_ = ping_interval.next(), if ping_config.is_some() => {
						let ping_fut = send_ping(&mut ws_sender);
						let stall_sleep = tokio::time::sleep(stall_timeout.unwrap_or(POST_STOP_DRAIN_TIMEOUT));
						tokio::pin!(ping_fut, stall_sleep);

						tokio::select! {
							res = &mut ping_fut => {
								if let Err(err) = res {
									tracing::debug!(target: LOG_TARGET, "WS send ping error: {}", err);
									clean_close = false;
									break 'outer;
								}
							}
							_ = &mut stall_sleep, if stall_timeout.is_some() => {
								tracing::debug!(target: LOG_TARGET, "WS ping stalled past inactivity limit; closing connection");
								clean_close = false;
								break 'outer;
							}
							_ = &mut stop => {
								clean_close = false;
								break 'outer;
							}
						}
					}
					_ = &mut stop => {
						stop_received = true;
						if let Ok(message) = rx.try_recv() {
							buffered_bytes = buffered_bytes.saturating_add(message.len());
							break message;
						}
						break 'outer;
					}
				}
			}
		};

		let message_len = next_message.len();
		let send_fut = send_message(&mut ws_sender, next_message);
		let active_timeout = match (stall_timeout, stop_received) {
			(Some(stall), true) => Some(stall.min(POST_STOP_DRAIN_TIMEOUT)),
			(Some(stall), false) => Some(stall),
			(None, true) => Some(POST_STOP_DRAIN_TIMEOUT),
			(None, false) => None,
		};
		let stall_sleep = tokio::time::sleep(active_timeout.unwrap_or(POST_STOP_DRAIN_TIMEOUT));
		tokio::pin!(send_fut, stall_sleep);
		let mut timeout_enabled = active_timeout.is_some();

		loop {
			let can_buffer = !rx_closed
				&& !stop_received
				&& queue.len() < max_buffered_messages
				&& buffered_bytes < max_buffered_bytes;

			tokio::select! {
				biased;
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
				_ = &mut stall_sleep, if timeout_enabled => {
					tracing::debug!(target: LOG_TARGET, "WS send stalled past inactivity limit; closing connection");
					clean_close = false;
					break 'outer;
				}
				_ = &mut stop, if !stop_received => {
					stop_received = true;
					let drain_deadline = tokio::time::Instant::now() + match stall_timeout {
						Some(stall) => stall.min(POST_STOP_DRAIN_TIMEOUT),
						None => POST_STOP_DRAIN_TIMEOUT,
					};
					if !timeout_enabled || drain_deadline < stall_sleep.deadline() {
						stall_sleep.as_mut().reset(drain_deadline);
						timeout_enabled = true;
					}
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

/// Attempts to read data from WebSocket fails if the server was stopped.
async fn try_recv<T, S>(
	ws_stream: &mut T,
	stopped: &mut S,
	ping_config: Option<PingConfig>,
	missed_pings: &mut usize,
) -> Receive
where
	S: Future<Output = ()> + Unpin,
	T: StreamExt<Item = Result<Incoming, SokettoError>> + Unpin,
{
	let mut last_active = Instant::now();
	let inactivity_check = match ping_config {
		Some(p) => IntervalStream::new(interval_at(tokio::time::Instant::now() + p.ping_interval, p.ping_interval)),
		None => IntervalStream::pending(),
	};

	tokio::pin!(inactivity_check);

	let mut futs = futures_util::future::select(ws_stream.next(), inactivity_check.next());

	loop {
		match futures_util::future::select(futs, &mut *stopped).await {
			// The connection is closed.
			Either::Left((Either::Left((None, _)), _)) => break Receive::ConnectionClosed,
			// The message has been received, we are done
			Either::Left((Either::Left((Some(Ok(Incoming::Data(d))), _)), _)) => break Receive::Ok(d),
			// Got a pong response, update our "last seen" timestamp.
			Either::Left((Either::Left((Some(Ok(Incoming::Pong)), inactive)), _)) => {
				last_active = Instant::now();
				futs = futures_util::future::select(ws_stream.next(), inactive);
			}
			// Received an error, terminate the connection.
			Either::Left((Either::Left((Some(Err(e)), _)), _)) => break Receive::Err(e),
			// Max inactivity timeout fired, check if the connection has been idle too long.
			Either::Left((Either::Right((_instant, rcv)), _)) => {
				if let Some(p) = ping_config {
					if last_active.elapsed() > p.inactive_limit {
						*missed_pings += 1;

						if *missed_pings >= p.max_failures {
							tracing::debug!(
								target: LOG_TARGET,
								"WS ping/pong inactivity limit `{}` exceeded; closing connection",
								p.max_failures,
							);
							break Receive::ConnectionClosed;
						}
					}
				}

				futs = futures_util::future::select(rcv, inactivity_check.next());
			}
			// Server has been stopped.
			Either::Right(_) => break Receive::Stopped,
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
	mut conn_tx: oneshot::Sender<()>,
	send_task_handle: tokio::task::JoinHandle<()>,
) where
	S: StreamExt<Item = Result<Incoming, SokettoError>> + Unpin,
{
	let pending_calls = ReceiverStream::new(pending_calls);

	if let Ok(Shutdown::Stopped) = result {
		let graceful_shutdown = pending_calls.for_each(|_| async {});
		let disconnect = ws_stream.try_for_each(|_| async { Ok(()) });

		tokio::select! {
			_ = graceful_shutdown => {}
			res = disconnect => {
				if let Err(err) = res {
					tracing::warn!(target: LOG_TARGET, "Graceful shutdown terminated because of error: `{err}`");
				}
			}
			_ = conn_tx.closed() => {}
		}
	}

	// Send a message to close down the "send task".
	_ = conn_tx.send(());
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
