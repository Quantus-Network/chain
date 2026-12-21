use std::sync::atomic::{AtomicUsize, Ordering};
use std::sync::Arc;
use std::time::Duration;

use crate::transport::http::attach_connection_guard;
use crate::utils::MAX_IN_FLIGHT_CALLS_PER_CONN;
use crate::{ConnectionGuard, ConnectionState, HttpBody, HttpResponse, PingConfig, RpcModule, ServerBuilder};
use futures_util::io::{BufReader, BufWriter};
use http_body::Body as _;
use http_body_util::BodyExt as _;
use tokio::io::{AsyncReadExt, AsyncWriteExt};
use tokio::net::TcpStream;
use tokio::sync::Notify;
use tokio_util::compat::TokioAsyncReadCompatExt;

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
		peak_active.load(Ordering::SeqCst) <= MAX_IN_FLIGHT_CALLS_PER_CONN,
		"expected peak in-flight calls <= {MAX_IN_FLIGHT_CALLS_PER_CONN}, got {}",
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
	for id in 0..MAX_IN_FLIGHT_CALLS_PER_CONN {
		let req = format!(r#"{{"jsonrpc":"2.0","id":{id},"method":"hold"}}"#);
		tx1.send_text(req).await.unwrap();
	}
	tx1.flush().await.unwrap();

	tokio::time::timeout(Duration::from_secs(2), async {
		while entered.load(Ordering::SeqCst) < MAX_IN_FLIGHT_CALLS_PER_CONN {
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
	for id in 0..(MAX_IN_FLIGHT_CALLS_PER_CONN + INGRESS_CAP + 2) {
		let req = format!(r#"{{"jsonrpc":"2.0","id":{id},"method":"hold"}}"#);
		tx1.send_text(req).await.unwrap();
	}
	tx1.flush().await.unwrap();

	tokio::time::timeout(Duration::from_secs(2), async {
		while entered.load(Ordering::SeqCst) < MAX_IN_FLIGHT_CALLS_PER_CONN {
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
	for id in 0..MAX_IN_FLIGHT_CALLS_PER_CONN {
		let req = format!(r#"{{"jsonrpc":"2.0","id":{id},"method":"hold"}}"#);
		tx1.send_text(req).await.unwrap();
	}
	tx1.flush().await.unwrap();

	tokio::time::timeout(Duration::from_secs(2), async {
		while entered.load(Ordering::SeqCst) < MAX_IN_FLIGHT_CALLS_PER_CONN {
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

	const TOTAL_CALLS: usize = MAX_IN_FLIGHT_CALLS_PER_CONN + 2;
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
				.inactive_limit(Duration::from_millis(200))
				.max_failures(1),
		)
		.build("127.0.0.1:0")
		.await
		.unwrap();
	let addr = server.local_addr().unwrap();
	let handle = server.start(module);

	let (mut tx, mut rx) = connect_ws(addr).await;

	const TOTAL_CALLS: usize = 40;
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
	assert_eq!(max_concurrent_streams, Some(MAX_IN_FLIGHT_CALLS_PER_CONN as u32));

	drop(stream);
	handle.stop().unwrap();
	handle.stopped().await;
}
