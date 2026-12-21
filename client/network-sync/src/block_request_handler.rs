// Copyright (C) Parity Technologies (UK) Ltd.
// This file is part of Substrate.
// SPDX-License-Identifier: GPL-3.0-or-later WITH Classpath-exception-2.0

// Substrate is free software: you can redistribute it and/or modify
// it under the terms of the GNU General Public License as published by
// the Free Software Foundation, either version 3 of the License, or
// (at your option) any later version.

// Substrate is distributed in the hope that it will be useful,
// but WITHOUT ANY WARRANTY; without even the implied warranty of
// MERCHANTABILITY or FITNESS FOR A PARTICULAR PURPOSE. See the
// GNU General Public License for more details.

// You should have received a copy of the GNU General Public License
// along with Substrate. If not, see <https://www.gnu.org/licenses/>.

//! Helper for handling (i.e. answering) block requests from a remote peer via the
//! `crate::request_responses::RequestResponsesBehaviour`.

use crate::request_limits::SeenRequest as SeenRequestsValue;

use crate::{
	block_relay_protocol::{BlockDownloader, BlockRelayParams, BlockResponseError, BlockServer},
	schema::v1::{
		block_request::FromBlock as FromBlockSchema, BlockRequest as BlockRequestSchema,
		BlockResponse as BlockResponseSchema, BlockResponse, Direction,
	},
	service::network::NetworkServiceHandle,
	LOG_TARGET,
};

use codec::{Decode, DecodeAll, Encode};
use futures::{channel::oneshot, stream::StreamExt};
use log::debug;
use prost::Message;
use schnellru::{ByLength, LruMap};

use sc_client_api::BlockBackend;
use sc_network::{
	config::ProtocolId,
	request_responses::{IfDisconnected, IncomingRequest, OutgoingResponse, RequestFailure},
	service::traits::RequestResponseConfig,
	types::ProtocolName,
	NetworkBackend, MAX_RESPONSE_SIZE,
};
use sc_network_common::sync::message::{BlockAttributes, BlockData, BlockRequest, FromBlock};
use sc_network_types::PeerId;
use sp_blockchain::HeaderBackend;
use sp_runtime::{
	generic::BlockId,
	traits::{Block as BlockT, Header, One, Zero},
};

use std::{
	cmp::min,
	hash::{Hash, Hasher},
	sync::Arc,
	time::Instant,
};

/// Maximum blocks per response.
pub(crate) const MAX_BLOCKS_IN_RESPONSE: usize = 128;

/// Maximum SCALE-encoded size of a block header accepted from a peer.
///
/// Quantus headers encode to at most 244 bytes (four 32-byte hashes, a compact block number,
/// and a digest capped at 111 bytes). Checking this before decoding keeps a digest-heavy header
/// from expanding by an order of magnitude on the heap.
pub(crate) const MAX_ENCODED_HEADER_SIZE: usize = 512;

/// Maximum digest items in a block header accepted from a peer.
pub(crate) const MAX_HEADER_DIGEST_ITEMS: usize = 16;

/// Maximum extrinsics or indexed body entries in a single block accepted from a peer.
pub(crate) const MAX_EXTRINSICS_PER_BLOCK: usize = 16_384;

/// Maximum extrinsics or indexed body entries across one block response.
pub(crate) const MAX_EXTRINSICS_PER_RESPONSE: usize = 32_768;

mod rep {
	use sc_network::ReputationChange as Rep;

	/// Reputation change when a peer sent us the same request multiple times.
	pub const SAME_REQUEST: Rep = Rep::new(-(1 << 12), "Same block request multiple times");

	/// Reputation change when a peer sent us the same "small" request multiple times.
	pub const SAME_SMALL_REQUEST: Rep =
		Rep::new(-(1 << 10), "same small block request multiple times");
}

/// Generates a `RequestResponseProtocolConfig` for the block request protocol,
/// refusing incoming requests.
pub fn generate_protocol_config<
	Hash: AsRef<[u8]>,
	B: BlockT,
	N: NetworkBackend<B, <B as BlockT>::Hash>,
>(
	protocol_id: &ProtocolId,
	genesis_hash: Hash,
	fork_id: Option<&str>,
	inbound_queue: async_channel::Sender<IncomingRequest>,
) -> N::RequestResponseProtocolConfig {
	let timeout = crate::block_request_timeout();
	log::info!(target: LOG_TARGET, "📡 Block sync request timeout configured to {:?}", timeout);
	N::request_response_config(
		generate_protocol_name(genesis_hash, fork_id).into(),
		std::iter::once(generate_legacy_protocol_name(protocol_id).into()).collect(),
		1024 * 1024,
		MAX_RESPONSE_SIZE,
		timeout,
		Some(inbound_queue),
	)
}

/// Generate the block protocol name from the genesis hash and fork id.
fn generate_protocol_name<Hash: AsRef<[u8]>>(genesis_hash: Hash, fork_id: Option<&str>) -> String {
	let genesis_hash = genesis_hash.as_ref();
	if let Some(fork_id) = fork_id {
		format!("/{}/{}/sync/2", array_bytes::bytes2hex("", genesis_hash), fork_id)
	} else {
		format!("/{}/sync/2", array_bytes::bytes2hex("", genesis_hash))
	}
}

/// Generate the legacy block protocol name from chain specific protocol identifier.
fn generate_legacy_protocol_name(protocol_id: &ProtocolId) -> String {
	format!("/{}/sync/2", protocol_id.as_ref())
}

/// The key of [`BlockRequestHandler::seen_requests`].
#[derive(Eq, PartialEq, Clone)]
struct SeenRequestsKey<B: BlockT> {
	peer: PeerId,
	from: BlockId<B>,
	max_blocks: usize,
	direction: Direction,
	attributes: BlockAttributes,
	support_multiple_justifications: bool,
}

#[allow(clippy::derived_hash_with_manual_eq)]
impl<B: BlockT> Hash for SeenRequestsKey<B> {
	fn hash<H: Hasher>(&self, state: &mut H) {
		self.peer.hash(state);
		self.max_blocks.hash(state);
		self.direction.hash(state);
		self.attributes.hash(state);
		self.support_multiple_justifications.hash(state);
		match self.from {
			BlockId::Hash(h) => h.hash(state),
			BlockId::Number(n) => n.hash(state),
		}
	}
}

/// The full block server implementation of [`BlockServer`]. It handles
/// the incoming block requests from a remote peer.
pub struct BlockRequestHandler<B: BlockT, Client> {
	client: Arc<Client>,
	request_receiver: async_channel::Receiver<IncomingRequest>,
	/// Maps from request to number of times we have seen this request.
	///
	/// This is used to check if a peer is spamming us with the same request.
	seen_requests: LruMap<SeenRequestsKey<B>, SeenRequestsValue>,
}

impl<B, Client> BlockRequestHandler<B, Client>
where
	B: BlockT,
	Client: HeaderBackend<B> + BlockBackend<B> + Send + Sync + 'static,
{
	/// Create a new [`BlockRequestHandler`].
	pub fn new<N: NetworkBackend<B, <B as BlockT>::Hash>>(
		network: NetworkServiceHandle,
		protocol_id: &ProtocolId,
		fork_id: Option<&str>,
		client: Arc<Client>,
		num_peer_hint: usize,
	) -> BlockRelayParams<B, N> {
		// Reserve enough request slots for one request per peer when we are at the maximum
		// number of peers.
		let capacity = std::cmp::max(num_peer_hint, 1);
		let (tx, request_receiver) = async_channel::bounded(capacity);

		let protocol_config = generate_protocol_config::<_, B, N>(
			protocol_id,
			client
				.block_hash(0u32.into())
				.ok()
				.flatten()
				.expect("Genesis block exists; qed"),
			fork_id,
			tx,
		);

		let capacity = ByLength::new(num_peer_hint.max(1) as u32 * 2);
		let seen_requests = LruMap::new(capacity);

		BlockRelayParams {
			server: Box::new(Self { client, request_receiver, seen_requests }),
			downloader: Arc::new(FullBlockDownloader::new(
				protocol_config.protocol_name().clone(),
				network,
			)),
			request_response_config: protocol_config,
		}
	}

	/// Run [`BlockRequestHandler`].
	async fn process_requests(&mut self) {
		while let Some(request) = self.request_receiver.next().await {
			let IncomingRequest { peer, payload, pending_response } = request;

			// The network gave up on the request while it was queued: nobody is
			// listening for the response, so do not spend the work on it.
			if pending_response.is_canceled() {
				debug!(target: LOG_TARGET, "Skipping expired block request from {}.", peer);
				continue;
			}

			match self.handle_request(payload, pending_response, &peer) {
				Ok(()) => debug!(target: LOG_TARGET, "Handled block request from {}.", peer),
				Err(e) => debug!(
					target: LOG_TARGET,
					"Failed to handle block request from {}: {}", peer, e,
				),
			}
		}
	}

	fn handle_request(
		&mut self,
		payload: Vec<u8>,
		pending_response: oneshot::Sender<OutgoingResponse>,
		peer: &PeerId,
	) -> Result<(), HandleRequestError> {
		let request = crate::schema::v1::BlockRequest::decode(&payload[..])?;

		let from_block_id = match request.from_block.ok_or(HandleRequestError::MissingFromField)? {
			FromBlockSchema::Hash(ref h) => {
				let h = Decode::decode(&mut h.as_ref())?;
				BlockId::<B>::Hash(h)
			},
			FromBlockSchema::Number(ref n) => {
				let n = Decode::decode(&mut n.as_ref())?;
				BlockId::<B>::Number(n)
			},
		};

		let max_blocks = if request.max_blocks == 0 {
			MAX_BLOCKS_IN_RESPONSE
		} else {
			min(request.max_blocks as usize, MAX_BLOCKS_IN_RESPONSE)
		};

		let direction =
			i32::try_into(request.direction).map_err(|_| HandleRequestError::ParseDirection)?;

		let attributes = BlockAttributes::from_be_u32(request.fields)?;

		let support_multiple_justifications = request.support_multiple_justifications;

		let key = SeenRequestsKey {
			peer: *peer,
			max_blocks,
			direction,
			from: from_block_id,
			attributes,
			support_multiple_justifications,
		};

		let mut reputation_change = None;

		let small_request = attributes
			.difference(BlockAttributes::HEADER | BlockAttributes::JUSTIFICATION)
			.is_empty();

		match self.seen_requests.get(&key) {
			Some(value) =>
				if value.exceeds_limit(Instant::now()) {
					reputation_change = Some(if small_request {
						rep::SAME_SMALL_REQUEST
					} else {
						rep::SAME_REQUEST
					});
				},
			None => {
				self.seen_requests.insert(key.clone(), SeenRequestsValue::First);
			},
		}

		debug!(
			target: LOG_TARGET,
			"Handling block request from {peer}: Starting at `{from_block_id:?}` with \
			maximum blocks of `{max_blocks}`, reputation_change: `{reputation_change:?}`, \
			small_request `{small_request:?}`, direction `{direction:?}` and \
			attributes `{attributes:?}`.",
		);

		let maybe_block_response = if reputation_change.is_none() || small_request {
			let block_response = self.get_block_response(
				attributes,
				from_block_id,
				direction,
				max_blocks,
				support_multiple_justifications,
			)?;

			// If any of the blocks contains any data, we can consider it as successful request.
			if block_response
				.blocks
				.iter()
				.any(|b| !b.header.is_empty() || !b.body.is_empty() || b.is_empty_justification)
			{
				if let Some(value) = self.seen_requests.get(&key) {
					// If this is the first time we have processed this request, we need to change
					// it to `Fulfilled`.
					value.note_fulfilled(Instant::now());
				}
			}

			Some(block_response)
		} else {
			None
		};

		debug!(
			target: LOG_TARGET,
			"Sending result of block request from {peer} starting at `{from_block_id:?}`: \
			blocks: {:?}, data: {:?}",
			maybe_block_response.as_ref().map(|res| res.blocks.len()),
			maybe_block_response.as_ref().map(|res| res.encoded_len()),
		);

		let result = if let Some(block_response) = maybe_block_response {
			let mut data = Vec::with_capacity(block_response.encoded_len());
			block_response.encode(&mut data)?;
			Ok(data)
		} else {
			Err(())
		};

		pending_response
			.send(OutgoingResponse {
				result,
				reputation_changes: reputation_change.into_iter().collect(),
				sent_feedback: None,
			})
			.map_err(|_| HandleRequestError::SendResponse)
	}

	fn get_block_response(
		&self,
		attributes: BlockAttributes,
		mut block_id: BlockId<B>,
		direction: Direction,
		max_blocks: usize,
		support_multiple_justifications: bool,
	) -> Result<BlockResponse, HandleRequestError> {
		let get_header = attributes.contains(BlockAttributes::HEADER);
		let get_body = attributes.contains(BlockAttributes::BODY);
		let get_indexed_body = attributes.contains(BlockAttributes::INDEXED_BODY);
		let get_justification = attributes.contains(BlockAttributes::JUSTIFICATION);

		let mut blocks = Vec::new();

		let mut total_size: usize = 0;

		let client_header_from_block_id =
			|block_id: BlockId<B>| -> Result<Option<B::Header>, HandleRequestError> {
				if let Some(hash) = self.client.block_hash_from_id(&block_id)? {
					return self.client.header(hash).map_err(Into::into)
				}
				Ok(None)
			};

		while let Some(header) = client_header_from_block_id(block_id).unwrap_or_default() {
			let number = *header.number();
			let hash = header.hash();
			let parent_hash = *header.parent_hash();
			let justifications =
				if get_justification { self.client.justifications(hash)? } else { None };

			let (justifications, justification, is_empty_justification) =
				if support_multiple_justifications {
					let justifications = match justifications {
						Some(v) => v.encode(),
						None => Vec::new(),
					};
					(justifications, Vec::new(), false)
				} else {
					// For now we keep compatibility by selecting precisely the GRANDPA one, and not
					// just the first one. When sending we could have just taken the first one,
					// since we don't expect there to be any other kind currently, but when
					// receiving we need to add the engine ID tag.
					// The ID tag is hardcoded here to avoid depending on the GRANDPA crate, and
					// will be removed once we remove the backwards compatibility.
					// See: https://github.com/paritytech/substrate/issues/8172
					let justification =
						justifications.and_then(|just| just.into_justification(*b"FRNK"));

					let is_empty_justification =
						justification.as_ref().map(|j| j.is_empty()).unwrap_or(false);

					let justification = justification.unwrap_or_default();

					(Vec::new(), justification, is_empty_justification)
				};

			let body = if get_body {
				match self.client.block_body(hash)? {
					Some(mut extrinsics) =>
						extrinsics.iter_mut().map(|extrinsic| extrinsic.encode()).collect(),
					None => {
						log::trace!(target: LOG_TARGET, "Missing data for block request.");
						break
					},
				}
			} else {
				Vec::new()
			};

			let indexed_body = if get_indexed_body {
				match self.client.block_indexed_body(hash)? {
					Some(transactions) => transactions,
					None => {
						log::trace!(
							target: LOG_TARGET,
							"Missing indexed block data for block request."
						);
						// If the indexed body is missing we still continue returning headers.
						// Ideally `None` should distinguish a missing body from the empty body,
						// but the current protobuf based protocol does not allow it.
						Vec::new()
					},
				}
			} else {
				Vec::new()
			};

			let block_data = crate::schema::v1::BlockData {
				hash: hash.encode(),
				header: if get_header { header.encode() } else { Vec::new() },
				body,
				receipt: Vec::new(),
				message_queue: Vec::new(),
				justification,
				is_empty_justification,
				justifications,
				indexed_body,
			};

			let new_total_size = total_size + block_data.encoded_len();

			if new_total_size > (MAX_RESPONSE_SIZE as usize - 20 * 1024) {
				if blocks.is_empty() {
					log::error!(target: LOG_TARGET, "Single block exceeds the maximum block response size");
				}
				break;
			}

			total_size = new_total_size;

			blocks.push(block_data);

			if blocks.len() >= max_blocks as usize {
				break
			}

			match direction {
				Direction::Ascending => block_id = BlockId::Number(number + One::one()),
				Direction::Descending => {
					if number.is_zero() {
						break
					}
					block_id = BlockId::Hash(parent_hash)
				},
			}
		}

		Ok(BlockResponse { blocks })
	}
}

#[async_trait::async_trait]
impl<B, Client> BlockServer<B> for BlockRequestHandler<B, Client>
where
	B: BlockT,
	Client: HeaderBackend<B> + BlockBackend<B> + Send + Sync + 'static,
{
	async fn run(&mut self) {
		self.process_requests().await;
	}
}

#[derive(Debug, thiserror::Error)]
enum HandleRequestError {
	#[error("Failed to decode request: {0}.")]
	DecodeProto(#[from] prost::DecodeError),
	#[error("Failed to encode response: {0}.")]
	EncodeProto(#[from] prost::EncodeError),
	#[error("Failed to decode block hash: {0}.")]
	DecodeScale(#[from] codec::Error),
	#[error("Missing `BlockRequest::from_block` field.")]
	MissingFromField,
	#[error("Failed to parse BlockRequest::direction.")]
	ParseDirection,
	#[error(transparent)]
	Client(#[from] sp_blockchain::Error),
	#[error("Failed to send response.")]
	SendResponse,
}

/// The full block downloader implementation of [`BlockDownloader].
#[derive(Debug)]
pub struct FullBlockDownloader {
	protocol_name: ProtocolName,
	network: NetworkServiceHandle,
}

impl FullBlockDownloader {
	fn new(protocol_name: ProtocolName, network: NetworkServiceHandle) -> Self {
		Self { protocol_name, network }
	}
}

const MAX_PROTOBUF_GROUP_DEPTH: u8 = 64;

fn max_blocks_for_request<B: BlockT>(request: &BlockRequest<B>) -> usize {
	match request.max {
		None | Some(0) => MAX_BLOCKS_IN_RESPONSE,
		Some(max) => (max as usize).min(MAX_BLOCKS_IN_RESPONSE),
	}
}

fn decode_protobuf_varint(input: &mut &[u8]) -> Result<u64, String> {
	let mut value = 0u64;
	for shift in (0..64).step_by(7) {
		let (&byte, rest) =
			input.split_first().ok_or_else(|| "truncated protobuf varint".to_string())?;
		*input = rest;
		if shift == 63 && byte > 1 {
			return Err("protobuf varint overflow".to_string());
		}
		value |= u64::from(byte & 0x7f) << shift;
		if byte & 0x80 == 0 {
			return Ok(value);
		}
	}
	Err("protobuf varint overflow".to_string())
}

fn decode_protobuf_key(input: &mut &[u8]) -> Result<(u32, u8), String> {
	let key = decode_protobuf_varint(input)?;
	let field_number = key >> 3;
	if field_number == 0 || field_number > u32::MAX as u64 {
		return Err(format!("invalid protobuf field number {field_number}"));
	}
	Ok((field_number as u32, (key & 0x7) as u8))
}

fn read_length_delimited<'a>(input: &mut &'a [u8]) -> Result<&'a [u8], String> {
	let length = usize::try_from(decode_protobuf_varint(input)?)
		.map_err(|_| "protobuf length exceeds usize".to_string())?;
	if input.len() < length {
		return Err("truncated protobuf length-delimited field".to_string());
	}
	let (chunk, rest) = input.split_at(length);
	*input = rest;
	Ok(chunk)
}

fn skip_protobuf_field(
	wire_type: u8,
	field_number: u32,
	input: &mut &[u8],
	depth: u8,
) -> Result<(), String> {
	match wire_type {
		0 => {
			decode_protobuf_varint(input)?;
			Ok(())
		},
		1 => {
			if input.len() < 8 {
				return Err("truncated protobuf 64-bit field".to_string());
			}
			*input = &input[8..];
			Ok(())
		},
		2 => {
			read_length_delimited(input)?;
			Ok(())
		},
		3 => {
			if depth >= MAX_PROTOBUF_GROUP_DEPTH {
				return Err("protobuf group nesting limit exceeded".to_string());
			}
			loop {
				let (nested_field, nested_wire_type) = decode_protobuf_key(input)?;
				if nested_wire_type == 4 {
					if nested_field != field_number {
						return Err("mismatched protobuf end-group tag".to_string());
					}
					return Ok(());
				}
				skip_protobuf_field(nested_wire_type, nested_field, input, depth + 1)?;
			}
		},
		4 => Err("unexpected protobuf end-group tag".to_string()),
		5 => {
			if input.len() < 4 {
				return Err("truncated protobuf 32-bit field".to_string());
			}
			*input = &input[4..];
			Ok(())
		},
		_ => Err(format!("invalid protobuf wire type {wire_type}")),
	}
}

/// Validates wire-level element counts and header sizes without allocating before
/// `BlockResponseSchema::decode` runs, preventing empty repeated entries from amplifying a
/// 16 MiB response into multi-GiB `Vec` allocations.
fn prescan_block_response<B: BlockT>(
	request: &BlockRequest<B>,
	mut bytes: &[u8],
) -> Result<(), String> {
	let max_blocks = max_blocks_for_request(request);
	let mut block_count = 0usize;
	let mut total_extrinsics = 0usize;
	let mut total_indexed_body = 0usize;

	while !bytes.is_empty() {
		let (field_number, wire_type) = decode_protobuf_key(&mut bytes)?;
		if field_number != 1 {
			skip_protobuf_field(wire_type, field_number, &mut bytes, 0)?;
			continue;
		}
		if wire_type != 2 {
			return Err(format!("unexpected wire type {wire_type} for BlockResponse.blocks"));
		}

		block_count = block_count.saturating_add(1);
		if block_count > max_blocks {
			return Err(format!("block response contains more than {max_blocks} blocks",));
		}

		let mut block_bytes = read_length_delimited(&mut bytes)?;
		let mut block_extrinsics = 0usize;
		let mut block_indexed_body = 0usize;

		while !block_bytes.is_empty() {
			let (block_field, block_wire_type) = decode_protobuf_key(&mut block_bytes)?;
			match block_field {
				// BlockData.header
				2 => {
					if block_wire_type != 2 {
						return Err(format!(
							"unexpected wire type {block_wire_type} for BlockData.header",
						));
					}
					let header_bytes = read_length_delimited(&mut block_bytes)?;
					if request.fields.contains(BlockAttributes::HEADER) &&
						header_bytes.len() > MAX_ENCODED_HEADER_SIZE
					{
						return Err(format!(
							"encoded block header is {} bytes, exceeding limit of {MAX_ENCODED_HEADER_SIZE}",
							header_bytes.len(),
						));
					}
				},
				// BlockData.body (repeated bytes)
				3 => {
					if block_wire_type != 2 {
						return Err(format!(
							"unexpected wire type {block_wire_type} for BlockData.body",
						));
					}
					read_length_delimited(&mut block_bytes)?;
					block_extrinsics = block_extrinsics.saturating_add(1);
					if block_extrinsics > MAX_EXTRINSICS_PER_BLOCK {
						return Err(format!(
							"block body exceeds limit of {MAX_EXTRINSICS_PER_BLOCK} extrinsics",
						));
					}
					total_extrinsics = total_extrinsics.saturating_add(1);
					if total_extrinsics > MAX_EXTRINSICS_PER_RESPONSE {
						return Err(format!(
							"block response exceeds limit of {MAX_EXTRINSICS_PER_RESPONSE} extrinsics",
						));
					}
				},
				// BlockData.indexed_body (repeated bytes)
				9 => {
					if block_wire_type != 2 {
						return Err(format!(
							"unexpected wire type {block_wire_type} for BlockData.indexed_body",
						));
					}
					read_length_delimited(&mut block_bytes)?;
					block_indexed_body = block_indexed_body.saturating_add(1);
					if block_indexed_body > MAX_EXTRINSICS_PER_BLOCK {
						return Err(format!(
							"block indexed body exceeds limit of {MAX_EXTRINSICS_PER_BLOCK} entries",
						));
					}
					total_indexed_body = total_indexed_body.saturating_add(1);
					if total_indexed_body > MAX_EXTRINSICS_PER_RESPONSE {
						return Err(format!(
							"block response exceeds limit of {MAX_EXTRINSICS_PER_RESPONSE} indexed body entries",
						));
					}
				},
				_ => skip_protobuf_field(block_wire_type, block_field, &mut block_bytes, 0)?,
			}
		}
	}

	Ok(())
}

/// Extracts the blocks from the response schema while enforcing bounds before decoding
/// attacker-controlled headers and bodies.
fn blocks_from_schema<B: BlockT>(
	request: &BlockRequest<B>,
	response: BlockResponseSchema,
) -> Result<Vec<BlockData<B>>, String> {
	let max_blocks = max_blocks_for_request(request);
	if response.blocks.len() > max_blocks {
		return Err(format!(
			"block response contains {} blocks, exceeding limit of {max_blocks}",
			response.blocks.len(),
		));
	}

	let mut total_extrinsics = 0usize;
	let mut total_indexed_body = 0usize;
	let mut stripped_unrequested = false;
	let mut blocks = Vec::with_capacity(response.blocks.len());

	for block_data in response.blocks {
		let hash =
			Decode::decode(&mut block_data.hash.as_ref()).map_err(|error| error.to_string())?;

		let has_unrequested = (!request.fields.contains(BlockAttributes::HEADER) &&
			!block_data.header.is_empty()) ||
			(!request.fields.contains(BlockAttributes::BODY) && !block_data.body.is_empty()) ||
			(!request.fields.contains(BlockAttributes::INDEXED_BODY) &&
				!block_data.indexed_body.is_empty()) ||
			(!request.fields.contains(BlockAttributes::RECEIPT) &&
				!block_data.receipt.is_empty()) ||
			(!request.fields.contains(BlockAttributes::MESSAGE_QUEUE) &&
				!block_data.message_queue.is_empty()) ||
			(!request.fields.contains(BlockAttributes::JUSTIFICATION) &&
				(!block_data.justification.is_empty() ||
					block_data.is_empty_justification ||
					!block_data.justifications.is_empty()));
		stripped_unrequested |= has_unrequested;

		let header =
			if request.fields.contains(BlockAttributes::HEADER) && !block_data.header.is_empty() {
				if block_data.header.len() > MAX_ENCODED_HEADER_SIZE {
					return Err(format!(
						"encoded block header is {} bytes, exceeding limit of {MAX_ENCODED_HEADER_SIZE}",
						block_data.header.len(),
					));
				}
				let header: B::Header = Decode::decode(&mut block_data.header.as_ref())
					.map_err(|error| error.to_string())?;
				if header.digest().logs.len() > MAX_HEADER_DIGEST_ITEMS {
					return Err(format!(
						"block header has {} digest items, exceeding limit of {MAX_HEADER_DIGEST_ITEMS}",
						header.digest().logs.len(),
					));
				}
				Some(header)
			} else {
				None
			};

		let body = if request.fields.contains(BlockAttributes::BODY) {
			if block_data.body.len() > MAX_EXTRINSICS_PER_BLOCK {
				return Err(format!(
					"block body has {} extrinsics, exceeding limit of {MAX_EXTRINSICS_PER_BLOCK}",
					block_data.body.len(),
				));
			}
			total_extrinsics = total_extrinsics.saturating_add(block_data.body.len());
			if total_extrinsics > MAX_EXTRINSICS_PER_RESPONSE {
				return Err(format!(
					"block response has {total_extrinsics} extrinsics, exceeding limit of {MAX_EXTRINSICS_PER_RESPONSE}",
				));
			}
			Some(
				block_data
					.body
					.iter()
					.map(|body| Decode::decode(&mut body.as_ref()))
					.collect::<Result<Vec<_>, _>>()
					.map_err(|error| error.to_string())?,
			)
		} else {
			None
		};

		let indexed_body = if request.fields.contains(BlockAttributes::INDEXED_BODY) {
			if block_data.indexed_body.len() > MAX_EXTRINSICS_PER_BLOCK {
				return Err(format!(
					"block indexed body has {} entries, exceeding limit of {MAX_EXTRINSICS_PER_BLOCK}",
					block_data.indexed_body.len(),
				));
			}
			total_indexed_body = total_indexed_body.saturating_add(block_data.indexed_body.len());
			if total_indexed_body > MAX_EXTRINSICS_PER_RESPONSE {
				return Err(format!(
					"block response has {total_indexed_body} indexed body entries, exceeding limit of {MAX_EXTRINSICS_PER_RESPONSE}",
				));
			}
			Some(block_data.indexed_body)
		} else {
			None
		};

		let receipt = if request.fields.contains(BlockAttributes::RECEIPT) &&
			!block_data.receipt.is_empty()
		{
			Some(block_data.receipt)
		} else {
			None
		};

		let message_queue = if request.fields.contains(BlockAttributes::MESSAGE_QUEUE) &&
			!block_data.message_queue.is_empty()
		{
			Some(block_data.message_queue)
		} else {
			None
		};

		let justification = if !request.fields.contains(BlockAttributes::JUSTIFICATION) {
			None
		} else if !block_data.justification.is_empty() {
			Some(block_data.justification)
		} else if block_data.is_empty_justification {
			Some(Vec::new())
		} else {
			None
		};

		let justifications = if request.fields.contains(BlockAttributes::JUSTIFICATION) &&
			!block_data.justifications.is_empty()
		{
			Some(
				DecodeAll::decode_all(&mut block_data.justifications.as_ref())
					.map_err(|error| error.to_string())?,
			)
		} else {
			None
		};

		blocks.push(BlockData::<B> {
			hash,
			header,
			body,
			indexed_body,
			receipt,
			message_queue,
			justification,
			justifications,
		});
	}

	if stripped_unrequested {
		debug!(
			target: LOG_TARGET,
			"Ignored unrequested non-empty block response fields (requested={:?})",
			request.fields,
		);
	}

	Ok(blocks)
}

#[async_trait::async_trait]
impl<B: BlockT> BlockDownloader<B> for FullBlockDownloader {
	fn protocol_name(&self) -> &ProtocolName {
		&self.protocol_name
	}

	async fn download_blocks(
		&self,
		who: PeerId,
		request: BlockRequest<B>,
	) -> Result<Result<(Vec<u8>, ProtocolName), RequestFailure>, oneshot::Canceled> {
		// Build the request protobuf.
		let bytes = BlockRequestSchema {
			fields: request.fields.to_be_u32(),
			from_block: match request.from {
				FromBlock::Hash(h) => Some(FromBlockSchema::Hash(h.encode())),
				FromBlock::Number(n) => Some(FromBlockSchema::Number(n.encode())),
			},
			direction: request.direction as i32,
			max_blocks: request.max.unwrap_or(0),
			support_multiple_justifications: true,
		}
		.encode_to_vec();

		let (tx, rx) = oneshot::channel();
		self.network.start_request(
			who,
			self.protocol_name.clone(),
			bytes,
			tx,
			IfDisconnected::ImmediateError,
		);
		rx.await
	}

	fn block_response_into_blocks(
		&self,
		request: &BlockRequest<B>,
		response: Vec<u8>,
	) -> Result<Vec<BlockData<B>>, BlockResponseError> {
		prescan_block_response::<B>(request, response.as_slice())
			.map_err(BlockResponseError::DecodeFailed)?;

		// Decode the response protobuf
		let response_schema = BlockResponseSchema::decode(response.as_slice())
			.map_err(|error| BlockResponseError::DecodeFailed(error.to_string()))?;

		// Extract the block data from the protobuf
		blocks_from_schema::<B>(request, response_schema)
			.map_err(|error| BlockResponseError::ExtractionFailed(error.to_string()))
	}
}

#[cfg(test)]
mod tests {
	use super::*;
	use crate::schema::v1::BlockData as BlockDataSchema;
	use sc_network_common::sync::message::Direction as MessageDirection;
	use sp_core::H256;
	use sp_runtime::{
		generic::{Digest, DigestItem},
		testing::{Block as RawBlock, MockCallU64, TestXt},
	};

	type TestBlock = RawBlock<TestXt<MockCallU64, ()>>;

	fn block_request(fields: BlockAttributes, max: Option<u32>) -> BlockRequest<TestBlock> {
		BlockRequest::<TestBlock> {
			id: 0,
			fields,
			from: FromBlock::Number(1),
			direction: MessageDirection::Ascending,
			max,
		}
	}

	fn test_xt(call: u64) -> TestXt<MockCallU64, ()> {
		TestXt::new_bare(MockCallU64(call))
	}

	fn schema_block(header: <TestBlock as BlockT>::Header, body: Vec<Vec<u8>>) -> BlockDataSchema {
		BlockDataSchema {
			hash: header.hash().encode(),
			header: header.encode(),
			body,
			receipt: Vec::new(),
			message_queue: Vec::new(),
			justification: Vec::new(),
			is_empty_justification: false,
			justifications: Vec::new(),
			indexed_body: Vec::new(),
		}
	}

	fn header_with_digest(logs: Vec<DigestItem>) -> <TestBlock as BlockT>::Header {
		<<TestBlock as BlockT>::Header as Header>::new(
			1,
			Default::default(),
			Default::default(),
			H256::zero(),
			Digest { logs },
		)
	}

	#[test]
	fn rejects_oversized_encoded_header_before_decoding() {
		let request = block_request(BlockAttributes::HEADER | BlockAttributes::BODY, Some(1));
		let mut block = schema_block(header_with_digest(Vec::new()), Vec::new());
		block.header = vec![0u8; MAX_ENCODED_HEADER_SIZE + 1];

		let err =
			blocks_from_schema::<TestBlock>(&request, BlockResponseSchema { blocks: vec![block] })
				.unwrap_err();
		assert!(err.contains("encoded block header"));
	}

	#[test]
	fn rejects_header_with_too_many_digest_items() {
		let request = block_request(BlockAttributes::HEADER, Some(1));
		let header =
			header_with_digest(vec![DigestItem::Other(Vec::new()); MAX_HEADER_DIGEST_ITEMS + 1]);
		assert!(header.encode().len() <= MAX_ENCODED_HEADER_SIZE);

		let err = blocks_from_schema::<TestBlock>(
			&request,
			BlockResponseSchema { blocks: vec![schema_block(header, Vec::new())] },
		)
		.unwrap_err();
		assert!(err.contains("digest items"));
	}

	#[test]
	fn rejects_body_exceeding_per_block_extrinsics_limit() {
		let request = block_request(BlockAttributes::HEADER | BlockAttributes::BODY, Some(1));
		let encoded_xt = test_xt(1).encode();
		let block = schema_block(
			header_with_digest(Vec::new()),
			vec![encoded_xt; MAX_EXTRINSICS_PER_BLOCK + 1],
		);

		let err =
			blocks_from_schema::<TestBlock>(&request, BlockResponseSchema { blocks: vec![block] })
				.unwrap_err();
		assert!(err.contains("extrinsics"));
	}

	#[test]
	fn rejects_response_exceeding_total_extrinsics_limit() {
		let request = block_request(BlockAttributes::HEADER | BlockAttributes::BODY, Some(4));
		let encoded_xt = test_xt(1).encode();
		let per_block = MAX_EXTRINSICS_PER_BLOCK;
		let blocks = (0..3)
			.map(|_| {
				schema_block(header_with_digest(Vec::new()), vec![encoded_xt.clone(); per_block])
			})
			.collect();

		let err =
			blocks_from_schema::<TestBlock>(&request, BlockResponseSchema { blocks }).unwrap_err();
		assert!(err.contains("extrinsics"));
	}

	#[test]
	fn rejects_response_exceeding_requested_block_count() {
		let request = block_request(BlockAttributes::HEADER, Some(2));
		let blocks = (0..3)
			.map(|_| schema_block(header_with_digest(Vec::new()), Vec::new()))
			.collect();

		let err =
			blocks_from_schema::<TestBlock>(&request, BlockResponseSchema { blocks }).unwrap_err();
		assert!(err.contains("exceeding limit"));
	}

	#[test]
	fn drops_unrequested_response_fields() {
		let request = block_request(BlockAttributes::HEADER, Some(1));
		let mut block = schema_block(
			header_with_digest(vec![DigestItem::Other(vec![1u8; 64])]),
			vec![test_xt(1).encode()],
		);
		block.receipt = vec![1, 2, 3];
		block.message_queue = vec![4, 5, 6];
		block.justification = vec![7, 8, 9];
		block.is_empty_justification = true;
		block.justifications = vec![0xff, 0xff];
		block.indexed_body = vec![vec![10, 11]];

		let decoded =
			blocks_from_schema::<TestBlock>(&request, BlockResponseSchema { blocks: vec![block] })
				.unwrap();
		assert_eq!(decoded.len(), 1);
		assert!(decoded[0].header.is_some());
		assert!(decoded[0].body.is_none());
		assert!(decoded[0].indexed_body.is_none());
		assert!(decoded[0].receipt.is_none());
		assert!(decoded[0].message_queue.is_none());
		assert!(decoded[0].justification.is_none());
		assert!(decoded[0].justifications.is_none());
	}

	#[test]
	fn accepts_valid_bounded_header_and_body() {
		let request = block_request(BlockAttributes::HEADER | BlockAttributes::BODY, Some(1));
		let header = header_with_digest(vec![
			DigestItem::Other(vec![1u8; 32]),
			DigestItem::Other(vec![2u8; 64]),
		]);
		let extrinsic = test_xt(42);
		let block = schema_block(header.clone(), vec![extrinsic.encode()]);
		let wire = BlockResponseSchema { blocks: vec![block.clone()] }.encode_to_vec();
		assert!(prescan_block_response::<TestBlock>(&request, &wire).is_ok());

		let decoded =
			blocks_from_schema::<TestBlock>(&request, BlockResponseSchema { blocks: vec![block] })
				.unwrap();
		assert_eq!(decoded.len(), 1);
		assert_eq!(decoded[0].header, Some(header));
		assert_eq!(decoded[0].body, Some(vec![extrinsic]));
	}

	#[test]
	fn prescan_rejects_excessive_empty_block_data_entries_before_decode() {
		let request = block_request(BlockAttributes::HEADER, Some(64));
		// 2-byte empty `BlockData` wire entries (`0x0a 0x00`) that would amplify into huge `Vec`
		// allocations if handed directly to `BlockResponseSchema::decode`.
		let mut wire = Vec::with_capacity(200_000 * 2);
		for _ in 0..200_000 {
			wire.extend_from_slice(&[0x0a, 0x00]);
		}

		let err = prescan_block_response::<TestBlock>(&request, &wire).unwrap_err();
		assert!(err.contains("more than 64 blocks"));
	}

	#[test]
	fn prescan_rejects_excessive_unrequested_body_entries_before_decode() {
		// Even on a HEADER-only request, repeated `body` entries must be bounded before prost
		// allocates a `Vec<Vec<u8>>` for them.
		let request = block_request(BlockAttributes::HEADER, Some(1));
		let count = MAX_EXTRINSICS_PER_BLOCK + 1;
		let mut block_payload = Vec::with_capacity(count * 2);
		for _ in 0..count {
			// field 3 (`body`), wire type 2, length 0
			block_payload.extend_from_slice(&[0x1a, 0x00]);
		}
		let mut wire = vec![0x0a];
		let mut length = block_payload.len() as u64;
		loop {
			let mut byte = (length & 0x7f) as u8;
			length >>= 7;
			if length != 0 {
				byte |= 0x80;
			}
			wire.push(byte);
			if length == 0 {
				break;
			}
		}
		wire.extend_from_slice(&block_payload);

		let err = prescan_block_response::<TestBlock>(&request, &wire).unwrap_err();
		assert!(err.contains("extrinsics"));
	}

	#[test]
	fn prescan_rejects_oversized_encoded_header() {
		let request = block_request(BlockAttributes::HEADER, Some(1));
		let mut block = schema_block(header_with_digest(Vec::new()), Vec::new());
		block.header = vec![0u8; MAX_ENCODED_HEADER_SIZE + 1];
		let wire = BlockResponseSchema { blocks: vec![block] }.encode_to_vec();

		let err = prescan_block_response::<TestBlock>(&request, &wire).unwrap_err();
		assert!(err.contains("encoded block header"));
	}

	#[test]
	fn request_max_zero_matches_unspecified_limit() {
		let request = block_request(BlockAttributes::HEADER, Some(0));
		assert_eq!(max_blocks_for_request(&request), MAX_BLOCKS_IN_RESPONSE);

		let blocks = (0..2)
			.map(|_| schema_block(header_with_digest(Vec::new()), Vec::new()))
			.collect();
		let wire = BlockResponseSchema { blocks }.encode_to_vec();
		assert!(prescan_block_response::<TestBlock>(&request, &wire).is_ok());
		let schema = BlockResponseSchema::decode(wire.as_slice()).unwrap();
		assert_eq!(blocks_from_schema::<TestBlock>(&request, schema).unwrap().len(), 2);
	}
}
