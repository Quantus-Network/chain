// This file is part of Substrate.

// Copyright (C) Parity Technologies (UK) Ltd.
// SPDX-License-Identifier: GPL-3.0-or-later WITH Classpath-exception-2.0

// This program is free software: you can redistribute it and/or modify
// it under the terms of the GNU General Public License as published by
// the Free Software Foundation, either version 3 of the License, or
// (at your option) any later version.

// This program is distributed in the hope that it will be useful,
// but WITHOUT ANY WARRANTY; without even the implied warranty of
// MERCHANTABILITY or FITNESS FOR A PARTICULAR PURPOSE. See the
// GNU General Public License for more details.

// You should have received a copy of the GNU General Public License
// along with this program. If not, see <https://www.gnu.org/licenses/>.

use crate::{
	litep2p::{
		peerstore::peerstore_handle_test,
		shim::notification::{
			peerset::{Peerset, PeersetCommand},
			NotificationProtocol,
		},
	},
	service::{
		metrics::NotificationMetrics,
		traits::{NotificationEvent, ValidationResult},
	},
	NotificationService, ProtocolName,
};

use futures::{channel::oneshot, StreamExt};
use litep2p::{
	config::ConfigBuilder as Litep2pConfigBuilder,
	protocol::notification::{
		ConfigBuilder, NotificationEvent as Litep2pNotificationEvent, NotificationHandle,
		ValidationResult as Litep2pValidationResult,
	},
	transport::tcp::config::Config as TcpConfig,
	Litep2p,
};
use sc_utils::mpsc::TracingUnboundedSender;

use std::{sync::Arc, time::Duration};

const PROTOCOL: &str = "/notif/1";

/// Create `litep2p` with a notification protocol and run it in the background.
fn spawn_litep2p(
	known_peer: Option<(litep2p::PeerId, litep2p::types::multiaddr::Multiaddr)>,
) -> (litep2p::PeerId, litep2p::types::multiaddr::Multiaddr, NotificationHandle) {
	let (config, handle) = ConfigBuilder::new(litep2p::ProtocolName::from(PROTOCOL))
		.with_max_size(1024)
		.with_handshake(vec![1])
		.build();
	let mut litep2p = Litep2p::new(
		Litep2pConfigBuilder::new()
			.with_notification_protocol(config)
			.with_tcp(TcpConfig {
				listen_addresses: vec!["/ip4/127.0.0.1/tcp/0".parse().unwrap()],
				..Default::default()
			})
			.build(),
	)
	.unwrap();

	if let Some((peer, address)) = known_peer {
		litep2p.add_known_address(peer, std::iter::once(address));
	}

	let peer = *litep2p.local_peer_id();
	let address = litep2p.listen_addresses().next().unwrap().clone();
	tokio::spawn(async move { while litep2p.next_event().await.is_some() {} });

	(peer, address, handle)
}

fn make_protocol(
	handle: NotificationHandle,
) -> (NotificationProtocol, TracingUnboundedSender<PeersetCommand>) {
	let (peerset, to_peerset) = Peerset::new(
		ProtocolName::from(PROTOCOL),
		0,
		25,
		false,
		Default::default(),
		Default::default(),
		Arc::new(peerstore_handle_test()),
	);
	let protocol = NotificationProtocol::new(
		ProtocolName::from(PROTOCOL),
		handle,
		peerset,
		NotificationMetrics::new(None),
	);

	(protocol, to_peerset)
}

async fn next_event(protocol: &mut NotificationProtocol) -> NotificationEvent {
	tokio::time::timeout(Duration::from_secs(30), protocol.next_event())
		.await
		.expect("notification protocol to emit an event")
		.expect("notification protocol to be running")
}

/// Open a substream from `remote` to `protocol` and wait until both sides report it open.
async fn open_substream(
	protocol: &mut NotificationProtocol,
	remote: &mut NotificationHandle,
	local_peer: litep2p::PeerId,
) {
	remote.open_substream(local_peer).await.unwrap();

	let (mut opened_local, mut opened_remote) = (false, false);
	while !(opened_local && opened_remote) {
		tokio::select! {
			event = next_event(protocol) => match event {
				NotificationEvent::ValidateInboundSubstream { result_tx, .. } =>
					result_tx.send(ValidationResult::Accept).unwrap(),
				NotificationEvent::NotificationStreamOpened { .. } => opened_local = true,
				event => panic!("unexpected event: {event:?}"),
			},
			event = remote.next() => match event.unwrap() {
				Litep2pNotificationEvent::ValidateSubstream { peer, .. } =>
					remote.send_validation_result(peer, Litep2pValidationResult::Accept),
				Litep2pNotificationEvent::NotificationStreamOpened { .. } => opened_remote = true,
				event => panic!("unexpected event: {event:?}"),
			},
		}
	}
}

// A peer that sends notifications faster than they are consumed keeps the `litep2p` handle ready
// on every poll.
//
// Verify that the validation result of another peer is still forwarded and that `Peerset` still
// handles its commands while such notifications are being consumed.
#[tokio::test]
async fn pending_notifications_do_not_starve_validation_and_peerset() {
	const NOTIFICATIONS: usize = 1024;

	let (local_peer, address, handle) = spawn_litep2p(None);
	let (mut protocol, to_peerset) = make_protocol(handle);
	let (_, _, mut flooder) = spawn_litep2p(Some((local_peer, address.clone())));
	let (_, _, joiner) = spawn_litep2p(Some((local_peer, address)));

	open_substream(&mut protocol, &mut flooder, local_peer).await;

	joiner.open_substream(local_peer).await.unwrap();
	let result_tx = match next_event(&mut protocol).await {
		NotificationEvent::ValidateInboundSubstream { result_tx, .. } => result_tx,
		event => panic!("unexpected event: {event:?}"),
	};

	for _ in 0..NOTIFICATIONS {
		flooder.send_sync_notification(local_peer, vec![0]).unwrap();
	}
	// Give the notifications time to queue up in the handle.
	tokio::time::sleep(Duration::from_secs(1)).await;

	result_tx.send(ValidationResult::Accept).unwrap();
	let (tx, mut reserved_peers) = oneshot::channel();
	to_peerset.unbounded_send(PeersetCommand::GetReservedPeers { tx }).unwrap();

	let mut received = 0;
	while received < NOTIFICATIONS {
		match next_event(&mut protocol).await {
			NotificationEvent::NotificationReceived { .. } => received += 1,
			// the substream of `joiner` may open once its validation result is forwarded
			NotificationEvent::NotificationStreamOpened { .. } => {},
			event => panic!("unexpected event: {event:?}"),
		}
	}

	assert!(protocol.pending_validations.is_empty());
	assert_eq!(reserved_peers.try_recv(), Ok(Some(Vec::new())));
}
