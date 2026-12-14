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

//! Implementation of the notification handshaking.

use crate::{substream::Substream, PeerId};

use futures::{FutureExt, Sink, Stream};
use futures_timer::Delay;
use parking_lot::RwLock;

use std::{
	collections::{HashMap, VecDeque},
	pin::Pin,
	sync::Arc,
	task::{Context, Poll},
	time::Duration,
};

/// Logging target for the file.
const LOG_TARGET: &str = "litep2p::notification::negotiation";

/// Maximum timeout wait before for handshake before operation is considered failed.
const NEGOTIATION_TIMEOUT: Duration = Duration::from_secs(10);

/// Substream direction.
#[derive(Debug, Copy, Clone, PartialEq, Eq, Hash)]
pub enum Direction {
	/// Outbound substream, opened by local node.
	Outbound,

	/// Inbound substream, opened by remote node.
	Inbound,
}

/// Events emitted by [`HandshakeService`].
#[derive(Debug)]
pub enum HandshakeEvent {
	/// Substream has been negotiated.
	Negotiated {
		/// Peer ID.
		peer: PeerId,

		/// Handshake.
		handshake: Vec<u8>,

		/// Substream.
		substream: Substream,

		/// Direction.
		direction: Direction,
	},

	/// Outbound substream has been negotiated.
	NegotiationError {
		/// Peer ID.
		peer: PeerId,

		/// Direction.
		direction: Direction,
	},
}

/// Outbound substream's handshake state
enum HandshakeState {
	/// Send handshake to remote peer.
	SendHandshake,

	/// Sink is ready for the handshake to be sent.
	SinkReady,

	/// Handshake has been sent.
	HandshakeSent,

	/// Read handshake from remote peer.
	ReadHandshake,
}

/// Handshake service.
pub(crate) struct HandshakeService {
	/// Handshake.
	handshake: Arc<RwLock<Vec<u8>>>,

	/// Maximum handshake size accepted from the remote peer.
	max_handshake_size: Option<usize>,

	/// Pending outbound substreams.
	/// Substreams:
	substreams: HashMap<(PeerId, Direction), (Substream, Delay, HandshakeState)>,

	/// Ready substreams.
	ready: VecDeque<(PeerId, Direction, Vec<u8>)>,
}

impl HandshakeService {
	/// Create new [`HandshakeService`].
	pub fn new(handshake: Arc<RwLock<Vec<u8>>>, max_handshake_size: Option<usize>) -> Self {
		Self { handshake, max_handshake_size, ready: VecDeque::new(), substreams: HashMap::new() }
	}

	/// Remove outbound substream from [`HandshakeService`].
	pub fn remove_outbound(&mut self, peer: &PeerId) -> Option<Substream> {
		self.take(*peer, Direction::Outbound)
	}

	/// Remove inbound substream from [`HandshakeService`].
	pub fn remove_inbound(&mut self, peer: &PeerId) -> Option<Substream> {
		self.take(*peer, Direction::Inbound)
	}

	/// Remove a substream, lifting the handshake read limit so notifications may use
	/// the protocol's full size.
	fn take(&mut self, peer: PeerId, direction: Direction) -> Option<Substream> {
		self.substreams.remove(&(peer, direction)).map(|(mut substream, _, _)| {
			substream.clear_read_limit();
			substream
		})
	}

	/// Negotiate outbound handshake.
	pub fn negotiate_outbound(&mut self, peer: PeerId, mut substream: Substream) {
		tracing::trace!(target: LOG_TARGET, ?peer, "negotiate outbound");

		substream.limit_reads_to(self.max_handshake_size);
		self.substreams.insert(
			(peer, Direction::Outbound),
			(substream, Delay::new(NEGOTIATION_TIMEOUT), HandshakeState::SendHandshake),
		);
	}

	/// Read handshake from remote peer.
	pub fn read_handshake(&mut self, peer: PeerId, mut substream: Substream) {
		tracing::trace!(target: LOG_TARGET, ?peer, "read handshake");

		substream.limit_reads_to(self.max_handshake_size);
		self.substreams.insert(
			(peer, Direction::Inbound),
			(substream, Delay::new(NEGOTIATION_TIMEOUT), HandshakeState::ReadHandshake),
		);
	}

	/// Write handshake to remote peer.
	pub fn send_handshake(&mut self, peer: PeerId, substream: Substream) {
		tracing::trace!(target: LOG_TARGET, ?peer, "send handshake");

		self.substreams.insert(
			(peer, Direction::Inbound),
			(substream, Delay::new(NEGOTIATION_TIMEOUT), HandshakeState::SendHandshake),
		);
	}

	/// Returns `true` if [`HandshakeService`] contains no elements.
	pub fn is_empty(&self) -> bool {
		self.substreams.is_empty()
	}

	/// Pop event from the event queue.
	///
	/// The substream may not exist in the queue anymore as it may have been removed
	/// by `NotificationProtocol` if either one of the substreams failed to negotiate.
	fn pop_event(&mut self) -> Option<(PeerId, HandshakeEvent)> {
		while let Some((peer, direction, handshake)) = self.ready.pop_front() {
			if let Some(substream) = self.take(peer, direction) {
				return Some((
					peer,
					HandshakeEvent::Negotiated { peer, handshake, substream, direction },
				));
			}
		}

		None
	}
}

impl Stream for HandshakeService {
	type Item = (PeerId, HandshakeEvent);

	fn poll_next(self: Pin<&mut Self>, cx: &mut Context<'_>) -> Poll<Option<Self::Item>> {
		let inner = Pin::into_inner(self);

		if let Some(event) = inner.pop_event() {
			return Poll::Ready(Some(event));
		}

		if inner.substreams.is_empty() {
			return Poll::Pending;
		}

		'outer: for ((peer, direction), (ref mut substream, ref mut timer, state)) in
			inner.substreams.iter_mut()
		{
			if let Poll::Ready(()) = timer.poll_unpin(cx) {
				return Poll::Ready(Some((
					*peer,
					HandshakeEvent::NegotiationError { peer: *peer, direction: *direction },
				)));
			}

			loop {
				let pinned = Pin::new(&mut *substream);

				match state {
					HandshakeState::SendHandshake => match pinned.poll_ready(cx) {
						Poll::Ready(Ok(())) => {
							*state = HandshakeState::SinkReady;
							continue;
						},
						Poll::Ready(Err(_)) =>
							return Poll::Ready(Some((
								*peer,
								HandshakeEvent::NegotiationError {
									peer: *peer,
									direction: *direction,
								},
							))),
						Poll::Pending => continue 'outer,
					},
					HandshakeState::SinkReady => {
						match pinned.start_send((*inner.handshake.read()).clone().into()) {
							Ok(()) => {
								*state = HandshakeState::HandshakeSent;
								continue;
							},
							Err(_) =>
								return Poll::Ready(Some((
									*peer,
									HandshakeEvent::NegotiationError {
										peer: *peer,
										direction: *direction,
									},
								))),
						}
					},
					HandshakeState::HandshakeSent => match pinned.poll_flush(cx) {
						Poll::Ready(Ok(())) => match direction {
							Direction::Outbound => {
								*state = HandshakeState::ReadHandshake;
								continue;
							},
							Direction::Inbound => {
								inner.ready.push_back((*peer, *direction, vec![]));
								continue 'outer;
							},
						},
						Poll::Ready(Err(_)) =>
							return Poll::Ready(Some((
								*peer,
								HandshakeEvent::NegotiationError {
									peer: *peer,
									direction: *direction,
								},
							))),
						Poll::Pending => continue 'outer,
					},
					HandshakeState::ReadHandshake => match pinned.poll_next(cx) {
						Poll::Ready(Some(Ok(handshake))) => {
							inner.ready.push_back((*peer, *direction, handshake.freeze().into()));
							continue 'outer;
						},
						Poll::Ready(Some(Err(_))) | Poll::Ready(None) => {
							return Poll::Ready(Some((
								*peer,
								HandshakeEvent::NegotiationError {
									peer: *peer,
									direction: *direction,
								},
							)));
						},
						Poll::Pending => continue 'outer,
					},
				}
			}
		}

		if let Some((peer, direction, handshake)) = inner.ready.pop_front() {
			let substream = inner.take(peer, direction).expect("peer to exist");

			return Poll::Ready(Some((
				peer,
				HandshakeEvent::Negotiated { peer, handshake, substream, direction },
			)));
		}

		Poll::Pending
	}
}

#[cfg(test)]
mod tests {
	use super::*;
	use crate::{
		codec::ProtocolCodec,
		mock::substream::{DummySubstream, MockSubstream},
		types::SubstreamId,
	};
	use futures::StreamExt;
	use tokio::io::AsyncWriteExt;

	/// Inbound substream over an in-memory duplex whose codec allows 1 KiB frames.
	fn framed_substream() -> (Substream, tokio::io::DuplexStream) {
		let (server, client) = tokio::io::duplex(4096);
		let substream = Substream::new_io(
			PeerId::random(),
			SubstreamId::from(0usize),
			server,
			ProtocolCodec::UnsignedVarint(Some(1024)),
		);

		(substream, client)
	}

	#[tokio::test]
	async fn handshake_above_the_limit_is_rejected_from_its_length_prefix() {
		let mut service = HandshakeService::new(Arc::new(RwLock::new(vec![1, 2, 3, 4])), Some(8));
		let (substream, mut client) = framed_substream();
		let peer = PeerId::random();
		service.read_handshake(peer, substream);

		// A 9-byte handshake fits the codec but not the handshake limit; the prefix alone is
		// enough to reject it, without waiting for the body or for `NEGOTIATION_TIMEOUT`.
		client.write_all(&[9u8]).await.unwrap();

		let event = tokio::time::timeout(Duration::from_secs(1), service.next())
			.await
			.expect("rejection from the length prefix, not the negotiation timeout");
		match event {
			Some((
				event_peer,
				HandshakeEvent::NegotiationError {
					peer: error_peer,
					direction: Direction::Inbound,
				},
			)) => {
				assert_eq!(event_peer, peer);
				assert_eq!(error_peer, peer);
			},
			event => panic!("invalid event received: {event:?}"),
		}
	}

	#[tokio::test]
	async fn handshake_limit_is_lifted_once_negotiated() {
		let mut service = HandshakeService::new(Arc::new(RwLock::new(vec![1, 2, 3, 4])), Some(8));
		let (substream, mut client) = framed_substream();
		let peer = PeerId::random();
		service.read_handshake(peer, substream);

		client.write_all(&[8u8]).await.unwrap();
		client.write_all(&[7u8; 8]).await.unwrap();

		let mut substream = match service.next().await {
			Some((
				event_peer,
				HandshakeEvent::Negotiated {
					handshake,
					substream,
					direction: Direction::Inbound,
					..
				},
			)) => {
				assert_eq!(event_peer, peer);
				assert_eq!(handshake, vec![7u8; 8]);
				substream
			},
			event => panic!("invalid event received: {event:?}"),
		};
		assert!(service.is_empty());

		// Notifications may use the codec's full size once the handshake is done.
		let mut prefix = unsigned_varint::encode::usize_buffer();
		client
			.write_all(unsigned_varint::encode::usize(1024, &mut prefix))
			.await
			.unwrap();
		client.write_all(&[9u8; 1024]).await.unwrap();

		let notification = substream.next().await.unwrap().unwrap();
		assert_eq!(notification.as_ref(), &[9u8; 1024][..]);
	}

	#[tokio::test]
	async fn substream_error_when_sending_handshake() {
		let mut service = HandshakeService::new(Arc::new(RwLock::new(vec![1, 2, 3, 4])), None);

		futures::future::poll_fn(|cx| match service.poll_next_unpin(cx) {
			Poll::Pending => Poll::Ready(()),
			_ => panic!("invalid event received"),
		})
		.await;

		let mut substream = MockSubstream::new();
		substream.expect_poll_ready().times(1).return_once(|_| Poll::Ready(Ok(())));
		substream
			.expect_start_send()
			.times(1)
			.return_once(|_| Err(crate::error::SubstreamError::ConnectionClosed));

		let peer = PeerId::random();
		let substream = Substream::new_mock(peer, SubstreamId::from(0usize), Box::new(substream));

		service.send_handshake(peer, substream);
		match service.next().await {
			Some((
				failed_peer,
				HandshakeEvent::NegotiationError { peer: event_peer, direction },
			)) => {
				assert_eq!(failed_peer, peer);
				assert_eq!(event_peer, peer);
				assert_eq!(direction, Direction::Inbound);
			},
			_ => panic!("invalid event received"),
		}
	}

	#[tokio::test]
	async fn substream_error_when_flushing_substream() {
		let mut service = HandshakeService::new(Arc::new(RwLock::new(vec![1, 2, 3, 4])), None);

		futures::future::poll_fn(|cx| match service.poll_next_unpin(cx) {
			Poll::Pending => Poll::Ready(()),
			_ => panic!("invalid event received"),
		})
		.await;

		let mut substream = MockSubstream::new();
		substream.expect_poll_ready().times(1).return_once(|_| Poll::Ready(Ok(())));
		substream.expect_start_send().times(1).return_once(|_| Ok(()));
		substream
			.expect_poll_flush()
			.times(1)
			.return_once(|_| Poll::Ready(Err(crate::error::SubstreamError::ConnectionClosed)));

		let peer = PeerId::random();
		let substream = Substream::new_mock(peer, SubstreamId::from(0usize), Box::new(substream));

		service.send_handshake(peer, substream);
		match service.next().await {
			Some((
				failed_peer,
				HandshakeEvent::NegotiationError { peer: event_peer, direction },
			)) => {
				assert_eq!(failed_peer, peer);
				assert_eq!(event_peer, peer);
				assert_eq!(direction, Direction::Inbound);
			},
			_ => panic!("invalid event received"),
		}
	}

	// inbound substream is negotiated and it pushed into `inner` but outbound substream fails to
	// negotiate
	#[tokio::test]
	async fn pop_event_but_substream_doesnt_exist() {
		let mut service = HandshakeService::new(Arc::new(RwLock::new(vec![1, 2, 3, 4])), None);
		let peer = PeerId::random();

		// inbound substream has finished
		service.ready.push_front((peer, Direction::Inbound, vec![]));
		service.substreams.insert(
			(peer, Direction::Inbound),
			(
				Substream::new_mock(
					peer,
					SubstreamId::from(1337usize),
					Box::new(DummySubstream::new()),
				),
				Delay::new(NEGOTIATION_TIMEOUT),
				HandshakeState::HandshakeSent,
			),
		);
		service.substreams.insert(
			(peer, Direction::Outbound),
			(
				Substream::new_mock(
					peer,
					SubstreamId::from(1337usize),
					Box::new(DummySubstream::new()),
				),
				Delay::new(NEGOTIATION_TIMEOUT),
				HandshakeState::SendHandshake,
			),
		);

		// outbound substream failed and `NotificationProtocol` removes
		// both substreams from `HandshakeService`
		assert!(service.remove_outbound(&peer).is_some());
		assert!(service.remove_inbound(&peer).is_some());

		futures::future::poll_fn(|cx| match service.poll_next_unpin(cx) {
			Poll::Pending => Poll::Ready(()),
			_ => panic!("invalid event received"),
		})
		.await
	}
}
