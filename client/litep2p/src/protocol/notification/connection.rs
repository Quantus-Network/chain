// Copyright 2023 litep2p developers
//
// Permission is hereby granted, free of charge, to any person obtaining a
// copy of this software and associated documentation files (the "Software"),
// to deal in the Software without restriction, including without limitation
// the rights to use, copy, modify, merge, publish, distribute, sublicense,
// and/or sell copies of the Software, and to permit persons to whom the
// Software is furnished to do so, subject to the following conditions:
//
// The above copyright notice and this permission notice shall be included in
// all copies or substantial portions of the Software.
//
// THE SOFTWARE IS PROVIDED "AS IS", WITHOUT WARRANTY OF ANY KIND, EXPRESS
// OR IMPLIED, INCLUDING BUT NOT LIMITED TO THE WARRANTIES OF MERCHANTABILITY,
// FITNESS FOR A PARTICULAR PURPOSE AND NONINFRINGEMENT. IN NO EVENT SHALL THE
// AUTHORS OR COPYRIGHT HOLDERS BE LIABLE FOR ANY CLAIM, DAMAGES OR OTHER
// LIABILITY, WHETHER IN AN ACTION OF CONTRACT, TORT OR OTHERWISE, ARISING
// FROM, OUT OF OR IN CONNECTION WITH THE SOFTWARE OR THE USE OR OTHER
// DEALINGS IN THE SOFTWARE.

use crate::{
	protocol::notification::handle::NotificationEventHandle, substream::Substream, PeerId,
};

use bytes::BytesMut;
use futures::{FutureExt, SinkExt, Stream, StreamExt};
use tokio::sync::{
	mpsc::{Receiver, Sender},
	oneshot,
};
use tokio_util::sync::PollSender;

use std::{
	pin::Pin,
	task::{Context, Poll},
	time::Duration,
};

/// Logging target for the file.
const LOG_TARGET: &str = "litep2p::notification::connection";

/// How long closing the substreams may take before they are dropped instead.
///
/// Closing a substream sends a command to the multiplexer, which stops taking commands while
/// the remote does not read the connection. The protocol and the user must still learn that
/// the connection is gone, and the queued notifications must be released, so the close is
/// bounded and the substreams dropped if it does not finish.
pub(crate) const CLOSE_TIMEOUT: Duration = Duration::from_secs(10);

/// Bidirectional substream pair representing a connection to a remote peer.
pub(crate) struct Connection {
	/// Remote peer ID.
	peer: PeerId,

	/// Inbound substreams for receiving notifications.
	inbound: Substream,

	/// Outbound substream for sending notifications.
	outbound: Substream,

	/// Handle for sending notification events to user.
	event_handle: NotificationEventHandle,

	/// TX channel used to notify [`NotificationProtocol`](super::NotificationProtocol)
	/// that the connection has been closed.
	conn_closed_tx: Sender<PeerId>,

	/// TX channel for sending notifications.
	notif_tx: PollSender<(PeerId, BytesMut)>,

	/// Receiver for asynchronously sent notifications.
	async_rx: Receiver<Vec<u8>>,

	/// Receiver for synchronously sent notifications.
	sync_rx: Receiver<Vec<u8>>,

	/// Oneshot receiver used by [`NotificationProtocol`](super::NotificationProtocol)
	/// to signal that local node wishes the close the connection.
	rx: oneshot::Receiver<()>,

	/// Next notification to send, if any.
	next_notification: Option<Vec<u8>>,
}

/// Notify [`NotificationProtocol`](super::NotificationProtocol) that the connection was closed.
#[derive(Debug)]
pub enum NotifyProtocol {
	/// Notify the protocol handler.
	Yes,

	/// Do not notify protocol handler.
	No,
}

impl Connection {
	/// Create new [`Connection`].
	pub(crate) fn new(
		peer: PeerId,
		inbound: Substream,
		outbound: Substream,
		event_handle: NotificationEventHandle,
		conn_closed_tx: Sender<PeerId>,
		notif_tx: Sender<(PeerId, BytesMut)>,
		async_rx: Receiver<Vec<u8>>,
		sync_rx: Receiver<Vec<u8>>,
	) -> (Self, oneshot::Sender<()>) {
		let (tx, rx) = oneshot::channel();

		(
			Self {
				rx,
				peer,
				sync_rx,
				async_rx,
				inbound,
				outbound,
				event_handle,
				conn_closed_tx,
				next_notification: None,
				notif_tx: PollSender::new(notif_tx),
			},
			tx,
		)
	}

	/// Connection closed, clean up state.
	///
	/// If [`NotificationProtocol`](super::NotificationProtocol) was the one that initiated
	/// shut down, it's not notified of connection getting closed.
	async fn close_connection(self, notify_protocol: NotifyProtocol) {
		tracing::trace!(
			target: LOG_TARGET,
			peer = ?self.peer,
			?notify_protocol,
			"close notification protocol",
		);

		let close_substreams = async {
			self.inbound.close().await;
			self.outbound.close().await;
		};
		if tokio::time::timeout(CLOSE_TIMEOUT, close_substreams).await.is_err() {
			tracing::debug!(
				target: LOG_TARGET,
				peer = ?self.peer,
				"substreams did not close within {CLOSE_TIMEOUT:?}, dropping them",
			);
		}

		if std::matches!(notify_protocol, NotifyProtocol::Yes) {
			let _ = self.conn_closed_tx.send(self.peer).await;
		}

		self.event_handle.report_notification_stream_closed(self.peer).await;
	}

	pub async fn start(mut self) {
		tracing::debug!(
			target: LOG_TARGET,
			peer = ?self.peer,
			"start connection event loop",
		);

		loop {
			match self.next().await {
				None | Some(ConnectionEvent::CloseConnection { notify: NotifyProtocol::Yes }) =>
					return self.close_connection(NotifyProtocol::Yes).await,
				Some(ConnectionEvent::CloseConnection { notify: NotifyProtocol::No }) =>
					return self.close_connection(NotifyProtocol::No).await,
				Some(ConnectionEvent::NotificationReceived { notification }) => {
					if let Err(_) = self.notif_tx.send_item((self.peer, notification)) {
						return self.close_connection(NotifyProtocol::Yes).await;
					}
				},
			}
		}
	}
}

/// Connection events.
pub enum ConnectionEvent {
	/// Close connection.
	///
	/// If `NotificationProtocol` requested [`Connection`] to be closed, it doesn't need to be
	/// notified. If, on the other hand, connection closes because it encountered an error or one
	/// of the substreams was closed, `NotificationProtocol` must be informed so it can inform the
	/// user.
	CloseConnection {
		/// Whether to notify `NotificationProtocol` or not.
		notify: NotifyProtocol,
	},

	/// Notification read from the inbound substream.
	///
	/// NOTE: [`Connection`] uses `PollSender::send_item()` to send the notification to user.
	/// `PollSender::poll_reserve()` must be called before calling `PollSender::send_item()` or it
	/// will panic. `PollSender::poll_reserve()` is called in the `Stream` implementation below
	/// before polling the inbound substream to ensure the channel has capacity to receive a
	/// notification.
	NotificationReceived {
		/// Notification.
		notification: BytesMut,
	},
}

impl Stream for Connection {
	type Item = ConnectionEvent;

	fn poll_next(self: Pin<&mut Self>, cx: &mut Context<'_>) -> Poll<Option<Self::Item>> {
		let this = Pin::into_inner(self);

		if let Poll::Ready(_) = this.rx.poll_unpin(cx) {
			return Poll::Ready(Some(ConnectionEvent::CloseConnection {
				notify: NotifyProtocol::No,
			}));
		}

		loop {
			let notification = match this.next_notification.take() {
				Some(notification) => Some(notification),
				None => {
					let future = async {
						tokio::select! {
							notification = this.async_rx.recv() => notification,
							notification = this.sync_rx.recv() => notification,
						}
					};
					futures::pin_mut!(future);

					match future.poll_unpin(cx) {
						Poll::Pending => None,
						Poll::Ready(None) =>
							return Poll::Ready(Some(ConnectionEvent::CloseConnection {
								notify: NotifyProtocol::Yes,
							})),
						Poll::Ready(Some(notification)) => Some(notification),
					}
				},
			};

			let Some(notification) = notification else {
				break;
			};

			match this.outbound.poll_ready_unpin(cx) {
				Poll::Ready(Ok(())) => {},
				Poll::Pending => {
					this.next_notification = Some(notification);
					break;
				},
				Poll::Ready(Err(_)) =>
					return Poll::Ready(Some(ConnectionEvent::CloseConnection {
						notify: NotifyProtocol::Yes,
					})),
			}

			if let Err(_) = this.outbound.start_send_unpin(notification.into()) {
				return Poll::Ready(Some(ConnectionEvent::CloseConnection {
					notify: NotifyProtocol::Yes,
				}));
			}
		}

		match this.outbound.poll_flush_unpin(cx) {
			Poll::Ready(Err(_)) =>
				return Poll::Ready(Some(ConnectionEvent::CloseConnection {
					notify: NotifyProtocol::Yes,
				})),
			Poll::Ready(Ok(())) | Poll::Pending => {},
		}

		if let Err(_) = futures::ready!(this.notif_tx.poll_reserve(cx)) {
			return Poll::Ready(Some(ConnectionEvent::CloseConnection {
				notify: NotifyProtocol::Yes,
			}));
		}

		match futures::ready!(this.inbound.poll_next_unpin(cx)) {
			None | Some(Err(_)) =>
				Poll::Ready(Some(ConnectionEvent::CloseConnection { notify: NotifyProtocol::Yes })),
			Some(Ok(notification)) =>
				Poll::Ready(Some(ConnectionEvent::NotificationReceived { notification })),
		}
	}
}

#[cfg(test)]
mod tests {
	use super::*;
	use crate::{
		codec::ProtocolCodec, mock::substream::MockSubstream, substream::WRITE_STALL_TIMEOUT,
		types::SubstreamId,
	};
	use tokio::{
		io::{AsyncReadExt, DuplexStream},
		sync::mpsc::channel,
	};

	/// Build a connection from the given substreams whose channels stay open, so it can
	/// only close because of the substreams or because the test drops `sync_tx`.
	fn connection(
		peer: PeerId,
		inbound: Substream,
		outbound: Substream,
	) -> (Connection, Receiver<PeerId>, Sender<Vec<u8>>) {
		let (event_tx, event_rx) = channel(16);
		let (conn_closed_tx, conn_closed_rx) = channel(1);
		let (notif_tx, notif_rx) = channel(16);
		let (async_tx, async_rx) = channel(8);
		let (sync_tx, sync_rx) = channel(8);
		std::mem::forget((event_rx, notif_rx, async_tx));

		let (connection, shutdown) = Connection::new(
			peer,
			inbound,
			outbound,
			NotificationEventHandle::new(event_tx),
			conn_closed_tx,
			notif_tx,
			async_rx,
			sync_rx,
		);
		std::mem::forget(shutdown);

		(connection, conn_closed_rx, sync_tx)
	}

	/// Connection whose outbound substream writes into a 1 KiB duplex read by the test.
	fn duplex_connection() -> (Connection, DuplexStream, Receiver<PeerId>, Sender<Vec<u8>>) {
		let peer = PeerId::random();
		let codec = ProtocolCodec::UnsignedVarint(Some(1024 * 1024));
		let (inbound_server, inbound_client) = tokio::io::duplex(1024);
		let (outbound_server, outbound_client) = tokio::io::duplex(1024);
		std::mem::forget(inbound_client);

		let inbound = Substream::new_io(peer, SubstreamId::from(0usize), inbound_server, codec);
		let outbound = Substream::new_io(peer, SubstreamId::from(1usize), outbound_server, codec);
		let (connection, conn_closed_rx, sync_tx) = connection(peer, inbound, outbound);

		(connection, outbound_client, conn_closed_rx, sync_tx)
	}

	#[tokio::test(start_paused = true)]
	async fn connection_is_closed_when_the_remote_stops_reading() {
		let (connection, outbound_client, mut conn_closed_rx, sync_tx) = duplex_connection();
		let started = tokio::time::Instant::now();

		// A notification larger than the duplex buffer cannot be written while the
		// remote end is not read from.
		sync_tx.send(vec![0u8; 4096]).await.unwrap();
		tokio::spawn(connection.start());

		assert!(conn_closed_rx.recv().await.is_some());
		assert!(started.elapsed() >= WRITE_STALL_TIMEOUT);
		drop(outbound_client);
	}

	#[tokio::test(start_paused = true)]
	async fn connection_stays_open_while_the_remote_reads() {
		let (connection, mut outbound_client, mut conn_closed_rx, sync_tx) = duplex_connection();

		tokio::spawn(async move {
			let mut sink = Vec::new();
			let _ = outbound_client.read_to_end(&mut sink).await;
		});
		sync_tx.send(vec![0u8; 4096]).await.unwrap();
		tokio::spawn(connection.start());

		// Send a second notification well after the deadline for the first one.
		tokio::time::sleep(WRITE_STALL_TIMEOUT * 2).await;
		sync_tx.send(vec![1u8; 4096]).await.unwrap();

		assert!(tokio::time::timeout(WRITE_STALL_TIMEOUT * 2, conn_closed_rx.recv())
			.await
			.is_err());
	}

	/// A peer that reads more slowly than notifications are produced keeps the queue
	/// non-empty indefinitely. It is still making progress and must stay connected.
	#[tokio::test(start_paused = true)]
	async fn slow_but_steady_reader_stays_connected() {
		let (connection, mut outbound_client, mut conn_closed_rx, sync_tx) = duplex_connection();
		tokio::spawn(connection.start());

		// Producer: always has a 4 KiB notification waiting.
		let producer =
			tokio::spawn(async move { while sync_tx.send(vec![0u8; 4096]).await.is_ok() {} });

		// Reader: 1 KiB every 20 s, far below the producer's rate.
		let mut chunk = vec![0u8; 1024];
		for _ in 0..30 {
			tokio::time::sleep(Duration::from_secs(20)).await;
			outbound_client.read_exact(&mut chunk).await.unwrap();
			assert!(conn_closed_rx.try_recv().is_err(), "closed despite steady reads");
		}

		// Once the reader stops, the connection closes after one stall period.
		drop(outbound_client);
		let stopped = tokio::time::Instant::now();
		assert!(conn_closed_rx.recv().await.is_some());
		assert!(stopped.elapsed() <= WRITE_STALL_TIMEOUT + Duration::from_secs(1));
		producer.abort();
	}

	/// Closing a substream can block for as long as the remote does not read the
	/// connection; the protocol must still hear that the connection is gone.
	#[tokio::test(start_paused = true)]
	async fn hanging_substream_close_does_not_delay_the_closed_notification() {
		let peer = PeerId::random();
		let substream = || {
			let mut mock = MockSubstream::new();
			mock.expect_poll_next().returning(|_| Poll::Pending);
			mock.expect_poll_flush().returning(|_| Poll::Ready(Ok(())));
			mock.expect_poll_close().returning(|_| Poll::Pending);
			Substream::new_mock(peer, SubstreamId::from(0usize), Box::new(mock))
		};
		let (connection, mut conn_closed_rx, sync_tx) = connection(peer, substream(), substream());
		let started = tokio::time::Instant::now();
		tokio::spawn(connection.start());

		// Dropping the last notification sender asks the connection to close.
		drop(sync_tx);

		assert!(conn_closed_rx.recv().await.is_some());
		assert!(started.elapsed() >= CLOSE_TIMEOUT);
		assert!(started.elapsed() < CLOSE_TIMEOUT * 2);
	}
}
