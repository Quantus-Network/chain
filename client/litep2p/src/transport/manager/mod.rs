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
	addresses::PublicAddresses,
	codec::ProtocolCodec,
	crypto::{dilithium::Keypair, noise::AuthenticKeypair},
	error::{AddressError, DialError, Error},
	executor::Executor,
	protocol::{InnerTransportEvent, TransportService},
	transport::{
		manager::{
			address::AddressRecord,
			handle::InnerTransportManagerCommand,
			peer_state::{ConnectionRecord, PeerState, StateDialResult},
			types::{limit_idle_peers, PeerContext},
		},
		Endpoint, Transport, TransportEvent,
	},
	types::{protocol::ProtocolName, ConnectionId},
	BandwidthSink, PeerId,
};

use address::{scores, AddressStore};
use futures::{future::BoxFuture, stream::FuturesUnordered, Stream, StreamExt};
use indexmap::IndexMap;
use multiaddr::{Multiaddr, Protocol};
use parking_lot::RwLock;
use tokio::sync::mpsc::{channel, error::TrySendError, Receiver, Sender};

use std::{
	collections::{HashMap, HashSet},
	pin::Pin,
	sync::{
		atomic::{AtomicUsize, Ordering},
		Arc,
	},
	task::{Context, Poll},
	time::Duration,
};

pub use crate::protocol::SubstreamKeepAlive;
pub use handle::{TransportHandle, TransportManagerHandle};
pub use types::SupportedTransport;

pub(crate) mod address;
pub mod limits;
mod peer_state;
mod types;

pub(crate) mod handle;

// TODO: https://github.com/paritytech/litep2p/issues/268 Periodically clean up idle peers.
// TODO: https://github.com/paritytech/litep2p/issues/344 add lots of documentation

/// Logging target for the file.
const LOG_TARGET: &str = "litep2p::transport-manager";

/// Number of dial failure reports that may wait for protocols whose channel is full. Once reached,
/// the manager stops handling the commands and transport events that produce such reports.
const MAX_PENDING_DIAL_FAILURES: usize = 1024;

/// The connection established result.
#[derive(Debug, Clone, Copy, Eq, PartialEq)]
enum ConnectionEstablishedResult {
	/// Accept connection and inform `Litep2p` about the connection.
	Accept,

	/// Reject connection.
	Reject,
}

/// [`crate::transport::manager::TransportManager`] events.
pub enum TransportManagerEvent {
	/// Connection closed to remote peer.
	ConnectionClosed {
		/// Peer ID.
		peer: PeerId,

		/// Connection ID.
		connection: ConnectionId,
	},
}

// Protocol context.
#[derive(Debug, Clone)]
pub struct ProtocolContext {
	/// Codec used by the protocol.
	pub codec: ProtocolCodec,

	/// TX channel for sending events to protocol.
	pub tx: Sender<InnerTransportEvent>,

	/// Fallback names for the protocol.
	pub fallback_names: Vec<ProtocolName>,

	/// Whether this protocol existing substreams should keep connection alive.
	pub keep_alive: SubstreamKeepAlive,
}

impl ProtocolContext {
	/// Create new [`ProtocolContext`].
	fn new(
		codec: ProtocolCodec,
		tx: Sender<InnerTransportEvent>,
		fallback_names: Vec<ProtocolName>,
		keep_alive: SubstreamKeepAlive,
	) -> Self {
		Self { tx, codec, fallback_names, keep_alive }
	}
}

/// Transport context for enabled transports.
struct TransportContext {
	/// Polling index.
	index: usize,

	/// Registered transports.
	transports: IndexMap<SupportedTransport, Box<dyn Transport<Item = TransportEvent>>>,
}

impl TransportContext {
	/// Create new [`TransportContext`].
	pub fn new() -> Self {
		Self { index: 0usize, transports: IndexMap::new() }
	}

	/// Get an iterator of supported transports.
	pub fn keys(&self) -> impl Iterator<Item = &SupportedTransport> {
		self.transports.keys()
	}

	/// Get mutable access to transport.
	pub fn get_mut(
		&mut self,
		key: &SupportedTransport,
	) -> Option<&mut Box<dyn Transport<Item = TransportEvent>>> {
		self.transports.get_mut(key)
	}

	/// Get mutable access to every transport.
	pub fn values_mut(
		&mut self,
	) -> impl Iterator<Item = &mut Box<dyn Transport<Item = TransportEvent>>> {
		self.transports.values_mut()
	}

	/// Register `transport` to `TransportContext`.
	pub fn register_transport(
		&mut self,
		name: SupportedTransport,
		transport: Box<dyn Transport<Item = TransportEvent>>,
	) {
		assert!(self.transports.insert(name, transport).is_none());
	}
}

impl Stream for TransportContext {
	type Item = (SupportedTransport, TransportEvent);

	fn poll_next(mut self: Pin<&mut Self>, cx: &mut Context<'_>) -> Poll<Option<Self::Item>> {
		loop {
			if self.transports.is_empty() {
				return Poll::Ready(None);
			}

			let len = self.transports.len();
			let mut removed_transport = false;
			for _ in 0..len {
				let current = self.index;
				self.index = (current + 1) % len;
				let (key, stream) =
					self.transports.get_index_mut(current).expect("transport to exist");
				let key = *key;
				match stream.poll_next_unpin(cx) {
					Poll::Pending => {},
					Poll::Ready(None) => {
						tracing::error!(
							target: LOG_TARGET,
							transport = ?key,
							"transport stream ended unexpectedly; remaining transports will continue. This transport is dead until process restart"
						);
						self.transports.shift_remove(&key);
						if self.transports.is_empty() {
							tracing::error!(
								target: LOG_TARGET,
								"all transports have terminated; this node is unreachable until restart"
							);
							return Poll::Ready(None);
						}
						self.index = 0;
						removed_transport = true;
						break;
					},
					Poll::Ready(Some(event)) => return Poll::Ready(Some((key, event))),
				}
			}

			if !removed_transport {
				return Poll::Pending;
			}
		}
	}
}

/// Litep2p connection manager.
pub struct TransportManager {
	/// Local peer ID.
	local_peer_id: PeerId,

	/// Noise static key and identity payload, shared by every connection.
	authentic_keypair: Arc<AuthenticKeypair>,

	/// Bandwidth sink.
	bandwidth_sink: BandwidthSink,

	/// Installed protocols.
	protocols: HashMap<ProtocolName, ProtocolContext>,

	/// All names (main and fallback(s)) of the installed protocols.
	protocol_names: HashSet<ProtocolName>,

	/// Listen addresses.
	listen_addresses: Arc<RwLock<HashSet<Multiaddr>>>,

	/// Listen addresses.
	public_addresses: PublicAddresses,

	/// Next connection ID.
	next_connection_id: Arc<AtomicUsize>,

	/// Next substream ID.
	next_substream_id: Arc<AtomicUsize>,

	/// Installed transports.
	transports: TransportContext,

	/// Peers
	peers: Arc<RwLock<HashMap<PeerId, PeerContext>>>,

	/// Handle to [`crate::transport::manager::TransportManager`].
	transport_manager_handle: TransportManagerHandle,

	/// RX channel for receiving events from installed transports.
	event_rx: Receiver<TransportManagerEvent>,

	/// RX channel for receiving commands from installed protocols.
	cmd_rx: Receiver<InnerTransportManagerCommand>,

	/// TX channel for transport events that is given to installed transports.
	event_tx: Sender<TransportManagerEvent>,

	/// Pending connections.
	pending_connections: HashMap<ConnectionId, PeerId>,

	/// Connection limits.
	connection_limits: limits::ConnectionLimits,

	/// Opening connections errors.
	opening_errors: HashMap<ConnectionId, Vec<(Multiaddr, DialError)>>,

	/// Pending accept futures with associated connection information.
	pending_accept: FuturesUnordered<BoxFuture<'static, (PeerId, Endpoint, crate::Result<()>)>>,

	/// Dial failure reports that wait for room in the channel of a protocol.
	pending_dial_failures: FuturesUnordered<BoxFuture<'static, ()>>,
}

/// Builder for [`crate::transport::manager::TransportManager`].
pub struct TransportManagerBuilder {
	/// Keypair.
	keypair: Option<Keypair>,

	/// Supported transports.
	supported_transports: HashSet<SupportedTransport>,

	/// Bandwidth sink.
	bandwidth_sink: Option<BandwidthSink>,

	/// Connection limits config.
	connection_limits_config: limits::ConnectionLimitsConfig,
}

impl Default for TransportManagerBuilder {
	fn default() -> Self {
		Self::new()
	}
}

impl TransportManagerBuilder {
	/// Create new [`crate::transport::manager::TransportManagerBuilder`].
	pub fn new() -> Self {
		Self {
			keypair: None,
			supported_transports: HashSet::new(),
			bandwidth_sink: None,
			connection_limits_config: limits::ConnectionLimitsConfig::default(),
		}
	}

	/// Set the keypair
	pub fn with_keypair(mut self, keypair: Keypair) -> Self {
		self.keypair = Some(keypair);
		self
	}

	/// Set the supported transports
	pub fn with_supported_transports(
		mut self,
		supported_transports: HashSet<SupportedTransport>,
	) -> Self {
		self.supported_transports = supported_transports;
		self
	}

	/// Set the bandwidth sink
	pub fn with_bandwidth_sink(mut self, bandwidth_sink: BandwidthSink) -> Self {
		self.bandwidth_sink = Some(bandwidth_sink);
		self
	}

	/// Set connection limits configuration.
	pub fn with_connection_limits_config(
		mut self,
		connection_limits_config: limits::ConnectionLimitsConfig,
	) -> Self {
		self.connection_limits_config = connection_limits_config;
		self
	}

	/// Build [`TransportManager`].
	pub fn build(self) -> TransportManager {
		let keypair = self.keypair.unwrap_or_else(Keypair::generate);
		let local_peer_id = PeerId::from_public_key(&keypair.public().into());
		let authentic_keypair = Arc::new(
			AuthenticKeypair::new(&keypair).expect("signing with the local node key succeeds"),
		);
		let peers = Arc::new(RwLock::new(HashMap::new()));
		let (cmd_tx, cmd_rx) = channel(256);
		let (event_tx, event_rx) = channel(256);
		let listen_addresses = Arc::new(RwLock::new(HashSet::new()));
		let public_addresses = PublicAddresses::new(local_peer_id);

		let handle = TransportManagerHandle::new(
			local_peer_id,
			peers.clone(),
			cmd_tx,
			self.supported_transports,
			listen_addresses.clone(),
			public_addresses.clone(),
		);

		TransportManager {
			local_peer_id,
			authentic_keypair,
			bandwidth_sink: self.bandwidth_sink.unwrap_or_else(BandwidthSink::new),
			protocols: HashMap::new(),
			protocol_names: HashSet::new(),
			listen_addresses,
			public_addresses,
			next_connection_id: Arc::new(AtomicUsize::new(0usize)),
			next_substream_id: Arc::new(AtomicUsize::new(0usize)),
			transports: TransportContext::new(),
			peers,
			transport_manager_handle: handle,
			event_rx,
			cmd_rx,
			event_tx,
			pending_connections: HashMap::new(),
			connection_limits: limits::ConnectionLimits::new(self.connection_limits_config),
			opening_errors: HashMap::new(),
			pending_accept: FuturesUnordered::new(),
			pending_dial_failures: FuturesUnordered::new(),
		}
	}
}

impl TransportManager {
	/// Get iterator to installed protocols.
	pub fn protocols(&self) -> impl Iterator<Item = &ProtocolName> {
		self.protocols.keys()
	}

	/// Get iterator to installed transports
	pub fn installed_transports(&self) -> impl Iterator<Item = &SupportedTransport> {
		self.transports.keys()
	}

	/// Get next connection ID.
	fn next_connection_id(&self) -> ConnectionId {
		let connection_id = self.next_connection_id.fetch_add(1usize, Ordering::Relaxed);

		ConnectionId::from(connection_id)
	}

	/// Get the transport manager handle
	pub fn transport_manager_handle(&self) -> TransportManagerHandle {
		self.transport_manager_handle.clone()
	}

	/// Register protocol to the [`crate::transport::manager::TransportManager`].
	///
	/// This allocates new context for the protocol and returns a handle
	/// which the protocol can use the interact with the transport subsystem.
	pub fn register_protocol(
		&mut self,
		protocol: ProtocolName,
		fallback_names: Vec<ProtocolName>,
		codec: ProtocolCodec,
		keep_alive_timeout: Duration,
		substream_keep_alive: SubstreamKeepAlive,
	) -> TransportService {
		assert!(!self.protocol_names.contains(&protocol));

		for fallback in &fallback_names {
			if self.protocol_names.contains(fallback) {
				panic!("duplicate fallback protocol given: {fallback:?}");
			}
		}

		let (service, sender) = TransportService::new(
			self.local_peer_id,
			protocol.clone(),
			fallback_names.clone(),
			self.next_substream_id.clone(),
			self.transport_manager_handle(),
			keep_alive_timeout,
			substream_keep_alive,
		);

		self.protocols.insert(
			protocol.clone(),
			ProtocolContext::new(codec, sender, fallback_names.clone(), substream_keep_alive),
		);
		self.protocol_names.insert(protocol);
		self.protocol_names.extend(fallback_names);

		service
	}

	/// Unregister a protocol in response of the user dropping the protocol handle.
	fn unregister_protocol(&mut self, protocol: ProtocolName) {
		let Some(context) = self.protocols.remove(&protocol) else {
			tracing::error!(target: LOG_TARGET, ?protocol, "Cannot unregister protocol, not registered");
			return;
		};

		for fallback in &context.fallback_names {
			if !self.protocol_names.remove(fallback) {
				tracing::error!(target: LOG_TARGET, ?fallback, ?protocol, "Cannot unregister fallback protocol, not registered");
			}
		}

		tracing::info!(
			target: LOG_TARGET,
			?protocol,
			"Protocol fully unregistered"
		);
	}

	/// Acquire `TransportHandle`.
	pub fn transport_handle(&self, executor: Arc<dyn Executor>) -> TransportHandle {
		TransportHandle {
			tx: self.event_tx.clone(),
			executor,
			authentic_keypair: self.authentic_keypair.clone(),
			protocols: self.protocols.clone(),
			bandwidth_sink: self.bandwidth_sink.clone(),
			next_substream_id: self.next_substream_id.clone(),
			next_connection_id: self.next_connection_id.clone(),
		}
	}

	/// Register transport to `TransportManager`.
	pub(crate) fn register_transport(
		&mut self,
		name: SupportedTransport,
		transport: Box<dyn Transport<Item = TransportEvent>>,
	) {
		tracing::debug!(target: LOG_TARGET, transport = ?name, "register transport");

		self.transports.register_transport(name, transport);
		self.transport_manager_handle.register_transport(name);
	}

	/// Get the list of public addresses of the node.
	pub(crate) fn public_addresses(&self) -> PublicAddresses {
		self.public_addresses.clone()
	}

	/// Register local listen address.
	pub fn register_listen_address(&mut self, address: Multiaddr) {
		assert!(!address.iter().any(|protocol| std::matches!(protocol, Protocol::P2p(_))));

		let mut listen_addresses = self.listen_addresses.write();

		listen_addresses.insert(address.clone());
		listen_addresses.insert(address.with(Protocol::P2p(self.local_peer_id.into())));
	}

	/// Add one or more known addresses for `peer`.
	pub fn add_known_address(
		&mut self,
		peer: PeerId,
		address: impl Iterator<Item = Multiaddr>,
	) -> usize {
		self.transport_manager_handle.add_known_address(&peer, address)
	}

	/// Add one or more known addresses for `peer` and exempt the peer from idle eviction.
	pub fn add_pinned_address(
		&mut self,
		peer: PeerId,
		address: impl Iterator<Item = Multiaddr>,
	) -> usize {
		self.transport_manager_handle.add_pinned_address(&peer, address)
	}

	/// Exempt `peer` from idle eviction, including addresses that are learned for it later.
	pub fn pin_peer(&mut self, peer: PeerId) {
		self.transport_manager_handle.pin_peer(&peer)
	}

	/// Make `peer` subject to idle eviction again.
	pub fn unpin_peer(&mut self, peer: PeerId) {
		self.transport_manager_handle.unpin_peer(&peer)
	}

	/// Return multiple addresses to dial on supported protocols.
	fn supported_transports_addresses(
		addresses: &[Multiaddr],
	) -> HashMap<SupportedTransport, Vec<Multiaddr>> {
		let mut transports = HashMap::<SupportedTransport, Vec<Multiaddr>>::new();

		for address in addresses.iter().cloned() {
			#[cfg(feature = "websocket")]
			if address.iter().any(|p| std::matches!(&p, Protocol::Ws(_) | Protocol::Wss(_))) {
				transports.entry(SupportedTransport::WebSocket).or_default().push(address);
				continue;
			}

			transports.entry(SupportedTransport::Tcp).or_default().push(address);
		}

		transports
	}

	/// Dial peer using `PeerId`.
	///
	/// Returns an error if the peer is unknown or the peer is already connected.
	pub async fn dial(&mut self, peer: PeerId) -> crate::Result<()> {
		if peer == self.local_peer_id {
			return Err(Error::TriedToDialSelf);
		}
		let mut peers = self.peers.write();

		let Some(context) = peers.get_mut(&peer) else {
			return Err(Error::NoAddressAvailable(peer));
		};

		// Check if dialing is possible before allocating addresses. This comes before the
		// connection limit: a peer that is connected or already being dialed needs no new
		// connection, and reporting the limit instead would look like that dial had failed.
		match context.state.can_dial() {
			StateDialResult::AlreadyConnected => return Err(Error::AlreadyConnected),
			StateDialResult::DialingInProgress => return Ok(()),
			StateDialResult::Ok => {},
		};

		// Don't alter the peer state if there's no capacity to dial.
		let available_capacity = self.connection_limits.on_dial_address()?;

		// The addresses are sorted by score and contain the remote peer ID.
		// We double checked above that the remote peer is not the local peer.
		// Limit addresses by the available connection capacity. The transport layer
		// handles dial concurrency via `max_parallel_dials`.
		let dial_addresses = context.addresses.addresses(available_capacity);
		if dial_addresses.is_empty() {
			return Err(Error::NoAddressAvailable(peer));
		}
		let connection_id = self.next_connection_id();

		tracing::debug!(
			target: LOG_TARGET,
			?connection_id,
			addresses = ?dial_addresses,
			"dial remote peer",
		);

		let transports = Self::supported_transports_addresses(&dial_addresses);

		// Dialing addresses will succeed because the `context.state.can_dial()` returned `Ok`.
		let result = context.state.dial_addresses(
			connection_id,
			dial_addresses.iter().cloned().collect(),
			transports.keys().cloned().collect(),
		);
		if result != StateDialResult::Ok {
			tracing::warn!(
				target: LOG_TARGET,
				?peer,
				?connection_id,
				state = ?context.state,
				"invalid state for dialing",
			);
		}

		for (transport, addresses) in transports {
			if addresses.is_empty() {
				continue;
			}

			let Some(installed_transport) = self.transports.get_mut(&transport) else {
				continue;
			};

			installed_transport.open(connection_id, addresses)?;
		}

		self.pending_connections.insert(connection_id, peer);

		Ok(())
	}

	/// Dial peer using `Multiaddr`.
	///
	/// Returns an error if address it not valid.
	pub async fn dial_address(&mut self, address: Multiaddr) -> crate::Result<()> {
		self.connection_limits.on_dial_address()?;

		let address_record = AddressRecord::from_multiaddr(address)
			.ok_or(Error::AddressError(AddressError::PeerIdMissing))?;

		if self.listen_addresses.read().contains(address_record.as_ref()) {
			return Err(Error::TriedToDialSelf);
		}

		tracing::debug!(target: LOG_TARGET, address = ?address_record.address(), "dial address");

		let mut protocol_stack = address_record.as_ref().iter();
		match protocol_stack
			.next()
			.ok_or_else(|| Error::TransportNotSupported(address_record.address().clone()))?
		{
			Protocol::Ip4(_) | Protocol::Ip6(_) => {},
			Protocol::Dns(_) | Protocol::Dns4(_) | Protocol::Dns6(_) => {},
			transport => {
				tracing::error!(
					target: LOG_TARGET,
					?transport,
					"invalid transport, expected `ip4`/`ip6`"
				);
				return Err(Error::TransportNotSupported(address_record.address().clone()));
			},
		};

		let supported_transport = match protocol_stack
			.next()
			.ok_or_else(|| Error::TransportNotSupported(address_record.address().clone()))?
		{
			Protocol::Tcp(_) => match protocol_stack.next() {
				#[cfg(feature = "websocket")]
				Some(Protocol::Ws(_)) | Some(Protocol::Wss(_)) => SupportedTransport::WebSocket,
				Some(Protocol::P2p(_)) => SupportedTransport::Tcp,
				_ => return Err(Error::TransportNotSupported(address_record.address().clone())),
			},
			protocol => {
				tracing::error!(
					target: LOG_TARGET,
					?protocol,
					"invalid protocol"
				);

				return Err(Error::TransportNotSupported(address_record.address().clone()));
			},
		};

		// when constructing `AddressRecord`, `PeerId` was verified to be part of the address
		let remote_peer_id =
			PeerId::try_from_multiaddr(address_record.address()).expect("`PeerId` to exist");

		// set connection id for the address record and put peer into `Dialing` state
		let connection_id = self.next_connection_id();
		let dial_record =
			ConnectionRecord { address: address_record.address().clone(), connection_id };

		{
			let mut peers = self.peers.write();

			let context = peers.entry(remote_peer_id).or_default();

			// Keep the provided record around for possible future dials.
			context.addresses.insert(address_record.clone());

			match context.state.dial_single_address(dial_record) {
				StateDialResult::AlreadyConnected => return Err(Error::AlreadyConnected),
				StateDialResult::DialingInProgress => return Ok(()),
				StateDialResult::Ok => {},
			};
		}

		self.transports
			.get_mut(&supported_transport)
			.ok_or(Error::TransportNotSupported(address_record.address().clone()))?
			.dial(connection_id, address_record.address().clone())?;
		self.pending_connections.insert(connection_id, remote_peer_id);

		Ok(())
	}

	// Update the address on a dial failure.
	fn update_address_on_dial_failure(&mut self, address: Multiaddr, error: &DialError) {
		let mut peers = self.peers.write();

		let score = AddressStore::error_score(error);

		// Extract the peer ID at this point to give `NegotiationError::PeerIdMismatch` a chance to
		// propagate.
		let peer_id = match address.iter().last() {
			Some(Protocol::P2p(peer_id)) => PeerId::from_multihash(peer_id).ok(),
			_ => None,
		};
		let Some(peer_id) = peer_id else {
			return;
		};

		// We need a valid context for this peer to keep track of failed addresses.
		let context = peers.entry(peer_id).or_default();
		context.addresses.insert(AddressRecord::new(&peer_id, address.clone(), score));
	}

	/// Handle dial failure.
	///
	/// The main purpose of this function is to advance the internal `PeerState`.
	fn on_dial_failure(&mut self, connection_id: ConnectionId) -> crate::Result<()> {
		tracing::trace!(target: LOG_TARGET, ?connection_id, "on dial failure");

		let peer = self.pending_connections.remove(&connection_id).ok_or_else(|| {
			tracing::error!(
				target: LOG_TARGET,
				?connection_id,
				"dial failed for a connection that doesn't exist",
			);
			Error::InvalidState
		})?;

		let mut peers = self.peers.write();
		let context = peers.entry(peer).or_default();
		let previous_state = context.state.clone();

		if !context.state.on_dial_failure(connection_id) {
			tracing::warn!(
				target: LOG_TARGET,
				?peer,
				?connection_id,
				state = ?context.state,
				"invalid state for dial failure",
			);
		} else {
			tracing::trace!(
				target: LOG_TARGET,
				?peer,
				?connection_id,
				?previous_state,
				state = ?context.state,
				"on dial failure completed"
			);
		}

		Ok(())
	}

	/// Admit a pending inbound connection, aborting the one evicted to make room.
	fn on_pending_incoming_connection(
		&mut self,
		connection_id: ConnectionId,
		address: std::net::IpAddr,
	) -> crate::Result<()> {
		if let Some(evicted) = self.connection_limits.on_incoming(connection_id, address)? {
			tracing::debug!(
				target: LOG_TARGET,
				?evicted,
				for_connection = ?connection_id,
				?address,
				"evict pending incoming connection",
			);
			for transport in self.transports.values_mut() {
				transport.abort_pending_inbound(evicted);
			}
		}
		Ok(())
	}

	/// Handle closed connection.
	fn on_connection_closed(
		&mut self,
		peer: PeerId,
		connection_id: ConnectionId,
	) -> Option<TransportEvent> {
		tracing::trace!(target: LOG_TARGET, ?peer, ?connection_id, "connection closed");

		self.connection_limits.on_connection_closed(connection_id);

		let mut peers = self.peers.write();
		let context = peers.entry(peer).or_default();

		let previous_state = context.state.clone();
		let connection_closed = context.state.on_connection_closed(connection_id);

		if context.state == previous_state {
			tracing::warn!(
				target: LOG_TARGET,
				?peer,
				?connection_id,
				state = ?context.state,
				"invalid state for a closed connection",
			);
		} else {
			tracing::trace!(
				target: LOG_TARGET,
				?peer,
				?connection_id,
				?previous_state,
				state = ?context.state,
				"on connection closed completed"
			);
		}

		// Without limits here a remote could exhaust memory by connecting with a stream of fresh
		// peer identities, each of which would otherwise be remembered forever.
		//
		// Every inbound-only peer holds no address, see `update_address_on_connection_established`,
		// and is dropped here. A peer that advertised addresses for itself is kept, but only
		// within the idle peer limit.
		limit_idle_peers(&mut peers, &peer);

		connection_closed.then_some(TransportEvent::ConnectionClosed { peer, connection_id })
	}

	/// Update the address on a connection established.
	fn update_address_on_connection_established(&mut self, peer: PeerId, endpoint: &Endpoint) {
		// The connection can be inbound or outbound.
		// For the inbound connection type, in most cases, the remote peer dialed
		// with an ephemeral port which it might not be listening on.
		// Therefore, we only insert the address into the store if we're the dialer.
		if endpoint.is_listener() {
			return;
		}

		let mut peers = self.peers.write();

		let record =
			AddressRecord::new(&peer, endpoint.address().clone(), scores::CONNECTION_ESTABLISHED);

		let context = peers.entry(peer).or_default();
		context.addresses.insert(record);
	}

	fn on_connection_established(
		&mut self,
		peer: PeerId,
		endpoint: &Endpoint,
	) -> crate::Result<ConnectionEstablishedResult> {
		self.update_address_on_connection_established(peer, endpoint);

		if let Some(dialed_peer) = self.pending_connections.remove(&endpoint.connection_id()) {
			if dialed_peer != peer {
				tracing::warn!(
					target: LOG_TARGET,
					?dialed_peer,
					?peer,
					?endpoint,
					"peer ids do not match but transport was supposed to reject connection"
				);
				debug_assert!(false);
				return Err(Error::InvalidState);
			}
		};

		// Reject the connection if exceeded limits.
		if let Err(error) = self.connection_limits.can_accept_connection(endpoint.is_listener()) {
			tracing::debug!(
				target: LOG_TARGET,
				?peer,
				?endpoint,
				?error,
				"connection limit exceeded, rejecting connection",
			);

			// The transport reports nothing more about a rejected connection, so the dial ends
			// here. With its dial record left in place the peer would count as being dialed
			// forever: never dialed again and never evicted.
			if !endpoint.is_listener() {
				if let Some(context) = self.peers.write().get_mut(&peer) {
					context.state.on_dial_failure(endpoint.connection_id());
				}
			}

			return Ok(ConnectionEstablishedResult::Reject);
		}

		let mut peers = self.peers.write();
		let context = peers.entry(peer).or_default();

		let previous_state = context.state.clone();
		let connection_accepted = context
			.state
			.on_connection_established(ConnectionRecord::from_endpoint(peer, endpoint));

		tracing::trace!(
			target: LOG_TARGET,
			?peer,
			?endpoint,
			?previous_state,
			state = ?context.state,
			"on connection established completed"
		);

		if connection_accepted {
			self.connection_limits
				.accept_established_connection(endpoint.connection_id(), endpoint.is_listener());

			// Cancel all pending dials if the connection was established.
			if let PeerState::Opening { connection_id, transports, .. } = previous_state {
				// cancel all pending dials
				transports.iter().for_each(|transport| {
					self.transports
						.get_mut(transport)
						.expect("transport to exist")
						.cancel(connection_id);
				});

				// since an inbound connection was removed, the outbound connection can be
				// removed from pending dials
				//
				// This may race in the following scenario:
				//
				// T0: we open address X on protocol TCP
				// T1: remote peer opens a connection with us
				// T2: address X is dialed and event is propagated from TCP to transport manager
				// T3: `on_connection_established` is called for T1 and pending connections cleared
				// T4: event from T2 is delivered.
				//
				// TODO: see https://github.com/paritytech/litep2p/issues/276 for more details.
				self.pending_connections.remove(&connection_id);
			}

			return Ok(ConnectionEstablishedResult::Accept);
		}

		Ok(ConnectionEstablishedResult::Reject)
	}

	fn on_connection_opened(
		&mut self,
		transport: SupportedTransport,
		connection_id: ConnectionId,
		address: Multiaddr,
	) -> crate::Result<()> {
		let Some(peer) = self.pending_connections.remove(&connection_id) else {
			tracing::warn!(
				target: LOG_TARGET,
				?connection_id,
				?transport,
				?address,
				"connection opened but dial record doesn't exist",
			);

			debug_assert!(false);
			return Err(Error::InvalidState);
		};

		let mut peers = self.peers.write();
		let context = peers.entry(peer).or_default();

		// Keep track of the address.
		context.addresses.insert(AddressRecord::new(
			&peer,
			address.clone(),
			scores::CONNECTION_ESTABLISHED,
		));

		let previous_state = context.state.clone();
		let record = ConnectionRecord::new(peer, address.clone(), connection_id);
		let state_advanced = context.state.on_connection_opened(record);
		if !state_advanced {
			tracing::warn!(
				target: LOG_TARGET,
				?peer,
				?connection_id,
				state = ?context.state,
				"connection opened but `PeerState` is not `Opening`",
			);
			return Err(Error::InvalidState);
		}

		// State advanced from `Opening` to `Dialing`.
		let PeerState::Opening { connection_id, transports, .. } = previous_state else {
			tracing::warn!(
				target: LOG_TARGET,
				?peer,
				?connection_id,
				state = ?context.state,
				"State mismatch in opening expected by peer state transition",
			);
			return Err(Error::InvalidState);
		};

		// Cancel open attempts for other transports as connection already exists.
		for transport in transports.iter() {
			self.transports
				.get_mut(transport)
				.expect("transport to exist")
				.cancel(connection_id);
		}

		let negotiation = self
			.transports
			.get_mut(&transport)
			.expect("transport to exist")
			.negotiate(connection_id);

		match negotiation {
			Ok(()) => {
				tracing::trace!(
					target: LOG_TARGET,
					?peer,
					?connection_id,
					?transport,
					"negotiation started"
				);

				self.pending_connections.insert(connection_id, peer);

				Ok(())
			},
			Err(err) => {
				tracing::warn!(
					target: LOG_TARGET,
					?peer,
					?connection_id,
					?err,
					"failed to negotiate connection",
				);
				context.state = PeerState::Disconnected { dial_record: None };
				Err(Error::InvalidState)
			},
		}
	}

	/// Handle open failure for dialing attempt for `transport`
	fn on_open_failure(
		&mut self,
		transport: SupportedTransport,
		connection_id: ConnectionId,
	) -> crate::Result<Option<PeerId>> {
		let Some(peer) = self.pending_connections.get(&connection_id).copied() else {
			tracing::warn!(
				target: LOG_TARGET,
				?connection_id,
				"open failure but dial record doesn't exist",
			);
			return Err(Error::InvalidState);
		};

		let mut peers = self.peers.write();
		let context = peers.entry(peer).or_default();

		let previous_state = context.state.clone();
		let last_transport = context.state.on_open_failure(transport);

		if context.state == previous_state {
			tracing::warn!(
				target: LOG_TARGET,
				?peer,
				?connection_id,
				?transport,
				state = ?context.state,
				"invalid state for a open failure",
			);

			return Err(Error::InvalidState);
		}

		tracing::trace!(
			target: LOG_TARGET,
			?peer,
			?connection_id,
			?transport,
			?previous_state,
			state = ?context.state,
			"on open failure transition completed"
		);

		if last_transport {
			tracing::trace!(target: LOG_TARGET, ?peer, ?connection_id, "open failure for last transport");
			// Remove the pending connection.
			self.pending_connections.remove(&connection_id);
			// Provide the peer to notify the open failure.
			return Ok(Some(peer));
		}

		Ok(None)
	}

	/// Report a failed dial of `peer` to all protocols.
	///
	/// This does not wait for a protocol whose channel is full. Waiting would stop the manager for
	/// all protocols, and the report would be lost if the future of [`TransportManager::next()`]
	/// was dropped in the meantime. Such a report is delivered through `pending_dial_failures`.
	fn report_dial_failure(&self, peer: PeerId, addresses: Vec<Multiaddr>) {
		for (protocol, context) in &self.protocols {
			let event = InnerTransportEvent::DialFailure { peer, addresses: addresses.clone() };

			let Err(TrySendError::Full(event)) = context.tx.try_send(event) else { continue };

			tracing::trace!(
				target: LOG_TARGET,
				?peer,
				%protocol,
				"dial failure, channel to protocol clogged, report it later",
			);

			let tx = context.tx.clone();
			self.pending_dial_failures.push(Box::pin(async move {
				let _ = tx.send(event).await;
			}));
		}
	}

	/// Poll next event from [`crate::transport::manager::TransportManager`].
	pub async fn next(&mut self) -> Option<TransportEvent> {
		loop {
			let can_report_dial_failures =
				self.pending_dial_failures.len() < MAX_PENDING_DIAL_FAILURES;

			tokio::select! {
				_ = self.pending_dial_failures.select_next_some(), if !self.pending_dial_failures.is_empty() => {}
				(peer, endpoint, result) = self.pending_accept.select_next_some(), if !self.pending_accept.is_empty() => {
					match result {
						Ok(()) => {
							tracing::trace!(
								target: LOG_TARGET,
								?peer,
								?endpoint,
								"connection accepted and protocols notified",
							);

							return Some(TransportEvent::ConnectionEstablished { peer, endpoint });
						}
						Err(error) => {
							// The pending accept future has failed to inform one of the
							// installed protocols about the connection. This can happen when the
							// node is shutting down or when the user has dropped the long running protocol.
							// To err on the safe side, roll back the state modification done in `on_connection_established`.
							self.on_connection_closed(peer, endpoint.connection_id());

							tracing::error!(
								target: LOG_TARGET,
								?peer,
								?endpoint,
								?error,
								"failed to notify protocols about connection",
							);
						}
					}
				}
				event = self.event_rx.recv() => {
					let Some(event) = event else {
						tracing::error!(
							target: LOG_TARGET,
							"Installed protocols terminated, ignore if the node is stopping"
						);

						return None;
					};

					match event {
						TransportManagerEvent::ConnectionClosed {
							peer,
							connection: connection_id,
						} => if let Some(event) = self.on_connection_closed(peer, connection_id) {
							return Some(event);
						}
					};
				},

				command = self.cmd_rx.recv(), if can_report_dial_failures => {
					let Some(command) = command else {
						tracing::error!(
							target: LOG_TARGET,
							"User command terminated, ignore if the node is stopping"
						);

						return None;
					};

					match command {
						InnerTransportManagerCommand::DialPeer { peer } => {
							if let Err(error) = self.dial(peer).await {
								tracing::debug!(target: LOG_TARGET, ?peer, ?error, "failed to dial peer");

								// `TransportManagerHandle::dial` already accepted this dial, so
								// protocols wait for its outcome, but the peer may have been
								// evicted since. `AlreadyConnected` needs no report because the
								// connection was announced to them.
								if !std::matches!(error, Error::AlreadyConnected) {
									self.report_dial_failure(peer, Vec::new());
								}
							}
						}
						InnerTransportManagerCommand::DialAddress { address } => {
							if let Err(error) = self.dial_address(address).await {
								tracing::debug!(target: LOG_TARGET, ?error, "failed to dial peer")
							}
						}
						InnerTransportManagerCommand::UnregisterProtocol { protocol } => {
							self.unregister_protocol(protocol);
						}
					}
				},

				event = self.transports.next(), if can_report_dial_failures => {
					let Some((transport, event)) = event else {
						tracing::error!(
							target: LOG_TARGET,
							"all installed transports have terminated; this node is unreachable until restart"
						);

						return None;
					};


					match event {
						TransportEvent::DialFailure { connection_id, address, error } => {
							tracing::debug!(
								target: LOG_TARGET,
								?connection_id,
								?address,
								?error,
								"failed to dial peer",
							);

							// Update the addresses on dial failure regardless of the
							// internal peer context state. This ensures a robust address tracking
							// while taking into account the error type.
							self.update_address_on_dial_failure(address.clone(), &error);

							if let Ok(()) = self.on_dial_failure(connection_id) {
								match address.iter().last() {
									Some(Protocol::P2p(peer_id)) => match PeerId::from_multihash(peer_id) {
										Ok(peer) => {
											tracing::trace!(
												target: LOG_TARGET,
												?connection_id,
												?error,
												?address,
												num_protocols = self.protocols.len(),
												"dial failure, notify protocols",
											);

											self.report_dial_failure(peer, vec![address.clone()]);
										}
										Err(error) => {
											tracing::warn!(
												target: LOG_TARGET,
												?address,
												?connection_id,
												?error,
												"failed to parse `PeerId` from `Multiaddr`",
											);
											debug_assert!(false);
										}
									},
									_ => {
										tracing::warn!(target: LOG_TARGET, ?address, ?connection_id, "address doesn't contain `PeerId`");
										debug_assert!(false);
									}
								}

								return Some(TransportEvent::DialFailure {
									connection_id,
									address,
									error,
								})
							}
						}
						TransportEvent::ConnectionEstablished { peer, endpoint } => {
							self.opening_errors.remove(&endpoint.connection_id());

							match self.on_connection_established(peer, &endpoint) {
								Err(error) => {
									tracing::debug!(
										target: LOG_TARGET,
										?peer,
										?endpoint,
										?error,
										"failed to handle established connection",
									);

									if endpoint.is_listener() {
										self.connection_limits
											.on_pending_incoming_failed(endpoint.connection_id());
									}

									let _ = self
										.transports
										.get_mut(&transport)
										.expect("transport to exist")
										.reject(endpoint.connection_id());
								}
								Ok(ConnectionEstablishedResult::Accept) => {
									tracing::trace!(
										target: LOG_TARGET,
										?peer,
										?endpoint,
										"accept connection",
									);

									match self
										.transports
										.get_mut(&transport)
										.expect("transport to exist")
										.accept(endpoint.connection_id())
									{
										Ok(future) => {
											// A ConnectionEstablished is propagated to the user once
											// all protocols have been notified.
											self.pending_accept.push(Box::pin(async move {
												let result = future.await;
												(peer, endpoint, result)
											}));
										}
										Err(error) => {
											// Roll back the state modification done in `on_connection_established` by
											// simulating a closed connection. The transport returns an error
											// while accepting the connection, which can happen if the transport is
											// already closed or the connection is dropped before the accept call.
											self.on_connection_closed(peer, endpoint.connection_id());

											tracing::debug!(
												target: LOG_TARGET,
												?peer,
												?endpoint,
												?error,
												"failed to accept connection",
											);
										}
									}
								}
								Ok(ConnectionEstablishedResult::Reject) => {
									tracing::trace!(
										target: LOG_TARGET,
										?peer,
										?endpoint,
										"reject connection",
									);

									if endpoint.is_listener() {
										self.connection_limits
											.on_pending_incoming_failed(endpoint.connection_id());
									} else {
										// Protocols wait for the outcome of the dial that led to
										// this connection. The address is left out because
										// protocols would score it as unreachable.
										self.report_dial_failure(peer, Vec::new());
									}

									let _ = self
										.transports
										.get_mut(&transport)
										.expect("transport to exist")
										.reject(endpoint.connection_id());
								}
							}
						}
						TransportEvent::ConnectionOpened { connection_id, address, errors } => {
							self.opening_errors.remove(&connection_id);

							for (addr, error) in &errors {
								self.update_address_on_dial_failure(addr.clone(), error);
							}

							if let Err(error) = self.on_connection_opened(transport, connection_id, address) {
								tracing::debug!(
									target: LOG_TARGET,
									?connection_id,
									?error,
									"failed to handle opened connection",
								);
							}
						}
						TransportEvent::OpenFailure { connection_id, errors } => {
							for (address, error) in &errors {
								self.update_address_on_dial_failure(address.clone(), error);
							}

							match self.on_open_failure(transport, connection_id) {
								Err(error) => tracing::debug!(
									target: LOG_TARGET,
									?connection_id,
									?error,
									"failed to handle opened connection",
								),
								Ok(Some(peer)) => {
									tracing::trace!(
										target: LOG_TARGET,
										?peer,
										?connection_id,
										num_protocols = self.protocols.len(),
										"inform protocols about open failure",
									);

									let addresses = errors
										.iter()
										.map(|(address, _)| address.clone())
										.collect::<Vec<_>>();

									self.report_dial_failure(peer, addresses);

									let mut grouped_errors = self.opening_errors.remove(&connection_id).unwrap_or_default();
									grouped_errors.extend(errors);
									return Some(TransportEvent::OpenFailure { connection_id, errors: grouped_errors });
								}
								Ok(None) => {
									tracing::trace!(
										target: LOG_TARGET,
										?connection_id,
										"open failure, but not the last transport",
									);

									self.opening_errors.entry(connection_id).or_default().extend(errors);
								}
							}
						},
						TransportEvent::PendingInboundConnection { connection_id, address } => {
							if self.on_pending_incoming_connection(connection_id, address).is_ok() {
								tracing::trace!(
									target: LOG_TARGET,
									?connection_id,
									"accept pending incoming connection",
								);

								if self
									.transports
									.get_mut(&transport)
									.expect("transport to exist")
									.accept_pending(connection_id)
									.is_err()
								{
									self.connection_limits.on_pending_incoming_failed(connection_id);
								}
							} else {
								tracing::debug!(
									target: LOG_TARGET,
									?connection_id,
									?address,
									"reject pending incoming connection",
								);

								let _ = self
									.transports
									.get_mut(&transport)
									.expect("transport to exist")
									.reject_pending(connection_id);
							}
						},
						TransportEvent::InboundConnectionFailed { connection_id } => {
							tracing::trace!(
								target: LOG_TARGET,
								?connection_id,
								"inbound connection failed before establishment",
							);
							self.connection_limits.on_pending_incoming_failed(connection_id);
						},
						event => panic!("event not supported: {event:?}"),
					}
				},
			}
		}
	}
}

#[cfg(test)]
mod tests {
	use crate::transport::manager::{
		address::AddressStore, peer_state::SecondaryOrDialing, types::MAX_IDLE_PEERS,
	};
	use limits::ConnectionLimitsConfig;

	use super::*;
	#[cfg(debug_assertions)]
	use crate::transport::KEEP_ALIVE_TIMEOUT;
	use crate::{
		crypto::dilithium::Keypair,
		executor::DefaultExecutor,
		protocol::{
			notification::{
				Config as NotificationConfig, NotificationError, NotificationEvent,
				NotificationProtocol,
			},
			TransportEvent as ProtocolEvent,
		},
		transport::dummy::DummyTransport,
	};
	#[cfg(feature = "websocket")]
	use std::borrow::Cow;
	use std::{
		net::{Ipv4Addr, Ipv6Addr},
		sync::Arc,
		usize,
	};

	/// Setup TCP address and connection id.
	fn setup_dial_addr(peer: PeerId, connection_id: u16) -> (Multiaddr, ConnectionId) {
		let dial_address = Multiaddr::empty()
			.with(Protocol::Ip4(Ipv4Addr::new(127, 0, 0, 1)))
			.with(Protocol::Tcp(8888 + connection_id))
			.with(Protocol::P2p(peer.into()));
		let connection_id = ConnectionId::from(connection_id as usize);

		(dial_address, connection_id)
	}

	#[test]
	#[should_panic]
	#[cfg(debug_assertions)]
	fn duplicate_protocol() {
		let mut manager = TransportManagerBuilder::new().build();

		manager.register_protocol(
			ProtocolName::from("/notif/1"),
			Vec::new(),
			ProtocolCodec::UnsignedVarint(None),
			KEEP_ALIVE_TIMEOUT,
			SubstreamKeepAlive::Yes,
		);
		manager.register_protocol(
			ProtocolName::from("/notif/1"),
			Vec::new(),
			ProtocolCodec::UnsignedVarint(None),
			KEEP_ALIVE_TIMEOUT,
			SubstreamKeepAlive::Yes,
		);
	}

	#[test]
	#[should_panic]
	#[cfg(debug_assertions)]
	fn fallback_protocol_as_duplicate_main_protocol() {
		let mut manager = TransportManagerBuilder::new().build();

		manager.register_protocol(
			ProtocolName::from("/notif/1"),
			Vec::new(),
			ProtocolCodec::UnsignedVarint(None),
			KEEP_ALIVE_TIMEOUT,
			SubstreamKeepAlive::Yes,
		);
		manager.register_protocol(
			ProtocolName::from("/notif/2"),
			vec![ProtocolName::from("/notif/2/new"), ProtocolName::from("/notif/1")],
			ProtocolCodec::UnsignedVarint(None),
			KEEP_ALIVE_TIMEOUT,
			SubstreamKeepAlive::Yes,
		);
	}

	#[test]
	#[should_panic]
	#[cfg(debug_assertions)]
	fn duplicate_fallback_protocol() {
		let mut manager = TransportManagerBuilder::new().build();

		manager.register_protocol(
			ProtocolName::from("/notif/1"),
			vec![ProtocolName::from("/notif/1/new"), ProtocolName::from("/notif/1")],
			ProtocolCodec::UnsignedVarint(None),
			KEEP_ALIVE_TIMEOUT,
			SubstreamKeepAlive::Yes,
		);
		manager.register_protocol(
			ProtocolName::from("/notif/2"),
			vec![ProtocolName::from("/notif/2/new"), ProtocolName::from("/notif/1/new")],
			ProtocolCodec::UnsignedVarint(None),
			KEEP_ALIVE_TIMEOUT,
			SubstreamKeepAlive::Yes,
		);
	}

	#[test]
	#[should_panic]
	#[cfg(debug_assertions)]
	fn duplicate_transport() {
		let mut manager = TransportManagerBuilder::new().build();

		manager.register_transport(SupportedTransport::Tcp, Box::new(DummyTransport::new()));
		manager.register_transport(SupportedTransport::Tcp, Box::new(DummyTransport::new()));
	}

	#[tokio::test]
	async fn tried_to_self_using_peer_id() {
		let keypair = Keypair::generate();
		let local_peer_id = PeerId::from_public_key(&keypair.public().into());
		let mut manager = TransportManagerBuilder::new().with_keypair(keypair).build();

		assert!(manager.dial(local_peer_id).await.is_err());
	}

	#[tokio::test]
	async fn try_to_dial_over_disabled_transport() {
		let mut manager = TransportManagerBuilder::new().build();
		let _handle = manager.transport_handle(Arc::new(DefaultExecutor {}));
		manager.register_transport(SupportedTransport::Tcp, Box::new(DummyTransport::new()));

		let address = Multiaddr::empty()
			.with(Protocol::Ip4(Ipv4Addr::new(127, 0, 0, 1)))
			.with(Protocol::Udp(8888))
			.with(Protocol::QuicV1)
			.with(Protocol::P2p(PeerId::random().into()));

		assert!(std::matches!(
			manager.dial_address(address).await,
			Err(Error::TransportNotSupported(_))
		));
	}

	#[tokio::test]
	async fn successful_dial_reported_to_transport_manager() {
		let _ = tracing_subscriber::fmt()
			.with_env_filter(tracing_subscriber::EnvFilter::from_default_env())
			.try_init();

		let mut manager = TransportManagerBuilder::new().build();
		let peer = PeerId::random();
		let dial_address = Multiaddr::empty()
			.with(Protocol::Ip4(Ipv4Addr::new(127, 0, 0, 1)))
			.with(Protocol::Tcp(8888))
			.with(Protocol::P2p(peer.into()));

		let transport = Box::new({
			let mut transport = DummyTransport::new();
			transport.inject_event(TransportEvent::ConnectionEstablished {
				peer,
				endpoint: Endpoint::dialer(dial_address.clone(), ConnectionId::from(0usize)),
			});
			transport
		});
		manager.register_transport(SupportedTransport::Tcp, transport);

		assert!(manager.dial_address(dial_address.clone()).await.is_ok());
		assert!(!manager.pending_connections.is_empty());

		{
			let peers = manager.peers.read();

			match peers.get(&peer) {
				Some(PeerContext { state: PeerState::Dialing { .. }, .. }) => {},
				state => panic!("invalid state for peer: {state:?}"),
			}
		}

		match manager.next().await.unwrap() {
			TransportEvent::ConnectionEstablished {
				peer: event_peer,
				endpoint: event_endpoint,
				..
			} => {
				assert_eq!(peer, event_peer);
				assert_eq!(
					event_endpoint,
					Endpoint::dialer(dial_address.clone(), ConnectionId::from(0usize))
				)
			},
			event => panic!("invalid event: {event:?}"),
		}
	}

	#[tokio::test]
	async fn try_to_dial_same_peer_twice() {
		let _ = tracing_subscriber::fmt()
			.with_env_filter(tracing_subscriber::EnvFilter::from_default_env())
			.try_init();

		let mut manager = TransportManagerBuilder::new().build();
		let _handle = manager.transport_handle(Arc::new(DefaultExecutor {}));
		manager.register_transport(SupportedTransport::Tcp, Box::new(DummyTransport::new()));

		let peer = PeerId::random();
		let dial_address = Multiaddr::empty()
			.with(Protocol::Ip4(Ipv4Addr::new(127, 0, 0, 1)))
			.with(Protocol::Tcp(8888))
			.with(Protocol::P2p(peer.into()));

		assert!(manager.dial_address(dial_address.clone()).await.is_ok());
		assert_eq!(manager.pending_connections.len(), 1);

		assert!(manager.dial_address(dial_address.clone()).await.is_ok());
		assert_eq!(manager.pending_connections.len(), 1);
	}

	#[tokio::test]
	async fn try_to_dial_same_peer_twice_diffrent_address() {
		let _ = tracing_subscriber::fmt()
			.with_env_filter(tracing_subscriber::EnvFilter::from_default_env())
			.try_init();

		let mut manager = TransportManagerBuilder::new().build();
		let _handle = manager.transport_handle(Arc::new(DefaultExecutor {}));
		manager.register_transport(SupportedTransport::Tcp, Box::new(DummyTransport::new()));

		let peer = PeerId::random();

		assert!(manager
			.dial_address(
				Multiaddr::empty()
					.with(Protocol::Ip4(Ipv4Addr::new(127, 0, 0, 1)))
					.with(Protocol::Tcp(8888))
					.with(Protocol::P2p(peer.into()))
			)
			.await
			.is_ok());
		assert_eq!(manager.pending_connections.len(), 1);

		assert!(manager
			.dial_address(
				Multiaddr::empty()
					.with(Protocol::Ip6(Ipv6Addr::new(0, 0, 0, 0, 0, 0, 0, 1)))
					.with(Protocol::Tcp(8888))
					.with(Protocol::P2p(peer.into()))
			)
			.await
			.is_ok());
		assert_eq!(manager.pending_connections.len(), 1);
	}

	#[tokio::test]
	async fn dial_non_existent_peer() {
		let _ = tracing_subscriber::fmt()
			.with_env_filter(tracing_subscriber::EnvFilter::from_default_env())
			.try_init();

		let mut manager = TransportManagerBuilder::new().build();
		let _handle = manager.transport_handle(Arc::new(DefaultExecutor {}));
		manager.register_transport(SupportedTransport::Tcp, Box::new(DummyTransport::new()));

		assert!(manager.dial(PeerId::random()).await.is_err());
	}

	#[tokio::test]
	async fn dial_non_peer_with_no_known_addresses() {
		let _ = tracing_subscriber::fmt()
			.with_env_filter(tracing_subscriber::EnvFilter::from_default_env())
			.try_init();

		let mut manager = TransportManagerBuilder::new().build();
		let _handle = manager.transport_handle(Arc::new(DefaultExecutor {}));
		manager.register_transport(SupportedTransport::Tcp, Box::new(DummyTransport::new()));

		let peer = PeerId::random();
		manager.peers.write().insert(
			peer,
			PeerContext {
				state: PeerState::Disconnected { dial_record: None },
				addresses: AddressStore::new(),
				pinned: false,
			},
		);

		assert!(manager.dial(peer).await.is_err());
	}

	#[tokio::test]
	async fn check_supported_transport_when_adding_known_address() {
		let _ = tracing_subscriber::fmt()
			.with_env_filter(tracing_subscriber::EnvFilter::from_default_env())
			.try_init();

		let mut transports = HashSet::new();
		transports.insert(SupportedTransport::Tcp);

		let manager = TransportManagerBuilder::new().with_supported_transports(transports).build();

		let handle = manager.transport_manager_handle;

		// ipv6
		let address = Multiaddr::empty()
			.with(Protocol::Ip6(Ipv6Addr::new(0, 0, 0, 0, 0, 0, 0, 1)))
			.with(Protocol::Tcp(8888))
			.with(Protocol::P2p(PeerId::random().into()));
		assert!(handle.supported_transport(&address));

		// ipv4
		let address = Multiaddr::empty()
			.with(Protocol::Ip4(Ipv4Addr::new(127, 0, 0, 1)))
			.with(Protocol::Tcp(8888))
			.with(Protocol::P2p(PeerId::random().into()));
		assert!(handle.supported_transport(&address));

		// quic - not supported
		let address = Multiaddr::empty()
			.with(Protocol::Ip4(Ipv4Addr::new(127, 0, 0, 1)))
			.with(Protocol::Udp(8888))
			.with(Protocol::QuicV1)
			.with(Protocol::P2p(PeerId::random().into()));
		assert!(!handle.supported_transport(&address));

		// websocket
		let address = Multiaddr::empty()
			.with(Protocol::Ip4(Ipv4Addr::new(127, 0, 0, 1)))
			.with(Protocol::Tcp(8888))
			.with(Protocol::Ws(std::borrow::Cow::Owned("/".to_string())));
		assert!(!handle.supported_transport(&address));

		// websocket secure
		let address = Multiaddr::empty()
			.with(Protocol::Ip4(Ipv4Addr::new(127, 0, 0, 1)))
			.with(Protocol::Tcp(8888))
			.with(Protocol::Wss(std::borrow::Cow::Owned("/".to_string())));
		assert!(!handle.supported_transport(&address));
	}

	// local node tried to dial a node and it failed but in the mean
	// time the remote node dialed local node and that succeeded.
	#[tokio::test]
	async fn on_dial_failure_already_connected() {
		let _ = tracing_subscriber::fmt()
			.with_env_filter(tracing_subscriber::EnvFilter::from_default_env())
			.try_init();

		let mut manager = TransportManagerBuilder::new().build();
		let _handle = manager.transport_handle(Arc::new(DefaultExecutor {}));
		manager.register_transport(SupportedTransport::Tcp, Box::new(DummyTransport::new()));

		let peer = PeerId::random();
		let dial_address = Multiaddr::empty()
			.with(Protocol::Ip4(Ipv4Addr::new(127, 0, 0, 1)))
			.with(Protocol::Tcp(8888))
			.with(Protocol::P2p(peer.into()));
		let connect_address = Multiaddr::empty()
			.with(Protocol::Ip4(Ipv4Addr::new(192, 168, 1, 173)))
			.with(Protocol::Tcp(8888))
			.with(Protocol::P2p(peer.into()));
		assert!(manager.dial_address(dial_address.clone()).await.is_ok());
		assert_eq!(manager.pending_connections.len(), 1);

		match &manager.peers.read().get(&peer).unwrap().state {
			PeerState::Dialing { dial_record } => {
				assert_eq!(dial_record.address, dial_address);
			},
			state => panic!("invalid state for peer: {state:?}"),
		}

		// remote peer connected to local node from a different address that was dialed
		manager
			.on_connection_established(
				peer,
				&Endpoint::dialer(connect_address, ConnectionId::from(1usize)),
			)
			.unwrap();

		// dialing the peer failed
		manager.on_dial_failure(ConnectionId::from(0usize)).unwrap();

		let peers = manager.peers.read();
		let peer = peers.get(&peer).unwrap();

		match &peer.state {
			PeerState::Connected { secondary, .. } => {
				assert!(secondary.is_none());
				assert!(peer.addresses.addresses.contains_key(&dial_address));
			},
			state => panic!("invalid state: {state:?}"),
		}
	}

	// local node tried to dial a node and it failed but in the mean
	// time the remote node dialed local node and that succeeded.
	//
	// while the dial was still in progresss, the remote node disconnected after which
	// the dial failure was reported.
	#[tokio::test]
	async fn on_dial_failure_already_connected_and_disconnected() {
		let _ = tracing_subscriber::fmt()
			.with_env_filter(tracing_subscriber::EnvFilter::from_default_env())
			.try_init();

		let mut manager = TransportManagerBuilder::new().build();
		let _handle = manager.transport_handle(Arc::new(DefaultExecutor {}));
		manager.register_transport(SupportedTransport::Tcp, Box::new(DummyTransport::new()));

		let peer = PeerId::random();
		let dial_address = Multiaddr::empty()
			.with(Protocol::Ip4(Ipv4Addr::new(127, 0, 0, 1)))
			.with(Protocol::Tcp(8888))
			.with(Protocol::P2p(peer.into()));
		let connect_address = Multiaddr::empty()
			.with(Protocol::Ip4(Ipv4Addr::new(192, 168, 1, 173)))
			.with(Protocol::Tcp(8888))
			.with(Protocol::P2p(peer.into()));
		assert!(manager.dial_address(dial_address.clone()).await.is_ok());
		assert_eq!(manager.pending_connections.len(), 1);

		match &manager.peers.read().get(&peer).unwrap().state {
			PeerState::Dialing { dial_record } => {
				assert_eq!(dial_record.address, dial_address);
			},
			state => panic!("invalid state for peer: {state:?}"),
		}

		// remote peer connected to local node from a different address that was dialed
		manager
			.on_connection_established(
				peer,
				&Endpoint::listener(connect_address, ConnectionId::from(1usize)),
			)
			.unwrap();

		// connection to remote was closed while the dial was still in progress
		manager.on_connection_closed(peer, ConnectionId::from(1usize)).unwrap();

		// verify that the peer state is `Disconnected`
		{
			let peers = manager.peers.read();
			let peer = peers.get(&peer).unwrap();

			match &peer.state {
				PeerState::Disconnected { dial_record: Some(dial_record), .. } => {
					assert_eq!(dial_record.address, dial_address);
				},
				state => panic!("invalid state: {state:?}"),
			}
		}

		// dialing the peer failed
		manager.on_dial_failure(ConnectionId::from(0usize)).unwrap();

		let peers = manager.peers.read();
		let peer = peers.get(&peer).unwrap();

		match &peer.state {
			PeerState::Disconnected { dial_record: None, .. } => {
				assert!(peer.addresses.addresses.contains_key(&dial_address));
			},
			state => panic!("invalid state: {state:?}"),
		}
	}

	// An inbound-only peer never gets a dialable address, so once it disconnects its entry must
	// be evicted. Otherwise a remote could exhaust memory by connecting with fresh identities.
	#[tokio::test]
	async fn inbound_only_peer_is_evicted_on_close() {
		let _ = tracing_subscriber::fmt()
			.with_env_filter(tracing_subscriber::EnvFilter::from_default_env())
			.try_init();

		let mut manager = TransportManagerBuilder::new().build();
		let _handle = manager.transport_handle(Arc::new(DefaultExecutor {}));
		manager.register_transport(SupportedTransport::Tcp, Box::new(DummyTransport::new()));

		let peer = PeerId::random();
		let connect_address = Multiaddr::empty()
			.with(Protocol::Ip4(Ipv4Addr::new(192, 168, 1, 173)))
			.with(Protocol::Tcp(8888))
			.with(Protocol::P2p(peer.into()));

		// remote peer dials us: we are the listener, so no address is recorded for the peer.
		manager
			.on_connection_established(
				peer,
				&Endpoint::listener(connect_address, ConnectionId::from(0usize)),
			)
			.unwrap();
		assert!(manager.peers.read().contains_key(&peer));
		assert!(manager.peers.read().get(&peer).unwrap().addresses.is_empty());

		// once the inbound connection closes, the addressless entry is evicted entirely.
		manager.on_connection_closed(peer, ConnectionId::from(0usize)).unwrap();
		assert!(!manager.peers.read().contains_key(&peer));

		// an address update without anything dialable must not bring the entry back.
		assert_eq!(manager.add_known_address(peer, std::iter::empty()), 0);
		assert!(!manager.peers.read().contains_key(&peer));
	}

	fn tcp_address(peer: PeerId) -> Multiaddr {
		Multiaddr::empty()
			.with(Protocol::Ip4(Ipv4Addr::new(192, 168, 1, 173)))
			.with(Protocol::Tcp(8888))
			.with(Protocol::P2p(peer.into()))
	}

	fn idle_unpinned_peers(manager: &TransportManager) -> usize {
		manager.peers.read().values().filter(|context| context.is_evictable()).count()
	}

	#[tokio::test]
	async fn undialable_address_update_does_not_track_peer() {
		let mut manager = TransportManagerBuilder::new().build();
		manager.register_transport(SupportedTransport::Tcp, Box::new(DummyTransport::new()));

		let peer = PeerId::random();
		let unsupported_transport = Multiaddr::empty()
			.with(Protocol::Ip4(Ipv4Addr::new(192, 168, 1, 173)))
			.with(Protocol::Udp(8888))
			.with(Protocol::QuicV1)
			.with(Protocol::P2p(peer.into()));
		let other_peer_address = tcp_address(PeerId::random());

		assert_eq!(manager.add_known_address(peer, std::iter::empty()), 0);
		assert_eq!(
			manager.add_known_address(
				peer,
				vec![unsupported_transport, other_peer_address].into_iter()
			),
			0
		);
		assert_eq!(manager.add_pinned_address(peer, std::iter::empty()), 0);

		assert!(manager.peers.read().is_empty());
	}

	// A remote can make the local node learn an address for it, e.g. by advertising one through
	// Identify, so remembering every disconnected peer that has an address is not bounded either.
	#[tokio::test]
	async fn idle_peers_with_addresses_are_bounded() {
		let mut manager = TransportManagerBuilder::new().build();
		let _handle = manager.transport_handle(Arc::new(DefaultExecutor {}));
		manager.register_transport(SupportedTransport::Tcp, Box::new(DummyTransport::new()));

		let pinned_peer = PeerId::random();
		assert_eq!(
			manager.add_pinned_address(pinned_peer, std::iter::once(tcp_address(pinned_peer))),
			1
		);

		let connected_peer = PeerId::random();
		manager
			.on_connection_established(
				connected_peer,
				&Endpoint::listener(tcp_address(connected_peer), ConnectionId::from(0usize)),
			)
			.unwrap();
		assert_eq!(
			manager.add_known_address(connected_peer, std::iter::once(tcp_address(connected_peer))),
			1
		);

		for connection_id in 1..=2 * MAX_IDLE_PEERS {
			let peer = PeerId::random();
			let connection_id = ConnectionId::from(connection_id);

			manager
				.on_connection_established(
					peer,
					&Endpoint::listener(tcp_address(peer), connection_id),
				)
				.unwrap();
			assert_eq!(manager.add_known_address(peer, std::iter::once(tcp_address(peer))), 1);
			manager.on_connection_closed(peer, connection_id).unwrap();

			assert!(idle_unpinned_peers(&manager) < MAX_IDLE_PEERS);
		}

		let peers = manager.peers.read();
		assert!(peers.len() < MAX_IDLE_PEERS + 2);
		assert!(!peers.get(&pinned_peer).unwrap().addresses.is_empty());
		assert!(matches!(peers.get(&connected_peer).unwrap().state, PeerState::Connected { .. }));
		assert!(!peers.get(&connected_peer).unwrap().addresses.is_empty());
	}

	// Addresses of peers that never connected are learned from the DHT, which a remote controls.
	#[tokio::test]
	async fn discovered_peers_are_bounded() {
		let mut manager = TransportManagerBuilder::new().build();
		manager.register_transport(SupportedTransport::Tcp, Box::new(DummyTransport::new()));

		let pinned_peer = PeerId::random();
		assert_eq!(
			manager.add_pinned_address(pinned_peer, std::iter::once(tcp_address(pinned_peer))),
			1
		);

		for _ in 0..2 * MAX_IDLE_PEERS {
			let peer = PeerId::random();
			assert_eq!(manager.add_known_address(peer, std::iter::once(tcp_address(peer))), 1);

			// the peer that was just learned is still dialable
			assert!(manager.peers.read().contains_key(&peer));
			assert!(idle_unpinned_peers(&manager) <= MAX_IDLE_PEERS);
		}

		assert!(manager.peers.read().get(&pinned_peer).unwrap().pinned);
	}

	// A peer that was learned from the network stays dialable once the local node pins it.
	#[tokio::test]
	async fn pinning_known_peer_exempts_it_from_eviction() {
		let mut manager = TransportManagerBuilder::new().build();
		manager.register_transport(SupportedTransport::Tcp, Box::new(DummyTransport::new()));

		let peer = PeerId::random();
		assert_eq!(manager.add_known_address(peer, std::iter::once(tcp_address(peer))), 1);
		assert!(!manager.peers.read().get(&peer).unwrap().pinned);

		assert_eq!(manager.add_pinned_address(peer, std::iter::once(tcp_address(peer))), 1);

		for _ in 0..2 * MAX_IDLE_PEERS {
			let peer = PeerId::random();
			manager.add_known_address(peer, std::iter::once(tcp_address(peer)));
		}

		assert!(manager.peers.read().contains_key(&peer));
	}

	// A reserved peer can be given by peer ID only, its address is then learned from the network.
	#[tokio::test]
	async fn address_learned_for_pinned_peer_is_kept() {
		let mut manager = TransportManagerBuilder::new().build();
		manager.register_transport(SupportedTransport::Tcp, Box::new(DummyTransport::new()));

		let peer = PeerId::random();
		manager.pin_peer(peer);
		assert_eq!(manager.add_known_address(peer, std::iter::once(tcp_address(peer))), 1);
		assert!(!manager.peers.read().get(&peer).unwrap().is_evictable());

		for _ in 0..2 * MAX_IDLE_PEERS {
			let peer = PeerId::random();
			manager.add_known_address(peer, std::iter::once(tcp_address(peer)));
		}

		assert!(!manager.peers.read().get(&peer).unwrap().addresses.is_empty());
	}

	#[tokio::test]
	async fn unpinned_peer_is_subject_to_idle_peer_limits() {
		let mut manager = TransportManagerBuilder::new().build();
		manager.register_transport(SupportedTransport::Tcp, Box::new(DummyTransport::new()));

		let unknown_peer = PeerId::random();
		manager.unpin_peer(unknown_peer);
		assert!(manager.peers.read().is_empty());

		let addressless_peer = PeerId::random();
		manager.pin_peer(addressless_peer);
		assert!(manager.peers.read().contains_key(&addressless_peer));
		manager.unpin_peer(addressless_peer);
		assert!(!manager.peers.read().contains_key(&addressless_peer));

		let peer = PeerId::random();
		assert_eq!(manager.add_pinned_address(peer, std::iter::once(tcp_address(peer))), 1);
		manager.unpin_peer(peer);
		assert!(manager.peers.read().get(&peer).unwrap().is_evictable());

		let connected_peer = PeerId::random();
		manager.pin_peer(connected_peer);
		manager
			.on_connection_established(
				connected_peer,
				&Endpoint::listener(tcp_address(connected_peer), ConnectionId::from(0usize)),
			)
			.unwrap();
		manager.unpin_peer(connected_peer);
		assert!(matches!(
			manager.peers.read().get(&connected_peer).unwrap().state,
			PeerState::Connected { .. }
		));

		// unpinning leaves no more idle peers behind than discovery does
		for _ in 0..MAX_IDLE_PEERS {
			let peer = PeerId::random();
			assert_eq!(manager.add_pinned_address(peer, std::iter::once(tcp_address(peer))), 1);
			manager.unpin_peer(peer);
		}
		assert!(idle_unpinned_peers(&manager) < MAX_IDLE_PEERS);
	}

	// The handle accepts a dial before the manager starts it, and the peer can be evicted in
	// between. The protocol must then learn that the dial failed, it has no other way out of
	// waiting for the connection.
	#[tokio::test]
	async fn queued_dial_of_evicted_peer_reports_failure() {
		let mut manager = TransportManagerBuilder::new().build();
		manager.register_transport(SupportedTransport::Tcp, Box::new(DummyTransport::new()));

		let service = manager.register_protocol(
			ProtocolName::from("/notif/1"),
			Vec::new(),
			ProtocolCodec::UnsignedVarint(None),
			Duration::from_secs(5),
			SubstreamKeepAlive::Yes,
		);
		let (config, mut handle) = NotificationConfig::new(
			ProtocolName::from("/notif/1"),
			1024usize,
			vec![1, 2, 3, 4],
			Vec::new(),
			false,
			64,
			64,
			true,
		);
		tokio::spawn(
			NotificationProtocol::new(service, config, Arc::new(DefaultExecutor {})).run(),
		);

		// fill the idle peer cache, so that the next discovered peer causes an eviction
		for _ in 0..MAX_IDLE_PEERS {
			let discovered = PeerId::random();
			manager.add_known_address(discovered, std::iter::once(tcp_address(discovered)));
		}

		// the eviction scans the peers in iteration order, so it starts with this one
		let peer = *manager.peers.read().keys().next().unwrap();
		handle.open_substream(peer).await.unwrap();

		tokio::time::timeout(Duration::from_secs(10), async {
			while manager.cmd_rx.is_empty() {
				tokio::task::yield_now().await;
			}
		})
		.await
		.expect("protocol to queue its dial");

		let discovered = PeerId::random();
		manager.add_known_address(discovered, std::iter::once(tcp_address(discovered)));
		assert!(!manager.peers.read().contains_key(&peer));

		let event = tokio::time::timeout(Duration::from_secs(10), async {
			tokio::select! {
				event = handle.next() => event,
				event = manager.next() => panic!("unexpected transport event: {event:?}"),
			}
		})
		.await
		.expect("protocol to be notified about the failed dial");

		match event {
			Some(NotificationEvent::NotificationStreamOpenFailure {
				peer: failed_peer,
				error: NotificationError::DialFailure,
			}) => assert_eq!(failed_peer, peer),
			event => panic!("invalid event: {event:?}"),
		}

		// the failed dial did not bring the peer back as an undialable entry
		assert!(!manager.peers.read().contains_key(&peer));
	}

	fn register_test_protocol(manager: &mut TransportManager) -> TransportService {
		manager.register_protocol(
			ProtocolName::from("/notif/1"),
			Vec::new(),
			ProtocolCodec::UnsignedVarint(None),
			Duration::from_secs(5),
			SubstreamKeepAlive::Yes,
		)
	}

	/// Queue a dial that the manager is going to reject, because the peer is forgotten before
	/// the manager handles the dial. Returns `None` if the dial could not be queued.
	fn queue_rejected_dial(manager: &mut TransportManager) -> Option<PeerId> {
		let peer = PeerId::random();
		manager.add_known_address(peer, std::iter::once(tcp_address(peer)));
		let queued = manager.transport_manager_handle.dial(&peer);
		manager.peers.write().remove(&peer);

		queued.ok().map(|()| peer)
	}

	/// Fill the channel of the only protocol with dial failures of the returned peer.
	fn clog_protocol(manager: &TransportManager) -> PeerId {
		let peer = PeerId::random();
		let tx = &manager.protocols.values().next().unwrap().tx;

		while tx
			.try_send(InnerTransportEvent::DialFailure { peer, addresses: Vec::new() })
			.is_ok()
		{}

		peer
	}

	/// Let the protocol catch up until it is told about a failed dial of a peer other than `clog`.
	async fn next_dial_failure(
		manager: &mut TransportManager,
		service: &mut TransportService,
		clog: Option<PeerId>,
	) -> (PeerId, Vec<Multiaddr>) {
		tokio::time::timeout(Duration::from_secs(10), async {
			loop {
				tokio::select! {
					event = service.next() => match event {
						Some(ProtocolEvent::DialFailure { peer, .. }) if Some(peer) == clog => {},
						Some(ProtocolEvent::DialFailure { peer, addresses }) =>
							return (peer, addresses),
						event => panic!("invalid event: {event:?}"),
					},
					event = manager.next() => panic!("unexpected transport event: {event:?}"),
				}
			}
		})
		.await
		.expect("protocol to be told about the failed dial")
	}

	// A protocol that does not keep up with its events must not stop the manager for everyone.
	#[tokio::test]
	async fn rejected_dial_report_does_not_wait_for_clogged_protocol() {
		let mut manager = TransportManagerBuilder::new().build();
		manager.register_transport(SupportedTransport::Tcp, Box::new(DummyTransport::new()));
		let mut service = register_test_protocol(&mut manager);
		let clog = clog_protocol(&manager);
		let peer = queue_rejected_dial(&mut manager).unwrap();

		// the future is dropped after every poll, which must not lose the report either
		tokio::time::timeout(Duration::from_secs(10), async {
			while manager.pending_dial_failures.is_empty() {
				assert!(futures::poll!(Box::pin(manager.next())).is_pending());
				tokio::task::yield_now().await;
			}
		})
		.await
		.expect("manager to handle the rejected dial");

		let connected = PeerId::random();
		let connection_id = ConnectionId::from(0usize);
		manager
			.on_connection_established(
				connected,
				&Endpoint::listener(tcp_address(connected), connection_id),
			)
			.unwrap();
		manager
			.event_tx
			.send(TransportManagerEvent::ConnectionClosed {
				peer: connected,
				connection: connection_id,
			})
			.await
			.unwrap();

		match tokio::time::timeout(Duration::from_secs(10), manager.next()).await {
			Ok(Some(TransportEvent::ConnectionClosed { peer, .. })) => assert_eq!(peer, connected),
			event => panic!("invalid event: {event:?}"),
		}

		assert_eq!(
			next_dial_failure(&mut manager, &mut service, Some(clog)).await,
			(peer, Vec::new())
		);
		assert!(manager.pending_dial_failures.is_empty());
	}

	/// Create a manager that dials the returned address, for which the transport reports a
	/// failure.
	async fn manager_with_failing_dial() -> (TransportManager, PeerId, Multiaddr) {
		let peer = PeerId::random();
		let address = tcp_address(peer);

		let mut manager = TransportManagerBuilder::new().build();
		manager.register_transport(
			SupportedTransport::Tcp,
			Box::new({
				let mut transport = DummyTransport::new();
				transport.inject_event(TransportEvent::DialFailure {
					connection_id: ConnectionId::from(0usize),
					address: address.clone(),
					error: DialError::Timeout,
				});
				transport
			}),
		);
		manager.dial_address(address.clone()).await.unwrap();

		(manager, peer, address)
	}

	async fn expect_dial_failure(manager: &mut TransportManager, address: &Multiaddr) {
		match tokio::time::timeout(Duration::from_secs(10), manager.next()).await {
			Ok(Some(TransportEvent::DialFailure { address: failed, .. })) =>
				assert_eq!(&failed, address),
			event => panic!("invalid event: {event:?}"),
		}
	}

	#[tokio::test]
	async fn failed_dial_report_does_not_wait_for_clogged_protocol() {
		let (mut manager, peer, address) = manager_with_failing_dial().await;
		let mut service = register_test_protocol(&mut manager);
		let clog = clog_protocol(&manager);

		expect_dial_failure(&mut manager, &address).await;

		assert_eq!(
			next_dial_failure(&mut manager, &mut service, Some(clog)).await,
			(peer, vec![address])
		);
	}

	#[tokio::test]
	async fn transport_events_wait_for_pending_dial_failures() {
		let (mut manager, _peer, address) = manager_with_failing_dial().await;

		for _ in 0..MAX_PENDING_DIAL_FAILURES {
			manager.pending_dial_failures.push(Box::pin(std::future::pending()));
		}
		assert!(futures::poll!(Box::pin(manager.next())).is_pending());

		manager.pending_dial_failures.clear();
		expect_dial_failure(&mut manager, &address).await;
	}

	// `tokio` makes a task yield once the task has used up its budget, which makes sending on a
	// channel wait even if the channel has room. Whoever polls the manager may then drop the
	// future, as `tokio::select!` does when another branch completes.
	#[tokio::test]
	async fn dial_failure_report_survives_dropped_poll() {
		let mut manager = TransportManagerBuilder::new().build();
		manager.register_transport(SupportedTransport::Tcp, Box::new(DummyTransport::new()));
		let mut service = register_test_protocol(&mut manager);
		let peer = queue_rejected_dial(&mut manager).unwrap();

		tokio::task::yield_now().await;
		let mut budget = 0;
		while tokio::task::coop::has_budget_remaining() {
			tokio::task::consume_budget().await;
			budget += 1;
		}

		// leave just enough of the budget for the manager to receive the dial
		tokio::task::yield_now().await;
		for _ in 1..budget {
			tokio::task::consume_budget().await;
		}
		assert!(futures::poll!(Box::pin(manager.next())).is_pending());
		assert!(manager.cmd_rx.is_empty());
		assert!(!tokio::task::coop::has_budget_remaining());

		assert_eq!(next_dial_failure(&mut manager, &mut service, None).await, (peer, Vec::new()));
	}

	// Reports for a protocol that never catches up must not pile up without limit.
	#[tokio::test]
	async fn pending_dial_failures_are_bounded() {
		let mut manager = TransportManagerBuilder::new().build();
		manager.register_transport(SupportedTransport::Tcp, Box::new(DummyTransport::new()));
		let mut service = register_test_protocol(&mut manager);
		let clog = clog_protocol(&manager);

		// reject dials until the manager stops taking them and the handle refuses more
		let mut dials = 0;
		while queue_rejected_dial(&mut manager).is_some() {
			dials += 1;
			assert!(dials <= 2 * MAX_PENDING_DIAL_FAILURES);

			assert!(futures::poll!(Box::pin(manager.next())).is_pending());
			tokio::task::yield_now().await;
		}

		assert_eq!(manager.pending_dial_failures.len(), MAX_PENDING_DIAL_FAILURES);
		assert_eq!(dials, MAX_PENDING_DIAL_FAILURES + manager.cmd_rx.len());

		// every dial is reported once the protocol catches up
		for _ in 0..dials {
			next_dial_failure(&mut manager, &mut service, Some(clog)).await;
		}
		assert!(manager.pending_dial_failures.is_empty());
		assert!(manager.cmd_rx.is_empty());
	}

	// Several protocols can queue a dial of the same peer before the manager starts it. The dials
	// that the manager handles after the first one share its outcome, whatever happened to the
	// connection limit in between.
	#[tokio::test]
	async fn duplicate_dial_at_connection_limit_is_not_reported_as_failure() {
		let mut manager = TransportManagerBuilder::new()
			.with_connection_limits_config(
				ConnectionLimitsConfig::default().max_outgoing_connections(Some(1)),
			)
			.build();
		manager.register_transport(SupportedTransport::Tcp, Box::new(DummyTransport::new()));
		let mut service = register_test_protocol(&mut manager);

		let peer = PeerId::random();
		manager.add_known_address(peer, std::iter::once(tcp_address(peer)));

		// a dial is queued, and another one of the same peer starts before the manager handles it
		manager.transport_manager_handle.dial(&peer).unwrap();
		manager.dial(peer).await.unwrap();

		// another connection takes the last outgoing slot
		let connected = PeerId::random();
		assert_eq!(
			manager
				.on_connection_established(
					connected,
					&Endpoint::dialer(tcp_address(connected), ConnectionId::from(usize::MAX)),
				)
				.unwrap(),
			ConnectionEstablishedResult::Accept
		);
		assert!(manager.connection_limits.on_dial_address().is_err());

		tokio::task::yield_now().await;
		assert!(futures::poll!(Box::pin(manager.next())).is_pending());
		assert!(manager.cmd_rx.is_empty());

		assert!(futures::poll!(service.next()).is_pending());
		assert_eq!(
			manager.peers.read().get(&peer).unwrap().state.can_dial(),
			StateDialResult::DialingInProgress
		);
	}

	// Dials are checked against the number of established connections, so more of them can be in
	// progress than there is room for. One that finds the limit reached once it is established has
	// failed like any other dial.
	#[tokio::test]
	async fn dial_rejected_at_connection_limit_is_a_failed_dial() {
		let first = PeerId::random();
		let second = PeerId::random();

		let mut manager = TransportManagerBuilder::new()
			.with_connection_limits_config(
				ConnectionLimitsConfig::default().max_outgoing_connections(Some(1)),
			)
			.build();
		manager.register_transport(
			SupportedTransport::Tcp,
			Box::new({
				let mut transport = DummyTransport::new();
				for (connection_id, peer) in [first, second].into_iter().enumerate() {
					transport.inject_event(TransportEvent::ConnectionEstablished {
						peer,
						endpoint: Endpoint::dialer(
							tcp_address(peer),
							ConnectionId::from(connection_id),
						),
					});
				}
				transport
			}),
		);
		let mut service = register_test_protocol(&mut manager);

		manager.dial_address(tcp_address(first)).await.unwrap();
		manager.dial_address(tcp_address(second)).await.unwrap();

		match tokio::time::timeout(Duration::from_secs(10), manager.next()).await {
			Ok(Some(TransportEvent::ConnectionEstablished { peer, .. })) => assert_eq!(peer, first),
			event => panic!("invalid event: {event:?}"),
		}

		// the address is not reported, it is not what made the dial fail
		assert_eq!(next_dial_failure(&mut manager, &mut service, None).await, (second, Vec::new()));
		assert!(manager.peers.read().get(&second).unwrap().is_evictable());

		// the peer is dialed again once there is room
		assert!(manager.on_connection_closed(first, ConnectionId::from(0usize)).is_some());
		manager.dial(second).await.unwrap();
		assert_eq!(manager.pending_connections.values().collect::<Vec<_>>(), [&second]);
	}

	#[tokio::test]
	async fn dial_rejected_at_connection_limit_leaves_no_dial_record() {
		let mut manager = TransportManagerBuilder::new()
			.with_connection_limits_config(
				ConnectionLimitsConfig::default().max_outgoing_connections(Some(1)),
			)
			.build();
		manager.register_transport(SupportedTransport::Tcp, Box::new(DummyTransport::new()));

		let peer = PeerId::random();
		let (address, dialed) = setup_dial_addr(peer, 0);
		let inbound = ConnectionId::from(1usize);
		manager.dial_address(address.clone()).await.unwrap();

		// the peer connects to the local node first, and another connection takes the last
		// outgoing slot
		let connected = PeerId::random();
		for (peer, endpoint) in [
			(peer, Endpoint::listener(address.clone(), inbound)),
			(connected, Endpoint::dialer(tcp_address(connected), ConnectionId::from(2usize))),
		] {
			assert_eq!(
				manager.on_connection_established(peer, &endpoint).unwrap(),
				ConnectionEstablishedResult::Accept
			);
		}

		assert_eq!(
			manager
				.on_connection_established(peer, &Endpoint::dialer(address, dialed))
				.unwrap(),
			ConnectionEstablishedResult::Reject
		);
		assert!(std::matches!(
			manager.peers.read().get(&peer).unwrap().state,
			PeerState::Connected { secondary: None, .. }
		));

		// without a dial record the peer is idle once its connection closes
		assert!(manager.on_connection_closed(peer, inbound).is_some());
		assert!(manager.peers.read().get(&peer).unwrap().is_evictable());
	}

	// local node tried to dial a node and it failed but in the mean
	// time the remote node dialed local node and that succeeded.
	//
	// while the dial was still in progresss, the remote node disconnected after which
	// the dial failure was reported.
	#[tokio::test]
	async fn on_dial_success_while_connected_and_disconnected() {
		let _ = tracing_subscriber::fmt()
			.with_env_filter(tracing_subscriber::EnvFilter::from_default_env())
			.try_init();

		let mut manager = TransportManagerBuilder::new().build();
		let _handle = manager.transport_handle(Arc::new(DefaultExecutor {}));
		manager.register_transport(SupportedTransport::Tcp, Box::new(DummyTransport::new()));

		let peer = PeerId::random();
		let dial_address = Multiaddr::empty()
			.with(Protocol::Ip4(Ipv4Addr::new(127, 0, 0, 1)))
			.with(Protocol::Tcp(8888))
			.with(Protocol::P2p(peer.into()));
		let connect_address = Multiaddr::empty()
			.with(Protocol::Ip4(Ipv4Addr::new(192, 168, 1, 173)))
			.with(Protocol::Tcp(8888))
			.with(Protocol::P2p(peer.into()));
		assert!(manager.dial_address(dial_address.clone()).await.is_ok());
		assert_eq!(manager.pending_connections.len(), 1);

		match &manager.peers.read().get(&peer).unwrap().state {
			PeerState::Dialing { dial_record } => {
				assert_eq!(dial_record.address, dial_address);
			},
			state => panic!("invalid state for peer: {state:?}"),
		}

		// remote peer connected to local node from a different address that was dialed
		manager
			.on_connection_established(
				peer,
				&Endpoint::listener(connect_address, ConnectionId::from(1usize)),
			)
			.unwrap();

		// connection to remote was closed while the dial was still in progress
		manager.on_connection_closed(peer, ConnectionId::from(1usize)).unwrap();

		// verify that the peer state is `Disconnected`
		{
			let peers = manager.peers.read();
			let peer = peers.get(&peer).unwrap();

			match &peer.state {
				PeerState::Disconnected { dial_record: Some(dial_record), .. } => {
					assert_eq!(dial_record.address, dial_address);
				},
				state => panic!("invalid state: {state:?}"),
			}
		}

		// the original dial succeeded
		manager
			.on_connection_established(
				peer,
				&Endpoint::dialer(dial_address, ConnectionId::from(0usize)),
			)
			.unwrap();

		let peers = manager.peers.read();
		let peer = peers.get(&peer).unwrap();

		match &peer.state {
			PeerState::Connected { secondary: None, .. } => {},
			state => panic!("invalid state: {state:?}"),
		}
	}

	#[tokio::test]
	async fn secondary_connection_is_tracked() {
		let _ = tracing_subscriber::fmt()
			.with_env_filter(tracing_subscriber::EnvFilter::from_default_env())
			.try_init();

		let mut manager = TransportManagerBuilder::new().build();
		manager.register_transport(SupportedTransport::Tcp, Box::new(DummyTransport::new()));

		let peer = PeerId::random();
		let address1 = Multiaddr::empty()
			.with(Protocol::Ip4(Ipv4Addr::new(127, 0, 0, 1)))
			.with(Protocol::Tcp(8888))
			.with(Protocol::P2p(peer.into()));
		let address2 = Multiaddr::empty()
			.with(Protocol::Ip4(Ipv4Addr::new(192, 168, 1, 173)))
			.with(Protocol::Tcp(8888))
			.with(Protocol::P2p(peer.into()));
		let address3 = Multiaddr::empty()
			.with(Protocol::Ip4(Ipv4Addr::new(192, 168, 10, 64)))
			.with(Protocol::Tcp(9999))
			.with(Protocol::P2p(peer.into()));

		// remote peer connected to local node
		let established_result = manager
			.on_connection_established(
				peer,
				&Endpoint::dialer(address1.clone(), ConnectionId::from(0usize)),
			)
			.unwrap();
		assert_eq!(established_result, ConnectionEstablishedResult::Accept);

		// verify that the peer state is `Connected` with no secondary connection
		{
			let peers = manager.peers.read();
			let peer = peers.get(&peer).unwrap();

			match &peer.state {
				PeerState::Connected { secondary: None, .. } => {},
				state => panic!("invalid state: {state:?}"),
			}
		}

		// second connection is established, verify that the secondary connection is tracked
		let established_result = manager
			.on_connection_established(
				peer,
				&Endpoint::listener(address2.clone(), ConnectionId::from(1usize)),
			)
			.unwrap();
		assert_eq!(established_result, ConnectionEstablishedResult::Accept);

		let peers = manager.peers.read();
		let context = peers.get(&peer).unwrap();

		match &context.state {
			PeerState::Connected {
				secondary: Some(SecondaryOrDialing::Secondary(secondary_connection)),
				..
			} => {
				assert_eq!(secondary_connection.address, address2);
			},
			state => panic!("invalid state: {state:?}"),
		}
		drop(peers);

		// tertiary connection is ignored
		let established_result = manager
			.on_connection_established(
				peer,
				&Endpoint::listener(address3.clone(), ConnectionId::from(2usize)),
			)
			.unwrap();
		assert_eq!(established_result, ConnectionEstablishedResult::Reject);

		let peers = manager.peers.read();
		let peer = peers.get(&peer).unwrap();

		match &peer.state {
			PeerState::Connected {
				secondary: Some(SecondaryOrDialing::Secondary(secondary_connection)),
				..
			} => {
				assert_eq!(secondary_connection.address, address2);
				// Endpoint::listener addresses are not tracked.
				assert!(!peer.addresses.addresses.contains_key(&address2));
				assert!(!peer.addresses.addresses.contains_key(&address3));
				assert_eq!(
					peer.addresses.addresses.get(&address1).unwrap().score(),
					scores::CONNECTION_ESTABLISHED
				);
			},
			state => panic!("invalid state: {state:?}"),
		}
	}
	#[tokio::test]
	async fn secondary_connection_with_different_dial_endpoint_is_rejected() {
		let _ = tracing_subscriber::fmt()
			.with_env_filter(tracing_subscriber::EnvFilter::from_default_env())
			.try_init();

		let mut manager = TransportManagerBuilder::new().build();
		manager.register_transport(SupportedTransport::Tcp, Box::new(DummyTransport::new()));

		let peer = PeerId::random();
		let address1 = Multiaddr::empty()
			.with(Protocol::Ip4(Ipv4Addr::new(127, 0, 0, 1)))
			.with(Protocol::Tcp(8888))
			.with(Protocol::P2p(peer.into()));
		let address2 = Multiaddr::empty()
			.with(Protocol::Ip4(Ipv4Addr::new(192, 168, 1, 173)))
			.with(Protocol::Tcp(8888))
			.with(Protocol::P2p(peer.into()));

		// remote peer connected to local node
		let established_result = manager
			.on_connection_established(
				peer,
				&Endpoint::listener(address1, ConnectionId::from(0usize)),
			)
			.unwrap();
		assert_eq!(established_result, ConnectionEstablishedResult::Accept);

		// verify that the peer state is `Connected` with no secondary connection
		{
			let peers = manager.peers.read();
			let peer = peers.get(&peer).unwrap();

			match &peer.state {
				PeerState::Connected { secondary: None, .. } => {},
				state => panic!("invalid state: {state:?}"),
			}
		}

		// Add a dial record for the peer.
		{
			let mut peers = manager.peers.write();
			let peer_context = peers.get_mut(&peer).unwrap();

			let record = match &peer_context.state {
				PeerState::Connected { record, .. } => record.clone(),
				state => panic!("invalid state: {state:?}"),
			};

			let dial_record = ConnectionRecord::new(peer, address2.clone(), ConnectionId::from(0));
			peer_context.state = PeerState::Connected {
				record,
				secondary: Some(SecondaryOrDialing::Dialing(dial_record)),
			};
		}

		// second connection is from a different endpoint should fail.
		let established_result = manager
			.on_connection_established(
				peer,
				&Endpoint::listener(address2.clone(), ConnectionId::from(1usize)),
			)
			.unwrap();
		assert_eq!(established_result, ConnectionEstablishedResult::Reject);

		// Multiple secondary connections should also fail.
		let established_result = manager
			.on_connection_established(
				peer,
				&Endpoint::listener(address2.clone(), ConnectionId::from(1usize)),
			)
			.unwrap();
		assert_eq!(established_result, ConnectionEstablishedResult::Reject);

		// Accept the proper connection ID.
		let established_result = manager
			.on_connection_established(
				peer,
				&Endpoint::listener(address2.clone(), ConnectionId::from(0usize)),
			)
			.unwrap();
		assert_eq!(established_result, ConnectionEstablishedResult::Accept);
	}

	#[tokio::test]
	async fn secondary_connection_closed() {
		let _ = tracing_subscriber::fmt()
			.with_env_filter(tracing_subscriber::EnvFilter::from_default_env())
			.try_init();

		let mut manager = TransportManagerBuilder::new().build();
		manager.register_transport(SupportedTransport::Tcp, Box::new(DummyTransport::new()));

		let peer = PeerId::random();
		let address1 = Multiaddr::empty()
			.with(Protocol::Ip4(Ipv4Addr::new(127, 0, 0, 1)))
			.with(Protocol::Tcp(8888))
			.with(Protocol::P2p(peer.into()));
		let address2 = Multiaddr::empty()
			.with(Protocol::Ip4(Ipv4Addr::new(192, 168, 1, 173)))
			.with(Protocol::Tcp(8888))
			.with(Protocol::P2p(peer.into()));

		// remote peer connected to local node
		let emit_event = manager
			.on_connection_established(
				peer,
				&Endpoint::listener(address1, ConnectionId::from(0usize)),
			)
			.unwrap();
		assert!(std::matches!(emit_event, ConnectionEstablishedResult::Accept));

		// verify that the peer state is `Connected` with no seconary connection
		{
			let peers = manager.peers.read();
			let peer = peers.get(&peer).unwrap();

			match &peer.state {
				PeerState::Connected { record, secondary: None, .. } => {
					// Primary connection is established.
					assert_eq!(record.connection_id, ConnectionId::from(0usize));
				},
				state => panic!("invalid state: {state:?}"),
			}
		}

		// second connection is established, verify that the secondary connection is tracked
		let emit_event = manager
			.on_connection_established(
				peer,
				&Endpoint::dialer(address2.clone(), ConnectionId::from(1usize)),
			)
			.unwrap();
		assert!(std::matches!(emit_event, ConnectionEstablishedResult::Accept));

		let peers = manager.peers.read();
		let context = peers.get(&peer).unwrap();

		match &context.state {
			PeerState::Connected {
				secondary: Some(SecondaryOrDialing::Secondary(secondary_connection)),
				..
			} => {
				assert_eq!(secondary_connection.address, address2);
			},
			state => panic!("invalid state: {state:?}"),
		}
		drop(peers);

		// close the secondary connection and verify that the peer remains connected
		let emit_event = manager.on_connection_closed(peer, ConnectionId::from(1usize));
		assert!(emit_event.is_none());

		let peers = manager.peers.read();
		let context = peers.get(&peer).unwrap();

		match &context.state {
			PeerState::Connected { secondary: None, record } => {
				assert!(context.addresses.addresses.contains_key(&address2));
				assert_eq!(
					context.addresses.addresses.get(&address2).unwrap().score(),
					scores::CONNECTION_ESTABLISHED
				);
				// Primary remains opened.
				assert_eq!(record.connection_id, ConnectionId::from(0usize));
			},
			state => panic!("invalid state: {state:?}"),
		}
	}

	#[tokio::test]
	async fn switch_to_secondary_connection() {
		let _ = tracing_subscriber::fmt()
			.with_env_filter(tracing_subscriber::EnvFilter::from_default_env())
			.try_init();

		let mut manager = TransportManagerBuilder::new().build();
		manager.register_transport(SupportedTransport::Tcp, Box::new(DummyTransport::new()));

		let peer = PeerId::random();
		let address1 = Multiaddr::empty()
			.with(Protocol::Ip4(Ipv4Addr::new(127, 0, 0, 1)))
			.with(Protocol::Tcp(8888))
			.with(Protocol::P2p(peer.into()));
		let address2 = Multiaddr::empty()
			.with(Protocol::Ip4(Ipv4Addr::new(192, 168, 1, 173)))
			.with(Protocol::Tcp(8888))
			.with(Protocol::P2p(peer.into()));

		// remote peer connected to local node
		let emit_event = manager
			.on_connection_established(
				peer,
				&Endpoint::listener(address1.clone(), ConnectionId::from(0usize)),
			)
			.unwrap();
		assert!(std::matches!(emit_event, ConnectionEstablishedResult::Accept));

		// verify that the peer state is `Connected` with no secondary connection
		{
			let peers = manager.peers.read();
			let peer = peers.get(&peer).unwrap();

			match &peer.state {
				PeerState::Connected { secondary: None, .. } => {},
				state => panic!("invalid state: {state:?}"),
			}
		}

		// second connection is established, verify that the secondary connection is tracked
		let emit_event = manager
			.on_connection_established(
				peer,
				&Endpoint::dialer(address2.clone(), ConnectionId::from(1usize)),
			)
			.unwrap();
		assert!(std::matches!(emit_event, ConnectionEstablishedResult::Accept));

		let peers = manager.peers.read();
		let context = peers.get(&peer).unwrap();

		match &context.state {
			PeerState::Connected {
				secondary: Some(SecondaryOrDialing::Secondary(secondary_connection)),
				..
			} => {
				assert_eq!(secondary_connection.address, address2);
			},
			state => panic!("invalid state: {state:?}"),
		}
		drop(peers);

		// close the primary connection and verify that the peer remains connected
		// while the primary connection address is stored in peer addresses
		let emit_event = manager.on_connection_closed(peer, ConnectionId::from(0usize));
		assert!(emit_event.is_none());

		let peers = manager.peers.read();
		let context = peers.get(&peer).unwrap();

		match &context.state {
			PeerState::Connected { secondary: None, record } => {
				assert!(!context.addresses.addresses.contains_key(&address1));
				assert!(context.addresses.addresses.contains_key(&address2));
				assert_eq!(record.connection_id, ConnectionId::from(1usize));
			},
			state => panic!("invalid state: {state:?}"),
		}
	}

	// two connections already exist and a third was opened which is ignored by
	// `on_connection_established()`, when that connection is closed, verify that
	// it's handled gracefully
	#[tokio::test]
	async fn tertiary_connection_closed() {
		let _ = tracing_subscriber::fmt()
			.with_env_filter(tracing_subscriber::EnvFilter::from_default_env())
			.try_init();

		let mut manager = TransportManagerBuilder::new().build();
		manager.register_transport(SupportedTransport::Tcp, Box::new(DummyTransport::new()));

		let peer = PeerId::random();
		let address1 = Multiaddr::empty()
			.with(Protocol::Ip4(Ipv4Addr::new(127, 0, 0, 1)))
			.with(Protocol::Tcp(8888))
			.with(Protocol::P2p(peer.into()));
		let address2 = Multiaddr::empty()
			.with(Protocol::Ip4(Ipv4Addr::new(192, 168, 1, 173)))
			.with(Protocol::Tcp(8888))
			.with(Protocol::P2p(peer.into()));
		let address3 = Multiaddr::empty()
			.with(Protocol::Ip4(Ipv4Addr::new(192, 168, 1, 173)))
			.with(Protocol::Tcp(9999))
			.with(Protocol::P2p(peer.into()));

		// remote peer connected to local node
		let emit_event = manager
			.on_connection_established(
				peer,
				&Endpoint::listener(address1.clone(), ConnectionId::from(0usize)),
			)
			.unwrap();
		assert!(std::matches!(emit_event, ConnectionEstablishedResult::Accept));

		// The address1 should be ignored because it is an inbound connection
		// initiated from an ephemeral port.
		let peers = manager.peers.read();
		let context = peers.get(&peer).unwrap();
		assert!(!context.addresses.addresses.contains_key(&address1));
		drop(peers);

		// verify that the peer state is `Connected` with no seconary connection
		{
			let peers = manager.peers.read();
			let peer = peers.get(&peer).unwrap();

			match &peer.state {
				PeerState::Connected { secondary: None, .. } => {},
				state => panic!("invalid state: {state:?}"),
			}
		}

		// second connection is established, verify that the seconary connection is tracked
		let emit_event = manager
			.on_connection_established(
				peer,
				&Endpoint::dialer(address2.clone(), ConnectionId::from(1usize)),
			)
			.unwrap();
		assert!(std::matches!(emit_event, ConnectionEstablishedResult::Accept));

		// Ensure we keep track of this address.
		let peers = manager.peers.read();
		let context = peers.get(&peer).unwrap();
		assert!(context.addresses.addresses.contains_key(&address2));
		drop(peers);

		let peers = manager.peers.read();
		let context = peers.get(&peer).unwrap();

		match &context.state {
			PeerState::Connected {
				secondary: Some(SecondaryOrDialing::Secondary(secondary_connection)),
				..
			} => {
				assert_eq!(secondary_connection.address, address2);
			},
			state => panic!("invalid state: {state:?}"),
		}
		drop(peers);

		// third connection is established, verify that it's discarded
		let emit_event = manager
			.on_connection_established(
				peer,
				&Endpoint::listener(address3.clone(), ConnectionId::from(2usize)),
			)
			.unwrap();
		assert!(std::matches!(emit_event, ConnectionEstablishedResult::Reject));

		let peers = manager.peers.read();
		let context = peers.get(&peer).unwrap();
		// The tertiary connection should be ignored because it is an inbound connection
		// initiated from an ephemeral port.
		assert!(!context.addresses.addresses.contains_key(&address3));
		drop(peers);

		// close the tertiary connection that was ignored
		let emit_event = manager.on_connection_closed(peer, ConnectionId::from(2usize));
		assert!(emit_event.is_none());

		// verify that the state remains unchanged
		let peers = manager.peers.read();
		let context = peers.get(&peer).unwrap();

		match &context.state {
			PeerState::Connected {
				secondary: Some(SecondaryOrDialing::Secondary(secondary_connection)),
				..
			} => {
				assert_eq!(secondary_connection.address, address2);
				assert_eq!(
					context.addresses.addresses.get(&address2).unwrap().score(),
					scores::CONNECTION_ESTABLISHED
				);
			},
			state => panic!("invalid state: {state:?}"),
		}

		drop(peers);
	}
	#[tokio::test]
	#[cfg(debug_assertions)]
	#[should_panic]
	async fn dial_failure_for_unknow_connection() {
		let _ = tracing_subscriber::fmt()
			.with_env_filter(tracing_subscriber::EnvFilter::from_default_env())
			.try_init();

		let mut manager = TransportManagerBuilder::new().build();

		manager.on_dial_failure(ConnectionId::random()).unwrap();
	}

	#[tokio::test]
	#[cfg(debug_assertions)]
	#[should_panic]
	async fn connection_closed_for_unknown_peer() {
		let _ = tracing_subscriber::fmt()
			.with_env_filter(tracing_subscriber::EnvFilter::from_default_env())
			.try_init();

		let mut manager = TransportManagerBuilder::new().build();
		manager.on_connection_closed(PeerId::random(), ConnectionId::random()).unwrap();
	}

	#[tokio::test]
	#[cfg(debug_assertions)]
	#[should_panic]
	async fn unknown_connection_opened() {
		let _ = tracing_subscriber::fmt()
			.with_env_filter(tracing_subscriber::EnvFilter::from_default_env())
			.try_init();

		let mut manager = TransportManagerBuilder::new().build();
		manager
			.on_connection_opened(
				SupportedTransport::Tcp,
				ConnectionId::random(),
				Multiaddr::empty(),
			)
			.unwrap();
	}

	#[tokio::test]
	#[cfg(debug_assertions)]
	#[should_panic]
	async fn connection_opened_for_unknown_peer() {
		let _ = tracing_subscriber::fmt()
			.with_env_filter(tracing_subscriber::EnvFilter::from_default_env())
			.try_init();

		let mut manager = TransportManagerBuilder::new().build();
		let connection_id = ConnectionId::random();
		let peer = PeerId::random();

		manager.pending_connections.insert(connection_id, peer);
		manager
			.on_connection_opened(SupportedTransport::Tcp, connection_id, Multiaddr::empty())
			.unwrap();
	}

	#[tokio::test]
	#[cfg(debug_assertions)]
	#[should_panic]
	async fn connection_established_for_wrong_peer() {
		let _ = tracing_subscriber::fmt()
			.with_env_filter(tracing_subscriber::EnvFilter::from_default_env())
			.try_init();

		let mut manager = TransportManagerBuilder::new().build();
		let connection_id = ConnectionId::random();
		let peer = PeerId::random();

		manager.pending_connections.insert(connection_id, peer);
		manager
			.on_connection_established(
				PeerId::random(),
				&Endpoint::dialer(Multiaddr::empty(), connection_id),
			)
			.unwrap();
	}

	#[tokio::test]
	#[cfg(debug_assertions)]
	#[should_panic]
	async fn open_failure_unknown_connection() {
		let _ = tracing_subscriber::fmt()
			.with_env_filter(tracing_subscriber::EnvFilter::from_default_env())
			.try_init();

		let mut manager = TransportManagerBuilder::new().build();

		manager
			.on_open_failure(SupportedTransport::Tcp, ConnectionId::random())
			.unwrap();
	}

	#[tokio::test]
	#[cfg(debug_assertions)]
	#[should_panic]
	async fn open_failure_unknown_peer() {
		let _ = tracing_subscriber::fmt()
			.with_env_filter(tracing_subscriber::EnvFilter::from_default_env())
			.try_init();

		let mut manager = TransportManagerBuilder::new().build();
		let connection_id = ConnectionId::random();
		let peer = PeerId::random();

		manager.pending_connections.insert(connection_id, peer);
		manager.on_open_failure(SupportedTransport::Tcp, connection_id).unwrap();
	}

	#[tokio::test]
	async fn no_transports() {
		let _ = tracing_subscriber::fmt()
			.with_env_filter(tracing_subscriber::EnvFilter::from_default_env())
			.try_init();

		let mut manager = TransportManagerBuilder::new().build();

		assert!(manager.next().await.is_none());
	}

	#[tokio::test]
	async fn dial_already_connected_peer() {
		let mut manager = TransportManagerBuilder::new().build();

		let peer = {
			let peer = PeerId::random();
			let mut peers = manager.peers.write();

			peers.insert(
				peer,
				PeerContext {
					state: PeerState::Connected {
						record: ConnectionRecord {
							address: Multiaddr::empty()
								.with(Protocol::Ip4(std::net::Ipv4Addr::new(127, 0, 0, 1)))
								.with(Protocol::Tcp(8888))
								.with(Protocol::P2p(peer.into())),
							connection_id: ConnectionId::from(0usize),
						},
						secondary: None,
					},

					addresses: AddressStore::from_iter(
						vec![Multiaddr::empty()
							.with(Protocol::Ip4(std::net::Ipv4Addr::new(127, 0, 0, 1)))
							.with(Protocol::Tcp(8888))
							.with(Protocol::P2p(peer.into()))]
						.into_iter(),
					),
					pinned: false,
				},
			);
			drop(peers);

			peer
		};

		match manager.dial(peer).await {
			Err(Error::AlreadyConnected) => {},
			_ => panic!("invalid return value"),
		}
	}

	#[tokio::test]
	async fn peer_already_being_dialed() {
		let mut manager = TransportManagerBuilder::new().build();

		let peer = {
			let peer = PeerId::random();
			let mut peers = manager.peers.write();

			peers.insert(
				peer,
				PeerContext {
					state: PeerState::Dialing {
						dial_record: ConnectionRecord {
							address: Multiaddr::empty()
								.with(Protocol::Ip4(std::net::Ipv4Addr::new(127, 0, 0, 1)))
								.with(Protocol::Tcp(8888))
								.with(Protocol::P2p(peer.into())),
							connection_id: ConnectionId::from(0usize),
						},
					},

					addresses: AddressStore::from_iter(
						vec![Multiaddr::empty()
							.with(Protocol::Ip4(std::net::Ipv4Addr::new(127, 0, 0, 1)))
							.with(Protocol::Tcp(8888))
							.with(Protocol::P2p(peer.into()))]
						.into_iter(),
					),
					pinned: false,
				},
			);
			drop(peers);

			peer
		};

		manager.dial(peer).await.unwrap();

		// Check state is unaltered.
		{
			let peers = manager.peers.read();
			let peer_context = peers.get(&peer).unwrap();

			match &peer_context.state {
				PeerState::Dialing { dial_record } => {
					assert_eq!(
						dial_record.address,
						Multiaddr::empty()
							.with(Protocol::Ip4(std::net::Ipv4Addr::new(127, 0, 0, 1)))
							.with(Protocol::Tcp(8888))
							.with(Protocol::P2p(peer.into()))
					);
				},
				state => panic!("invalid state: {state:?}"),
			}
		}
	}

	#[tokio::test]
	async fn pending_connection_for_disconnected_peer() {
		let mut manager = TransportManagerBuilder::new().build();

		let peer = {
			let peer = PeerId::random();
			let mut peers = manager.peers.write();

			peers.insert(
				peer,
				PeerContext {
					state: PeerState::Disconnected {
						dial_record: Some(ConnectionRecord::new(
							peer,
							Multiaddr::empty()
								.with(Protocol::Ip4(std::net::Ipv4Addr::new(127, 0, 0, 1)))
								.with(Protocol::Tcp(8888))
								.with(Protocol::P2p(peer.into())),
							ConnectionId::from(0),
						)),
					},

					addresses: AddressStore::new(),
					pinned: false,
				},
			);
			drop(peers);

			peer
		};

		manager.dial(peer).await.unwrap();
	}

	#[tokio::test]
	async fn dial_address_invalid_transport() {
		let _ = tracing_subscriber::fmt()
			.with_env_filter(tracing_subscriber::EnvFilter::from_default_env())
			.try_init();

		let mut manager = TransportManagerBuilder::new().build();

		// transport doesn't start with ip/dns
		{
			let address = Multiaddr::empty().with(Protocol::P2p(PeerId::random().into()));
			match manager.dial_address(address.clone()).await {
				Err(Error::TransportNotSupported(dial_address)) => {
					assert_eq!(dial_address, address);
				},
				_ => panic!("invalid return value"),
			}
		}

		{
			// upd-based protocol but not quic
			let address = Multiaddr::empty()
				.with(Protocol::Ip4(std::net::Ipv4Addr::new(127, 0, 0, 1)))
				.with(Protocol::Udp(8888))
				.with(Protocol::Utp)
				.with(Protocol::P2p(PeerId::random().into()));
			match manager.dial_address(address.clone()).await {
				Err(Error::TransportNotSupported(dial_address)) => {
					assert_eq!(dial_address, address);
				},
				res => panic!("invalid return value: {res:?}"),
			}
		}

		// not tcp nor udp
		{
			let address = Multiaddr::empty()
				.with(Protocol::Ip4(std::net::Ipv4Addr::new(127, 0, 0, 1)))
				.with(Protocol::Sctp(8888))
				.with(Protocol::P2p(PeerId::random().into()));
			match manager.dial_address(address.clone()).await {
				Err(Error::TransportNotSupported(dial_address)) => {
					assert_eq!(dial_address, address);
				},
				_ => panic!("invalid return value"),
			}
		}

		// random protocol after tcp
		{
			let address = Multiaddr::empty()
				.with(Protocol::Ip4(std::net::Ipv4Addr::new(127, 0, 0, 1)))
				.with(Protocol::Tcp(8888))
				.with(Protocol::Utp)
				.with(Protocol::P2p(PeerId::random().into()));
			match manager.dial_address(address.clone()).await {
				Err(Error::TransportNotSupported(dial_address)) => {
					assert_eq!(dial_address, address);
				},
				_ => panic!("invalid return value"),
			}
		}
	}

	#[tokio::test]
	async fn dial_address_peer_id_missing() {
		let mut manager = TransportManagerBuilder::new().build();

		async fn call_manager(manager: &mut TransportManager, address: Multiaddr) {
			match manager.dial_address(address).await {
				Err(Error::AddressError(AddressError::PeerIdMissing)) => {},
				_ => panic!("invalid return value"),
			}
		}

		{
			call_manager(
				&mut manager,
				Multiaddr::empty()
					.with(Protocol::Ip4(std::net::Ipv4Addr::new(127, 0, 0, 1)))
					.with(Protocol::Tcp(8888)),
			)
			.await;
		}

		{
			call_manager(
				&mut manager,
				Multiaddr::empty()
					.with(Protocol::Ip4(std::net::Ipv4Addr::new(127, 0, 0, 1)))
					.with(Protocol::Tcp(8888))
					.with(Protocol::Wss(std::borrow::Cow::Owned("".to_string()))),
			)
			.await;
		}

		{
			call_manager(
				&mut manager,
				Multiaddr::empty()
					.with(Protocol::Ip4(std::net::Ipv4Addr::new(127, 0, 0, 1)))
					.with(Protocol::Udp(8888))
					.with(Protocol::QuicV1),
			)
			.await;
		}
	}

	#[tokio::test]
	async fn inbound_connection_while_dialing() {
		let _ = tracing_subscriber::fmt()
			.with_env_filter(tracing_subscriber::EnvFilter::from_default_env())
			.try_init();

		let mut manager = TransportManagerBuilder::new().build();
		let peer = PeerId::random();
		let dial_address = Multiaddr::empty()
			.with(Protocol::Ip4(Ipv4Addr::new(127, 0, 0, 1)))
			.with(Protocol::Tcp(8888))
			.with(Protocol::P2p(peer.into()));

		let connection_id = ConnectionId::random();
		let transport = Box::new({
			let mut transport = DummyTransport::new();
			transport.inject_event(TransportEvent::ConnectionEstablished {
				peer,
				endpoint: Endpoint::listener(dial_address.clone(), connection_id),
			});
			transport
		});
		manager.register_transport(SupportedTransport::Tcp, transport);
		manager.add_known_address(
			peer,
			vec![Multiaddr::empty()
				.with(Protocol::Ip4(Ipv4Addr::new(192, 168, 1, 5)))
				.with(Protocol::Tcp(8888))
				.with(Protocol::P2p(peer.into()))]
			.into_iter(),
		);

		assert!(manager.dial(peer).await.is_ok());
		assert!(!manager.pending_connections.is_empty());

		{
			let peers = manager.peers.read();

			match peers.get(&peer) {
				Some(PeerContext { state: PeerState::Opening { .. }, .. }) => {},
				state => panic!("invalid state for peer: {state:?}"),
			}
		}

		match manager.next().await.unwrap() {
			TransportEvent::ConnectionEstablished {
				peer: event_peer,
				endpoint: event_endpoint,
				..
			} => {
				assert_eq!(peer, event_peer);
				assert_eq!(event_endpoint, Endpoint::listener(dial_address.clone(), connection_id),);
			},
			event => panic!("invalid event: {event:?}"),
		}
		assert!(manager.pending_connections.is_empty());

		let peers = manager.peers.read();
		match peers.get(&peer).unwrap() {
			PeerContext {
				state: PeerState::Connected { record, secondary }, addresses, ..
			} => {
				assert!(!addresses.addresses.contains_key(&record.address));
				assert!(secondary.is_none());
				assert_eq!(record.address, dial_address);
				assert_eq!(record.connection_id, connection_id);
			},
			state => panic!("invalid peer state: {state:?}"),
		}
	}

	#[tokio::test]
	async fn inbound_connection_for_same_address_while_dialing() {
		let _ = tracing_subscriber::fmt()
			.with_env_filter(tracing_subscriber::EnvFilter::from_default_env())
			.try_init();

		let mut manager = TransportManagerBuilder::new().build();
		let peer = PeerId::random();
		let dial_address = Multiaddr::empty()
			.with(Protocol::Ip4(Ipv4Addr::new(127, 0, 0, 1)))
			.with(Protocol::Tcp(8888))
			.with(Protocol::P2p(peer.into()));

		let connection_id = ConnectionId::random();
		let transport = Box::new({
			let mut transport = DummyTransport::new();
			transport.inject_event(TransportEvent::ConnectionEstablished {
				peer,
				endpoint: Endpoint::listener(dial_address.clone(), connection_id),
			});
			transport
		});
		manager.register_transport(SupportedTransport::Tcp, transport);
		manager.add_known_address(
			peer,
			vec![Multiaddr::empty()
				.with(Protocol::Ip4(Ipv4Addr::new(127, 0, 0, 1)))
				.with(Protocol::Tcp(8888))
				.with(Protocol::P2p(peer.into()))]
			.into_iter(),
		);

		assert!(manager.dial(peer).await.is_ok());
		assert!(!manager.pending_connections.is_empty());

		{
			let peers = manager.peers.read();

			match peers.get(&peer) {
				Some(PeerContext { state: PeerState::Opening { .. }, .. }) => {},
				state => panic!("invalid state for peer: {state:?}"),
			}
		}

		match manager.next().await.unwrap() {
			TransportEvent::ConnectionEstablished {
				peer: event_peer,
				endpoint: event_endpoint,
				..
			} => {
				assert_eq!(peer, event_peer);
				assert_eq!(event_endpoint, Endpoint::listener(dial_address.clone(), connection_id),);
			},
			event => panic!("invalid event: {event:?}"),
		}
		assert!(manager.pending_connections.is_empty());

		let peers = manager.peers.read();
		match peers.get(&peer).unwrap() {
			PeerContext {
				state: PeerState::Connected { record, secondary }, addresses, ..
			} => {
				// Saved from the dial attempt.
				assert_eq!(addresses.addresses.get(&dial_address).unwrap().score(), 0);

				assert!(secondary.is_none());
				assert_eq!(record.address, dial_address);
				assert_eq!(record.connection_id, connection_id);
			},
			state => panic!("invalid peer state: {state:?}"),
		}
	}

	#[tokio::test]
	async fn manager_limits_incoming_connections() {
		let _ = tracing_subscriber::fmt()
			.with_env_filter(tracing_subscriber::EnvFilter::from_default_env())
			.try_init();

		let mut manager = TransportManagerBuilder::new()
			.with_connection_limits_config(
				ConnectionLimitsConfig::default()
					.max_incoming_connections(Some(3))
					.max_outgoing_connections(Some(2)),
			)
			.build();
		// The connection limit is agnostic of the underlying transports.
		manager.register_transport(SupportedTransport::Tcp, Box::new(DummyTransport::new()));

		let peer = PeerId::random();
		let second_peer = PeerId::random();

		// Setup addresses.
		let (first_addr, first_connection_id) = setup_dial_addr(peer, 0);
		let (second_addr, second_connection_id) = setup_dial_addr(second_peer, 1);
		let (_, third_connection_id) = setup_dial_addr(peer, 2);
		let (_, remote_connection_id) = setup_dial_addr(peer, 3);

		// Peer established the first inbound connection.
		let result = manager
			.on_connection_established(
				peer,
				&Endpoint::listener(first_addr.clone(), first_connection_id),
			)
			.unwrap();
		assert_eq!(result, ConnectionEstablishedResult::Accept);

		// The peer is allowed to dial us a second time.
		let result = manager
			.on_connection_established(
				peer,
				&Endpoint::listener(first_addr.clone(), second_connection_id),
			)
			.unwrap();
		assert_eq!(result, ConnectionEstablishedResult::Accept);

		// Second peer calls us.
		let result = manager
			.on_connection_established(
				second_peer,
				&Endpoint::listener(second_addr.clone(), third_connection_id),
			)
			.unwrap();
		assert_eq!(result, ConnectionEstablishedResult::Accept);

		// Limits of inbound connections are reached.
		let result = manager
			.on_connection_established(
				second_peer,
				&Endpoint::listener(second_addr.clone(), remote_connection_id),
			)
			.unwrap();
		assert_eq!(result, ConnectionEstablishedResult::Reject);

		// Close one connection.
		assert!(manager.on_connection_closed(peer, first_connection_id).is_none());

		// The second peer can establish 2 inbounds now.
		let result = manager
			.on_connection_established(
				second_peer,
				&Endpoint::listener(second_addr.clone(), remote_connection_id),
			)
			.unwrap();
		assert_eq!(result, ConnectionEstablishedResult::Accept);
	}

	#[tokio::test]
	async fn manager_limits_pending_incoming_connections() {
		let mut manager = TransportManagerBuilder::new()
			.with_connection_limits_config(
				ConnectionLimitsConfig::default()
					.max_incoming_connections(Some(3))
					.max_pending_incoming_connections(Some(2)),
			)
			.build();

		let first = ConnectionId::from(0usize);
		let second = ConnectionId::from(1usize);
		let third = ConnectionId::from(2usize);

		let ip = std::net::IpAddr::from(std::net::Ipv4Addr::new(127, 0, 0, 1));
		assert!(manager.on_pending_incoming_connection(first, ip).is_ok());
		assert!(manager.on_pending_incoming_connection(second, ip).is_ok());
		assert!(manager.on_pending_incoming_connection(third, ip).is_err());

		manager.connection_limits.on_pending_incoming_failed(first);
		assert!(manager.on_pending_incoming_connection(third, ip).is_ok());
	}

	#[tokio::test]
	async fn manager_limits_incoming_connections_per_ip() {
		let mut manager = TransportManagerBuilder::new()
			.with_connection_limits_config(
				ConnectionLimitsConfig::default().max_incoming_connections_per_ip(Some(2)),
			)
			.build();

		let first = ConnectionId::from(0usize);
		let second = ConnectionId::from(1usize);
		let third = ConnectionId::from(2usize);
		let other = ConnectionId::from(3usize);
		let ip = std::net::IpAddr::from(std::net::Ipv4Addr::new(10, 0, 0, 1));
		let other_ip = std::net::IpAddr::from(std::net::Ipv4Addr::new(10, 0, 0, 2));

		assert!(manager.on_pending_incoming_connection(first, ip).is_ok());
		assert!(manager.on_pending_incoming_connection(second, ip).is_ok());
		assert!(manager.on_pending_incoming_connection(third, ip).is_err());
		assert!(manager.on_pending_incoming_connection(other, other_ip).is_ok());

		manager.connection_limits.on_pending_incoming_failed(first);
		assert!(manager.on_pending_incoming_connection(third, ip).is_ok());
	}

	#[cfg(feature = "websocket")]
	#[tokio::test]
	async fn one_transport_ending_does_not_stop_the_others() {
		let mut manager = TransportManagerBuilder::new().build();
		let peer = PeerId::random();
		let (dial_address, connection_id) = setup_dial_addr(peer, 0);

		let mut dead = DummyTransport::new();
		dead.terminate();
		manager.register_transport(SupportedTransport::Tcp, Box::new(dead));

		let mut live = DummyTransport::new();
		live.inject_event(TransportEvent::ConnectionEstablished {
			peer,
			endpoint: Endpoint::listener(dial_address.clone(), connection_id),
		});
		manager.register_transport(SupportedTransport::WebSocket, Box::new(live));

		match manager.next().await.unwrap() {
			TransportEvent::ConnectionEstablished {
				peer: event_peer,
				endpoint: event_endpoint,
			} => {
				assert_eq!(peer, event_peer);
				assert_eq!(event_endpoint, Endpoint::listener(dial_address, connection_id));
			},
			event => panic!("invalid event: {event:?}"),
		}
	}

	#[tokio::test]
	async fn manager_limits_outbound_connections() {
		let _ = tracing_subscriber::fmt()
			.with_env_filter(tracing_subscriber::EnvFilter::from_default_env())
			.try_init();

		let mut manager = TransportManagerBuilder::new()
			.with_connection_limits_config(
				ConnectionLimitsConfig::default()
					.max_incoming_connections(Some(3))
					.max_outgoing_connections(Some(2)),
			)
			.build();
		// The connection limit is agnostic of the underlying transports.
		manager.register_transport(SupportedTransport::Tcp, Box::new(DummyTransport::new()));

		let peer = PeerId::random();
		let second_peer = PeerId::random();
		let third_peer = PeerId::random();

		// Setup addresses.
		let (first_addr, first_connection_id) = setup_dial_addr(peer, 0);
		let (second_addr, second_connection_id) = setup_dial_addr(second_peer, 1);
		let (third_addr, third_connection_id) = setup_dial_addr(third_peer, 2);

		// First dial.
		manager.dial_address(first_addr.clone()).await.unwrap();

		// Second dial.
		manager.dial_address(second_addr.clone()).await.unwrap();

		// Third dial, we have a limit on 2 outbound connections.
		manager.dial_address(third_addr.clone()).await.unwrap();

		let result = manager
			.on_connection_established(
				peer,
				&Endpoint::dialer(first_addr.clone(), first_connection_id),
			)
			.unwrap();

		assert_eq!(result, ConnectionEstablishedResult::Accept);

		let result = manager
			.on_connection_established(
				second_peer,
				&Endpoint::dialer(second_addr.clone(), second_connection_id),
			)
			.unwrap();
		assert_eq!(result, ConnectionEstablishedResult::Accept);

		// We have reached the limit now.
		let result = manager
			.on_connection_established(
				third_peer,
				&Endpoint::dialer(third_addr.clone(), third_connection_id),
			)
			.unwrap();
		assert_eq!(result, ConnectionEstablishedResult::Reject);

		// While we have 2 outbound connections active, any dials will fail immediately.
		// We cannot perform this check for the non negotiated inbound connections yet,
		// since the transport will eagerly accept and negotiate them. This requires
		// a refactor into the transport manager, to not waste resources on
		// negotiating connections that will be rejected.
		let disconnected_peer = PeerId::random();
		manager
			.add_known_address(disconnected_peer, std::iter::once(tcp_address(disconnected_peer)));
		let result = manager.dial(disconnected_peer).await.unwrap_err();
		assert!(std::matches!(
			result,
			Error::ConnectionLimit(limits::ConnectionLimitsError::MaxOutgoingConnectionsExceeded)
		));
		// A connected peer needs no new connection, so the limit does not apply to it.
		assert!(std::matches!(manager.dial(peer).await, Err(Error::AlreadyConnected)));
		let result = manager.dial_address(first_addr.clone()).await.unwrap_err();
		assert!(std::matches!(
			result,
			Error::ConnectionLimit(limits::ConnectionLimitsError::MaxOutgoingConnectionsExceeded)
		));

		// Close one connection.
		assert!(manager.on_connection_closed(peer, first_connection_id).is_some());
		// We can now dial again.
		manager.dial_address(first_addr.clone()).await.unwrap();

		let result = manager
			.on_connection_established(peer, &Endpoint::dialer(first_addr, first_connection_id))
			.unwrap();
		assert_eq!(result, ConnectionEstablishedResult::Accept);
	}

	#[tokio::test]
	async fn reject_unknown_secondary_connections_with_different_connection_ids() {
		let _ = tracing_subscriber::fmt()
			.with_env_filter(tracing_subscriber::EnvFilter::from_default_env())
			.try_init();

		let mut manager = TransportManagerBuilder::new().build();
		manager.register_transport(SupportedTransport::Tcp, Box::new(DummyTransport::new()));

		// Random peer ID.
		let peer = PeerId::random();
		let (first_addr, _first_connection_id) = setup_dial_addr(peer, 0);
		let second_connection_id = ConnectionId::from(1);
		let different_connection_id = ConnectionId::from(2);

		// Setup a connected peer with a dial record active.
		{
			let mut peers = manager.peers.write();

			let state = PeerState::Connected {
				record: ConnectionRecord::new(peer, first_addr.clone(), ConnectionId::from(0)),
				secondary: Some(SecondaryOrDialing::Dialing(ConnectionRecord::new(
					peer,
					first_addr.clone(),
					second_connection_id,
				))),
			};

			let peer_context = PeerContext {
				state,
				addresses: AddressStore::from_iter(vec![first_addr.clone()].into_iter()),
				pinned: false,
			};

			peers.insert(peer, peer_context);
		}

		// Establish a connection, however the connection ID is different.
		let result = manager
			.on_connection_established(
				peer,
				&Endpoint::dialer(first_addr.clone(), different_connection_id),
			)
			.unwrap();
		assert_eq!(result, ConnectionEstablishedResult::Reject);
	}

	#[tokio::test]
	async fn guard_against_secondary_connections_with_different_connection_ids() {
		// This is the repro case for https://github.com/paritytech/litep2p/issues/172.
		let _ = tracing_subscriber::fmt()
			.with_env_filter(tracing_subscriber::EnvFilter::from_default_env())
			.try_init();

		let mut manager = TransportManagerBuilder::new().build();
		manager.register_transport(SupportedTransport::Tcp, Box::new(DummyTransport::new()));

		// Random peer ID.
		let peer = PeerId::random();

		let setup_dial_addr = |connection_id: u16| {
			let dial_address = Multiaddr::empty()
				.with(Protocol::Ip4(Ipv4Addr::new(127, 0, 0, 1)))
				.with(Protocol::Tcp(8888 + connection_id))
				.with(Protocol::P2p(peer.into()));
			let connection_id = ConnectionId::from(connection_id as usize);

			(dial_address, connection_id)
		};

		// Setup addresses.
		let (first_addr, first_connection_id) = setup_dial_addr(0);
		let (second_addr, _second_connection_id) = setup_dial_addr(1);
		let (remote_addr, remote_connection_id) = setup_dial_addr(2);

		// Step 1. Dialing state to peer.
		manager.dial_address(first_addr.clone()).await.unwrap();
		{
			let peers = manager.peers.read();
			let peer_context = peers.get(&peer).unwrap();
			match &peer_context.state {
				PeerState::Dialing { dial_record } => {
					assert_eq!(dial_record.address, first_addr);
				},
				state => panic!("invalid state: {state:?}"),
			}
		}

		// Step 2. Connection established by the remote peer.
		let result = manager
			.on_connection_established(
				peer,
				&Endpoint::listener(remote_addr.clone(), remote_connection_id),
			)
			.unwrap();
		assert_eq!(result, ConnectionEstablishedResult::Accept);
		{
			let peers = manager.peers.read();
			let peer_context = peers.get(&peer).unwrap();
			match &peer_context.state {
				PeerState::Connected {
					record,
					secondary: Some(SecondaryOrDialing::Dialing(dial_record)),
				} => {
					assert_eq!(record.address, remote_addr);
					assert_eq!(record.connection_id, remote_connection_id);

					assert_eq!(dial_record.address, first_addr);
					assert_eq!(dial_record.connection_id, first_connection_id)
				},
				state => panic!("invalid state: {state:?}"),
			}
		}

		// Step 3. The peer disconnects while we have a dialing in flight.
		let event = manager.on_connection_closed(peer, remote_connection_id).unwrap();
		match event {
			TransportEvent::ConnectionClosed {
				peer: event_peer,
				connection_id: event_connection_id,
			} => {
				assert_eq!(peer, event_peer);
				assert_eq!(event_connection_id, remote_connection_id);
			},
			event => panic!("invalid event: {event:?}"),
		}
		{
			let peers = manager.peers.read();
			let peer_context = peers.get(&peer).unwrap();
			match &peer_context.state {
				PeerState::Disconnected { dial_record } => {
					let dial_record = dial_record.as_ref().unwrap();
					assert_eq!(dial_record.address, first_addr);
					assert_eq!(dial_record.connection_id, first_connection_id);
				},
				state => panic!("invalid state: {state:?}"),
			}
		}

		// Step 4. Dial by the second address and expect to not overwrite the state.
		manager.dial_address(second_addr.clone()).await.unwrap();
		// The state remains unchanged since we already have a dialing in flight.
		{
			let peers = manager.peers.read();
			let peer_context = peers.get(&peer).unwrap();
			match &peer_context.state {
				PeerState::Disconnected { dial_record } => {
					let dial_record = dial_record.as_ref().unwrap();
					assert_eq!(dial_record.address, first_addr);
					assert_eq!(dial_record.connection_id, first_connection_id);
				},
				state => panic!("invalid state: {state:?}"),
			}
		}

		// Step 5. Remote peer reconnects again.
		let result = manager
			.on_connection_established(
				peer,
				&Endpoint::listener(remote_addr.clone(), remote_connection_id),
			)
			.unwrap();
		assert_eq!(result, ConnectionEstablishedResult::Accept);
		{
			let peers = manager.peers.read();
			let peer_context = peers.get(&peer).unwrap();
			match &peer_context.state {
				PeerState::Connected {
					record,
					secondary: Some(SecondaryOrDialing::Dialing(dial_record)),
				} => {
					assert_eq!(record.address, remote_addr);
					assert_eq!(record.connection_id, remote_connection_id);

					// We have not overwritten the first dial record in step 4.
					assert_eq!(dial_record.address, first_addr);
					assert_eq!(dial_record.connection_id, first_connection_id);
				},
				state => panic!("invalid state: {state:?}"),
			}
		}

		// Step 6. First dial responds.
		let result = manager
			.on_connection_established(
				peer,
				&Endpoint::dialer(first_addr.clone(), first_connection_id),
			)
			.unwrap();
		assert_eq!(result, ConnectionEstablishedResult::Accept);
	}

	#[tokio::test]
	async fn persist_dial_addresses() {
		let _ = tracing_subscriber::fmt()
			.with_env_filter(tracing_subscriber::EnvFilter::from_default_env())
			.try_init();

		let mut manager = TransportManagerBuilder::new().build();
		let peer = PeerId::random();
		let dial_address = Multiaddr::empty()
			.with(Protocol::Ip4(Ipv4Addr::new(127, 0, 0, 1)))
			.with(Protocol::Tcp(8888))
			.with(Protocol::P2p(peer.into()));

		let connection_id = ConnectionId::from(0);
		let transport = Box::new({
			let mut transport = DummyTransport::new();
			transport.inject_event(TransportEvent::ConnectionEstablished {
				peer,
				endpoint: Endpoint::listener(dial_address.clone(), connection_id),
			});
			transport
		});
		manager.register_transport(SupportedTransport::Tcp, transport);

		// First dial attempt.
		manager.dial_address(dial_address.clone()).await.unwrap();
		// check the state of the peer.
		{
			let peers = manager.peers.read();
			let peer_context = peers.get(&peer).unwrap();
			match &peer_context.state {
				PeerState::Dialing { dial_record } => {
					assert_eq!(dial_record.address, dial_address);
				},
				state => panic!("invalid state: {state:?}"),
			}

			// The address is saved for future dials.
			assert_eq!(peer_context.addresses.addresses.get(&dial_address).unwrap().score(), 0);
		}

		let second_address = Multiaddr::empty()
			.with(Protocol::Ip4(Ipv4Addr::new(127, 0, 0, 1)))
			.with(Protocol::Tcp(8889))
			.with(Protocol::P2p(peer.into()));

		// Second dial attempt with different address.
		manager.dial_address(second_address.clone()).await.unwrap();
		// check the state of the peer.
		{
			let peers = manager.peers.read();
			let peer_context = peers.get(&peer).unwrap();
			match &peer_context.state {
				// Must still be dialing the first address.
				PeerState::Dialing { dial_record } => {
					assert_eq!(dial_record.address, dial_address);
				},
				state => panic!("invalid state: {state:?}"),
			}

			// The address is still saved, even if a second dial is not initiated.
			assert_eq!(peer_context.addresses.addresses.get(&dial_address).unwrap().score(), 0);
			assert_eq!(peer_context.addresses.addresses.get(&second_address).unwrap().score(), 0);
		}
	}

	#[cfg(feature = "websocket")]
	#[tokio::test]
	async fn opening_errors_are_reported() {
		let _ = tracing_subscriber::fmt()
			.with_env_filter(tracing_subscriber::EnvFilter::from_default_env())
			.try_init();

		let mut manager = TransportManagerBuilder::new().build();
		let peer = PeerId::random();
		let connection_id = ConnectionId::from(0);

		// Setup TCP transport.
		let dial_address_tcp = Multiaddr::empty()
			.with(Protocol::Ip4(Ipv4Addr::new(127, 0, 0, 1)))
			.with(Protocol::Tcp(8888))
			.with(Protocol::P2p(peer.into()));
		let transport = Box::new({
			let mut transport = DummyTransport::new();
			transport.inject_event(TransportEvent::OpenFailure {
				connection_id,
				errors: vec![(dial_address_tcp.clone(), DialError::Timeout)],
			});
			transport
		});
		manager.register_transport(SupportedTransport::Tcp, transport);
		manager.add_known_address(
			peer,
			vec![Multiaddr::empty()
				.with(Protocol::Ip4(Ipv4Addr::new(192, 168, 1, 5)))
				.with(Protocol::Tcp(8888))
				.with(Protocol::P2p(peer.into()))]
			.into_iter(),
		);

		// Setup WebSockets transport.
		let dial_address_ws = Multiaddr::empty()
			.with(Protocol::Ip4(Ipv4Addr::new(127, 0, 0, 1)))
			.with(Protocol::Tcp(8889))
			.with(Protocol::Ws(Cow::Borrowed("/")))
			.with(Protocol::P2p(peer.into()));

		let transport = Box::new({
			let mut transport = DummyTransport::new();
			transport.inject_event(TransportEvent::OpenFailure {
				connection_id,
				errors: vec![(dial_address_ws.clone(), DialError::Timeout)],
			});
			transport
		});
		manager.register_transport(SupportedTransport::WebSocket, transport);
		manager.add_known_address(
			peer,
			vec![Multiaddr::empty()
				.with(Protocol::Ip4(Ipv4Addr::new(192, 168, 1, 5)))
				.with(Protocol::Tcp(8889))
				.with(Protocol::Ws(Cow::Borrowed("/")))
				.with(Protocol::P2p(peer.into()))]
			.into_iter(),
		);

		// Dial the peer on both transports.
		assert!(manager.dial(peer).await.is_ok());
		assert!(!manager.pending_connections.is_empty());

		{
			let peers = manager.peers.read();

			match peers.get(&peer) {
				Some(PeerContext { state: PeerState::Opening { .. }, .. }) => {},
				state => panic!("invalid state for peer: {state:?}"),
			}
		}

		match manager.next().await.unwrap() {
			TransportEvent::OpenFailure { connection_id, errors } => {
				assert_eq!(connection_id, ConnectionId::from(0));
				assert_eq!(errors.len(), 2);
				let tcp = errors.iter().find(|(addr, _)| addr == &dial_address_tcp).unwrap();
				assert!(std::matches!(tcp.1, DialError::Timeout));

				let ws = errors.iter().find(|(addr, _)| addr == &dial_address_ws).unwrap();
				assert!(std::matches!(ws.1, DialError::Timeout));
			},
			event => panic!("invalid event: {event:?}"),
		}
		assert!(manager.pending_connections.is_empty());
		assert!(manager.opening_errors.is_empty());
	}
}
