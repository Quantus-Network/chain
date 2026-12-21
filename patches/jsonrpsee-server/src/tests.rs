use std::sync::atomic::{AtomicUsize, Ordering};
use std::sync::Arc;
use std::time::Duration;

use crate::transport::http::attach_connection_guard;
use crate::utils::{DEFAULT_HTTP2_MAX_CONCURRENT_STREAMS, DEFAULT_MAX_IN_FLIGHT_WS_CALLS_PER_CONN};
use crate::{
	BatchRequestConfig, ConnectionGuard, ConnectionState, HttpBody, HttpResponse, PingConfig, RpcModule, ServerBuilder,
};
use futures_util::io::{BufReader, BufWriter};
use http_body::Body as _;
use http_body_util::BodyExt as _;
use tokio::io::{AsyncReadExt, AsyncWriteExt};
use tokio::net::{TcpSocket, TcpStream};
use tokio::sync::Notify;
use tokio_util::compat::TokioAsyncReadCompatExt;

const DEFAULT_WS_IN_FLIGHT: usize = DEFAULT_MAX_IN_FLIGHT_WS_CALLS_PER_CONN as usize;

async fn try_connect_ws(
	addr: std::net::SocketAddr,
) -> Option<(
	soketto::Sender<BufReader<BufWriter<tokio_util::compat::Compat<TcpStream>>>>,
	soketto::Receiver<BufReader<BufWriter<tokio_util::compat::Compat<TcpStream>>>>,
)> {
	let stream = TcpStream::connect(addr).await.ok()?;
	let io = BufReader::new(BufWriter::new(stream.compat()));
	let host = addr.to_string();
	let mut client = soketto::handshake::Client::new(io, &host, "/");
	match client.handshake().await.ok()? {
		soketto::handshake::ServerResponse::Accepted { .. } => Some(client.into_builder().finish()),
		_ => None,
	}
}

async fn connect_ws(
	addr: std::net::SocketAddr,
) -> (
	soketto::Sender<BufReader<BufWriter<tokio_util::compat::Compat<TcpStream>>>>,
	soketto::Receiver<BufReader<BufWriter<tokio_util::compat::Compat<TcpStream>>>>,
) {
	try_connect_ws(addr).await.expect("expected accepted WebSocket handshake")
}

/// Drains a `soketto::Receiver` from a single task so tests can apply negative timeouts
/// via cancellation-safe channel receives without dropping `receive_data` mid-frame.
fn spawn_ws_reader(
	mut rx: soketto::Receiver<BufReader<BufWriter<tokio_util::compat::Compat<TcpStream>>>>,
) -> tokio::sync::mpsc::UnboundedReceiver<Vec<u8>> {
	let (tx, msg_rx) = tokio::sync::mpsc::unbounded_channel();
	tokio::spawn(async move {
		let mut buf = Vec::new();
		while rx.receive_data(&mut buf).await.is_ok() {
			if tx.send(std::mem::take(&mut buf)).is_err() {
				break;
			}
		}
	});
	msg_rx
}

#[tokio::test]
async fn ws_in_flight_calls_are_capped_per_connection() {
	let active = Arc::new(AtomicUsize::new(0));
	let peak_active = Arc::new(AtomicUsize::new(0));

	let mut module = RpcModule::new(());
	let active_clone = active.clone();
	let peak_clone = peak_active.clone();
	module
		.register_async_method("slow_echo", move |_, _, _| {
			let active = active_clone.clone();
			let peak = peak_clone.clone();
			async move {
				let now = active.fetch_add(1, Ordering::SeqCst) + 1;
				peak.fetch_max(now, Ordering::SeqCst);
				tokio::time::sleep(Duration::from_millis(40)).await;
				active.fetch_sub(1, Ordering::SeqCst);
				"ok"
			}
		})
		.unwrap();

	let server = ServerBuilder::default().set_message_buffer_capacity(64).build("127.0.0.1:0").await.unwrap();
	let addr = server.local_addr().unwrap();
	let handle = server.start(module);

	let (mut tx, mut rx) = connect_ws(addr).await;

	const TOTAL_CALLS: usize = 20;
	for id in 0..TOTAL_CALLS {
		let req = format!(r#"{{"jsonrpc":"2.0","id":{id},"method":"slow_echo"}}"#);
		tx.send_text(req).await.unwrap();
	}
	tx.flush().await.unwrap();

	let mut buf = Vec::new();
	for _ in 0..TOTAL_CALLS {
		buf.clear();
		rx.receive_data(&mut buf).await.unwrap();
	}

	assert!(
		peak_active.load(Ordering::SeqCst) <= DEFAULT_WS_IN_FLIGHT,
		"expected peak in-flight calls <= {DEFAULT_WS_IN_FLIGHT}, got {}",
		peak_active.load(Ordering::SeqCst),
	);

	handle.stop().unwrap();
	handle.stopped().await;
}

#[tokio::test]
async fn ws_non_reading_client_triggers_backpressure_and_recovers() {
	let calls = Arc::new(AtomicUsize::new(0));
	let payload = Arc::new("a".repeat(512 * 1024));

	let mut module = RpcModule::new(());
	let calls_clone = calls.clone();
	let payload_clone = payload.clone();
	module
		.register_method("big_reply", move |_, _, _| {
			calls_clone.fetch_add(1, Ordering::SeqCst);
			(*payload_clone).clone()
		})
		.unwrap();

	let server = ServerBuilder::default()
		.max_response_body_size(1024 * 1024)
		.set_message_buffer_capacity(64)
		.build("127.0.0.1:0")
		.await
		.unwrap();
	let addr = server.local_addr().unwrap();
	let handle = server.start(module);

	let (mut tx, mut rx) = connect_ws(addr).await;

	const TOTAL_CALLS: usize = 80;
	for id in 0..TOTAL_CALLS {
		let req = format!(r#"{{"jsonrpc":"2.0","id":{id},"method":"big_reply"}}"#);
		tx.send_text(req).await.unwrap();
	}
	tx.flush().await.unwrap();

	tokio::time::sleep(Duration::from_millis(250)).await;
	let executed_while_stalled = calls.load(Ordering::SeqCst);
	assert!(
		executed_while_stalled < TOTAL_CALLS,
		"expected read backpressure to cap executed calls below {TOTAL_CALLS}, got {executed_while_stalled}",
	);

	let mut buf = Vec::new();
	for _ in 0..TOTAL_CALLS {
		buf.clear();
		rx.receive_data(&mut buf).await.unwrap();
	}
	assert_eq!(calls.load(Ordering::SeqCst), TOTAL_CALLS);

	handle.stop().unwrap();
	handle.stopped().await;
}

#[tokio::test]
async fn ws_subscription_does_not_deadlock_with_min_buffer_capacity() {
	let mut module = RpcModule::new(());
	module
		.register_subscription("sub_test", "sub_notif", "unsub_test", |_, pending, _, _| async move {
			let sink = pending.accept().await.unwrap();
			let msg = crate::SubscriptionMessage::from_json(&"hello").unwrap();
			let _ = sink.send(msg).await;
		})
		.unwrap();

	let server = ServerBuilder::default().set_message_buffer_capacity(1).build("127.0.0.1:0").await.unwrap();
	let addr = server.local_addr().unwrap();
	let handle = server.start(module);

	let (mut tx, mut rx) = connect_ws(addr).await;
	tx.send_text(r#"{"jsonrpc":"2.0","id":1,"method":"sub_test"}"#).await.unwrap();
	tx.flush().await.unwrap();

	let mut accept_buf = Vec::new();
	rx.receive_data(&mut accept_buf).await.unwrap();
	let accept_text = String::from_utf8(accept_buf).unwrap();
	assert!(accept_text.contains(r#""result""#), "expected subscription accept, got {accept_text}");

	let mut notif_buf = Vec::new();
	rx.receive_data(&mut notif_buf).await.unwrap();
	let notif_text = String::from_utf8(notif_buf).unwrap();
	assert!(notif_text.contains("hello"), "expected subscription notification, got {notif_text}");

	handle.stop().unwrap();
	handle.stopped().await;
}

#[tokio::test]
async fn ws_stalled_non_reading_client_closes_after_inactive_limit() {
	let payload = Arc::new("b".repeat(512 * 1024));
	let mut module = RpcModule::new(());
	module
		.register_method("big_reply", move |_, _, _| (*payload).clone())
		.unwrap();

	let server = ServerBuilder::default()
		.max_response_body_size(1024 * 1024)
		.set_message_buffer_capacity(64)
		.enable_ws_ping(
			PingConfig::new()
				.ping_interval(Duration::from_millis(50))
				.inactive_limit(Duration::from_millis(150))
				.max_failures(2),
		)
		.build("127.0.0.1:0")
		.await
		.unwrap();
	let addr = server.local_addr().unwrap();
	let handle = server.start(module);

	let (mut tx, mut rx) = connect_ws(addr).await;

	for id in 0..80 {
		let req = format!(r#"{{"jsonrpc":"2.0","id":{id},"method":"big_reply"}}"#);
		if tx.send_text(req).await.is_err() {
			break;
		}
	}
	let _ = tx.flush().await;

	// Never read until after the write-stall timeout has elapsed; the server must drop the connection.
	tokio::time::sleep(Duration::from_millis(500)).await;

	// Drain whatever landed in the kernel receive buffer before EOF/reset.
	let mut buf = Vec::new();
	let closed = tokio::time::timeout(Duration::from_secs(2), async {
		loop {
			buf.clear();
			if rx.receive_data(&mut buf).await.is_err() {
				break;
			}
		}
	})
	.await;
	assert!(closed.is_ok(), "stalled non-reading client connection should be closed by server");

	handle.stop().unwrap();
	handle.stopped().await;
}

#[tokio::test]
async fn ws_inactivity_timeout_fires_while_all_call_permits_are_occupied() {
	let entered = Arc::new(AtomicUsize::new(0));
	let release = Arc::new(Notify::new());

	let mut module = RpcModule::new(());
	let entered_clone = entered.clone();
	let release_clone = release.clone();
	module
		.register_async_method("hold", move |_, _, _| {
			let entered = entered_clone.clone();
			let release = release_clone.clone();
			async move {
				entered.fetch_add(1, Ordering::SeqCst);
				release.notified().await;
				"ok"
			}
		})
		.unwrap();

	let server = ServerBuilder::default()
		.max_connections(1)
		.enable_ws_ping(
			PingConfig::new()
				.ping_interval(Duration::from_millis(50))
				.inactive_limit(Duration::from_millis(100))
				.max_failures(1),
		)
		.build("127.0.0.1:0")
		.await
		.unwrap();
	let addr = server.local_addr().unwrap();
	let handle = server.start(module);

	let (mut tx1, rx1) = connect_ws(addr).await;
	for id in 0..DEFAULT_WS_IN_FLIGHT {
		let req = format!(r#"{{"jsonrpc":"2.0","id":{id},"method":"hold"}}"#);
		tx1.send_text(req).await.unwrap();
	}
	tx1.flush().await.unwrap();

	tokio::time::timeout(Duration::from_secs(2), async {
		while entered.load(Ordering::SeqCst) < DEFAULT_WS_IN_FLIGHT {
			tokio::time::sleep(Duration::from_millis(10)).await;
		}
	})
	.await
	.expect("all call permits should be occupied");

	// Client 1 sends no pongs; the connection must expire and free the single slot.
	let client2 = tokio::time::timeout(Duration::from_secs(2), async {
		loop {
			if let Some(conn) = try_connect_ws(addr).await {
				break conn;
			}
			tokio::time::sleep(Duration::from_millis(25)).await;
		}
	})
	.await
	.expect("timed-out saturated connection should release its slot");

	release.notify_waiters();
	drop(client2);
	drop((tx1, rx1));
	handle.stop().unwrap();
	handle.stopped().await;
}

#[tokio::test]
async fn ws_inactivity_timeout_fires_with_full_ingress_queue() {
	let entered = Arc::new(AtomicUsize::new(0));
	let release = Arc::new(Notify::new());

	let mut module = RpcModule::new(());
	let entered_clone = entered.clone();
	let release_clone = release.clone();
	module
		.register_async_method("hold", move |_, _, _| {
			let entered = entered_clone.clone();
			let release = release_clone.clone();
			async move {
				entered.fetch_add(1, Ordering::SeqCst);
				release.notified().await;
				"ok"
			}
		})
		.unwrap();

	const INGRESS_CAP: usize = 4;
	let server = ServerBuilder::default()
		.max_connections(1)
		.set_message_buffer_capacity(INGRESS_CAP as u32)
		.enable_ws_ping(
			PingConfig::new()
				.ping_interval(Duration::from_millis(50))
				.inactive_limit(Duration::from_millis(100))
				.max_failures(1),
		)
		.build("127.0.0.1:0")
		.await
		.unwrap();
	let addr = server.local_addr().unwrap();
	let handle = server.start(module);

	let (mut tx1, rx1) = connect_ws(addr).await;
	// Occupy all in-flight permits, fill the bounded ingress queue, and leave extra requests behind it.
	for id in 0..(DEFAULT_WS_IN_FLIGHT + INGRESS_CAP + 2) {
		let req = format!(r#"{{"jsonrpc":"2.0","id":{id},"method":"hold"}}"#);
		tx1.send_text(req).await.unwrap();
	}
	tx1.flush().await.unwrap();

	tokio::time::timeout(Duration::from_secs(2), async {
		while entered.load(Ordering::SeqCst) < DEFAULT_WS_IN_FLIGHT {
			tokio::time::sleep(Duration::from_millis(10)).await;
		}
	})
	.await
	.expect("all call permits should be occupied");

	// Even with ingress reads suppressed at queue capacity, the read-pause deadline must expire the
	// blocked session and free its connection slot.
	let client2 = tokio::time::timeout(Duration::from_secs(2), async {
		loop {
			if let Some(conn) = try_connect_ws(addr).await {
				break conn;
			}
			tokio::time::sleep(Duration::from_millis(25)).await;
		}
	})
	.await
	.expect("full-ingress-queue blocked session should expire and release its slot");

	release.notify_waiters();
	drop(client2);
	drop((tx1, rx1));
	handle.stop().unwrap();
	handle.stopped().await;
}

#[tokio::test]
async fn ws_disconnect_releases_slot_while_all_call_permits_are_occupied() {
	let entered = Arc::new(AtomicUsize::new(0));
	let release = Arc::new(Notify::new());

	let mut module = RpcModule::new(());
	let entered_clone = entered.clone();
	let release_clone = release.clone();
	module
		.register_async_method("hold", move |_, _, _| {
			let entered = entered_clone.clone();
			let release = release_clone.clone();
			async move {
				entered.fetch_add(1, Ordering::SeqCst);
				release.notified().await;
				"ok"
			}
		})
		.unwrap();

	let server = ServerBuilder::default().max_connections(1).build("127.0.0.1:0").await.unwrap();
	let addr = server.local_addr().unwrap();
	let handle = server.start(module);

	let (mut tx1, rx1) = connect_ws(addr).await;
	for id in 0..DEFAULT_WS_IN_FLIGHT {
		let req = format!(r#"{{"jsonrpc":"2.0","id":{id},"method":"hold"}}"#);
		tx1.send_text(req).await.unwrap();
	}
	tx1.flush().await.unwrap();

	tokio::time::timeout(Duration::from_secs(2), async {
		while entered.load(Ordering::SeqCst) < DEFAULT_WS_IN_FLIGHT {
			tokio::time::sleep(Duration::from_millis(10)).await;
		}
	})
	.await
	.expect("all call permits should be occupied");

	drop((tx1, rx1));

	// Even with pings disabled and handlers still blocked, disconnect must free the slot.
	let client2 = tokio::time::timeout(Duration::from_secs(2), async {
		loop {
			if let Some(conn) = try_connect_ws(addr).await {
				break conn;
			}
			tokio::time::sleep(Duration::from_millis(25)).await;
		}
	})
	.await
	.expect("disconnected saturated client should release its slot");

	release.notify_waiters();
	drop(client2);
	handle.stop().unwrap();
	handle.stopped().await;
}

async fn assert_silent_backpressured_client_expires(message_buffer_capacity: u32) {
	let payload = Arc::new("c".repeat(512 * 1024));
	let mut module = RpcModule::new(());
	module.register_method("big_reply", move |_, _, _| (*payload).clone()).unwrap();

	let server = ServerBuilder::default()
		.max_connections(1)
		.max_response_body_size(1024 * 1024)
		.set_message_buffer_capacity(message_buffer_capacity)
		.enable_ws_ping(
			PingConfig::new()
				.ping_interval(Duration::from_millis(50))
				.inactive_limit(Duration::from_millis(100))
				.max_failures(1),
		)
		.build("127.0.0.1:0")
		.await
		.unwrap();
	let addr = server.local_addr().unwrap();
	let handle = server.start(module);

	let (mut tx1, rx1) = connect_ws(addr).await;
	for id in 0..80 {
		let req = format!(r#"{{"jsonrpc":"2.0","id":{id},"method":"big_reply"}}"#);
		if tx1.send_text(req).await.is_err() {
			break;
		}
	}
	let _ = tx1.flush().await;

	let client2 = tokio::time::timeout(Duration::from_secs(2), async {
		loop {
			if let Some(conn) = try_connect_ws(addr).await {
				break conn;
			}
			tokio::time::sleep(Duration::from_millis(25)).await;
		}
	})
	.await
	.expect("backpressured silent client should expire and free its slot");

	drop(client2);
	drop((tx1, rx1));
	handle.stop().unwrap();
	handle.stopped().await;
}

#[tokio::test]
async fn ws_inactivity_timeout_fires_during_outbound_backpressure() {
	assert_silent_backpressured_client_expires(64).await;
	assert_silent_backpressured_client_expires(4).await;
}

#[tokio::test]
async fn ws_responsive_client_with_queued_requests_survives_pings_past_inactivity_limit() {
	let mut module = RpcModule::new(());
	module
		.register_async_method("slow_echo", |_, _, _| async move {
			tokio::time::sleep(Duration::from_millis(400)).await;
			"ok"
		})
		.unwrap();

	let server = ServerBuilder::default()
		.enable_ws_ping(
			PingConfig::new()
				.ping_interval(Duration::from_millis(50))
				.inactive_limit(Duration::from_millis(150))
				.max_failures(1),
		)
		.build("127.0.0.1:0")
		.await
		.unwrap();
	let addr = server.local_addr().unwrap();
	let handle = server.start(module);

	let (mut tx, mut rx) = connect_ws(addr).await;

	const TOTAL_CALLS: usize = DEFAULT_WS_IN_FLIGHT + 2;
	for id in 0..TOTAL_CALLS {
		let req = format!(r#"{{"jsonrpc":"2.0","id":{id},"method":"slow_echo"}}"#);
		tx.send_text(req).await.unwrap();
	}
	tx.flush().await.unwrap();

	// Continuously drain replies (which also auto-answers incoming server pings with pongs).
	let mut buf = Vec::new();
	for _ in 0..TOTAL_CALLS {
		buf.clear();
		rx.receive_data(&mut buf).await.expect("responsive client should receive all replies");
	}

	drop((tx, rx));
	handle.stop().unwrap();
	handle.stopped().await;
}

async fn assert_responsive_backpressured_client_survives_pings(message_buffer_capacity: u32) {
	let calls = Arc::new(AtomicUsize::new(0));
	let payload = Arc::new("e".repeat(512 * 1024));
	let mut module = RpcModule::new(());
	let calls_clone = calls.clone();
	module
		.register_method("big_reply", move |_, _, _| {
			calls_clone.fetch_add(1, Ordering::SeqCst);
			(*payload).clone()
		})
		.unwrap();

	let server = ServerBuilder::default()
		.max_response_body_size(1024 * 1024)
		.set_message_buffer_capacity(message_buffer_capacity)
		.enable_ws_ping(
			PingConfig::new()
				.ping_interval(Duration::from_millis(50))
				.inactive_limit(Duration::from_millis(250))
				.max_failures(1),
		)
		.build("127.0.0.1:0")
		.await
		.unwrap();
	let addr = server.local_addr().unwrap();
	let handle = server.start(module);

	let (mut tx, mut rx) = connect_ws(addr).await;

	const TOTAL_CALLS: usize = 50;
	for id in 0..TOTAL_CALLS {
		let req = format!(r#"{{"jsonrpc":"2.0","id":{id},"method":"big_reply"}}"#);
		tx.send_text(req).await.unwrap();
	}
	tx.flush().await.unwrap();

	// Pause briefly (< stall timeout) so outbound backpressure and request queueing both engage.
	tokio::time::sleep(Duration::from_millis(80)).await;
	let executed_while_paused = calls.load(Ordering::SeqCst);
	assert!(
		executed_while_paused < TOTAL_CALLS,
		"expected outbound backpressure to pause request admission; executed {executed_while_paused}/{TOTAL_CALLS}",
	);

	// Drain all replies steadily across multiple ping intervals (> inactive_limit total).
	let mut buf = Vec::new();
	for _ in 0..TOTAL_CALLS {
		tokio::time::sleep(Duration::from_millis(5)).await;
		buf.clear();
		rx.receive_data(&mut buf).await.expect("responsive backpressured client should receive all replies");
	}
	assert_eq!(calls.load(Ordering::SeqCst), TOTAL_CALLS);

	drop((tx, rx));
	handle.stop().unwrap();
	handle.stopped().await;
}

#[tokio::test]
async fn ws_responsive_client_under_outbound_backpressure_survives_pings() {
	// Exercise both non-full ingress queueing (control frames still read) and full ingress queueing
	// (local read suppression active).
	assert_responsive_backpressured_client_survives_pings(64).await;
	assert_responsive_backpressured_client_survives_pings(4).await;
}

#[tokio::test]
async fn ws_stop_completes_while_backpressured_with_pings_disabled() {
	let payload = Arc::new("d".repeat(512 * 1024));
	let mut module = RpcModule::new(());
	module.register_method("big_reply", move |_, _, _| (*payload).clone()).unwrap();

	let server = ServerBuilder::default()
		.max_response_body_size(1024 * 1024)
		.set_message_buffer_capacity(64)
		.build("127.0.0.1:0")
		.await
		.unwrap();
	let addr = server.local_addr().unwrap();
	let handle = server.start(module);

	let (mut tx, rx) = connect_ws(addr).await;
	for id in 0..80 {
		let req = format!(r#"{{"jsonrpc":"2.0","id":{id},"method":"big_reply"}}"#);
		if tx.send_text(req).await.is_err() {
			break;
		}
	}
	let _ = tx.flush().await;

	tokio::time::sleep(Duration::from_millis(250)).await;

	handle.stop().unwrap();
	let stopped = tokio::time::timeout(Duration::from_secs(7), handle.stopped()).await;
	assert!(stopped.is_ok(), "server shutdown should not hang on a backpressured non-reading client");

	drop((tx, rx));
}

#[tokio::test]
async fn http_response_holds_connection_permit_until_chunks_are_drained() {
	let guard = ConnectionGuard::new(1);
	let permit = guard.try_acquire().unwrap();
	assert_eq!(guard.available_connections(), 0);

	let (stop_handle, _server_handle) = crate::stop_channel();
	let conn = ConnectionState::new(stop_handle, 1, permit);

	let body_size = 256 * 1024 + 36;
	let response = HttpResponse::new(HttpBody::from("x".repeat(body_size)));
	let mut guarded = attach_connection_guard(response, conn).into_body();

	assert_eq!(guarded.size_hint().exact(), Some(body_size as u64));
	assert!(!guarded.is_end_stream());

	// Polling the first 64 KiB chunk must leave the connection permit held and update size_hint.
	let first = guarded.frame().await.unwrap().unwrap().into_data().unwrap();
	assert_eq!(first.len(), 64 * 1024);
	let mut remaining = body_size - first.len();
	assert_eq!(guarded.size_hint().exact(), Some(remaining as u64));
	assert!(!guarded.is_end_stream());
	assert_eq!(guard.available_connections(), 0);

	// Drain remaining chunks, checking size_hint after every chunk, then drop to release permit.
	let mut total = first.len();
	while let Some(frame) = guarded.frame().await {
		let len = frame.unwrap().into_data().unwrap().len();
		total += len;
		remaining -= len;
		assert_eq!(guarded.size_hint().exact(), Some(remaining as u64));
	}
	assert_eq!(total, body_size);
	assert_eq!(remaining, 0);
	assert!(guarded.is_end_stream());
	drop(guarded);
	assert_eq!(guard.available_connections(), 1);
}

#[tokio::test]
async fn http2_advertises_bounded_max_concurrent_streams() {
	let module = RpcModule::new(());
	let server = ServerBuilder::default().build("127.0.0.1:0").await.unwrap();
	let addr = server.local_addr().unwrap();
	let handle = server.start(module);

	let mut stream = TcpStream::connect(addr).await.unwrap();
	// HTTP/2 client connection preface + empty client SETTINGS frame.
	stream.write_all(b"PRI * HTTP/2.0\r\n\r\nSM\r\n\r\n").await.unwrap();
	stream.write_all(&[0, 0, 0, 4, 0, 0, 0, 0, 0]).await.unwrap();

	let mut header = [0u8; 9];
	stream.read_exact(&mut header).await.unwrap();
	let payload_len = ((header[0] as usize) << 16) | ((header[1] as usize) << 8) | (header[2] as usize);
	let frame_type = header[3];
	assert_eq!(frame_type, 0x04, "expected HTTP/2 SETTINGS frame");

	let mut payload = vec![0u8; payload_len];
	stream.read_exact(&mut payload).await.unwrap();

	let max_concurrent_streams = payload.chunks_exact(6).find_map(|chunk| {
		let id = u16::from_be_bytes([chunk[0], chunk[1]]);
		let val = u32::from_be_bytes([chunk[2], chunk[3], chunk[4], chunk[5]]);
		(id == 0x0003).then_some(val)
	});
	assert_eq!(max_concurrent_streams, Some(DEFAULT_HTTP2_MAX_CONCURRENT_STREAMS));

	drop(stream);
	handle.stop().unwrap();
	handle.stopped().await;
}

#[tokio::test]
async fn http2_max_concurrent_streams_is_configurable() {
	let module = RpcModule::new(());
	let server = ServerBuilder::default().set_http2_max_concurrent_streams(32).build("127.0.0.1:0").await.unwrap();
	let addr = server.local_addr().unwrap();
	let handle = server.start(module);

	let mut stream = TcpStream::connect(addr).await.unwrap();
	stream.write_all(b"PRI * HTTP/2.0\r\n\r\nSM\r\n\r\n").await.unwrap();
	stream.write_all(&[0, 0, 0, 4, 0, 0, 0, 0, 0]).await.unwrap();

	let mut header = [0u8; 9];
	stream.read_exact(&mut header).await.unwrap();
	let payload_len = ((header[0] as usize) << 16) | ((header[1] as usize) << 8) | (header[2] as usize);
	assert_eq!(header[3], 0x04, "expected HTTP/2 SETTINGS frame");

	let mut payload = vec![0u8; payload_len];
	stream.read_exact(&mut payload).await.unwrap();

	let max_concurrent_streams = payload.chunks_exact(6).find_map(|chunk| {
		let id = u16::from_be_bytes([chunk[0], chunk[1]]);
		let val = u32::from_be_bytes([chunk[2], chunk[3], chunk[4], chunk[5]]);
		(id == 0x0003).then_some(val)
	});
	assert_eq!(max_concurrent_streams, Some(32));

	drop(stream);
	handle.stop().unwrap();
	handle.stopped().await;
}

#[tokio::test]
async fn ws_rpc_and_unsubscribe_succeed_under_active_subscription_backpressure() {
	let sub_stopped = Arc::new(Notify::new());
	let sub_stopped_clone = sub_stopped.clone();
	let notif_payload = Arc::new("s".repeat(8 * 1024));

	let mut module = RpcModule::new(());
	module.register_method("ping_rpc", |_, _, _| "pong").unwrap();
	module
		.register_subscription("sub_flood", "sub_flood_notif", "unsub_flood", move |_, pending, _, _| {
			let sub_stopped = sub_stopped_clone.clone();
			let payload = notif_payload.clone();
			async move {
				let sink = pending.accept().await.unwrap();
				while !sink.is_closed() {
					let msg = crate::SubscriptionMessage::from_json(&*payload).unwrap();
					tokio::select! {
						_ = sink.closed() => break,
						res = sink.send(msg) => {
							if res.is_err() {
								break;
							}
						}
					}
				}
				sub_stopped.notify_one();
			}
		})
		.unwrap();

	let server = ServerBuilder::default()
		.set_message_buffer_capacity(8)
		.max_response_body_size(128 * 1024)
		.build("127.0.0.1:0")
		.await
		.unwrap();
	let addr = server.local_addr().unwrap();
	let handle = server.start(module);

	let (mut tx, mut rx) = connect_ws(addr).await;

	tx.send_text(r#"{"jsonrpc":"2.0","id":1,"method":"sub_flood"}"#).await.unwrap();
	tx.flush().await.unwrap();

	let mut buf = Vec::new();
	rx.receive_data(&mut buf).await.unwrap();
	let accept: serde_json::Value = serde_json::from_slice(&buf).unwrap();
	let sub_id = accept["result"].clone();
	assert!(!sub_id.is_null(), "expected subscription id, got {accept}");

	// Let the flooding subscription saturate send_task's outbound subscription buffer and MethodSink.
	tokio::time::sleep(Duration::from_millis(80)).await;

	// Send both a regular RPC call and an unsubscribe while subscription backpressure is saturated.
	tx.send_text(r#"{"jsonrpc":"2.0","id":100,"method":"ping_rpc"}"#).await.unwrap();
	let unsub_req = format!(r#"{{"jsonrpc":"2.0","id":101,"method":"unsub_flood","params":[{sub_id}]}}"#);
	tx.send_text(unsub_req).await.unwrap();
	tx.flush().await.unwrap();

	let (mut saw_rpc, mut saw_unsub) = (false, false);
	tokio::time::timeout(Duration::from_secs(3), async {
		while !(saw_rpc && saw_unsub) {
			buf.clear();
			rx.receive_data(&mut buf).await.unwrap();
			let val: serde_json::Value = serde_json::from_slice(&buf).unwrap();
			if val.get("id") == Some(&serde_json::json!(100)) {
				assert_eq!(val["result"], serde_json::json!("pong"));
				saw_rpc = true;
			} else if val.get("id") == Some(&serde_json::json!(101)) {
				assert_eq!(val["result"], serde_json::json!(true));
				saw_unsub = true;
			}
		}
	})
	.await
	.expect("RPC call and unsubscribe must not starve under active subscription backpressure");

	tokio::time::timeout(Duration::from_secs(2), sub_stopped.notified())
		.await
		.expect("flooding subscription task should terminate after unsubscribe");

	drop((tx, rx));
	handle.stop().unwrap();
	handle.stopped().await;
}

#[tokio::test]
async fn ws_unsubscribe_succeeds_while_all_in_flight_call_permits_are_occupied() {
	let entered = Arc::new(AtomicUsize::new(0));
	let release = Arc::new(Notify::new());
	let sub_stopped = Arc::new(Notify::new());

	let mut module = RpcModule::new(());
	let entered_clone = entered.clone();
	let release_clone = release.clone();
	module
		.register_async_method("hold", move |_, _, _| {
			let entered = entered_clone.clone();
			let release = release_clone.clone();
			async move {
				entered.fetch_add(1, Ordering::SeqCst);
				release.notified().await;
				"held"
			}
		})
		.unwrap();

	let sub_stopped_clone = sub_stopped.clone();
	module
		.register_subscription("sub_hold", "sub_hold_notif", "unsub_hold", move |_, pending, _, _| {
			let sub_stopped = sub_stopped_clone.clone();
			async move {
				let sink = pending.accept().await.unwrap();
				sink.closed().await;
				sub_stopped.notify_one();
			}
		})
		.unwrap();

	const IN_FLIGHT_CAP: u32 = 2;
	let server = ServerBuilder::default()
		.set_max_in_flight_ws_calls_per_connection(IN_FLIGHT_CAP)
		.build("127.0.0.1:0")
		.await
		.unwrap();
	let addr = server.local_addr().unwrap();
	let handle = server.start(module);

	let (mut tx, mut rx) = connect_ws(addr).await;

	tx.send_text(r#"{"jsonrpc":"2.0","id":1,"method":"sub_hold"}"#).await.unwrap();
	tx.flush().await.unwrap();

	let mut buf = Vec::new();
	rx.receive_data(&mut buf).await.unwrap();
	let accept: serde_json::Value = serde_json::from_slice(&buf).unwrap();
	let sub_id = accept["result"].clone();

	// Occupy all in-flight call permits with blocked RPC calls.
	for id in 10..(10 + IN_FLIGHT_CAP) {
		let req = format!(r#"{{"jsonrpc":"2.0","id":{id},"method":"hold"}}"#);
		tx.send_text(req).await.unwrap();
	}
	tx.flush().await.unwrap();

	tokio::time::timeout(Duration::from_secs(2), async {
		while entered.load(Ordering::SeqCst) < IN_FLIGHT_CAP as usize {
			tokio::time::sleep(Duration::from_millis(10)).await;
		}
	})
	.await
	.expect("all WS call permits should be occupied");

	// Unsubscribe must still execute and respond immediately while all call permits are held.
	let unsub_req = format!(r#"{{"jsonrpc":"2.0","id":99,"method":"unsub_hold","params":[{sub_id}]}}"#);
	tx.send_text(unsub_req).await.unwrap();
	tx.flush().await.unwrap();

	buf.clear();
	tokio::time::timeout(Duration::from_secs(2), rx.receive_data(&mut buf))
		.await
		.expect("unsubscribe response should not be blocked by occupied call permits")
		.unwrap();
	let unsub_rp: serde_json::Value = serde_json::from_slice(&buf).unwrap();
	assert_eq!(unsub_rp["id"], serde_json::json!(99));
	assert_eq!(unsub_rp["result"], serde_json::json!(true));

	tokio::time::timeout(Duration::from_secs(2), sub_stopped.notified())
		.await
		.expect("subscription should close on unsubscribe");

	release.notify_waiters();
	for _ in 0..IN_FLIGHT_CAP {
		buf.clear();
		rx.receive_data(&mut buf).await.unwrap();
	}

	drop((tx, rx));
	handle.stop().unwrap();
	handle.stopped().await;
}

#[tokio::test]
async fn ws_batched_unsubscribe_admission_respects_batch_config_and_rejects_mixed_bypass() {
	let entered = Arc::new(AtomicUsize::new(0));
	let stopped_count = Arc::new(AtomicUsize::new(0));
	let release = Arc::new(Notify::new());

	let mut module = RpcModule::new(());
	let entered_clone = entered.clone();
	let release_clone = release.clone();
	module
		.register_async_method("hold", move |_, _, _| {
			let entered = entered_clone.clone();
			let release = release_clone.clone();
			async move {
				entered.fetch_add(1, Ordering::SeqCst);
				release.notified().await;
				"held"
			}
		})
		.unwrap();
	module.register_method("ping_rpc", |_, _, _| "pong").unwrap();

	let stopped_clone = stopped_count.clone();
	module
		.register_subscription("sub_hold", "sub_hold_notif", "unsub_hold", move |_, pending, _, _| {
			let stopped = stopped_clone.clone();
			async move {
				let sink = pending.accept().await.unwrap();
				sink.closed().await;
				stopped.fetch_add(1, Ordering::SeqCst);
			}
		})
		.unwrap();

	const IN_FLIGHT_CAP: u32 = 2;
	let server = ServerBuilder::default()
		.set_max_in_flight_ws_calls_per_connection(IN_FLIGHT_CAP)
		.set_batch_request_config(BatchRequestConfig::Limit(2))
		.build("127.0.0.1:0")
		.await
		.unwrap();
	let addr = server.local_addr().unwrap();
	let handle = server.start(module);

	let (mut tx, rx) = connect_ws(addr).await;
	let mut rx = spawn_ws_reader(rx);
	let mut sub_ids = Vec::new();
	for id in 1..=4 {
		tx.send_text(format!(r#"{{"jsonrpc":"2.0","id":{id},"method":"sub_hold"}}"#)).await.unwrap();
		tx.flush().await.unwrap();
		let buf = rx.recv().await.unwrap();
		let accept: serde_json::Value = serde_json::from_slice(&buf).unwrap();
		sub_ids.push(accept["result"].clone());
	}

	// Occupy all in-flight call permits with blocked RPC calls.
	for id in 10..(10 + IN_FLIGHT_CAP) {
		tx.send_text(format!(r#"{{"jsonrpc":"2.0","id":{id},"method":"hold"}}"#)).await.unwrap();
	}
	tx.flush().await.unwrap();

	tokio::time::timeout(Duration::from_secs(2), async {
		while entered.load(Ordering::SeqCst) < IN_FLIGHT_CAP as usize {
			tokio::time::sleep(Duration::from_millis(10)).await;
		}
	})
	.await
	.expect("all WS call permits should be occupied");

	// A 1-element all-unsubscribe batch must bypass blocked call permits.
	let single_batch = format!(r#"[{{"jsonrpc":"2.0","id":90,"method":"unsub_hold","params":[{}]}}]"#, sub_ids[0]);
	tx.send_text(single_batch).await.unwrap();
	tx.flush().await.unwrap();

	let buf = tokio::time::timeout(Duration::from_secs(2), rx.recv())
		.await
		.expect("1-element unsubscribe batch should not be blocked by occupied call permits")
		.unwrap();
	let rp: serde_json::Value = serde_json::from_slice(&buf).unwrap();
	assert_eq!(rp, serde_json::json!([{"jsonrpc":"2.0","id":90,"result":true}]));

	// A 2-element all-unsubscribe batch within Limit(2) must also bypass blocked call permits.
	let pair_batch = format!(
		r#"[{{"jsonrpc":"2.0","id":91,"method":"unsub_hold","params":[{}]}},{{"jsonrpc":"2.0","id":92,"method":"unsub_hold","params":[{}]}}]"#,
		sub_ids[1], sub_ids[2]
	);
	tx.send_text(pair_batch).await.unwrap();
	tx.flush().await.unwrap();

	let buf = tokio::time::timeout(Duration::from_secs(2), rx.recv())
		.await
		.expect("2-element unsubscribe batch within Limit(2) should not be blocked")
		.unwrap();
	let rp: serde_json::Value = serde_json::from_slice(&buf).unwrap();
	assert_eq!(
		rp,
		serde_json::json!([
			{"jsonrpc":"2.0","id":91,"result":true},
			{"jsonrpc":"2.0","id":92,"result":true}
		])
	);

	tokio::time::timeout(Duration::from_secs(2), async {
		while stopped_count.load(Ordering::SeqCst) < 3 {
			tokio::time::sleep(Duration::from_millis(10)).await;
		}
	})
	.await
	.expect("batched unsubscribes should terminate all three subscriptions");

	// Mixed batches and batches exceeding Limit(2) must NOT bypass ordinary call admission.
	let mixed_batch = format!(
		r#"[{{"jsonrpc":"2.0","id":93,"method":"unsub_hold","params":[{}]}},{{"jsonrpc":"2.0","id":94,"method":"ping_rpc"}}]"#,
		sub_ids[3]
	);
	let oversized_batch = format!(
		r#"[{{"jsonrpc":"2.0","id":95,"method":"unsub_hold","params":[{}]}},{{"jsonrpc":"2.0","id":96,"method":"unsub_hold","params":[{}]}},{{"jsonrpc":"2.0","id":97,"method":"unsub_hold","params":[{}]}}]"#,
		sub_ids[3], sub_ids[3], sub_ids[3]
	);
	tx.send_text(mixed_batch).await.unwrap();
	tx.send_text(oversized_batch).await.unwrap();
	tx.flush().await.unwrap();

	let unexpected = tokio::time::timeout(Duration::from_millis(150), rx.recv()).await;
	assert!(unexpected.is_err(), "mixed and oversized batches must wait for ordinary call permits");

	// Releasing blocked calls allows the queued mixed and oversized batches to complete normally.
	release.notify_waiters();
	let mut saw_holds = 0usize;
	let mut saw_mixed = false;
	let mut saw_oversized_err = false;
	tokio::time::timeout(Duration::from_secs(2), async {
		while saw_holds < IN_FLIGHT_CAP as usize || !saw_mixed || !saw_oversized_err {
			let buf = rx.recv().await.unwrap();
			let val: serde_json::Value = serde_json::from_slice(&buf).unwrap();
			if val.is_array() {
				assert_eq!(
					val,
					serde_json::json!([
						{"jsonrpc":"2.0","id":93,"result":true},
						{"jsonrpc":"2.0","id":94,"result":"pong"}
					])
				);
				saw_mixed = true;
			} else if val.get("result") == Some(&serde_json::json!("held")) {
				saw_holds += 1;
			} else if val.get("error").is_some() {
				saw_oversized_err = true;
			}
		}
	})
	.await
	.expect("queued mixed and oversized batches should complete once call permits are freed");

	drop((tx, rx));
	handle.stop().unwrap();
	handle.stopped().await;
}

#[tokio::test]
async fn ws_batched_unsubscribe_does_not_bypass_when_batching_disabled() {
	let entered = Arc::new(AtomicUsize::new(0));
	let release = Arc::new(Notify::new());

	let mut module = RpcModule::new(());
	let entered_clone = entered.clone();
	let release_clone = release.clone();
	module
		.register_async_method("hold", move |_, _, _| {
			let entered = entered_clone.clone();
			let release = release_clone.clone();
			async move {
				entered.fetch_add(1, Ordering::SeqCst);
				release.notified().await;
				"held"
			}
		})
		.unwrap();
	module
		.register_subscription("sub_hold", "sub_hold_notif", "unsub_hold", |_, pending, _, _| async move {
			let sink = pending.accept().await.unwrap();
			sink.closed().await;
		})
		.unwrap();

	const IN_FLIGHT_CAP: u32 = 2;
	let server = ServerBuilder::default()
		.set_max_in_flight_ws_calls_per_connection(IN_FLIGHT_CAP)
		.set_batch_request_config(BatchRequestConfig::Disabled)
		.build("127.0.0.1:0")
		.await
		.unwrap();
	let addr = server.local_addr().unwrap();
	let handle = server.start(module);

	let (mut tx, rx) = connect_ws(addr).await;
	let mut rx = spawn_ws_reader(rx);
	tx.send_text(r#"{"jsonrpc":"2.0","id":1,"method":"sub_hold"}"#).await.unwrap();
	tx.flush().await.unwrap();
	let buf = rx.recv().await.unwrap();
	let sub_id = serde_json::from_slice::<serde_json::Value>(&buf).unwrap()["result"].clone();

	for id in 10..(10 + IN_FLIGHT_CAP) {
		tx.send_text(format!(r#"{{"jsonrpc":"2.0","id":{id},"method":"hold"}}"#)).await.unwrap();
	}
	tx.flush().await.unwrap();

	tokio::time::timeout(Duration::from_secs(2), async {
		while entered.load(Ordering::SeqCst) < IN_FLIGHT_CAP as usize {
			tokio::time::sleep(Duration::from_millis(10)).await;
		}
	})
	.await
	.expect("all WS call permits should be occupied");

	// When batching is disabled, a batched unsubscribe must NOT bypass ordinary call admission.
	let disabled_batch = format!(r#"[{{"jsonrpc":"2.0","id":90,"method":"unsub_hold","params":[{sub_id}]}}]"#);
	tx.send_text(disabled_batch).await.unwrap();
	tx.flush().await.unwrap();

	let unexpected = tokio::time::timeout(Duration::from_millis(150), rx.recv()).await;
	assert!(unexpected.is_err(), "disabled batch must not bypass call permits");

	// Single-request unsubscribe still bypasses normally.
	let single_unsub = format!(r#"{{"jsonrpc":"2.0","id":91,"method":"unsub_hold","params":[{sub_id}]}}"#);
	tx.send_text(single_unsub).await.unwrap();
	tx.flush().await.unwrap();

	let buf = tokio::time::timeout(Duration::from_secs(2), rx.recv())
		.await
		.expect("single unsubscribe should still bypass when batching is disabled")
		.unwrap();
	let rp: serde_json::Value = serde_json::from_slice(&buf).unwrap();
	assert_eq!(rp, serde_json::json!({"jsonrpc":"2.0","id":91,"result":true}));

	release.notify_waiters();
	let mut saw_holds = 0usize;
	let mut saw_disabled_err = false;
	tokio::time::timeout(Duration::from_secs(2), async {
		while saw_holds < IN_FLIGHT_CAP as usize || !saw_disabled_err {
			let buf = rx.recv().await.unwrap();
			let val: serde_json::Value = serde_json::from_slice(&buf).unwrap();
			if val.get("result") == Some(&serde_json::json!("held")) {
				saw_holds += 1;
			} else if val.get("error").is_some() {
				saw_disabled_err = true;
			}
		}
	})
	.await
	.expect("disabled batch should return an error once call permits are freed");

	drop((tx, rx));
	handle.stop().unwrap();
	handle.stopped().await;
}

#[tokio::test]
async fn ws_subscription_sink_reports_multi_slot_capacity_and_try_send_burst() {
	let mut module = RpcModule::new(());
	module
		.register_subscription("sub_burst", "sub_burst_notif", "unsub_burst", |_, pending, _, _| async move {
			let mut sink = pending.accept().await.unwrap();
			assert!(sink.max_capacity() > 1, "expected multi-slot MethodSink capacity, got {}", sink.max_capacity());
			for i in 0..4u32 {
				let msg = crate::SubscriptionMessage::from_json(&i).unwrap();
				sink.try_send(msg).expect("try_send burst should not spuriously fail when outbound queue is empty");
			}
		})
		.unwrap();

	let server = ServerBuilder::default().set_message_buffer_capacity(64).build("127.0.0.1:0").await.unwrap();
	let addr = server.local_addr().unwrap();
	let handle = server.start(module);

	let (mut tx, mut rx) = connect_ws(addr).await;
	tx.send_text(r#"{"jsonrpc":"2.0","id":1,"method":"sub_burst"}"#).await.unwrap();
	tx.flush().await.unwrap();

	let mut buf = Vec::new();
	// 1 accept + 4 burst notifications
	for _ in 0..5 {
		buf.clear();
		rx.receive_data(&mut buf).await.unwrap();
	}

	drop((tx, rx));
	handle.stop().unwrap();
	handle.stopped().await;
}

#[tokio::test]
async fn ws_graceful_shutdown_drain_delivers_queued_responses_with_pings_enabled() {
	let mut module = RpcModule::new(());
	module
		.register_async_method("delayed_reply", |_, _, _| async move {
			tokio::time::sleep(Duration::from_millis(60)).await;
			"final-answer"
		})
		.unwrap();

	let server = ServerBuilder::default()
		.enable_ws_ping(
			PingConfig::new()
				.ping_interval(Duration::from_millis(10))
				.inactive_limit(Duration::from_millis(500))
				.max_failures(2),
		)
		.build("127.0.0.1:0")
		.await
		.unwrap();
	let addr = server.local_addr().unwrap();
	let handle = server.start(module);

	let (mut tx, mut rx) = connect_ws(addr).await;
	tx.send_text(r#"{"jsonrpc":"2.0","id":42,"method":"delayed_reply"}"#).await.unwrap();
	tx.flush().await.unwrap();

	// Stop the server while the call is in-flight and rapid pings are firing.
	tokio::time::sleep(Duration::from_millis(15)).await;
	handle.stop().unwrap();

	let mut buf = Vec::new();
	tokio::time::timeout(Duration::from_secs(2), rx.receive_data(&mut buf))
		.await
		.expect("graceful shutdown drain should deliver the in-flight response")
		.unwrap();
	let rp: serde_json::Value = serde_json::from_slice(&buf).unwrap();
	assert_eq!(rp["id"], serde_json::json!(42));
	assert_eq!(rp["result"], serde_json::json!("final-answer"));

	handle.stopped().await;
	drop((tx, rx));
}

#[tokio::test]
async fn http1_stalled_reader_releases_connection_permit_and_does_not_hang_shutdown() {
	let payload = Arc::new("h".repeat(6 * 1024 * 1024));
	let mut module = RpcModule::new(());
	module.register_method("huge_http", move |_, _, _| (*payload).clone()).unwrap();
	module.register_method("small_http", |_, _, _| "ok").unwrap();

	let server = ServerBuilder::default()
		.max_connections(1)
		.max_response_body_size(8 * 1024 * 1024)
		.set_http_write_timeout(Duration::from_millis(200))
		.build("127.0.0.1:0")
		.await
		.unwrap();
	let addr = server.local_addr().unwrap();
	let handle = server.start(module);

	// Connect with a small TCP receive window and never read the 6 MiB response.
	let stalled_socket = TcpSocket::new_v4().unwrap();
	let _ = stalled_socket.set_recv_buffer_size(32 * 1024);
	let mut stalled_stream = stalled_socket.connect(addr).await.unwrap();
	let huge_body = r#"{"jsonrpc":"2.0","id":1,"method":"huge_http"}"#;
	let huge_req = format!(
		"POST / HTTP/1.1\r\nHost: {addr}\r\nContent-Type: application/json\r\nContent-Length: {}\r\n\r\n{huge_body}",
		huge_body.len()
	);
	stalled_stream.write_all(huge_req.as_bytes()).await.unwrap();
	stalled_stream.flush().await.unwrap();

	// Once the HTTP/1.1 write-stall timeout fires, the single connection slot must become available again.
	let small_body = r#"{"jsonrpc":"2.0","id":2,"method":"small_http"}"#;
	let small_req = format!(
		"POST / HTTP/1.1\r\nHost: {addr}\r\nContent-Type: application/json\r\nContent-Length: {}\r\nConnection: close\r\n\r\n{small_body}",
		small_body.len()
	);
	let ok_response = tokio::time::timeout(Duration::from_secs(3), async {
		loop {
			let mut stream = TcpStream::connect(addr).await.unwrap();
			stream.write_all(small_req.as_bytes()).await.unwrap();
			let mut resp = Vec::new();
			if stream.read_to_end(&mut resp).await.is_ok() {
				let text = String::from_utf8_lossy(&resp);
				if text.starts_with("HTTP/1.1 200") && text.contains(r#""result":"ok""#) {
					break text.into_owned();
				}
			}
			tokio::time::sleep(Duration::from_millis(30)).await;
		}
	})
	.await
	.expect("stalled HTTP/1.1 reader should release its connection permit after write timeout");
	assert!(ok_response.contains(r#""result":"ok""#));

	// Start a second stalled reader and stop the server immediately; graceful shutdown must not hang.
	let stalled_socket2 = TcpSocket::new_v4().unwrap();
	let _ = stalled_socket2.set_recv_buffer_size(32 * 1024);
	let mut stalled_stream2 = stalled_socket2.connect(addr).await.unwrap();
	stalled_stream2.write_all(huge_req.as_bytes()).await.unwrap();
	stalled_stream2.flush().await.unwrap();
	tokio::time::sleep(Duration::from_millis(30)).await;

	handle.stop().unwrap();
	tokio::time::timeout(Duration::from_secs(3), handle.stopped())
		.await
		.expect("graceful shutdown must not hang on a stalled HTTP/1.1 reader");

	drop((stalled_stream, stalled_stream2));
}

fn h2_encode_frame(frame_type: u8, flags: u8, stream_id: u32, payload: &[u8]) -> Vec<u8> {
	let len = payload.len();
	let mut frame = Vec::with_capacity(9 + len);
	frame.push(((len >> 16) & 0xff) as u8);
	frame.push(((len >> 8) & 0xff) as u8);
	frame.push((len & 0xff) as u8);
	frame.push(frame_type);
	frame.push(flags);
	frame.extend_from_slice(&(stream_id & 0x7fff_ffff).to_be_bytes());
	frame.extend_from_slice(payload);
	frame
}

async fn h2_read_frame(stream: &mut TcpStream) -> std::io::Result<(u8, u8, u32, Vec<u8>)> {
	let mut header = [0u8; 9];
	stream.read_exact(&mut header).await?;
	let payload_len = ((header[0] as usize) << 16) | ((header[1] as usize) << 8) | (header[2] as usize);
	let frame_type = header[3];
	let flags = header[4];
	let stream_id = u32::from_be_bytes([header[5], header[6], header[7], header[8]]) & 0x7fff_ffff;
	let mut payload = vec![0u8; payload_len];
	stream.read_exact(&mut payload).await?;
	Ok((frame_type, flags, stream_id, payload))
}

fn h2_post_json_rpc_headers() -> Vec<u8> {
	let mut hpack = Vec::new();
	hpack.push(0x83); // :method: POST
	hpack.push(0x86); // :scheme: http
	hpack.push(0x84); // :path: /
	hpack.push(0x01); // :authority (static index 1, literal without indexing)
	hpack.push(9);
	hpack.extend_from_slice(b"localhost");
	hpack.push(0x00); // literal without indexing, new name
	hpack.push(12);
	hpack.extend_from_slice(b"content-type");
	hpack.push(16);
	hpack.extend_from_slice(b"application/json");
	hpack
}

async fn h2_send_post_request(stream: &mut TcpStream, initial_window_size: Option<u32>, body: &[u8]) {
	stream.write_all(b"PRI * HTTP/2.0\r\n\r\nSM\r\n\r\n").await.unwrap();
	let mut settings_payload = Vec::new();
	if let Some(window) = initial_window_size {
		settings_payload.extend_from_slice(&0x0004u16.to_be_bytes());
		settings_payload.extend_from_slice(&window.to_be_bytes());
	}
	stream.write_all(&h2_encode_frame(0x04, 0x00, 0, &settings_payload)).await.unwrap();
	let headers = h2_post_json_rpc_headers();
	stream.write_all(&h2_encode_frame(0x01, 0x04, 1, &headers)).await.unwrap();
	stream.write_all(&h2_encode_frame(0x00, 0x01, 1, body)).await.unwrap();
	stream.flush().await.unwrap();
}

#[tokio::test]
async fn http2_normal_request_completes_under_response_progress_tracker() {
	let mut module = RpcModule::new(());
	module.register_method("h2_reply", |_, _, _| "h2-payload").unwrap();

	let server = ServerBuilder::default()
		.set_http_write_timeout(Duration::from_millis(500))
		.build("127.0.0.1:0")
		.await
		.unwrap();
	let addr = server.local_addr().unwrap();
	let handle = server.start(module);

	let mut stream = TcpStream::connect(addr).await.unwrap();
	h2_send_post_request(&mut stream, None, br#"{"jsonrpc":"2.0","id":1,"method":"h2_reply"}"#).await;

	let mut saw_headers = false;
	let mut response_body = Vec::new();
	tokio::time::timeout(Duration::from_secs(2), async {
		loop {
			let (frame_type, flags, stream_id, payload) = h2_read_frame(&mut stream).await.unwrap();
			match frame_type {
				0x04 if flags & 0x01 == 0 => {
					stream.write_all(&h2_encode_frame(0x04, 0x01, 0, &[])).await.unwrap();
					stream.flush().await.unwrap();
				}
				0x06 if flags & 0x01 == 0 => {
					stream.write_all(&h2_encode_frame(0x06, 0x01, 0, &payload)).await.unwrap();
					stream.flush().await.unwrap();
				}
				0x01 if stream_id == 1 => {
					saw_headers = true;
				}
				0x00 if stream_id == 1 => {
					response_body.extend_from_slice(&payload);
					if flags & 0x01 != 0 {
						break;
					}
				}
				_ => {}
			}
		}
	})
	.await
	.expect("normal HTTP/2 JSON-RPC request should complete");

	assert!(saw_headers, "expected HTTP/2 HEADERS on stream 1");
	let text = String::from_utf8(response_body).unwrap();
	assert!(text.contains(r#""result":"h2-payload""#), "unexpected HTTP/2 body: {text}");

	drop(stream);
	handle.stop().unwrap();
	handle.stopped().await;
}

#[tokio::test]
async fn http2_stalled_flow_control_expires_and_releases_connection_permit() {
	let mut module = RpcModule::new(());
	module.register_method("h2_reply", |_, _, _| "h2-payload").unwrap();
	module.register_method("small_http", |_, _, _| "ok").unwrap();

	let server = ServerBuilder::default()
		.max_connections(1)
		.set_http_write_timeout(Duration::from_millis(200))
		.build("127.0.0.1:0")
		.await
		.unwrap();
	let addr = server.local_addr().unwrap();
	let handle = server.start(module);

	// Advertise SETTINGS_INITIAL_WINDOW_SIZE = 0 so Hyper's H2Stream parks in
	// `SendStream::poll_capacity` while holding `ChunkedGuardBody` and its sole permit.
	let mut h2_stream = TcpStream::connect(addr).await.unwrap();
	h2_send_post_request(&mut h2_stream, Some(0), br#"{"jsonrpc":"2.0","id":1,"method":"h2_reply"}"#).await;

	// Wait for HEADERS on stream 1 while keeping the socket drained and answering PINGs.
	tokio::time::timeout(Duration::from_secs(2), async {
		loop {
			let (frame_type, flags, stream_id, payload) = h2_read_frame(&mut h2_stream).await.unwrap();
			match frame_type {
				0x04 if flags & 0x01 == 0 => {
					h2_stream.write_all(&h2_encode_frame(0x04, 0x01, 0, &[])).await.unwrap();
					h2_stream.flush().await.unwrap();
				}
				0x06 if flags & 0x01 == 0 => {
					h2_stream.write_all(&h2_encode_frame(0x06, 0x01, 0, &payload)).await.unwrap();
					h2_stream.flush().await.unwrap();
				}
				0x01 if stream_id == 1 => break,
				_ => {}
			}
		}
	})
	.await
	.expect("server should send HTTP/2 HEADERS before stalling on flow control");

	// Never send WINDOW_UPDATE; exchange a live PING while continuing to answer any
	// PING/SETTINGS frames until the response-progress deadline expires and closes
	// the stalled HTTP/2 connection.
	let _ = h2_stream.write_all(&h2_encode_frame(0x06, 0x00, 0, b"keepaliv")).await;
	let _ = h2_stream.flush().await;
	tokio::time::timeout(Duration::from_secs(2), async {
		loop {
			match h2_read_frame(&mut h2_stream).await {
				Ok((0x04, flags, _, _)) if flags & 0x01 == 0 => {
					let _ = h2_stream.write_all(&h2_encode_frame(0x04, 0x01, 0, &[])).await;
					let _ = h2_stream.flush().await;
				}
				Ok((0x06, flags, _, payload)) if flags & 0x01 == 0 => {
					let _ = h2_stream.write_all(&h2_encode_frame(0x06, 0x01, 0, &payload)).await;
					let _ = h2_stream.flush().await;
				}
				Ok((0x00, _, 1, payload)) => {
					assert!(payload.is_empty(), "unexpected non-empty DATA frame under zero flow-control window");
				}
				Ok(_) => {}
				Err(_) => break,
			}
		}
	})
	.await
	.expect("stalled HTTP/2 connection should close once the response-progress deadline expires");

	// Verify the shared `max_connections(1)` permit was released for unrelated requests.
	let small_body = r#"{"jsonrpc":"2.0","id":2,"method":"small_http"}"#;
	let small_req = format!(
		"POST / HTTP/1.1\r\nHost: {addr}\r\nContent-Type: application/json\r\nContent-Length: {}\r\nConnection: close\r\n\r\n{small_body}",
		small_body.len()
	);
	let ok_response = tokio::time::timeout(Duration::from_secs(2), async {
		loop {
			let mut stream = TcpStream::connect(addr).await.unwrap();
			stream.write_all(small_req.as_bytes()).await.unwrap();
			let mut resp = Vec::new();
			if stream.read_to_end(&mut resp).await.is_ok() {
				let text = String::from_utf8_lossy(&resp);
				if text.starts_with("HTTP/1.1 200") && text.contains(r#""result":"ok""#) {
					break text.into_owned();
				}
			}
			tokio::time::sleep(Duration::from_millis(20)).await;
		}
	})
	.await
	.expect("shared connection permit must be released after HTTP/2 response stall expiry");
	assert!(ok_response.contains(r#""result":"ok""#));

	drop(h2_stream);
	handle.stop().unwrap();
	handle.stopped().await;
}

#[derive(Clone)]
struct GuardedResponseService {
	conn: Arc<std::sync::Mutex<Option<ConnectionState>>>,
}

impl hyper::service::Service<crate::HttpRequest<hyper::body::Incoming>> for GuardedResponseService {
	type Response = HttpResponse;
	type Error = std::convert::Infallible;
	type Future = std::future::Ready<Result<Self::Response, Self::Error>>;

	fn call(&self, _req: crate::HttpRequest<hyper::body::Incoming>) -> Self::Future {
		let conn = self.conn.lock().unwrap().take().expect("single test request");
		let rp = HttpResponse::new(HttpBody::from("x".repeat(4096)));
		std::future::ready(Ok(attach_connection_guard(rp, conn)))
	}
}

#[tokio::test]
async fn serve_hyper_connection_cancels_stalled_http2_response_and_releases_guard() {
	let guard = ConnectionGuard::new(1);
	let permit = guard.try_acquire().unwrap();
	let (stop_handle, _server_handle) = crate::stop_channel();
	let conn_state = ConnectionState::new(stop_handle.clone(), 1, permit);
	let service = GuardedResponseService { conn: Arc::new(std::sync::Mutex::new(Some(conn_state))) };

	let listener = tokio::net::TcpListener::bind("127.0.0.1:0").await.unwrap();
	let addr = listener.local_addr().unwrap();

	let serve_task = tokio::spawn(async move {
		let (socket, _) = listener.accept().await.unwrap();
		crate::utils::serve_hyper_connection_with_graceful_shutdown(
			socket,
			service,
			DEFAULT_HTTP2_MAX_CONCURRENT_STREAMS,
			Duration::from_millis(200),
			stop_handle.shutdown(),
		)
		.await
	});

	let mut h2_stream = TcpStream::connect(addr).await.unwrap();
	h2_send_post_request(&mut h2_stream, Some(0), b"{}").await;

	// Wait until response HEADERS arrive on stream 1; the body is now parked in poll_capacity
	// holding the sole ConnectionPermit.
	tokio::time::timeout(Duration::from_secs(2), async {
		loop {
			let (frame_type, flags, stream_id, payload) = h2_read_frame(&mut h2_stream).await.unwrap();
			match frame_type {
				0x04 if flags & 0x01 == 0 => {
					h2_stream.write_all(&h2_encode_frame(0x04, 0x01, 0, &[])).await.unwrap();
					h2_stream.flush().await.unwrap();
				}
				0x06 if flags & 0x01 == 0 => {
					h2_stream.write_all(&h2_encode_frame(0x06, 0x01, 0, &payload)).await.unwrap();
					h2_stream.flush().await.unwrap();
				}
				0x01 if stream_id == 1 => break,
				_ => {}
			}
		}
	})
	.await
	.expect("expected HTTP/2 HEADERS before flow-control stall");
	assert_eq!(guard.available_connections(), 0, "permit must be held while HTTP/2 response is stalled");

	let serve_res = tokio::time::timeout(Duration::from_secs(2), serve_task)
		.await
		.expect("serve_hyper_connection_with_graceful_shutdown should time out stalled HTTP/2 response")
		.unwrap();
	assert!(serve_res.is_err(), "expected timeout error from stalled HTTP/2 response");

	tokio::time::timeout(Duration::from_secs(2), async {
		while guard.available_connections() != 1 {
			tokio::time::sleep(Duration::from_millis(10)).await;
		}
	})
	.await
	.expect("dropping timed-out HTTP/2 connection must drop response body and release permit");

	drop(h2_stream);
}
