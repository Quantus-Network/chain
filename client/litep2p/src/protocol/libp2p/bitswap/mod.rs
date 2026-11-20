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

//! [`/ipfs/bitswap/1.2.0`](https://github.com/ipfs/specs/blob/main/BITSWAP.md) implementation.

use crate::{
	error::{Error, ImmediateDialError, SubstreamError},
	protocol::{Direction, TransportEvent, TransportService},
	substream::Substream,
	types::{
		multihash::{Code, MultihashDigest},
		SubstreamId,
	},
	PeerId,
};

use bytes::Bytes;
use cid::{Cid, Version};
use prost::Message;
use tokio::sync::mpsc::{Receiver, Sender};
use tokio_stream::{StreamExt, StreamMap};

pub use config::Config;
pub use handle::{BitswapCommand, BitswapEvent, BitswapHandle, ResponseType};
pub use schema::bitswap::{wantlist::WantType, BlockPresenceType};
use std::{
	collections::{hash_map::Entry, vec_deque::Drain, HashMap, HashSet, VecDeque},
	time::Duration,
};

mod config;
mod handle;

mod schema {
	pub(super) mod bitswap {
		include!(concat!(env!("OUT_DIR"), "/bitswap.rs"));
	}
}

/// Log target for the file.
const LOG_TARGET: &str = "litep2p::ipfs::bitswap";

/// Write timeout for outbound messages.
const WRITE_TIMEOUT: Duration = Duration::from_secs(15);

/// Maximum number of actions queued for a peer while its outbound substream is being opened.
///
/// Further actions are dropped, so that a peer cannot take up memory without limit by sending
/// requests while it keeps the substream from opening.
const MAX_PENDING_ACTIONS: usize = 16;

/// Bitswap metadata.
#[derive(Debug)]
struct Prefix {
	/// CID version.
	version: Version,

	/// CID codec.
	codec: u64,

	/// CID multihash type.
	multihash_type: u64,

	/// CID multihash length.
	multihash_len: u8,
}

impl Prefix {
	/// Convert the prefix to encoded bytes.
	pub fn to_bytes(&self) -> Vec<u8> {
		let mut res = Vec::with_capacity(4 * 10);

		let mut buf = unsigned_varint::encode::u64_buffer();
		let version = unsigned_varint::encode::u64(self.version.into(), &mut buf);
		res.extend_from_slice(version);

		let mut buf = unsigned_varint::encode::u64_buffer();
		let codec = unsigned_varint::encode::u64(self.codec, &mut buf);
		res.extend_from_slice(codec);

		let mut buf = unsigned_varint::encode::u64_buffer();
		let multihash_type = unsigned_varint::encode::u64(self.multihash_type, &mut buf);
		res.extend_from_slice(multihash_type);

		let mut buf = unsigned_varint::encode::u64_buffer();
		let multihash_len = unsigned_varint::encode::u64(self.multihash_len as u64, &mut buf);
		res.extend_from_slice(multihash_len);
		res
	}

	/// Parse byte representation of prefix.
	pub fn from_bytes(prefix_bytes: &[u8]) -> Option<Prefix> {
		let (version, rest) = unsigned_varint::decode::u64(prefix_bytes).ok()?;
		let (codec, rest) = unsigned_varint::decode::u64(rest).ok()?;
		let (multihash_type, rest) = unsigned_varint::decode::u64(rest).ok()?;
		let (multihash_len, rest) = unsigned_varint::decode::u64(rest).ok()?;
		if !rest.is_empty() {
			return None;
		}

		let version = Version::try_from(version).ok()?;
		let multihash_len = u8::try_from(multihash_len).ok()?;

		Some(Prefix { version, codec, multihash_type, multihash_len })
	}
}

/// Action to perform when substream is opened.
#[derive(Debug)]
enum SubstreamAction {
	/// Send a request.
	SendRequest(Vec<(Cid, WantType)>),
	/// Send a response.
	SendResponse(Vec<ResponseType>),
}

/// Bitswap protocol.
pub(crate) struct Bitswap {
	// Connection service.
	service: TransportService,

	/// TX channel for sending events to the user protocol.
	event_tx: Sender<BitswapEvent>,

	/// RX channel for receiving commands from `BitswapHandle`.
	cmd_rx: Receiver<BitswapCommand>,

	/// Pending outbound actions.
	///
	/// A peer has an entry only while a dial ([`Self::pending_dials`]) or an outbound substream
	/// ([`Self::pending_substreams`]) is pending for it.
	pending_outbound: HashMap<PeerId, Vec<SubstreamAction>>,

	/// Inbound substreams.
	inbound: StreamMap<PeerId, Substream>,

	/// Outbound substreams.
	outbound: HashMap<PeerId, Substream>,

	/// Peers waiting for dial.
	pending_dials: HashSet<PeerId>,

	/// Outbound substreams that are being opened.
	pending_substreams: HashMap<SubstreamId, PeerId>,
}

impl Bitswap {
	/// Create new [`Bitswap`] protocol.
	pub(crate) fn new(service: TransportService, config: Config) -> Self {
		Self {
			service,
			cmd_rx: config.cmd_rx,
			event_tx: config.event_tx,
			pending_outbound: HashMap::new(),
			inbound: StreamMap::new(),
			outbound: HashMap::new(),
			pending_dials: HashSet::new(),
			pending_substreams: HashMap::new(),
		}
	}

	/// Substream opened to remote peer.
	fn on_inbound_substream(&mut self, peer: PeerId, substream: Substream) {
		tracing::debug!(target: LOG_TARGET, ?peer, "handle inbound substream");

		if self.inbound.insert(peer, substream).is_some() {
			// Only one inbound substream per peer is allowed in order to constrain resources.
			tracing::debug!(
				target: LOG_TARGET,
				?peer,
				"dropping inbound substream as remote opened a new one",
			);
		}
	}

	/// Message received from remote peer.
	fn on_message_received(&mut self, peer: PeerId, message: bytes::BytesMut) -> Result<(), Error> {
		tracing::trace!(target: LOG_TARGET, ?peer, "handle inbound message");

		let message = schema::bitswap::Message::decode(message)?;

		// Check if this is a request (has wantlist with entries).
		if let Some(wantlist) = &message.wantlist {
			if !wantlist.entries.is_empty() {
				let cids = wantlist
					.entries
					.iter()
					.filter_map(|entry| {
						let cid = Cid::read_bytes(entry.block.as_slice()).ok()?;

						let want_type = match entry.want_type {
							0 => WantType::Block,
							1 => WantType::Have,
							_ => return None,
						};

						Some((cid, want_type))
					})
					.collect::<Vec<_>>();

				if !cids.is_empty() {
					self.emit(peer, BitswapEvent::Request { peer, cids });
				}
			}
		}

		// Check if this is a response (has payload or block presences).
		if !message.payload.is_empty() || !message.block_presences.is_empty() {
			let mut responses = Vec::new();

			// Process payload (blocks).
			for block in message.payload {
				let Some(Prefix { version, codec, multihash_type, multihash_len: _ }) =
					Prefix::from_bytes(&block.prefix)
				else {
					tracing::trace!(target: LOG_TARGET, ?peer, "invalid CID prefix received");
					continue;
				};

				// Create multihash from the block data.
				let Ok(code) = Code::try_from(multihash_type) else {
					tracing::trace!(
						target: LOG_TARGET,
						?peer,
						multihash_type,
						"usupported multihash type",
					);
					continue;
				};

				let multihash = code.digest(&block.data);

				// We need to convert multihash to version supported by `cid` crate.
				let Ok(multihash) =
					cid::multihash::Multihash::wrap(multihash.code(), multihash.digest())
				else {
					tracing::trace!(
						target: LOG_TARGET,
						?peer,
						multihash_type,
						"multihash size > 64 unsupported",
					);
					continue;
				};

				match Cid::new(version, codec, multihash) {
					Ok(cid) => responses.push(ResponseType::Block { cid, block: block.data }),
					Err(error) => tracing::trace!(
						target: LOG_TARGET,
						?peer,
						?error,
						"invalid CID received",
					),
				}
			}

			// Process block presences.
			for presence in message.block_presences {
				if let Ok(cid) = Cid::read_bytes(&presence.cid[..]) {
					let presence_type = match presence.r#type {
						0 => BlockPresenceType::Have,
						1 => BlockPresenceType::DontHave,
						_ => continue,
					};

					responses.push(ResponseType::Presence { cid, presence: presence_type });
				}
			}

			if !responses.is_empty() {
				self.emit(peer, BitswapEvent::Response { peer, responses });
			}
		}

		Ok(())
	}

	/// Hand `event` to the user without waiting for room in the channel.
	///
	/// The event loop below is the only thing polling the inbound substreams, and with
	/// them the partial-frame deadlines that bound the memory a stalled peer can hold.
	/// Blocking it on a slow user would suspend those deadlines for every peer, so a
	/// full channel drops the event instead; Bitswap is best effort and the peer can ask
	/// again.
	fn emit(&self, peer: PeerId, event: BitswapEvent) {
		if let Err(error) = self.event_tx.try_send(event) {
			tracing::debug!(
				target: LOG_TARGET,
				?peer,
				?error,
				"user is not keeping up with bitswap events, dropping event",
			);
		}
	}

	/// Handle opened outbound substream.
	async fn on_outbound_substream(
		&mut self,
		peer: PeerId,
		substream_id: SubstreamId,
		mut substream: Substream,
	) {
		self.pending_substreams.remove(&substream_id);

		let Some(actions) = self.pending_outbound.remove(&peer) else {
			tracing::warn!(target: LOG_TARGET, ?peer, ?substream_id, "pending outbound entry doesn't exist");
			return;
		};

		tracing::trace!(target: LOG_TARGET, ?peer, "handle outbound substream");

		for action in actions {
			match action {
				SubstreamAction::SendRequest(cids) => {
					if let Err(error) = send_request(&mut substream, cids).await {
						// Drop the substream and all actions in case of sending error.
						tracing::debug!(target: LOG_TARGET, ?peer, ?error, "bitswap request failed");
						return;
					}
				},
				SubstreamAction::SendResponse(entries) => {
					if let Err(error) = send_response(&mut substream, entries).await {
						// Drop the substream and all actions in case of sending error.
						tracing::debug!(target: LOG_TARGET, ?peer, ?error, "bitswap response failed");
						return;
					}
				},
			}
		}

		self.outbound.insert(peer, substream);
	}

	/// Handle connection established event.
	fn on_connection_established(&mut self, peer: PeerId) {
		// If we have pending actions for this peer, open a substream.
		if self.pending_dials.remove(&peer) {
			tracing::trace!(
				target: LOG_TARGET,
				?peer,
				"open substream after connection established",
			);

			if let Err(error) = self.open_substream(peer) {
				tracing::debug!(
					target: LOG_TARGET,
					?peer,
					?error,
					"failed to open substream after connection established",
				);
				// Drop all pending actions; they are not going to be handled anyway, and we need
				// the entry to be empty to properly open subsequent substreams.
				self.pending_outbound.remove(&peer);
			}
		}
	}

	/// Handle connection closed event.
	fn on_connection_closed(&mut self, peer: PeerId) {
		self.outbound.remove(&peer);
		// The transport does not report the substreams that were still opening on the connection.
		self.pending_substreams.retain(|_, pending_peer| pending_peer != &peer);

		// A dial started after the connection broke reports its own outcome.
		if !self.pending_dials.contains(&peer) {
			self.pending_outbound.remove(&peer);
		}
	}

	/// Handle dial failure.
	fn on_dial_failure(&mut self, peer: PeerId) {
		// Dial failures are reported for dials that other protocols started as well.
		if self.pending_dials.remove(&peer) {
			tracing::debug!(target: LOG_TARGET, ?peer, "failed to dial peer");
			self.pending_outbound.remove(&peer);
		}
	}

	/// Handle failure to open an outbound substream.
	fn on_substream_open_failure(&mut self, substream_id: SubstreamId, error: SubstreamError) {
		if let Some(peer) = self.pending_substreams.remove(&substream_id) {
			tracing::debug!(target: LOG_TARGET, ?peer, ?substream_id, ?error, "failed to open substream");
			self.pending_outbound.remove(&peer);
		}
	}

	/// Start opening an outbound substream to `peer`.
	fn open_substream(&mut self, peer: PeerId) -> Result<(), SubstreamError> {
		let substream_id = self.service.open_substream(peer)?;
		self.pending_substreams.insert(substream_id, peer);

		Ok(())
	}

	/// Open substream or dial a peer.
	fn open_substream_or_dial(&mut self, peer: PeerId) {
		tracing::trace!(target: LOG_TARGET, ?peer, "open substream");

		if let Err(error) = self.open_substream(peer) {
			tracing::trace!(
				target: LOG_TARGET,
				?peer,
				?error,
				"failed to open substream, dialing peer",
			);

			// Failed to open substream, try to dial the peer.
			match self.service.dial(&peer) {
				Ok(()) => {
					// Store the peer to open a substream once it is connected.
					self.pending_dials.insert(peer);
				},
				Err(ImmediateDialError::AlreadyConnected) => {
					// By the time we tried to dial peer, it got connected.
					if let Err(error) = self.open_substream(peer) {
						tracing::trace!(
							target: LOG_TARGET,
							?peer,
							?error,
							"failed to open substream for a second time",
						);
						self.pending_outbound.remove(&peer);
					}
				},
				Err(error) => {
					tracing::debug!(target: LOG_TARGET, ?peer, ?error, "failed to dial peer");
					self.pending_outbound.remove(&peer);
				},
			}
		}
	}

	/// Queue `action` until an outbound substream to `peer` is open, opening one if needed.
	fn queue_action(&mut self, peer: PeerId, action: SubstreamAction) {
		let pending_actions = self.pending_outbound.entry(peer).or_default();
		// If we inserted the default empty entry above, this means no substream was requested
		// for a previous action. We will request a substream in this case below.
		let no_substream_pending = pending_actions.is_empty();

		if pending_actions.len() >= MAX_PENDING_ACTIONS {
			tracing::debug!(target: LOG_TARGET, ?peer, "too many pending actions, dropping action");
			return;
		}

		pending_actions.push(action);

		if no_substream_pending {
			self.open_substream_or_dial(peer);
		}
	}

	/// Handle bitswap request.
	async fn on_bitswap_request(&mut self, peer: PeerId, cids: Vec<(Cid, WantType)>) {
		// Try to send request over existing substream first.
		if let Entry::Occupied(mut entry) = self.outbound.entry(peer) {
			if send_request(entry.get_mut(), cids.clone()).await.is_ok() {
				return;
			} else {
				tracing::debug!(
					target: LOG_TARGET,
					?peer,
					"failed to send request over existing substream",
				);
				entry.remove();
			}
		}

		self.queue_action(peer, SubstreamAction::SendRequest(cids));
	}

	/// Handle bitswap response.
	async fn on_bitswap_response(&mut self, peer: PeerId, responses: Vec<ResponseType>) {
		// Try to send response over existing substream first.
		if let Entry::Occupied(mut entry) = self.outbound.entry(peer) {
			if send_response(entry.get_mut(), responses.clone()).await.is_ok() {
				return;
			} else {
				tracing::debug!(
					target: LOG_TARGET,
					?peer,
					"failed to send response over existing substream",
				);
				entry.remove();
			}
		}

		self.queue_action(peer, SubstreamAction::SendResponse(responses));
	}

	/// Handle event from the transport.
	async fn on_transport_event(&mut self, event: TransportEvent) {
		match event {
			TransportEvent::ConnectionEstablished { peer, .. } =>
				self.on_connection_established(peer),
			TransportEvent::ConnectionClosed { peer } => self.on_connection_closed(peer),
			TransportEvent::DialFailure { peer, .. } => self.on_dial_failure(peer),
			TransportEvent::SubstreamOpened { peer, substream, direction, .. } => match direction {
				Direction::Inbound => self.on_inbound_substream(peer, substream),
				Direction::Outbound(substream_id) =>
					self.on_outbound_substream(peer, substream_id, substream).await,
			},
			TransportEvent::SubstreamOpenFailure { substream, error } =>
				self.on_substream_open_failure(substream, error),
		}
	}

	/// Start [`Bitswap`] event loop.
	pub async fn run(mut self) {
		tracing::debug!(target: LOG_TARGET, "starting bitswap event loop");

		loop {
			tokio::select! {
				event = self.service.next() => match event {
					Some(event) => self.on_transport_event(event).await,
					None => return,
				},
				command = self.cmd_rx.recv() => match command {
					Some(BitswapCommand::SendRequest { peer, cids }) => {
						self.on_bitswap_request(peer, cids).await;
					}
					Some(BitswapCommand::SendResponse { peer, responses }) => {
						self.on_bitswap_response(peer, responses).await;
					}
					None => return,
				},
				Some((peer, message)) = self.inbound.next(), if !self.inbound.is_empty() => {
					match message {
						Ok(message) => if let Err(e) = self.on_message_received(peer, message) {
							tracing::trace!(
								target: LOG_TARGET,
								?peer,
								?e,
								"error handling inbound message, dropping substream",
							);
							self.inbound.remove(&peer);
						},
						Err(e) => {
							tracing::trace!(
								target: LOG_TARGET,
								?peer,
								?e,
								"inbound substream closed",
							);
							self.inbound.remove(&peer);
						},
					}
				}
			}
		}
	}
}

async fn send_request(substream: &mut Substream, cids: Vec<(Cid, WantType)>) -> Result<(), Error> {
	let request = schema::bitswap::Message {
		wantlist: Some(schema::bitswap::Wantlist {
			entries: cids
				.into_iter()
				.map(|(cid, want_type)| schema::bitswap::wantlist::Entry {
					block: cid.to_bytes(),
					priority: 1,
					cancel: false,
					want_type: want_type as i32,
					send_dont_have: false,
				})
				.collect(),
			full: false,
		}),
		..Default::default()
	};

	let message = request.encode_to_vec().into();
	match tokio::time::timeout(WRITE_TIMEOUT, substream.send_framed(message)).await {
		Err(_) => Err(Error::Timeout),
		Ok(Err(e)) => Err(Error::SubstreamError(e)),
		Ok(Ok(())) => Ok(()),
	}
}

async fn send_response(substream: &mut Substream, entries: Vec<ResponseType>) -> Result<(), Error> {
	// Send presences in a separate message to not deal with it when batching blocks below.
	if let Some((message, cid_count)) =
		presences_message(entries.iter().filter_map(|entry| match entry {
			ResponseType::Presence { cid, presence } => Some((*cid, *presence)),
			ResponseType::Block { .. } => None,
		})) {
		if message.len() <= config::MAX_MESSAGE_SIZE {
			tracing::trace!(
				target: LOG_TARGET,
				cid_count,
				"sending Bitswap presence message",
			);
			match tokio::time::timeout(WRITE_TIMEOUT, substream.send_framed(message)).await {
				Err(_) => return Err(Error::Timeout),
				Ok(Err(e)) => return Err(Error::SubstreamError(e)),
				Ok(Ok(())) => {},
			}
		} else {
			// This should never happen in practice, but log a warning if the presence message
			// exceeded [`config::MAX_MESSAGE_SIZE`].
			tracing::warn!(
				target: LOG_TARGET,
				size = message.len(),
				max_size = config::MAX_MESSAGE_SIZE,
				"outgoing Bitswap presence message exceeded max size",
			);
		}
	}

	// Send blocks in batches of up to [`config::MAX_BATCH_SIZE`] bytes.
	let mut blocks = entries
		.into_iter()
		.filter_map(|entry| match entry {
			ResponseType::Block { cid, block } => Some((cid, block)),
			ResponseType::Presence { .. } => None,
		})
		.collect::<VecDeque<_>>();

	while let Some(batch) = extract_next_batch(&mut blocks, config::MAX_BATCH_SIZE) {
		if let Some((message, block_count)) = blocks_message(batch) {
			if message.len() <= config::MAX_MESSAGE_SIZE {
				tracing::trace!(
					target: LOG_TARGET,
					block_count,
					"sending Bitswap blocks message",
				);
				match tokio::time::timeout(WRITE_TIMEOUT, substream.send_framed(message)).await {
					Err(_) => return Err(Error::Timeout),
					Ok(Err(e)) => return Err(Error::SubstreamError(e)),
					Ok(Ok(())) => {},
				}
			} else {
				// This should never happen in practice, but log a warning if the blocks message
				// exceeded [`config::MAX_MESSAGE_SIZE`].
				tracing::warn!(
					target: LOG_TARGET,
					size = message.len(),
					max_size = config::MAX_MESSAGE_SIZE,
					"outgoing Bitswap blocks message exceeded max size",
				);
			}
		}
	}

	Ok(())
}

fn presences_message(
	presences: impl IntoIterator<Item = (Cid, BlockPresenceType)>,
) -> Option<(Bytes, usize)> {
	let message = schema::bitswap::Message {
		// Set wantlist to not cause null pointer dereference in older versions of Kubo.
		wantlist: Some(Default::default()),
		block_presences: presences
			.into_iter()
			.map(|(cid, presence)| schema::bitswap::BlockPresence {
				cid: cid.to_bytes(),
				r#type: presence as i32,
			})
			.collect(),
		..Default::default()
	};

	let count = message.block_presences.len();

	(count > 0).then(|| (message.encode_to_vec().into(), count))
}

fn blocks_message(blocks: impl IntoIterator<Item = (Cid, Vec<u8>)>) -> Option<(Bytes, usize)> {
	let message = schema::bitswap::Message {
		// Set wantlist to not cause null pointer dereference in older versions of Kubo.
		wantlist: Some(Default::default()),
		payload: blocks
			.into_iter()
			.map(|(cid, block)| {
				let prefix = Prefix {
					version: cid.version(),
					codec: cid.codec(),
					multihash_type: cid.hash().code(),
					multihash_len: cid.hash().size(),
				}
				.to_bytes();

				schema::bitswap::Block { prefix, data: block }
			})
			.collect(),
		..Default::default()
	};

	let count = message.payload.len();

	(count > 0).then(|| (message.encode_to_vec().into(), count))
}

/// Extract a batch of blocks of no more than `max_size` from `blocks`.
/// Returns `None` if no more blocks are left.
fn extract_next_batch<'a>(
	blocks: &'a mut VecDeque<(Cid, Vec<u8>)>,
	max_batch_size: usize,
) -> Option<Drain<'a, (Cid, Vec<u8>)>> {
	// Get rid of oversized blocks to not stall the processing by not being able to queue them.
	loop {
		if let Some(block) = blocks.front() {
			if block.1.len() > max_batch_size {
				tracing::warn!(
					target: LOG_TARGET,
					cid = block.0.to_string(),
					size = block.1.len(),
					max_batch_size,
					"outgoing Bitswap block exceeded max batch size",
				);
				blocks.pop_front();
			} else {
				break;
			}
		} else {
			return None;
		}
	}

	// Determine how many blocks we can batch. Note that we can always batch at least one
	// block due to check above.
	let mut total_size = 0;
	let mut block_count = 0;

	for b in blocks.iter() {
		let next_block_size = b.1.len();
		if total_size + next_block_size > max_batch_size {
			break;
		}
		total_size += next_block_size;
		block_count += 1;
	}

	Some(blocks.drain(..block_count))
}

#[cfg(test)]
mod tests {
	use cid::multihash::Multihash;
	use multiaddr::{Multiaddr, Protocol};
	use tokio::sync::mpsc::channel;

	use super::*;
	use crate::{
		mock::substream::DummySubstream,
		protocol::{
			connection::ConnectionHandle, InnerTransportEvent, ProtocolCommand, SubstreamKeepAlive,
		},
		transport::{
			dummy::DummyTransport,
			manager::{SupportedTransport, TransportManager, TransportManagerBuilder},
			Endpoint, KEEP_ALIVE_TIMEOUT,
		},
		types::{protocol::ProtocolName, ConnectionId},
	};

	fn cid(block: &[u8]) -> Cid {
		let codec = 0x55;
		let multihash = Code::Sha2_256.digest(block);
		let multihash =
			Multihash::wrap(multihash.code(), multihash.digest()).expect("to be valid multihash");

		Cid::new_v1(codec, multihash)
	}

	fn make_bitswap() -> (Bitswap, TransportManager, Sender<InnerTransportEvent>) {
		let mut manager = TransportManagerBuilder::new().build();
		manager.register_transport(SupportedTransport::Tcp, Box::new(DummyTransport::new()));

		let (service, tx) = TransportService::new(
			PeerId::random(),
			ProtocolName::from(config::PROTOCOL_NAME),
			Vec::new(),
			std::sync::Arc::new(Default::default()),
			manager.transport_manager_handle(),
			KEEP_ALIVE_TIMEOUT,
			SubstreamKeepAlive::Yes,
		);
		let (config, _handle) = Config::new();

		(Bitswap::new(service, config), manager, tx)
	}

	/// Add a peer that [`Bitswap`] is able to dial.
	fn add_dialable_peer(manager: &mut TransportManager) -> PeerId {
		let peer = PeerId::random();
		let address = Multiaddr::empty()
			.with(Protocol::Ip4(std::net::Ipv4Addr::new(192, 168, 1, 173)))
			.with(Protocol::Tcp(8888))
			.with(Protocol::P2p(peer.into()));
		assert_eq!(manager.add_known_address(peer, std::iter::once(address)), 1);

		peer
	}

	/// Pass `event` to [`Bitswap`] the way its event loop receives it.
	async fn deliver(
		bitswap: &mut Bitswap,
		tx: &Sender<InnerTransportEvent>,
		event: InnerTransportEvent,
	) {
		tx.send(event).await.unwrap();
		let event = tokio::time::timeout(Duration::from_secs(10), bitswap.service.next())
			.await
			.expect("transport service to forward the event")
			.unwrap();
		bitswap.on_transport_event(event).await;
	}

	async fn connect(
		bitswap: &mut Bitswap,
		tx: &Sender<InnerTransportEvent>,
		peer: PeerId,
	) -> (ConnectionId, Receiver<ProtocolCommand>) {
		let (conn_tx, conn_rx) = channel(64);
		let connection = ConnectionId::new();

		deliver(
			bitswap,
			tx,
			InnerTransportEvent::ConnectionEstablished {
				peer,
				connection,
				endpoint: Endpoint::dialer(Multiaddr::empty(), connection),
				sender: ConnectionHandle::new(connection, conn_tx),
			},
		)
		.await;

		(connection, conn_rx)
	}

	/// Take the substream that [`Bitswap`] asked the connection to open.
	fn requested_substream(conn_rx: &mut Receiver<ProtocolCommand>) -> SubstreamId {
		match conn_rx.try_recv() {
			Ok(ProtocolCommand::OpenSubstream { substream_id, .. }) => substream_id,
			command => panic!("expected a request to open a substream, got {command:?}"),
		}
	}

	fn response() -> Vec<ResponseType> {
		vec![ResponseType::Presence { cid: cid(&[0x01]), presence: BlockPresenceType::DontHave }]
	}

	#[tokio::test]
	async fn rejected_dial_drops_actions() {
		let (mut bitswap, _manager, _tx) = make_bitswap();
		let peer = PeerId::random();

		bitswap.on_bitswap_response(peer, response()).await;

		assert!(bitswap.pending_dials.is_empty());
		assert!(bitswap.pending_outbound.is_empty());
	}

	#[tokio::test]
	async fn dial_failure_drops_actions() {
		let (mut bitswap, mut manager, tx) = make_bitswap();
		let peer = add_dialable_peer(&mut manager);

		bitswap.on_bitswap_response(peer, response()).await;
		assert!(bitswap.pending_dials.contains(&peer));
		assert_eq!(bitswap.pending_outbound[&peer].len(), 1);

		deliver(
			&mut bitswap,
			&tx,
			InnerTransportEvent::DialFailure { peer, addresses: Vec::new() },
		)
		.await;
		assert!(bitswap.pending_dials.is_empty());
		assert!(bitswap.pending_outbound.is_empty());

		// The next action dials again.
		bitswap.on_bitswap_response(peer, response()).await;
		assert!(bitswap.pending_dials.contains(&peer));
		assert_eq!(bitswap.pending_outbound[&peer].len(), 1);
	}

	#[tokio::test]
	async fn substream_open_failure_drops_actions() {
		let (mut bitswap, _manager, tx) = make_bitswap();
		let peer = PeerId::random();
		let (_connection, mut conn_rx) = connect(&mut bitswap, &tx, peer).await;

		bitswap.on_bitswap_response(peer, response()).await;
		let substream = requested_substream(&mut conn_rx);
		assert_eq!(bitswap.pending_outbound[&peer].len(), 1);

		// The failure of a dial that another protocol started leaves the substream pending.
		deliver(
			&mut bitswap,
			&tx,
			InnerTransportEvent::DialFailure { peer, addresses: Vec::new() },
		)
		.await;
		assert_eq!(bitswap.pending_outbound[&peer].len(), 1);

		deliver(
			&mut bitswap,
			&tx,
			InnerTransportEvent::SubstreamOpenFailure {
				substream,
				error: SubstreamError::ConnectionClosed,
			},
		)
		.await;
		assert!(bitswap.pending_substreams.is_empty());
		assert!(bitswap.pending_outbound.is_empty());

		// The next action opens a new substream.
		bitswap.on_bitswap_response(peer, response()).await;
		assert_ne!(requested_substream(&mut conn_rx), substream);
		assert_eq!(bitswap.pending_outbound[&peer].len(), 1);
	}

	#[tokio::test]
	async fn connection_closed_drops_peer_state() {
		let (mut bitswap, _manager, tx) = make_bitswap();

		let opening = PeerId::random();
		let (opening_connection, mut conn_rx) = connect(&mut bitswap, &tx, opening).await;
		bitswap.on_bitswap_response(opening, response()).await;
		requested_substream(&mut conn_rx);

		let open = PeerId::random();
		let (open_connection, _conn_rx) = connect(&mut bitswap, &tx, open).await;
		bitswap.outbound.insert(
			open,
			Substream::new_mock(open, SubstreamId::new(), Box::new(DummySubstream::new())),
		);

		for (peer, connection) in [(opening, opening_connection), (open, open_connection)] {
			deliver(&mut bitswap, &tx, InnerTransportEvent::ConnectionClosed { peer, connection })
				.await;
		}

		assert!(bitswap.pending_substreams.is_empty());
		assert!(bitswap.pending_outbound.is_empty());
		assert!(bitswap.outbound.is_empty());
	}

	#[tokio::test]
	async fn connection_closed_keeps_actions_waiting_for_dial() {
		let (mut bitswap, mut manager, tx) = make_bitswap();
		let peer = add_dialable_peer(&mut manager);

		// The connection breaks before `Bitswap` learns that it was closed.
		let (connection, conn_rx) = connect(&mut bitswap, &tx, peer).await;
		drop(conn_rx);

		bitswap.on_bitswap_response(peer, response()).await;
		assert!(bitswap.pending_dials.contains(&peer));

		deliver(&mut bitswap, &tx, InnerTransportEvent::ConnectionClosed { peer, connection })
			.await;
		assert_eq!(bitswap.pending_outbound[&peer].len(), 1);

		let (_connection, mut conn_rx) = connect(&mut bitswap, &tx, peer).await;
		requested_substream(&mut conn_rx);
		assert!(bitswap.pending_dials.is_empty());
		assert_eq!(bitswap.pending_outbound[&peer].len(), 1);
	}

	#[tokio::test]
	async fn pending_actions_are_bounded() {
		let (mut bitswap, _manager, tx) = make_bitswap();
		let peer = PeerId::random();
		let (_connection, mut conn_rx) = connect(&mut bitswap, &tx, peer).await;

		for _ in 0..MAX_PENDING_ACTIONS + 1 {
			bitswap.on_bitswap_response(peer, response()).await;
		}

		assert_eq!(bitswap.pending_outbound[&peer].len(), MAX_PENDING_ACTIONS);
		requested_substream(&mut conn_rx);
		assert!(conn_rx.try_recv().is_err());
	}

	#[test]
	fn extract_next_batch_fits_max_size() {
		let max_size = 100;

		let block1 = vec![0x01; 10];
		let block2 = vec![0x02; 10];
		let block3 = vec![0x03; 10];

		let blocks = vec![(cid(&block1), block1), (cid(&block2), block2), (cid(&block3), block3)];
		let mut blocks_deque = blocks.iter().cloned().collect::<VecDeque<_>>();

		let batch = extract_next_batch(&mut blocks_deque, max_size).unwrap();
		assert_eq!(batch.collect::<Vec<_>>(), blocks);

		assert!(extract_next_batch(&mut blocks_deque, max_size).is_none());
	}

	#[test]
	fn extract_next_batch_chunking_exact() {
		let max_size = 20;

		let block1 = vec![0x01; 10];
		let block2 = vec![0x02; 10];
		let block3 = vec![0x03; 10];

		let blocks = vec![
			(cid(&block1), block1.clone()),
			(cid(&block2), block2.clone()),
			(cid(&block3), block3.clone()),
		];
		let chunk1 = vec![(cid(&block1), block1.clone()), (cid(&block2), block2.clone())];
		let chunk2 = vec![(cid(&block3), block3.clone())];
		let mut blocks_deque = blocks.iter().cloned().collect::<VecDeque<_>>();

		let batch = extract_next_batch(&mut blocks_deque, max_size).unwrap();
		assert_eq!(batch.collect::<Vec<_>>(), chunk1);

		let batch = extract_next_batch(&mut blocks_deque, max_size).unwrap();
		assert_eq!(batch.collect::<Vec<_>>(), chunk2);

		assert!(extract_next_batch(&mut blocks_deque, max_size).is_none());
	}

	#[test]
	fn extract_next_batch_chunking_less_than() {
		let max_size = 20;

		let block1 = vec![0x01; 10];
		let block2 = vec![0x02; 9];
		let block3 = vec![0x03; 10];

		let blocks = vec![
			(cid(&block1), block1.clone()),
			(cid(&block2), block2.clone()),
			(cid(&block3), block3.clone()),
		];
		let chunk1 = vec![(cid(&block1), block1.clone()), (cid(&block2), block2.clone())];
		let chunk2 = vec![(cid(&block3), block3.clone())];
		let mut blocks_deque = blocks.iter().cloned().collect::<VecDeque<_>>();

		let batch = extract_next_batch(&mut blocks_deque, max_size).unwrap();
		assert_eq!(batch.collect::<Vec<_>>(), chunk1);

		let batch = extract_next_batch(&mut blocks_deque, max_size).unwrap();
		assert_eq!(batch.collect::<Vec<_>>(), chunk2);

		assert!(extract_next_batch(&mut blocks_deque, max_size).is_none());
	}

	#[test]
	fn extract_next_batch_oversized_blocks_discarded() {
		let max_size = 20;

		let block1 = vec![0x01; 10];
		let block2 = vec![0x02; 101];
		let block3 = vec![0x03; 10];

		let blocks = vec![
			(cid(&block1), block1.clone()),
			(cid(&block2), block2.clone()),
			(cid(&block3), block3.clone()),
		];
		let chunk1 = vec![(cid(&block1), block1.clone())];
		let chunk2 = vec![(cid(&block3), block3.clone())];
		let mut blocks_deque = blocks.iter().cloned().collect::<VecDeque<_>>();

		let batch = extract_next_batch(&mut blocks_deque, max_size).unwrap();
		assert_eq!(batch.collect::<Vec<_>>(), chunk1);

		let batch = extract_next_batch(&mut blocks_deque, max_size).unwrap();
		assert_eq!(batch.collect::<Vec<_>>(), chunk2);

		assert!(extract_next_batch(&mut blocks_deque, max_size).is_none());
	}

	/// A user that does not keep up with the events must not stall the event loop,
	/// which is the only thing polling the inbound substreams and their
	/// partial-frame deadlines: events that do not fit in the channel are dropped.
	#[tokio::test]
	async fn full_event_channel_drops_events_instead_of_blocking() {
		let (mut bitswap, _manager, _tx) = make_bitswap();
		let (event_tx, mut event_rx) = tokio::sync::mpsc::channel(1);
		bitswap.event_tx = event_tx;

		let peer = PeerId::random();
		let request = |block: &[u8]| {
			bytes::BytesMut::from(
				schema::bitswap::Message {
					wantlist: Some(schema::bitswap::Wantlist {
						entries: vec![schema::bitswap::wantlist::Entry {
							block: cid(block).to_bytes(),
							priority: 1,
							cancel: false,
							want_type: WantType::Block as i32,
							send_dont_have: false,
						}],
						full: false,
					}),
					..Default::default()
				}
				.encode_to_vec()
				.as_slice(),
			)
		};

		// The first request fills the channel; the second does not fit and would have
		// blocked the loop until the user read the first one.
		bitswap.on_message_received(peer, request(&[0x01])).unwrap();
		bitswap.on_message_received(peer, request(&[0x02])).unwrap();

		match event_rx.try_recv() {
			Ok(BitswapEvent::Request { peer: from, cids }) => {
				assert_eq!(from, peer);
				assert_eq!(cids, vec![(cid(&[0x01]), WantType::Block)]);
			},
			event => panic!("unexpected event: {event:?}"),
		}
		assert!(event_rx.try_recv().is_err());
	}
}
