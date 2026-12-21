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
	protocol::libp2p::kademlia::{
		record::{ContentProvider, Key as RecordKey, Record},
		schema,
		types::{ConnectionType, KademliaPeer},
	},
	PeerId,
};

use bytes::{Bytes, BytesMut};
use enum_display::EnumDisplay;
use prost::Message;
use std::time::{Duration, Instant};

/// Logging target for the file.
const LOG_TARGET: &str = "litep2p::ipfs::kademlia::message";

/// Kademlia message.
#[derive(Debug, Clone, EnumDisplay)]
pub enum KademliaMessage {
	/// `FIND_NODE` message.
	FindNode {
		/// Query target.
		target: Vec<u8>,

		/// Found peers.
		peers: Vec<KademliaPeer>,
	},

	/// Kademlia `PUT_VALUE` message.
	PutValue {
		/// Record.
		record: Record,
	},

	/// `GET_VALUE` message.
	GetRecord {
		/// Key.
		key: Option<RecordKey>,

		/// Record.
		record: Option<Record>,

		/// Peers closer to the key.
		peers: Vec<KademliaPeer>,
	},

	/// `ADD_PROVIDER` message.
	AddProvider {
		/// Key.
		key: RecordKey,

		/// Peers, providing the data for `key`. Must contain exactly one peer matching the sender
		/// of the message.
		providers: Vec<KademliaPeer>,
	},

	/// `GET_PROVIDERS` message.
	GetProviders {
		/// Key. `None` in response.
		key: Option<RecordKey>,

		/// Peers closer to the key.
		peers: Vec<KademliaPeer>,

		/// Peers, providing the data for `key`.
		providers: Vec<KademliaPeer>,
	},
}

impl KademliaMessage {
	/// Create `FIND_NODE` message for `peer`.
	pub fn find_node<T: Into<Vec<u8>>>(key: T) -> Bytes {
		let message = schema::kademlia::Message {
			key: key.into(),
			r#type: schema::kademlia::MessageType::FindNode.into(),
			cluster_level_raw: 10,
			..Default::default()
		};

		let mut buf = BytesMut::with_capacity(message.encoded_len());
		message.encode(&mut buf).expect("Vec<u8> to provide needed capacity");

		buf.freeze()
	}

	/// Create `PUT_VALUE` message for `record`.
	pub fn put_value(record: Record) -> Bytes {
		let message = schema::kademlia::Message {
			key: record.key.clone().into(),
			r#type: schema::kademlia::MessageType::PutValue.into(),
			record: Some(record_to_schema(record)),
			cluster_level_raw: 10,
			..Default::default()
		};

		let mut buf = BytesMut::with_capacity(message.encoded_len());
		message.encode(&mut buf).expect("BytesMut to provide needed capacity");

		buf.freeze()
	}

	/// Create `GET_VALUE` message for `record`.
	pub fn get_record(key: RecordKey) -> Bytes {
		let message = schema::kademlia::Message {
			key: key.clone().into(),
			r#type: schema::kademlia::MessageType::GetValue.into(),
			cluster_level_raw: 10,
			..Default::default()
		};

		let mut buf = BytesMut::with_capacity(message.encoded_len());
		message.encode(&mut buf).expect("BytesMut to provide needed capacity");

		buf.freeze()
	}

	/// Create `FIND_NODE` response trimmed to `max_message_size`.
	pub fn find_node_response<K: AsRef<[u8]>>(
		key: K,
		peers: Vec<KademliaPeer>,
		max_message_size: usize,
	) -> Vec<u8> {
		let mut message = schema::kademlia::Message {
			key: key.as_ref().to_vec(),
			cluster_level_raw: 10,
			r#type: schema::kademlia::MessageType::FindNode.into(),
			..Default::default()
		};

		if message.encoded_len() > max_message_size {
			message.cluster_level_raw = 0;
		}
		if message.encoded_len() > max_message_size {
			message.key.clear();
		}

		push_peers_within_limit(
			&mut message,
			peers.iter().map(Into::into),
			max_message_size,
			|message| &mut message.closer_peers,
		);

		let mut buf = Vec::with_capacity(message.encoded_len());
		message.encode(&mut buf).expect("Vec<u8> to provide needed capacity");

		buf
	}

	/// Create `PUT_VALUE` response trimmed to `max_message_size`.
	pub fn put_value_response(key: RecordKey, value: Vec<u8>, max_message_size: usize) -> Bytes {
		let mut message = schema::kademlia::Message {
			key: key.to_vec(),
			cluster_level_raw: 10,
			r#type: schema::kademlia::MessageType::PutValue.into(),
			record: Some(schema::kademlia::Record {
				key: key.to_vec(),
				value,
				..Default::default()
			}),
			..Default::default()
		};

		if message.encoded_len() > max_message_size {
			message.key.clear();
			message.cluster_level_raw = 0;
		}

		let mut buf = BytesMut::with_capacity(message.encoded_len());
		message.encode(&mut buf).expect("BytesMut to provide needed capacity");

		buf.freeze()
	}

	/// Create `GET_VALUE` response trimmed to `max_message_size`.
	pub fn get_value_response(
		key: RecordKey,
		peers: Vec<KademliaPeer>,
		record: Option<Record>,
		max_message_size: usize,
	) -> Vec<u8> {
		let mut message = schema::kademlia::Message {
			key: key.to_vec(),
			cluster_level_raw: 10,
			r#type: schema::kademlia::MessageType::GetValue.into(),
			record: record.map(record_to_schema),
			..Default::default()
		};

		if message.encoded_len() > max_message_size {
			message.cluster_level_raw = 0;
		}
		if message.encoded_len() > max_message_size && message.record.is_some() {
			message.key.clear();
		}
		if message.encoded_len() > max_message_size {
			message.record = None;
		}
		if message.encoded_len() > max_message_size {
			message.key.clear();
		}

		push_peers_within_limit(
			&mut message,
			peers.iter().map(Into::into),
			max_message_size,
			|message| &mut message.closer_peers,
		);

		let mut buf = Vec::with_capacity(message.encoded_len());
		message.encode(&mut buf).expect("Vec<u8> to provide needed capacity");

		buf
	}

	/// Create `ADD_PROVIDER` message with `provider`, trimmed to `max_message_size`.
	pub fn add_provider(
		provided_key: RecordKey,
		provider: ContentProvider,
		max_message_size: usize,
	) -> Bytes {
		let peer = KademliaPeer::new(
			provider.peer,
			provider.addresses,
			ConnectionType::CanConnect, // ignored by message recipient
		);
		let mut message = schema::kademlia::Message {
			key: provided_key.clone().to_vec(),
			cluster_level_raw: 10,
			r#type: schema::kademlia::MessageType::AddProvider.into(),
			..Default::default()
		};

		push_peers_within_limit(
			&mut message,
			std::iter::once(schema::kademlia::Peer::from(&peer)),
			max_message_size,
			|message| &mut message.provider_peers,
		);

		let mut buf = BytesMut::with_capacity(message.encoded_len());
		message.encode(&mut buf).expect("BytesMut to provide needed capacity");

		buf.freeze()
	}

	/// Create `GET_PROVIDERS` request for `key`.
	pub fn get_providers_request(key: RecordKey) -> Bytes {
		let message = schema::kademlia::Message {
			key: key.to_vec(),
			cluster_level_raw: 10,
			r#type: schema::kademlia::MessageType::GetProviders.into(),
			..Default::default()
		};

		let mut buf = BytesMut::with_capacity(message.encoded_len());
		message.encode(&mut buf).expect("BytesMut to provide needed capacity");

		buf.freeze()
	}

	/// Create `GET_PROVIDERS` response trimmed to `max_message_size`.
	pub fn get_providers_response(
		providers: Vec<ContentProvider>,
		closer_peers: &[KademliaPeer],
		max_message_size: usize,
	) -> Vec<u8> {
		let closer_limit =
			if providers.is_empty() { max_message_size } else { max_message_size / 2 };

		let provider_peers = providers.into_iter().map(|provider| {
			let peer = KademliaPeer::new(
				provider.peer,
				provider.addresses,
				// `ConnectionType` is ignored by a recipient
				ConnectionType::NotConnected,
			);
			schema::kademlia::Peer::from(&peer)
		});

		let mut message = schema::kademlia::Message {
			cluster_level_raw: 10,
			r#type: schema::kademlia::MessageType::GetProviders.into(),
			..Default::default()
		};

		push_peers_within_limit(
			&mut message,
			closer_peers.iter().map(Into::into),
			closer_limit,
			|message| &mut message.closer_peers,
		);
		push_peers_within_limit(&mut message, provider_peers, max_message_size, |message| {
			&mut message.provider_peers
		});

		let mut buf = Vec::with_capacity(message.encoded_len());
		message.encode(&mut buf).expect("Vec<u8> to provide needed capacity");

		buf
	}

	/// Get [`KademliaMessage`] from bytes.
	pub fn from_bytes(bytes: BytesMut, replication_factor: usize) -> Option<Self> {
		match schema::kademlia::Message::decode(bytes) {
			Ok(message) => match message.r#type {
				// FIND_NODE
				4 => {
					let peers = message
						.closer_peers
						.iter()
						.filter_map(|peer| KademliaPeer::try_from(peer).ok())
						.take(replication_factor)
						.collect();

					Some(Self::FindNode { target: message.key, peers })
				},
				// PUT_VALUE
				0 => {
					let record = message.record?;

					Some(Self::PutValue { record: record_from_schema(record)? })
				},
				// GET_VALUE
				1 => {
					let key = match message.key.is_empty() {
						true => message.record.as_ref().and_then(|record| {
							(!record.key.is_empty()).then_some(RecordKey::from(record.key.clone()))
						}),
						false => Some(RecordKey::from(message.key.clone())),
					};

					let record = if let Some(record) = message.record {
						Some(record_from_schema(record)?)
					} else {
						None
					};

					Some(Self::GetRecord {
						key,
						record,
						peers: message
							.closer_peers
							.iter()
							.filter_map(|peer| KademliaPeer::try_from(peer).ok())
							.take(replication_factor)
							.collect(),
					})
				},
				// ADD_PROVIDER
				2 => {
					let key = (!message.key.is_empty()).then_some(message.key.into())?;
					let providers = message
						.provider_peers
						.iter()
						.filter_map(|peer| KademliaPeer::try_from(peer).ok())
						.take(replication_factor)
						.collect();

					Some(Self::AddProvider { key, providers })
				},
				// GET_PROVIDERS
				3 => {
					let key = (!message.key.is_empty()).then_some(message.key.into());
					let peers = message
						.closer_peers
						.iter()
						.filter_map(|peer| KademliaPeer::try_from(peer).ok())
						.take(replication_factor)
						.collect();
					let providers = message
						.provider_peers
						.iter()
						.filter_map(|peer| KademliaPeer::try_from(peer).ok())
						.take(replication_factor)
						.collect();

					Some(Self::GetProviders { key, peers, providers })
				},
				message_type => {
					tracing::warn!(target: LOG_TARGET, ?message_type, "unhandled message");
					None
				},
			},
			Err(error) => {
				tracing::debug!(target: LOG_TARGET, ?error, "failed to decode message");
				None
			},
		}
	}
}

fn push_peers_within_limit(
	message: &mut schema::kademlia::Message,
	peers: impl IntoIterator<Item = schema::kademlia::Peer>,
	max_message_size: usize,
	select_peers: impl Fn(&mut schema::kademlia::Message) -> &mut Vec<schema::kademlia::Peer>,
) {
	for peer in peers {
		select_peers(message).push(peer);
		if message.encoded_len() <= max_message_size {
			continue;
		}

		let mut peer = select_peers(message).pop().expect("peer was just pushed");
		let original_addresses = std::mem::take(&mut peer.addrs);
		let had_addresses = !original_addresses.is_empty();

		select_peers(message).push(peer);
		if message.encoded_len() > max_message_size {
			select_peers(message).pop();
			continue;
		}

		for address in original_addresses {
			select_peers(message)
				.last_mut()
				.expect("peer was just pushed")
				.addrs
				.push(address);
			if message.encoded_len() > max_message_size {
				select_peers(message).last_mut().expect("peer was just pushed").addrs.pop();
			}
		}

		if had_addresses && select_peers(message).last().is_some_and(|peer| peer.addrs.is_empty()) {
			select_peers(message).pop();
		}
	}
}

fn record_to_schema(record: Record) -> schema::kademlia::Record {
	schema::kademlia::Record {
		key: record.key.into(),
		value: record.value,
		time_received: String::new(),
		publisher: record.publisher.map(|peer_id| peer_id.to_bytes()).unwrap_or_default(),
		ttl: record
			.expires
			.map(|expires| {
				let now = Instant::now();
				if expires > now {
					u32::try_from((expires - now).as_secs()).unwrap_or(u32::MAX)
				} else {
					1 // because 0 means "does not expire"
				}
			})
			.unwrap_or(0),
	}
}

fn record_from_schema(record: schema::kademlia::Record) -> Option<Record> {
	Some(Record {
		key: record.key.into(),
		value: record.value,
		publisher: if !record.publisher.is_empty() {
			Some(PeerId::from_bytes(&record.publisher).ok()?)
		} else {
			None
		},
		expires: if record.ttl > 0 {
			Some(Instant::now() + Duration::from_secs(record.ttl as u64))
		} else {
			None
		},
	})
}

#[cfg(test)]
mod tests {
	use super::*;
	use multiaddr::{Multiaddr, Protocol};

	fn make_addresses(peer: PeerId, count: usize, label_len: usize) -> Vec<Multiaddr> {
		let prefix = "a".repeat(label_len);
		(0..count)
			.map(|index| {
				Multiaddr::empty()
					.with(Protocol::Dns(format!("{prefix}-{index}.example").into()))
					.with(Protocol::Tcp(30333))
					.with(Protocol::P2p(peer.into()))
			})
			.collect()
	}

	fn make_peer(address_count: usize, label_len: usize) -> KademliaPeer {
		let peer = PeerId::random();
		KademliaPeer::new(
			peer,
			make_addresses(peer, address_count, label_len),
			ConnectionType::Connected,
		)
	}

	#[test]
	fn non_empty_publisher_and_ttl_are_preserved() {
		let expires = Instant::now() + Duration::from_secs(3600);

		let record = Record {
			key: vec![1, 2, 3].into(),
			value: vec![17],
			publisher: Some(PeerId::random()),
			expires: Some(expires),
		};

		let got_record = record_from_schema(record_to_schema(record.clone())).unwrap();

		assert_eq!(got_record.key, record.key);
		assert_eq!(got_record.value, record.value);
		assert_eq!(got_record.publisher, record.publisher);

		// Check that the expiration time is sane.
		let got_expires = got_record.expires.unwrap();
		assert!(got_expires - expires >= Duration::ZERO);
		assert!(got_expires - expires < Duration::from_secs(10));
	}

	#[test]
	fn empty_publisher_and_ttl_are_preserved() {
		let record =
			Record { key: vec![1, 2, 3].into(), value: vec![17], publisher: None, expires: None };

		let got_record = record_from_schema(record_to_schema(record.clone())).unwrap();

		assert_eq!(got_record, record);
	}

	#[test]
	fn find_node_response_trims_to_max_message_size() {
		let max_message_size = 8 * 1024;
		let peers: Vec<_> = (0..20).map(|_| make_peer(10, 200)).collect();
		let target = PeerId::random().to_bytes();

		let encoded = KademliaMessage::find_node_response(&target, peers, max_message_size);
		assert!(encoded.len() <= max_message_size);

		let decoded = KademliaMessage::from_bytes(BytesMut::from(&encoded[..]), 20)
			.expect("trimmed FIND_NODE response must decode");
		match decoded {
			KademliaMessage::FindNode { peers, .. } => {
				assert!(!peers.is_empty());
				assert!(peers.len() < 20);
				assert!(peers.iter().all(|peer| !peer.addresses().is_empty()));
			},
			other => panic!("unexpected message: {other:?}"),
		}
	}

	#[test]
	fn get_value_response_preserves_record_and_trims_closer_peers() {
		let max_message_size = 70 * 1024;
		let key = RecordKey::from(vec![7u8; 32]);
		let record = Record::new(key.clone(), vec![42u8; 64 * 1024]);
		let peers: Vec<_> = (0..20).map(|_| make_peer(10, 200)).collect();

		let encoded = KademliaMessage::get_value_response(
			key.clone(),
			peers,
			Some(record.clone()),
			max_message_size,
		);
		assert!(encoded.len() <= max_message_size);

		let decoded = KademliaMessage::from_bytes(BytesMut::from(&encoded[..]), 20)
			.expect("trimmed GET_VALUE response must decode");
		match decoded {
			KademliaMessage::GetRecord { record: decoded_record, peers, .. } => {
				let decoded_record = decoded_record.expect("record must be preserved");
				assert_eq!(decoded_record.key, key);
				assert_eq!(decoded_record.value, record.value);
				assert!(!peers.is_empty());
			},
			other => panic!("unexpected message: {other:?}"),
		}
	}

	#[test]
	fn get_providers_response_trims_providers_and_closer_peers() {
		let max_message_size = 4 * 1024;
		let providers: Vec<_> = (0..10)
			.map(|_| {
				let peer = PeerId::random();
				ContentProvider { peer, addresses: make_addresses(peer, 8, 200) }
			})
			.collect();
		let closer_peers: Vec<_> = (0..10).map(|_| make_peer(8, 200)).collect();

		let encoded =
			KademliaMessage::get_providers_response(providers, &closer_peers, max_message_size);
		assert!(encoded.len() <= max_message_size);

		let decoded = KademliaMessage::from_bytes(BytesMut::from(&encoded[..]), 20)
			.expect("trimmed GET_PROVIDERS response must decode");
		match decoded {
			KademliaMessage::GetProviders { providers, peers, .. } => {
				assert!(!providers.is_empty());
				assert!(providers.iter().all(|provider| !provider.addresses().is_empty()));
				assert!(!peers.is_empty());
				assert!(peers.iter().all(|peer| !peer.addresses().is_empty()));
			},
			other => panic!("unexpected message: {other:?}"),
		}
	}

	#[test]
	fn put_value_response_drops_duplicate_key_to_fit_cap() {
		let key = RecordKey::from(vec![3u8; 512]);
		let value = vec![9u8; 1024];
		let max_message_size = 1600;

		let encoded =
			KademliaMessage::put_value_response(key.clone(), value.clone(), max_message_size);
		assert!(encoded.len() <= max_message_size);

		let decoded = KademliaMessage::from_bytes(BytesMut::from(&encoded[..]), 20)
			.expect("trimmed PUT_VALUE response must decode");
		match decoded {
			KademliaMessage::PutValue { record } => {
				assert_eq!(record.key, key);
				assert_eq!(record.value, value);
			},
			other => panic!("unexpected message: {other:?}"),
		}
	}

	#[test]
	fn add_provider_trims_addresses_to_fit_cap() {
		let peer = PeerId::random();
		let key = RecordKey::from(vec![5u8; 32]);
		let provider = ContentProvider { peer, addresses: make_addresses(peer, 20, 200) };
		let max_message_size = 1024;

		let encoded = KademliaMessage::add_provider(key, provider, max_message_size);
		assert!(encoded.len() <= max_message_size);

		let decoded = KademliaMessage::from_bytes(BytesMut::from(&encoded[..]), 20)
			.expect("trimmed ADD_PROVIDER must decode");
		match decoded {
			KademliaMessage::AddProvider { providers, .. } => {
				assert_eq!(providers.len(), 1);
				assert!(!providers[0].addresses().is_empty());
				assert!(providers[0].addresses().len() < 20);
			},
			other => panic!("unexpected message: {other:?}"),
		}
	}
}
