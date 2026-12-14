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

use bytes::Bytes;

use crate::{
	protocol::libp2p::kademlia::{
		message::KademliaMessage,
		query::{QueryAction, QueryId},
		types::{Distance, KademliaPeer, Key},
	},
	PeerId,
};

use std::collections::{BTreeMap, HashMap, HashSet, VecDeque};

/// Logging target for the file.
const LOG_TARGET: &str = "litep2p::ipfs::kademlia::query::find_node";

/// Default timeout for a peer to respond to a query.
const DEFAULT_PEER_TIMEOUT: std::time::Duration = std::time::Duration::from_secs(10);

/// Number of requests a query may send for every peer it looks for. It looks for as many peers
/// as the replication factor.
///
/// Every response names more peers, and the query goes on for as long as one of them is closer
/// to the target than the peers that have responded. Peer IDs are free to generate, so without
/// a limit a remote could keep a query going, and its candidates growing, for as long as it
/// likes.
const MAX_REQUESTS_PER_RESULT: usize = 10;

/// The configuration needed to instantiate a new [`FindNodeContext`].
#[derive(Debug, Clone)]
pub struct FindNodeConfig<T: Clone + Into<Vec<u8>>> {
	/// Local peer ID.
	pub local_peer_id: PeerId,

	/// Replication factor.
	pub replication_factor: usize,

	/// Parallelism factor.
	pub parallelism_factor: usize,

	/// Query ID.
	pub query: QueryId,

	/// Target key.
	pub target: Key<T>,
}

/// Context for `FIND_NODE` queries.
#[derive(Debug)]
pub struct FindNodeContext<T: Clone + Into<Vec<u8>>> {
	/// Query immutable config.
	pub config: FindNodeConfig<T>,

	/// Cached Kademlia message to send.
	kad_message: Bytes,

	/// Peers from whom the `QueryEngine` is waiting to hear a response.
	pub pending: HashMap<PeerId, (KademliaPeer, std::time::Instant)>,

	/// Queried candidates.
	///
	/// These are the peers for whom the query has already been sent
	/// and who have either returned their closest peers or failed to answer.
	pub queried: HashSet<PeerId>,

	/// Candidates.
	pub candidates: BTreeMap<Distance, KademliaPeer>,

	/// Responses.
	pub responses: BTreeMap<Distance, KademliaPeer>,

	/// The timeout after which the pending request is no longer
	/// counting towards the parallelism factor.
	///
	/// This is used to prevent the query from getting stuck when a peer
	/// is slow or fails to respond in due time.
	peer_timeout: std::time::Duration,
	/// The number of pending responses that count towards the parallelism factor.
	///
	/// These represent the number of peers added to the `Self::pending` minus the number of peers
	/// that have failed to respond within the `Self::peer_timeout`
	pending_responses: usize,
}

impl<T: Clone + Into<Vec<u8>>> FindNodeContext<T> {
	/// Create new [`FindNodeContext`].
	pub fn new(config: FindNodeConfig<T>, in_peers: VecDeque<KademliaPeer>) -> Self {
		let kad_message = KademliaMessage::find_node(config.target.clone().into_preimage());

		let mut context = Self {
			config,
			kad_message,

			candidates: BTreeMap::new(),
			pending: HashMap::new(),
			queried: HashSet::new(),
			responses: BTreeMap::new(),

			peer_timeout: DEFAULT_PEER_TIMEOUT,
			pending_responses: 0,
		};
		context.add_candidates(in_peers);

		context
	}

	/// Add `peers` to the candidates, keeping no more candidates than the query has requests
	/// left to send.
	///
	/// Candidates are queried closest first, so the query would not get to the ones that are
	/// dropped. Once all requests are sent, no candidates are left and the query ends like any
	/// query that has run out of them.
	fn add_candidates(&mut self, peers: impl IntoIterator<Item = KademliaPeer>) {
		for candidate in peers {
			let distance = self.config.target.distance(&candidate.key);
			self.candidates.insert(distance, candidate);
		}

		let max_requests = self.config.replication_factor.saturating_mul(MAX_REQUESTS_PER_RESULT);
		let requests_left = max_requests.saturating_sub(self.queried.len() + self.pending.len());

		while self.candidates.len() > requests_left {
			self.candidates.pop_last();
		}
	}

	/// Register response failure for `peer`.
	pub fn register_response_failure(&mut self, peer: PeerId) {
		let Some((peer, instant)) = self.pending.remove(&peer) else {
			tracing::debug!(target: LOG_TARGET, query = ?self.config.query, ?peer, "pending peer doesn't exist during response failure");
			return;
		};
		self.pending_responses = self.pending_responses.saturating_sub(1);

		tracing::trace!(target: LOG_TARGET, query = ?self.config.query, ?peer, elapsed = ?instant.elapsed(), "peer failed to respond");

		self.queried.insert(peer.peer);
	}

	/// Register `FIND_NODE` response from `peer`.
	pub fn register_response(&mut self, peer: PeerId, peers: Vec<KademliaPeer>) {
		let Some((peer, instant)) = self.pending.remove(&peer) else {
			tracing::debug!(target: LOG_TARGET, query = ?self.config.query, ?peer, "received response from peer but didn't expect it");
			return;
		};
		self.pending_responses = self.pending_responses.saturating_sub(1);

		tracing::trace!(target: LOG_TARGET, query = ?self.config.query, ?peer, elapsed = ?instant.elapsed(), "received response from peer");

		// calculate distance for `peer` from target and insert it if
		//  a) the map doesn't have 20 responses
		//  b) it can replace some other peer that has a higher distance
		let distance = self.config.target.distance(&peer.key);

		// always mark the peer as queried to prevent it getting queried again
		self.queried.insert(peer.peer);

		if self.responses.len() < self.config.replication_factor {
			self.responses.insert(distance, peer);
		} else {
			// Update the furthest peer if this response is closer.
			// Find the furthest distance.
			let furthest_distance =
				self.responses.last_entry().map(|entry| *entry.key()).unwrap_or(distance);

			// The response received from the peer is closer than the furthest response.
			if distance < furthest_distance {
				self.responses.insert(distance, peer);

				// Remove the furthest entry.
				if self.responses.len() > self.config.replication_factor {
					self.responses.pop_last();
				}
			}
		}

		let to_query_candidate = peers.into_iter().filter_map(|peer| {
			// Peer already produced a response.
			if self.queried.contains(&peer.peer) {
				return None;
			}

			// Peer was queried, awaiting response.
			if self.pending.contains_key(&peer.peer) {
				return None;
			}

			// Local node.
			if self.config.local_peer_id == peer.peer {
				return None;
			}

			Some(peer)
		});

		self.add_candidates(to_query_candidate.collect::<Vec<_>>());
	}

	/// Register a failure of sending `FIN_NODE` request to `peer`.
	pub fn register_send_failure(&mut self, _peer: PeerId) {
		// In case of a send failure, `register_response_failure` is called as well.
		// Failure is handled there.
	}

	/// Register a success of sending `FIND_NODE` request to `peer`.
	pub fn register_send_success(&mut self, _peer: PeerId) {
		// `FIND_NODE` requests are compound request-response pairs of messages,
		// so we handle final success/failure in `register_response`/`register_response_failure`.
	}

	/// Get next action for `peer`.
	pub fn next_peer_action(&mut self, peer: &PeerId) -> Option<QueryAction> {
		self.pending.contains_key(peer).then_some(QueryAction::SendMessage {
			query: self.config.query,
			peer: *peer,
			message: self.kad_message.clone(),
		})
	}

	/// Schedule next peer for outbound `FIND_NODE` query.
	fn schedule_next_peer(&mut self) -> Option<QueryAction> {
		tracing::trace!(target: LOG_TARGET, query = ?self.config.query, "get next peer");

		let (_, candidate) = self.candidates.pop_first()?;
		let peer = candidate.peer;

		tracing::trace!(target: LOG_TARGET, query = ?self.config.query, ?peer, "current candidate");
		self.pending.insert(candidate.peer, (candidate, std::time::Instant::now()));
		self.pending_responses = self.pending_responses.saturating_add(1);

		Some(QueryAction::SendMessage {
			query: self.config.query,
			peer,
			message: self.kad_message.clone(),
		})
	}

	/// Check if the query cannot make any progress.
	///
	/// Returns true when there are no pending responses and no candidates to query.
	fn is_done(&self) -> bool {
		self.pending.is_empty() && self.candidates.is_empty()
	}

	/// Get next action for a `FIND_NODE` query.
	pub fn next_action(&mut self) -> Option<QueryAction> {
		// If we cannot make progress, return the final result.
		// A query failed when we are not able to identify one single peer.
		if self.is_done() {
			tracing::trace!(
				target: LOG_TARGET,
				query = ?self.config.query,
				pending = self.pending.len(),
				candidates = self.candidates.len(),
				"query finished"
			);

			return if self.responses.is_empty() {
				Some(QueryAction::QueryFailed { query: self.config.query })
			} else {
				Some(QueryAction::QuerySucceeded { query: self.config.query })
			};
		}

		// A peer that has timed out is subtracted on every call for as long as it is pending, not
		// once. The parallelism factor therefore stops limiting the query when a request times
		// out, and what limits the query from then on is `MAX_REQUESTS_PER_RESULT`.
		//
		// Peer discovery depends on this. Most peers that a response names cannot be reached,
		// which the transport takes 10 to 20 seconds to report, and the next random walk only
		// starts when the current one has finished.
		for (peer, instant) in self.pending.values() {
			if instant.elapsed() > self.peer_timeout {
				tracing::trace!(
					target: LOG_TARGET,
					query = ?self.config.query,
					?peer,
					elapsed = ?instant.elapsed(),
					"peer no longer counting towards parallelism factor"
				);
				self.pending_responses = self.pending_responses.saturating_sub(1);
			}
		}

		// At this point, we either have pending responses or candidates to query; and we need more
		// results. Ensure we do not exceed the parallelism factor.
		if self.pending_responses == self.config.parallelism_factor {
			return None;
		}

		// Schedule the next peer to fill up the responses.
		if self.responses.len() < self.config.replication_factor {
			return self.schedule_next_peer();
		}

		// We can finish the query here, but check if there is a better candidate for the query.
		match (self.candidates.first_key_value(), self.responses.last_key_value()) {
			(Some((_, candidate_peer)), Some((worst_response_distance, _))) => {
				let first_candidate_distance = self.config.target.distance(&candidate_peer.key);
				if first_candidate_distance < *worst_response_distance {
					return self.schedule_next_peer();
				}
			},

			_ => (),
		}

		// We have found enough responses and there are no better candidates to query.
		Some(QueryAction::QuerySucceeded { query: self.config.query })
	}
}

#[cfg(test)]
mod tests {
	use super::*;
	use crate::protocol::libp2p::kademlia::types::ConnectionType;

	fn default_config() -> FindNodeConfig<Vec<u8>> {
		FindNodeConfig {
			local_peer_id: PeerId::random(),
			replication_factor: 20,
			parallelism_factor: 10,
			query: QueryId(0),
			target: Key::new(vec![1, 2, 3]),
		}
	}

	fn peer_to_kad(peer: PeerId) -> KademliaPeer {
		KademliaPeer {
			peer,
			key: Key::from(peer),
			address_store: Default::default(),
			connection: ConnectionType::Connected,
		}
	}

	fn setup_closest_responses() -> (PeerId, PeerId, FindNodeConfig<PeerId>) {
		let peer_a = PeerId::random();
		let peer_b = PeerId::random();
		let target = PeerId::random();

		let distance_a = Key::from(peer_a).distance(&Key::from(target));
		let distance_b = Key::from(peer_b).distance(&Key::from(target));

		let (closest, furthest) =
			if distance_a < distance_b { (peer_a, peer_b) } else { (peer_b, peer_a) };

		let config = FindNodeConfig {
			parallelism_factor: 1,
			replication_factor: 1,
			target: Key::from(target),
			local_peer_id: PeerId::random(),
			query: QueryId(0),
		};

		(closest, furthest, config)
	}

	#[test]
	fn completes_when_no_candidates() {
		let config = default_config();
		let mut context = FindNodeContext::new(config, VecDeque::new());
		assert!(context.is_done());
		let event = context.next_action().unwrap();
		match event {
			QueryAction::QueryFailed { query, .. } => {
				assert_eq!(query, QueryId(0));
			},
			_ => panic!("Unexpected event"),
		};
	}

	#[test]
	fn fulfill_parallelism() {
		let config = FindNodeConfig { parallelism_factor: 3, ..default_config() };

		let in_peers_set = (0..3).map(|_| PeerId::random()).collect::<HashSet<_>>();
		let in_peers = in_peers_set.iter().map(|peer| peer_to_kad(*peer)).collect();
		let mut context = FindNodeContext::new(config, in_peers);

		for num in 0..3 {
			let event = context.next_action().unwrap();
			match event {
				QueryAction::SendMessage { query, peer, .. } => {
					assert_eq!(query, QueryId(0));
					// Added as pending.
					assert_eq!(context.pending.len(), num + 1);
					assert!(context.pending.contains_key(&peer));

					// Check the peer is the one provided.
					assert!(in_peers_set.contains(&peer));
				},
				_ => panic!("Unexpected event"),
			}
		}

		// Fulfilled parallelism.
		assert!(context.next_action().is_none());
	}

	#[test]
	fn fulfill_parallelism_with_timeout_optimization() {
		let config = FindNodeConfig { parallelism_factor: 3, ..default_config() };

		let in_peers_set = (0..4).map(|_| PeerId::random()).collect::<HashSet<_>>();
		let in_peers = in_peers_set.iter().map(|peer| peer_to_kad(*peer)).collect();
		let mut context = FindNodeContext::new(config, in_peers);
		// Test overwrite.
		context.peer_timeout = std::time::Duration::from_secs(1);

		for num in 0..3 {
			let event = context.next_action().unwrap();
			match event {
				QueryAction::SendMessage { query, peer, .. } => {
					assert_eq!(query, QueryId(0));
					// Added as pending.
					assert_eq!(context.pending.len(), num + 1);
					assert!(context.pending.contains_key(&peer));

					// Check the peer is the one provided.
					assert!(in_peers_set.contains(&peer));
				},
				_ => panic!("Unexpected event"),
			}
		}

		// Fulfilled parallelism.
		assert!(context.next_action().is_none());

		// Sleep more than 1 second.
		std::thread::sleep(std::time::Duration::from_secs(2));

		// The pending responses are reset only on the next query action.
		assert_eq!(context.pending_responses, 3);
		assert_eq!(context.pending.len(), 3);

		// This allows other peers to be queried.
		let event = context.next_action().unwrap();
		match event {
			QueryAction::SendMessage { query, peer, .. } => {
				assert_eq!(query, QueryId(0));
				// Added as pending.
				assert_eq!(context.pending.len(), 4);
				assert!(context.pending.contains_key(&peer));

				// Check the peer is the one provided.
				assert!(in_peers_set.contains(&peer));
			},
			_ => panic!("Unexpected event"),
		}

		assert_eq!(context.pending_responses, 1);
		assert_eq!(context.pending.len(), 4);
	}

	// Most peers that a response names cannot be reached, and the transport takes up to 20 seconds
	// to report that.
	#[test]
	fn query_does_not_wait_for_peers_that_have_timed_out() {
		let config = FindNodeConfig { parallelism_factor: 3, ..default_config() };
		let max_requests = config.replication_factor * MAX_REQUESTS_PER_RESULT;
		let in_peers = (0..2 * max_requests).map(|_| peer_to_kad(PeerId::random())).collect();
		let mut context = FindNodeContext::new(config, in_peers);
		context.peer_timeout = std::time::Duration::from_millis(100);

		let schedule_all = |context: &mut FindNodeContext<Vec<u8>>| {
			std::iter::from_fn(|| context.next_action())
				.map(|action| match action {
					QueryAction::SendMessage { peer, .. } => peer,
					action => panic!("unexpected action: {action:?}"),
				})
				.collect::<Vec<_>>()
		};

		let mut requested = schedule_all(&mut context);
		assert_eq!(requested.len(), 3);

		std::thread::sleep(std::time::Duration::from_millis(150));

		requested.extend(schedule_all(&mut context));
		assert_eq!(requested.len(), max_requests);
		assert!(context.candidates.is_empty());

		for peer in requested {
			context.register_response_failure(peer);
		}
		assert!(matches!(context.next_action(), Some(QueryAction::QueryFailed { .. })));
	}

	// Peer IDs are free to generate, so a remote can answer every request with a peer that is
	// closer to the target than all the peers before it. The query asks that peer next, and the
	// other peers that the response names stay candidates.
	#[test]
	fn query_fed_with_ever_closer_peers_finishes() {
		let config = default_config();
		let max_requests = config.replication_factor * MAX_REQUESTS_PER_RESULT;

		let mut peers = (0..60 * max_requests).map(|_| PeerId::random()).collect::<Vec<_>>();
		peers.sort_by_cached_key(|peer| {
			std::cmp::Reverse(config.target.distance(&Key::from(*peer)))
		});
		let (far, closer) = peers.split_at(57 * max_requests);
		let response = |peer: PeerId| {
			let index = closer.iter().position(|other| other == &peer).unwrap();
			let next_closer = closer.iter().skip(index + 1).take(1);
			let far = far.iter().skip(19 * index).take(19);

			next_closer.chain(far).map(|peer| peer_to_kad(*peer)).collect::<Vec<_>>()
		};

		let mut context = FindNodeContext::new(config, [peer_to_kad(closer[0])].into());
		let mut requests = 0;

		loop {
			match context.next_action().unwrap() {
				QueryAction::SendMessage { peer, .. } => {
					requests += 1;
					context.register_response(peer, response(peer));
					assert!(requests + context.candidates.len() <= max_requests);
				},
				QueryAction::QuerySucceeded { .. } => break,
				action => panic!("unexpected action: {action:?}"),
			}
		}

		assert_eq!((requests, context.candidates.len()), (max_requests, 0));
		assert_eq!(context.responses.len(), context.config.replication_factor);
	}

	#[test]
	fn query_that_runs_out_of_requests_has_queried_the_closest_candidates() {
		let config = FindNodeConfig { replication_factor: 1, ..default_config() };
		let max_requests = MAX_REQUESTS_PER_RESULT;

		let mut peers = (0..3 * max_requests).map(|_| PeerId::random()).collect::<Vec<_>>();
		let target = config.target.clone();
		let in_peers = peers.iter().map(|peer| peer_to_kad(*peer)).collect();
		let mut context = FindNodeContext::new(config, in_peers);
		peers.sort_by_key(|peer| target.distance(&Key::from(*peer)));

		let mut queried = Vec::new();
		loop {
			match context.next_action().unwrap() {
				QueryAction::SendMessage { peer, .. } => {
					queried.push(peer);
					context.register_response_failure(peer);
				},
				QueryAction::QueryFailed { .. } => break,
				action => panic!("unexpected action: {action:?}"),
			}
		}

		assert_eq!(queried, peers[..max_requests]);
	}

	#[test]
	fn requests_without_a_response_count_towards_the_request_limit() {
		let config =
			FindNodeConfig { replication_factor: 2, parallelism_factor: 100, ..default_config() };
		let max_requests = 2 * MAX_REQUESTS_PER_RESULT;

		let random_peers = |count| (0..count).map(|_| peer_to_kad(PeerId::random()));
		let schedule_all = |context: &mut FindNodeContext<Vec<u8>>| {
			std::iter::from_fn(|| context.next_action())
				.map(|action| match action {
					QueryAction::SendMessage { peer, .. } => peer,
					action => panic!("unexpected action: {action:?}"),
				})
				.collect::<Vec<_>>()
		};

		let mut context = FindNodeContext::new(config, random_peers(max_requests / 2).collect());
		let pending = schedule_all(&mut context);
		assert_eq!(pending.len(), max_requests / 2);

		context.register_response(pending[0], random_peers(2 * max_requests).collect());
		assert_eq!(schedule_all(&mut context).len(), max_requests / 2);
		assert!(context.candidates.is_empty());
	}

	#[test]
	fn completes_when_responses() {
		let config =
			FindNodeConfig { parallelism_factor: 3, replication_factor: 3, ..default_config() };

		let peer_a = PeerId::random();
		let peer_b = PeerId::random();
		let peer_c = PeerId::random();

		let in_peers_set: HashSet<_> = [peer_a, peer_b, peer_c].into_iter().collect();
		assert_eq!(in_peers_set.len(), 3);

		let in_peers = [peer_a, peer_b, peer_c].iter().map(|peer| peer_to_kad(*peer)).collect();
		let mut context = FindNodeContext::new(config, in_peers);

		// Schedule peer queries.
		for num in 0..3 {
			let event = context.next_action().unwrap();
			match event {
				QueryAction::SendMessage { query, peer, .. } => {
					assert_eq!(query, QueryId(0));
					// Added as pending.
					assert_eq!(context.pending.len(), num + 1);
					assert!(context.pending.contains_key(&peer));

					// Check the peer is the one provided.
					assert!(in_peers_set.contains(&peer));
				},
				_ => panic!("Unexpected event"),
			}
		}

		// Checks a failed query that was not initiated.
		let peer_d = PeerId::random();
		context.register_response_failure(peer_d);
		assert_eq!(context.pending.len(), 3);
		assert!(context.queried.is_empty());

		// Provide responses back.
		context.register_response(peer_a, vec![]);
		assert_eq!(context.pending.len(), 2);
		assert_eq!(context.queried.len(), 1);
		assert_eq!(context.responses.len(), 1);

		// Provide different response from peer b with peer d as candidate.
		context.register_response(peer_b, vec![peer_to_kad(peer_d)]);
		assert_eq!(context.pending.len(), 1);
		assert_eq!(context.queried.len(), 2);
		assert_eq!(context.responses.len(), 2);
		assert_eq!(context.candidates.len(), 1);

		// Peer C fails.
		context.register_response_failure(peer_c);
		assert!(context.pending.is_empty());
		assert_eq!(context.queried.len(), 3);
		assert_eq!(context.responses.len(), 2);

		// Drain the last candidate.
		let event = context.next_action().unwrap();
		match event {
			QueryAction::SendMessage { query, peer, .. } => {
				assert_eq!(query, QueryId(0));
				// Added as pending.
				assert_eq!(context.pending.len(), 1);
				assert_eq!(peer, peer_d);
			},
			_ => panic!("Unexpected event"),
		}

		// Peer D responds.
		context.register_response(peer_d, vec![]);

		// Produces the result.
		let event = context.next_action().unwrap();
		match event {
			QueryAction::QuerySucceeded { query, .. } => {
				assert_eq!(query, QueryId(0));
			},
			_ => panic!("Unexpected event"),
		};
	}

	#[test]
	fn offers_closest_responses() {
		let (closest, furthest, config) = setup_closest_responses();

		// Scenario where we should return with the number of responses.
		let in_peers = vec![peer_to_kad(furthest), peer_to_kad(closest)];
		let mut context = FindNodeContext::new(config.clone(), in_peers.into_iter().collect());

		let event = context.next_action().unwrap();
		match event {
			QueryAction::SendMessage { query, peer, .. } => {
				assert_eq!(query, QueryId(0));
				// Added as pending.
				assert_eq!(context.pending.len(), 1);
				assert!(context.pending.contains_key(&peer));

				// The closest should be queried first regardless of the input order.
				assert_eq!(closest, peer);
			},
			_ => panic!("Unexpected event"),
		}

		context.register_response(closest, vec![]);

		let event = context.next_action().unwrap();
		match event {
			QueryAction::QuerySucceeded { query } => {
				assert_eq!(query, QueryId(0));
			},
			_ => panic!("Unexpected event"),
		};
	}

	#[test]
	fn offers_closest_responses_with_better_candidates() {
		let (closest, furthest, config) = setup_closest_responses();

		// Scenario where the query is fulfilled however it continues because
		// there is a closer peer to query.
		let in_peers = vec![peer_to_kad(furthest)];
		let mut context = FindNodeContext::new(config, in_peers.into_iter().collect());

		let event = context.next_action().unwrap();
		match event {
			QueryAction::SendMessage { query, peer, .. } => {
				assert_eq!(query, QueryId(0));
				// Added as pending.
				assert_eq!(context.pending.len(), 1);
				assert!(context.pending.contains_key(&peer));

				// Furthest is the only peer available.
				assert_eq!(furthest, peer);
			},
			_ => panic!("Unexpected event"),
		}

		// Furthest node produces a response with the closest node.
		// Even if we reach a total of 1 (parallelism factor) replies, we should continue.
		context.register_response(furthest, vec![peer_to_kad(closest)]);

		let event = context.next_action().unwrap();
		match event {
			QueryAction::SendMessage { query, peer, .. } => {
				assert_eq!(query, QueryId(0));
				// Added as pending.
				assert_eq!(context.pending.len(), 1);
				assert!(context.pending.contains_key(&peer));

				// Furthest provided another peer that is closer.
				assert_eq!(closest, peer);
			},
			_ => panic!("Unexpected event"),
		}

		// Even if we have the total number of responses, we have at least one
		// inflight query which might be closer to the target.
		assert!(context.next_action().is_none());

		// Query finishes when receiving the response back.
		context.register_response(closest, vec![]);

		let event = context.next_action().unwrap();
		match event {
			QueryAction::QuerySucceeded { query, .. } => {
				assert_eq!(query, QueryId(0));
			},
			_ => panic!("Unexpected event"),
		};
	}

	#[test]
	fn keep_k_best_results() {
		let mut peers = (0..6).map(|_| PeerId::random()).collect::<Vec<_>>();
		let target = Key::from(PeerId::random());
		// Sort the peers by their distance to the target in descending order.
		peers.sort_by_key(|peer| std::cmp::Reverse(target.distance(&Key::from(*peer))));

		let config = FindNodeConfig {
			parallelism_factor: 3,
			replication_factor: 3,
			target,
			local_peer_id: PeerId::random(),
			query: QueryId(0),
		};

		let in_peers = vec![peers[0], peers[1], peers[2]]
			.iter()
			.map(|peer| peer_to_kad(*peer))
			.collect();
		let mut context = FindNodeContext::new(config, in_peers);

		// Schedule peer queries.
		for num in 0..3 {
			let event = context.next_action().unwrap();
			match event {
				QueryAction::SendMessage { query, peer, .. } => {
					assert_eq!(query, QueryId(0));
					// Added as pending.
					assert_eq!(context.pending.len(), num + 1);
					assert!(context.pending.contains_key(&peer));
				},
				_ => panic!("Unexpected event"),
			}
		}

		// Each peer responds with a better (closer) peer.
		context.register_response(peers[0], vec![peer_to_kad(peers[3])]);
		context.register_response(peers[1], vec![peer_to_kad(peers[4])]);
		context.register_response(peers[2], vec![peer_to_kad(peers[5])]);

		// Must schedule better peers.
		for num in 0..3 {
			let event = context.next_action().unwrap();
			match event {
				QueryAction::SendMessage { query, peer, .. } => {
					assert_eq!(query, QueryId(0));
					// Added as pending.
					assert_eq!(context.pending.len(), num + 1);
					assert!(context.pending.contains_key(&peer));
				},
				_ => panic!("Unexpected event"),
			}
		}

		context.register_response(peers[3], vec![]);
		context.register_response(peers[4], vec![]);
		context.register_response(peers[5], vec![]);

		// Produces the result.
		let event = context.next_action().unwrap();
		match event {
			QueryAction::QuerySucceeded { query } => {
				assert_eq!(query, QueryId(0));
			},
			_ => panic!("Unexpected event"),
		};

		// Because the FindNode query keeps a window of the best K (3 in this case) peers,
		// we expect to produce the best K peers. As opposed to having only the last entry
		// updated, which would have produced [peer[0], peer[1], peer[5]].

		// Check the responses.
		let responses = context.responses.values().map(|peer| peer.peer).collect::<Vec<_>>();
		// Note: peers are returned in order closest to the target, our `peers` input is sorted in
		// decreasing order.
		assert_eq!(responses, [peers[5], peers[4], peers[3]]);
	}
}
