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
	mock::substream::{DummySubstream, MockSubstream},
	protocol::{
		request_response::{
			ConfigBuilder, DialOptions, InboundOutcome, RequestResponseError, RequestResponseEvent,
			RequestResponseHandle, RequestResponseProtocol,
		},
		InnerTransportEvent, SubstreamError, SubstreamKeepAlive, TransportService,
	},
	substream::Substream,
	transport::{
		manager::{TransportManager, TransportManagerBuilder},
		KEEP_ALIVE_TIMEOUT,
	},
	types::{RequestId, SubstreamId},
	Error, PeerId, ProtocolName,
};

use futures::StreamExt;
use tokio::sync::mpsc::Sender;

use std::{task::Poll, time::Duration};

// create new protocol for testing
fn protocol(
) -> (RequestResponseProtocol, RequestResponseHandle, TransportManager, Sender<InnerTransportEvent>)
{
	let manager = TransportManagerBuilder::new().build();

	let peer = PeerId::random();
	let (transport_service, tx) = TransportService::new(
		peer,
		ProtocolName::from("/notif/1"),
		Vec::new(),
		std::sync::Arc::new(Default::default()),
		manager.transport_manager_handle(),
		KEEP_ALIVE_TIMEOUT,
		SubstreamKeepAlive::Yes,
	);
	let (config, handle) =
		ConfigBuilder::new(ProtocolName::from("/req/1")).with_max_size(1024).build();

	(RequestResponseProtocol::new(transport_service, config), handle, manager, tx)
}

#[tokio::test]
#[cfg(debug_assertions)]
#[should_panic]
async fn connection_closed_twice() {
	let (mut protocol, _handle, _manager, _tx) = protocol();

	let peer = PeerId::random();
	protocol.on_connection_established(peer).await.unwrap();
	assert!(protocol.peers.contains_key(&peer));

	protocol.on_connection_established(peer).await.unwrap();
}

#[tokio::test]
#[cfg(debug_assertions)]
async fn connection_established_twice() {
	let (mut protocol, _handle, _manager, _tx) = protocol();

	let peer = PeerId::random();
	protocol.on_connection_established(peer).await.unwrap();
	assert!(protocol.peers.contains_key(&peer));

	protocol.on_connection_closed(peer).await;
	assert!(!protocol.peers.contains_key(&peer));

	protocol.on_connection_closed(peer).await;
}

#[tokio::test]
#[cfg(debug_assertions)]
#[should_panic]
async fn unknown_outbound_substream_opened() {
	let (mut protocol, _handle, _manager, _tx) = protocol();
	let peer = PeerId::random();

	match protocol
		.on_outbound_substream(
			peer,
			SubstreamId::from(1337usize),
			Substream::new_mock(peer, SubstreamId::from(0usize), Box::new(MockSubstream::new())),
			None,
		)
		.await
	{
		Err(Error::InvalidState) => {},
		_ => panic!("invalid return value"),
	}
}

#[tokio::test]
#[cfg(debug_assertions)]
#[should_panic]
async fn unknown_substream_open_failure() {
	let (mut protocol, _handle, _manager, _tx) = protocol();

	match protocol
		.on_substream_open_failure(SubstreamId::from(1338usize), SubstreamError::ConnectionClosed)
		.await
	{
		Err(Error::InvalidState) => {},
		_ => panic!("invalid return value"),
	}
}

#[tokio::test]
async fn cancel_unknown_request() {
	let (mut protocol, _handle, _manager, _tx) = protocol();

	let request_id = RequestId::from(1337usize);
	assert!(!protocol.pending_outbound_cancels.contains_key(&request_id));
	assert!(protocol.on_cancel_request(request_id).is_ok());
}

#[tokio::test]
async fn substream_event_for_unknown_peer() {
	let (mut protocol, _handle, _manager, _tx) = protocol();

	// register peer
	let peer = PeerId::random();
	protocol.on_connection_established(peer).await.unwrap();
	assert!(protocol.peers.contains_key(&peer));

	match protocol
		.on_substream_event(peer, RequestId::from(1337usize), None, Ok(vec![13, 37]))
		.await
	{
		Err(Error::InvalidState) => {},
		_ => panic!("invalid return value"),
	}
}

#[tokio::test]
async fn inbound_substream_error() {
	let (mut protocol, _handle, _manager, _tx) = protocol();

	// register peer
	let peer = PeerId::random();
	protocol.on_connection_established(peer).await.unwrap();
	assert!(protocol.peers.contains_key(&peer));

	let mut substream = MockSubstream::new();
	substream
		.expect_poll_next()
		.times(1)
		.return_once(|_| Poll::Ready(Some(Err(SubstreamError::ConnectionClosed))));

	// register inbound substream from peer
	protocol
		.on_inbound_substream(
			peer,
			None,
			Substream::new_mock(peer, SubstreamId::from(0usize), Box::new(substream)),
		)
		.await
		.unwrap();

	// poll the substream and get the failure event
	assert_eq!(protocol.pending_inbound_requests.len(), 1);
	let (peer, request_id, event, substream, cancel) =
		protocol.pending_inbound_requests.next().await.unwrap();

	match protocol.on_inbound_request(peer, request_id, event, substream, cancel).await {
		Err(Error::InvalidData) => {},
		_ => panic!("invalid return value"),
	}
}

// when a peer who had an active inbound substream disconnects, verify that the substream is removed
// from `pending_inbound_requests` so it doesn't generate new wake-up notifications
#[tokio::test]
async fn disconnect_peer_has_active_inbound_substream() {
	let _ = tracing_subscriber::fmt()
		.with_env_filter(tracing_subscriber::EnvFilter::from_default_env())
		.try_init();

	let (mut protocol, mut handle, _manager, _tx) = protocol();

	// register new peer
	let peer = PeerId::random();
	protocol.on_connection_established(peer).await.unwrap();

	// register inbound substream from peer
	protocol
		.on_inbound_substream(
			peer,
			None,
			Substream::new_mock(peer, SubstreamId::from(0usize), Box::new(DummySubstream::new())),
		)
		.await
		.unwrap();

	assert_eq!(protocol.pending_inbound_requests.len(), 1);

	// disconnect the peer and verify that no events are read from the handle
	// since no outbound request was initiated
	protocol.on_connection_closed(peer).await;

	futures::future::poll_fn(|cx| match handle.poll_next_unpin(cx) {
		Poll::Pending => Poll::Ready(()),
		event => panic!("read an unexpected event from handle: {event:?}"),
	})
	.await;
}

// when user initiates an outbound request and `RequestResponseProtocol` tries to open an outbound
// substream to them and it fails, the failure should be reported to the user. When the remote peer
// later disconnects, this failure should not be reported again.
#[tokio::test]
async fn request_failure_reported_once() {
	let _ = tracing_subscriber::fmt()
		.with_env_filter(tracing_subscriber::EnvFilter::from_default_env())
		.try_init();

	let (mut protocol, mut handle, _manager, _tx) = protocol();

	// register new peer
	let peer = PeerId::random();
	protocol.on_connection_established(peer).await.unwrap();

	// initiate outbound request
	//
	// since the peer wasn't properly registered, opening substream to them will fail
	let request_id = RequestId::from(1337usize);
	let error = protocol
		.on_send_request(peer, request_id, vec![1, 2, 3, 4], DialOptions::Reject, None)
		.unwrap_err();
	protocol.report_request_failure(peer, request_id, error).await.unwrap();

	match handle.next().await {
		Some(RequestResponseEvent::RequestFailed { peer: request_peer, request_id, error }) => {
			assert_eq!(request_peer, peer);
			assert_eq!(request_id, RequestId::from(1337usize));
			assert!(matches!(error, RequestResponseError::Rejected(_)));
		},
		event => panic!("unexpected event: {event:?}"),
	}

	// disconnect the peer and verify that no events are read from the handle
	// since the outbound request failure was already reported
	protocol.on_connection_closed(peer).await;

	futures::future::poll_fn(|cx| match handle.poll_next_unpin(cx) {
		Poll::Pending => Poll::Ready(()),
		event => panic!("read an unexpected event from handle: {event:?}"),
	})
	.await;
}

#[tokio::test]
async fn inbound_request_body_times_out() {
	let manager = TransportManagerBuilder::new().build();
	let local = PeerId::random();
	let (transport_service, _tx) = TransportService::new(
		local,
		ProtocolName::from("/notif/1"),
		Vec::new(),
		std::sync::Arc::new(Default::default()),
		manager.transport_manager_handle(),
		KEEP_ALIVE_TIMEOUT,
		SubstreamKeepAlive::Yes,
	);
	let (config, _handle) = ConfigBuilder::new(ProtocolName::from("/req/1"))
		.with_max_size(1024)
		.with_timeout(Duration::from_millis(50))
		.build();
	let mut protocol = RequestResponseProtocol::new(transport_service, config);

	let peer = PeerId::random();
	protocol.on_connection_established(peer).await.unwrap();
	protocol
		.on_inbound_substream(
			peer,
			None,
			Substream::new_mock(peer, SubstreamId::from(0usize), Box::new(DummySubstream::new())),
		)
		.await
		.unwrap();

	let (peer, request_id, event, substream, cancel) =
		protocol.pending_inbound_requests.next().await.unwrap();
	assert!(event.is_err());
	match protocol.on_inbound_request(peer, request_id, event, substream, cancel).await {
		Err(Error::InvalidData) => {},
		other => panic!("unexpected result: {other:?}"),
	}
	assert!(protocol.peers.get(&peer).unwrap().active_inbound.is_empty());
}

/// Feed one complete inbound request from `peer` through the protocol up to the
/// point where the user has been handed it, and return its id.
async fn receive_inbound_request(
	protocol: &mut RequestResponseProtocol,
	handle: &mut RequestResponseHandle,
	peer: PeerId,
) -> RequestId {
	let mut substream = MockSubstream::new();
	substream
		.expect_poll_next()
		.times(1)
		.return_once(|_| Poll::Ready(Some(Ok(bytes::BytesMut::from(&[1u8, 2, 3][..])))));
	substream.expect_poll_ready().returning(|_| Poll::Ready(Ok(())));
	substream.expect_start_send().returning(|_| Ok(()));
	substream.expect_poll_flush().returning(|_| Poll::Ready(Ok(())));
	substream.expect_poll_close().returning(|_| Poll::Ready(Ok(())));
	protocol
		.on_inbound_substream(
			peer,
			None,
			Substream::new_mock(peer, SubstreamId::from(0usize), Box::new(substream)),
		)
		.await
		.unwrap();
	let (peer, request_id, event, substream, cancel) =
		protocol.pending_inbound_requests.next().await.unwrap();
	protocol
		.on_inbound_request(peer, request_id, event, substream, cancel)
		.await
		.unwrap();

	match handle.next().await {
		Some(RequestResponseEvent::RequestReceived { request_id: received, .. }) => {
			assert_eq!(received, request_id);
		},
		event => panic!("unexpected event: {event:?}"),
	}
	request_id
}

/// Reading the body does not release the per-peer slot: it is held while the user
/// decides and while the response is written, and returned when the response
/// future resolves, whether the request was answered or rejected.
#[tokio::test]
async fn inbound_slot_is_held_until_the_response_is_sent() {
	let (mut protocol, mut handle, _manager, _tx) = protocol();
	let peer = PeerId::random();
	protocol.on_connection_established(peer).await.unwrap();

	let answered = receive_inbound_request(&mut protocol, &mut handle, peer).await;
	let rejected = receive_inbound_request(&mut protocol, &mut handle, peer).await;
	assert_eq!(protocol.peers.get(&peer).unwrap().active_inbound.len(), 2);
	assert_eq!(protocol.pending_outbound_responses.len(), 2);

	handle.send_response(answered, vec![4, 5, 6]);
	let (finished_peer, finished, outcome) =
		protocol.pending_outbound_responses.next().await.unwrap();
	assert_eq!((finished_peer, finished, outcome), (peer, answered, InboundOutcome::Answered));
	protocol.on_inbound_request_finished(finished_peer, finished, outcome).await;
	assert_eq!(
		protocol.peers.get(&peer).unwrap().active_inbound.keys().collect::<Vec<_>>(),
		vec![&rejected]
	);

	handle.reject_request(rejected);
	let (finished_peer, finished, outcome) =
		protocol.pending_outbound_responses.next().await.unwrap();
	assert_eq!((finished_peer, finished, outcome), (peer, rejected, InboundOutcome::Answered));
	protocol.on_inbound_request_finished(finished_peer, finished, outcome).await;
	assert!(protocol.peers.get(&peer).unwrap().active_inbound.is_empty());

	// The user answered both itself, so it is not told anything more.
	futures::future::poll_fn(|cx| match handle.poll_next_unpin(cx) {
		Poll::Pending => Poll::Ready(()),
		event => panic!("read an unexpected event from handle: {event:?}"),
	})
	.await;
}

/// A user that never answers cannot pin the slot: the wait for the response is
/// bounded by the request timeout, after which the substream is closed and the
/// slot released.
#[tokio::test]
async fn inbound_slot_is_released_when_the_response_times_out() {
	let manager = TransportManagerBuilder::new().build();
	let local = PeerId::random();
	let (transport_service, _tx) = TransportService::new(
		local,
		ProtocolName::from("/notif/1"),
		Vec::new(),
		std::sync::Arc::new(Default::default()),
		manager.transport_manager_handle(),
		KEEP_ALIVE_TIMEOUT,
		SubstreamKeepAlive::Yes,
	);
	let (config, mut handle) = ConfigBuilder::new(ProtocolName::from("/req/1"))
		.with_max_size(1024)
		.with_timeout(Duration::from_millis(50))
		.build();
	let mut protocol = RequestResponseProtocol::new(transport_service, config);
	let peer = PeerId::random();
	protocol.on_connection_established(peer).await.unwrap();

	let request_id = receive_inbound_request(&mut protocol, &mut handle, peer).await;
	assert_eq!(protocol.peers.get(&peer).unwrap().active_inbound.len(), 1);

	// The user holds on to the request without answering.
	let (finished_peer, finished, outcome) =
		protocol.pending_outbound_responses.next().await.unwrap();
	assert_eq!((finished_peer, finished, outcome), (peer, request_id, InboundOutcome::Expired));
	protocol.on_inbound_request_finished(finished_peer, finished, outcome).await;
	assert!(protocol.peers.get(&peer).unwrap().active_inbound.is_empty());

	// The user is told that the request is over and its response sender is dropped.
	match handle.next().await {
		Some(RequestResponseEvent::InboundRequestExpired {
			peer: expired_peer,
			request_id: expired,
		}) => {
			assert_eq!((expired_peer, expired), (peer, request_id));
		},
		event => panic!("unexpected event: {event:?}"),
	}
	assert!(!handle.has_pending_response(request_id));

	// A late answer is harmless.
	handle.send_response(request_id, vec![4, 5, 6]);
}

/// Releasing a slot after the peer reconnected does not touch the new context.
#[tokio::test]
async fn finished_request_of_a_previous_connection_is_ignored() {
	let (mut protocol, mut handle, _manager, _tx) = protocol();
	let peer = PeerId::random();
	protocol.on_connection_established(peer).await.unwrap();
	let old = receive_inbound_request(&mut protocol, &mut handle, peer).await;

	protocol.on_connection_closed(peer).await;
	protocol.on_connection_established(peer).await.unwrap();
	let new = receive_inbound_request(&mut protocol, &mut handle, peer).await;

	protocol.on_inbound_request_finished(peer, old, InboundOutcome::Answered).await;
	assert_eq!(
		protocol.peers.get(&peer).unwrap().active_inbound.keys().collect::<Vec<_>>(),
		vec![&new]
	);
}

/// Closing the connection ends the response wait of every in-flight inbound
/// request right away instead of letting it run until the user answers or the
/// timeout fires, so a reconnecting peer cannot stack old waits under a fresh
/// per-peer allowance.
#[tokio::test]
async fn disconnect_cancels_in_flight_response_waits() {
	let (mut protocol, mut handle, _manager, _tx) = protocol();
	let peer = PeerId::random();
	protocol.on_connection_established(peer).await.unwrap();

	let first = receive_inbound_request(&mut protocol, &mut handle, peer).await;
	let second = receive_inbound_request(&mut protocol, &mut handle, peer).await;
	assert_eq!(protocol.pending_outbound_responses.len(), 2);

	protocol.on_connection_closed(peer).await;

	// Both waits resolve without the user answering and without waiting for the timeout.
	let mut expected = vec![first, second];
	for _ in 0..2 {
		let (finished_peer, request_id, outcome) = tokio::time::timeout(
			Duration::from_secs(1),
			protocol.pending_outbound_responses.next(),
		)
		.await
		.expect("response waits are cancelled on disconnect")
		.unwrap();
		assert_eq!((finished_peer, outcome), (peer, InboundOutcome::Expired));
		let position = expected.iter().position(|id| *id == request_id).expect("known request");
		expected.remove(position);
		protocol.on_inbound_request_finished(finished_peer, request_id, outcome).await;
	}
	assert!(expected.is_empty());
	assert!(protocol.pending_outbound_responses.is_empty());

	// The user is told about both so it can drop the work it queued for them.
	let mut expired = vec![first, second];
	for _ in 0..2 {
		match handle.next().await {
			Some(RequestResponseEvent::InboundRequestExpired {
				peer: expired_peer,
				request_id,
			}) => {
				assert_eq!(expired_peer, peer);
				let position =
					expired.iter().position(|id| *id == request_id).expect("known request");
				expired.remove(position);
			},
			event => panic!("unexpected event: {event:?}"),
		}
	}
	assert!(expired.is_empty());

	// A late answer from the user is harmless.
	handle.send_response(first, vec![4, 5, 6]);
	handle.reject_request(second);
}

/// A body read that is still pending when the connection closes is cancelled too,
/// and surfaces as a closed connection rather than lingering until the timeout.
#[tokio::test]
async fn disconnect_cancels_pending_body_reads() {
	let (mut protocol, _handle, _manager, _tx) = protocol();
	let peer = PeerId::random();
	protocol.on_connection_established(peer).await.unwrap();

	protocol
		.on_inbound_substream(
			peer,
			None,
			Substream::new_mock(peer, SubstreamId::from(0usize), Box::new(DummySubstream::new())),
		)
		.await
		.unwrap();
	assert_eq!(protocol.pending_inbound_requests.len(), 1);

	protocol.on_connection_closed(peer).await;

	let (finished_peer, request_id, body, substream, cancel) =
		tokio::time::timeout(Duration::from_secs(1), protocol.pending_inbound_requests.next())
			.await
			.expect("body reads are cancelled on disconnect")
			.unwrap();
	assert_eq!(finished_peer, peer);
	assert!(matches!(body, Err(SubstreamError::ConnectionClosed)));
	match protocol
		.on_inbound_request(finished_peer, request_id, body, substream, cancel)
		.await
	{
		Err(Error::PeerDoesntExist(_)) => {},
		other => panic!("unexpected result: {other:?}"),
	}
}

/// Reconnecting gives the peer a fresh allowance only because the old requests are
/// gone: the new connection admits `MAX_INBOUND_REQUESTS_PER_PEER` requests and
/// nothing from the previous connection is still waiting.
#[tokio::test]
async fn reconnect_does_not_stack_requests_across_connections() {
	let (mut protocol, mut handle, _manager, _tx) = protocol();
	let peer = PeerId::random();
	protocol.on_connection_established(peer).await.unwrap();

	for _ in 0..super::MAX_INBOUND_REQUESTS_PER_PEER {
		receive_inbound_request(&mut protocol, &mut handle, peer).await;
	}
	assert_eq!(protocol.pending_outbound_responses.len(), super::MAX_INBOUND_REQUESTS_PER_PEER);

	protocol.on_connection_closed(peer).await;
	protocol.on_connection_established(peer).await.unwrap();

	// Drain the cancelled waits of the old connection.
	for _ in 0..super::MAX_INBOUND_REQUESTS_PER_PEER {
		let (finished_peer, request_id, outcome) = tokio::time::timeout(
			Duration::from_secs(1),
			protocol.pending_outbound_responses.next(),
		)
		.await
		.expect("response waits are cancelled on disconnect")
		.unwrap();
		protocol.on_inbound_request_finished(finished_peer, request_id, outcome).await;
	}
	for _ in 0..super::MAX_INBOUND_REQUESTS_PER_PEER {
		assert!(matches!(
			handle.next().await,
			Some(RequestResponseEvent::InboundRequestExpired { .. })
		));
	}

	for _ in 0..super::MAX_INBOUND_REQUESTS_PER_PEER {
		receive_inbound_request(&mut protocol, &mut handle, peer).await;
	}
	// Only the new connection's requests are in flight.
	assert_eq!(protocol.pending_outbound_responses.len(), super::MAX_INBOUND_REQUESTS_PER_PEER);
	assert_eq!(
		protocol.peers.get(&peer).unwrap().active_inbound.len(),
		super::MAX_INBOUND_REQUESTS_PER_PEER
	);
}

#[tokio::test]
async fn peer_cannot_open_unbounded_inbound_requests() {
	let (mut protocol, _handle, _manager, _tx) = protocol();
	let peer = PeerId::random();
	protocol.on_connection_established(peer).await.unwrap();

	for _ in 0..super::MAX_INBOUND_REQUESTS_PER_PEER {
		protocol
			.on_inbound_substream(
				peer,
				None,
				Substream::new_mock(
					peer,
					SubstreamId::from(0usize),
					Box::new(DummySubstream::new()),
				),
			)
			.await
			.unwrap();
	}
	assert_eq!(
		protocol.peers.get(&peer).unwrap().active_inbound.len(),
		super::MAX_INBOUND_REQUESTS_PER_PEER
	);

	protocol
		.on_inbound_substream(
			peer,
			None,
			Substream::new_mock(peer, SubstreamId::from(0usize), Box::new(DummySubstream::new())),
		)
		.await
		.unwrap();
	assert_eq!(protocol.pending_inbound_requests.len(), super::MAX_INBOUND_REQUESTS_PER_PEER);
	assert_eq!(
		protocol.peers.get(&peer).unwrap().active_inbound.len(),
		super::MAX_INBOUND_REQUESTS_PER_PEER
	);
}
