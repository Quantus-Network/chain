// Copyright 2024 litep2p developers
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

//! Limits for the transport manager.

use crate::types::ConnectionId;

use std::{
	collections::{HashMap, HashSet},
	net::{IpAddr, Ipv6Addr},
};

/// Collapse a remote address into the key used for per-IP inbound limits.
///
/// IPv4-mapped IPv6 addresses count as IPv4. Other IPv6 addresses are grouped
/// by `/64` so a single advertised prefix cannot bypass the cap.
fn inbound_ip_key(ip: IpAddr) -> IpAddr {
	match ip {
		IpAddr::V4(v4) => IpAddr::V4(v4),
		IpAddr::V6(v6) =>
			if let Some(v4) = v6.to_ipv4_mapped() {
				IpAddr::V4(v4)
			} else {
				let mut octets = v6.octets();
				octets[8..].fill(0);
				IpAddr::V6(Ipv6Addr::from(octets))
			},
	}
}

/// Collapse an [`inbound_ip_key`] into the coarser key used for pending limits.
///
/// Pending slots are the scarcest inbound resource and a single host is often
/// handed a whole IPv6 `/48`, so IPv6 pending connections are grouped by `/48`.
fn pending_ip_key(ip_key: IpAddr) -> IpAddr {
	match ip_key {
		IpAddr::V4(v4) => IpAddr::V4(v4),
		IpAddr::V6(v6) => {
			let mut octets = v6.octets();
			octets[6..].fill(0);
			IpAddr::V6(Ipv6Addr::from(octets))
		},
	}
}

/// Configuration for the connection limits.
#[derive(Debug, Clone, Default)]
pub struct ConnectionLimitsConfig {
	/// Maximum number of incoming connections that can be established.
	max_incoming_connections: Option<usize>,
	/// Maximum number of outgoing connections that can be established.
	max_outgoing_connections: Option<usize>,
	/// Maximum number of incoming connections that have been accepted but not
	/// yet established (in handshake / negotiation).
	///
	/// This must be set independently of [`Self::max_incoming_connections`]:
	/// established-only limits do not bound pre-handshake sockets, which hold a
	/// file descriptor until negotiation times out.
	///
	/// When the pool is full, a newcomer from a source holding fewer pending
	/// connections than the heaviest source evicts that source's oldest one.
	max_pending_incoming_connections: Option<usize>,
	/// Maximum number of incoming connections (pending + established) from one
	/// source IP (IPv6 grouped by `/64`).
	max_incoming_connections_per_ip: Option<usize>,
	/// Maximum number of not-yet-established incoming connections from one
	/// source IP (IPv6 grouped by `/48`).
	///
	/// Separate from [`Self::max_incoming_connections_per_ip`], which also counts
	/// established connections and so lets a few sources fill
	/// [`Self::max_pending_incoming_connections`].
	max_pending_incoming_connections_per_ip: Option<usize>,
}

impl ConnectionLimitsConfig {
	/// Configures the maximum number of incoming connections that can be established.
	pub fn max_incoming_connections(mut self, limit: Option<usize>) -> Self {
		self.max_incoming_connections = limit;
		self
	}

	/// Configures the maximum number of outgoing connections that can be established.
	pub fn max_outgoing_connections(mut self, limit: Option<usize>) -> Self {
		self.max_outgoing_connections = limit;
		self
	}

	/// Configures the maximum number of incoming connections in handshake.
	pub fn max_pending_incoming_connections(mut self, limit: Option<usize>) -> Self {
		self.max_pending_incoming_connections = limit;
		self
	}

	/// Configures the maximum number of incoming connections (pending + established)
	/// allowed from one source IP.
	pub fn max_incoming_connections_per_ip(mut self, limit: Option<usize>) -> Self {
		self.max_incoming_connections_per_ip = limit;
		self
	}

	/// Configures the maximum number of incoming connections in handshake allowed
	/// from one source IP.
	pub fn max_pending_incoming_connections_per_ip(mut self, limit: Option<usize>) -> Self {
		self.max_pending_incoming_connections_per_ip = limit;
		self
	}
}

/// Error type for connection limits.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum ConnectionLimitsError {
	/// Maximum number of incoming connections exceeded.
	MaxIncomingConnectionsExceeded,
	/// Maximum number of outgoing connections exceeded.
	MaxOutgoingConnectionsExceeded,
	/// Maximum number of incoming connections from one source IP exceeded.
	MaxIncomingConnectionsPerIpExceeded,
	/// Maximum number of incoming connections in handshake from one source IP exceeded.
	MaxPendingIncomingConnectionsPerIpExceeded,
}

/// Connection limits.
#[derive(Debug, Clone)]
pub struct ConnectionLimits {
	/// Configuration for the connection limits.
	config: ConnectionLimitsConfig,

	/// Incoming connections that have been accepted but not yet established,
	/// with their admission order.
	pending_incoming: HashMap<ConnectionId, u64>,
	/// Admission order of the next pending connection.
	next_admission: u64,
	/// Established incoming connections.
	incoming_connections: HashSet<ConnectionId>,
	/// Established outgoing connections.
	outgoing_connections: HashSet<ConnectionId>,
	/// Remote IP key for each tracked incoming connection.
	connection_ips: HashMap<ConnectionId, IpAddr>,
	/// Incoming connections (pending + established) per IP key.
	incoming_per_ip: HashMap<IpAddr, usize>,
	/// Pending incoming connections per pending IP key.
	pending_per_ip: HashMap<IpAddr, usize>,
}

impl ConnectionLimits {
	/// Creates a new connection limits instance.
	pub fn new(config: ConnectionLimitsConfig) -> Self {
		let max_incoming_connections = config.max_incoming_connections.unwrap_or(0);
		let max_outgoing_connections = config.max_outgoing_connections.unwrap_or(0);
		let max_pending_incoming = config.max_pending_incoming_connections.unwrap_or(0);

		Self {
			config,
			pending_incoming: HashMap::with_capacity(max_pending_incoming),
			next_admission: 0,
			incoming_connections: HashSet::with_capacity(max_incoming_connections),
			outgoing_connections: HashSet::with_capacity(max_outgoing_connections),
			connection_ips: HashMap::new(),
			incoming_per_ip: HashMap::new(),
			pending_per_ip: HashMap::new(),
		}
	}

	/// Called when dialing an address.
	///
	/// Returns the number of outgoing connections permitted to be established.
	/// It is guaranteed that at least one connection can be established if the method returns `Ok`.
	/// The number of available outgoing connections can influence the maximum parallel dials to a
	/// single address.
	///
	/// If the maximum number of outgoing connections is not set, `Ok(usize::MAX)` is returned.
	pub fn on_dial_address(&mut self) -> Result<usize, ConnectionLimitsError> {
		if let Some(max_outgoing_connections) = self.config.max_outgoing_connections {
			if self.outgoing_connections.len() >= max_outgoing_connections {
				return Err(ConnectionLimitsError::MaxOutgoingConnectionsExceeded);
			}

			return Ok(max_outgoing_connections - self.outgoing_connections.len());
		}

		Ok(usize::MAX)
	}

	/// Called before accepting a new incoming connection, including pre-handshake.
	///
	/// Counts the connection against pending (and combined incoming) limits so
	/// unauthenticated peers cannot exhaust file descriptors. Returns the pending
	/// connection evicted to make room, if any; the caller must abort it.
	pub fn on_incoming(
		&mut self,
		connection_id: ConnectionId,
		ip: IpAddr,
	) -> Result<Option<ConnectionId>, ConnectionLimitsError> {
		let ip_key = inbound_ip_key(ip);
		let pending_key = pending_ip_key(ip_key);

		if let Some(max_pending_per_ip) = self.config.max_pending_incoming_connections_per_ip {
			if self.pending_per_ip.get(&pending_key).copied().unwrap_or(0) >= max_pending_per_ip {
				return Err(ConnectionLimitsError::MaxPendingIncomingConnectionsPerIpExceeded);
			}
		}

		if let Some(max_per_ip) = self.config.max_incoming_connections_per_ip {
			if self.incoming_per_ip.get(&ip_key).copied().unwrap_or(0) >= max_per_ip {
				return Err(ConnectionLimitsError::MaxIncomingConnectionsPerIpExceeded);
			}
		}

		if let Some(max_incoming_connections) = self.config.max_incoming_connections {
			if self.pending_incoming.len() + self.incoming_connections.len() >=
				max_incoming_connections
			{
				return Err(ConnectionLimitsError::MaxIncomingConnectionsExceeded);
			}
		}

		let mut evicted = None;
		if let Some(max_pending) = self.config.max_pending_incoming_connections {
			if self.pending_incoming.len() >= max_pending {
				let victim = self
					.evictable_pending(pending_key)
					.ok_or(ConnectionLimitsError::MaxIncomingConnectionsExceeded)?;
				self.on_pending_incoming_failed(victim);
				evicted = Some(victim);
			}
		}

		self.pending_incoming.insert(connection_id, self.next_admission);
		self.next_admission += 1;
		self.connection_ips.insert(connection_id, ip_key);
		*self.incoming_per_ip.entry(ip_key).or_insert(0) += 1;
		*self.pending_per_ip.entry(pending_key).or_insert(0) += 1;

		Ok(evicted)
	}

	/// The oldest pending connection of the source holding the most pending
	/// connections, if that source holds more than `newcomer_key` does.
	///
	/// Picking from the heaviest source keeps a pool full of one party's
	/// connections from locking everyone else out, while a source that already
	/// holds its fair share cannot evict anyone.
	fn evictable_pending(&self, newcomer_key: IpAddr) -> Option<ConnectionId> {
		let newcomer_count = self.pending_per_ip.get(&newcomer_key).copied().unwrap_or(0);
		let heaviest_count = self.pending_per_ip.values().copied().max()?;
		if heaviest_count <= newcomer_count {
			return None;
		}

		self.pending_incoming
			.iter()
			.filter(|(connection_id, _)| {
				self.connection_ips.get(connection_id).is_some_and(|ip_key| {
					self.pending_per_ip.get(&pending_ip_key(*ip_key)) == Some(&heaviest_count)
				})
			})
			.min_by_key(|(_, admission)| **admission)
			.map(|(connection_id, _)| *connection_id)
	}

	fn release_ip(&mut self, connection_id: ConnectionId) {
		if let Some(ip) = self.connection_ips.remove(&connection_id) {
			if let Some(count) = self.incoming_per_ip.get_mut(&ip) {
				*count = count.saturating_sub(1);
				if *count == 0 {
					self.incoming_per_ip.remove(&ip);
				}
			}
		}
	}

	/// Remove `connection_id` from the pending set, returning whether it was there.
	fn remove_pending(&mut self, connection_id: ConnectionId) -> bool {
		if self.pending_incoming.remove(&connection_id).is_none() {
			return false;
		}
		if let Some(ip) = self.connection_ips.get(&connection_id) {
			let pending_key = pending_ip_key(*ip);
			if let Some(count) = self.pending_per_ip.get_mut(&pending_key) {
				*count = count.saturating_sub(1);
				if *count == 0 {
					self.pending_per_ip.remove(&pending_key);
				}
			}
		}
		true
	}

	/// Called when a pending incoming connection fails or is rejected before
	/// it is established.
	pub fn on_pending_incoming_failed(&mut self, connection_id: ConnectionId) {
		if self.remove_pending(connection_id) {
			self.release_ip(connection_id);
		}
	}

	/// Called when a new connection is established.
	///
	/// Returns an error if the connection cannot be accepted due to connection limits.
	pub fn can_accept_connection(
		&mut self,
		is_listener: bool,
	) -> Result<(), ConnectionLimitsError> {
		// Check connection limits.
		if is_listener {
			if let Some(max_incoming_connections) = self.config.max_incoming_connections {
				if self.incoming_connections.len() >= max_incoming_connections {
					return Err(ConnectionLimitsError::MaxIncomingConnectionsExceeded);
				}
			}
		} else if let Some(max_outgoing_connections) = self.config.max_outgoing_connections {
			if self.outgoing_connections.len() >= max_outgoing_connections {
				return Err(ConnectionLimitsError::MaxOutgoingConnectionsExceeded);
			}
		}

		Ok(())
	}

	/// Accept an established connection.
	///
	/// # Note
	///
	/// This method should be called after the `Self::can_accept_connection` method
	/// to ensure that the connection can be accepted.
	pub fn accept_established_connection(
		&mut self,
		connection_id: ConnectionId,
		is_listener: bool,
	) {
		if is_listener {
			self.remove_pending(connection_id);
			if self.config.max_incoming_connections.is_some() {
				self.incoming_connections.insert(connection_id);
			}
		} else if self.config.max_outgoing_connections.is_some() {
			self.outgoing_connections.insert(connection_id);
		}
	}

	/// Called when a connection is closed.
	pub fn on_connection_closed(&mut self, connection_id: ConnectionId) {
		self.remove_pending(connection_id);
		self.incoming_connections.remove(&connection_id);
		self.outgoing_connections.remove(&connection_id);
		self.release_ip(connection_id);
	}
}

#[cfg(test)]
mod tests {
	use super::*;
	use crate::types::ConnectionId;
	use std::net::{Ipv4Addr, Ipv6Addr};

	fn v4(a: u8, b: u8, c: u8, d: u8) -> IpAddr {
		IpAddr::V4(Ipv4Addr::new(a, b, c, d))
	}

	#[test]
	fn connection_limits() {
		let config = ConnectionLimitsConfig::default()
			.max_incoming_connections(Some(3))
			.max_outgoing_connections(Some(2));
		let mut limits = ConnectionLimits::new(config);

		let connection_id_in_1 = ConnectionId::random();
		let connection_id_in_2 = ConnectionId::random();
		let connection_id_out_1 = ConnectionId::random();
		let connection_id_out_2 = ConnectionId::random();
		let connection_id_in_3 = ConnectionId::random();

		// Establish incoming connection.
		assert!(limits.can_accept_connection(true).is_ok());
		limits.accept_established_connection(connection_id_in_1, true);
		assert_eq!(limits.incoming_connections.len(), 1);

		assert!(limits.can_accept_connection(true).is_ok());
		limits.accept_established_connection(connection_id_in_2, true);
		assert_eq!(limits.incoming_connections.len(), 2);

		assert!(limits.can_accept_connection(true).is_ok());
		limits.accept_established_connection(connection_id_in_3, true);
		assert_eq!(limits.incoming_connections.len(), 3);

		assert_eq!(
			limits.can_accept_connection(true).unwrap_err(),
			ConnectionLimitsError::MaxIncomingConnectionsExceeded
		);
		assert_eq!(limits.incoming_connections.len(), 3);

		// Establish outgoing connection.
		assert!(limits.can_accept_connection(false).is_ok());
		limits.accept_established_connection(connection_id_out_1, false);
		assert_eq!(limits.incoming_connections.len(), 3);
		assert_eq!(limits.outgoing_connections.len(), 1);

		assert!(limits.can_accept_connection(false).is_ok());
		limits.accept_established_connection(connection_id_out_2, false);
		assert_eq!(limits.incoming_connections.len(), 3);
		assert_eq!(limits.outgoing_connections.len(), 2);

		assert_eq!(
			limits.can_accept_connection(false).unwrap_err(),
			ConnectionLimitsError::MaxOutgoingConnectionsExceeded
		);

		// Close connections with peer a.
		limits.on_connection_closed(connection_id_in_1);
		assert_eq!(limits.incoming_connections.len(), 2);
		assert_eq!(limits.outgoing_connections.len(), 2);

		limits.on_connection_closed(connection_id_out_1);
		assert_eq!(limits.incoming_connections.len(), 2);
		assert_eq!(limits.outgoing_connections.len(), 1);
	}

	#[test]
	fn pending_incoming_counts_against_limits() {
		let config = ConnectionLimitsConfig::default()
			.max_incoming_connections(Some(3))
			.max_pending_incoming_connections(Some(2));
		let mut limits = ConnectionLimits::new(config);

		let pending_1 = ConnectionId::random();
		let pending_2 = ConnectionId::random();
		let pending_3 = ConnectionId::random();

		assert!(limits.on_incoming(pending_1, v4(1, 1, 1, 1)).is_ok());
		assert_eq!(limits.pending_incoming.len(), 1);
		assert!(limits.on_incoming(pending_2, v4(1, 1, 1, 1)).is_ok());
		assert_eq!(limits.pending_incoming.len(), 2);
		assert_eq!(
			limits.on_incoming(pending_3, v4(1, 1, 1, 1)).unwrap_err(),
			ConnectionLimitsError::MaxIncomingConnectionsExceeded
		);
		assert_eq!(limits.pending_incoming.len(), 2);

		limits.accept_established_connection(pending_1, true);
		assert_eq!(limits.pending_incoming.len(), 1);
		assert_eq!(limits.incoming_connections.len(), 1);

		assert!(limits.on_incoming(pending_3, v4(1, 1, 1, 1)).is_ok());
		assert_eq!(limits.pending_incoming.len(), 2);

		limits.on_pending_incoming_failed(pending_2);
		assert_eq!(limits.pending_incoming.len(), 1);
		assert!(limits.on_incoming(pending_2, v4(1, 1, 1, 1)).is_ok());
	}

	#[test]
	fn pending_plus_established_cannot_exceed_incoming_max() {
		let config = ConnectionLimitsConfig::default().max_incoming_connections(Some(2));
		let mut limits = ConnectionLimits::new(config);

		let a = ConnectionId::random();
		let b = ConnectionId::random();
		let c = ConnectionId::random();

		assert!(limits.on_incoming(a, v4(1, 1, 1, 1)).is_ok());
		limits.accept_established_connection(a, true);
		assert!(limits.on_incoming(b, v4(1, 1, 1, 1)).is_ok());
		assert_eq!(
			limits.on_incoming(c, v4(1, 1, 1, 1)).unwrap_err(),
			ConnectionLimitsError::MaxIncomingConnectionsExceeded
		);

		limits.on_pending_incoming_failed(b);
		assert!(limits.on_incoming(c, v4(1, 1, 1, 1)).is_ok());
	}

	#[test]
	fn per_ip_cap_counts_pending_and_established() {
		let config = ConnectionLimitsConfig::default().max_incoming_connections_per_ip(Some(2));
		let mut limits = ConnectionLimits::new(config);

		let a = ConnectionId::random();
		let b = ConnectionId::random();
		let c = ConnectionId::random();
		let other = ConnectionId::random();
		let ip = v4(10, 0, 0, 1);
		let other_ip = v4(10, 0, 0, 2);

		assert!(limits.on_incoming(a, ip).is_ok());
		limits.accept_established_connection(a, true);
		assert!(limits.on_incoming(b, ip).is_ok());
		assert_eq!(
			limits.on_incoming(c, ip).unwrap_err(),
			ConnectionLimitsError::MaxIncomingConnectionsPerIpExceeded
		);
		assert!(limits.on_incoming(other, other_ip).is_ok());

		limits.on_pending_incoming_failed(b);
		assert!(limits.on_incoming(c, ip).is_ok());

		limits.on_connection_closed(a);
		assert!(limits.on_incoming(b, ip).is_ok());
	}

	#[test]
	fn ipv4_mapped_ipv6_shares_ipv4_bucket() {
		let config = ConnectionLimitsConfig::default().max_incoming_connections_per_ip(Some(1));
		let mut limits = ConnectionLimits::new(config);

		let first = ConnectionId::random();
		let second = ConnectionId::random();
		let v4_ip = v4(192, 0, 2, 1);
		let mapped = IpAddr::V6(Ipv4Addr::new(192, 0, 2, 1).to_ipv6_mapped());

		assert!(limits.on_incoming(first, v4_ip).is_ok());
		assert_eq!(
			limits.on_incoming(second, mapped).unwrap_err(),
			ConnectionLimitsError::MaxIncomingConnectionsPerIpExceeded
		);
	}

	#[test]
	fn ipv6_addresses_are_grouped_by_slash_64() {
		let config = ConnectionLimitsConfig::default().max_incoming_connections_per_ip(Some(1));
		let mut limits = ConnectionLimits::new(config);

		let first = ConnectionId::random();
		let same_prefix = ConnectionId::random();
		let other_prefix = ConnectionId::random();

		let a: IpAddr = "2001:db8:1:2::1".parse().unwrap();
		let b: IpAddr = "2001:db8:1:2::ffff".parse().unwrap();
		let c: IpAddr = "2001:db8:1:3::1".parse().unwrap();

		assert_eq!(inbound_ip_key(a), IpAddr::V6("2001:db8:1:2::".parse::<Ipv6Addr>().unwrap()));
		assert_eq!(inbound_ip_key(a), inbound_ip_key(b));
		assert_ne!(inbound_ip_key(a), inbound_ip_key(c));

		assert!(limits.on_incoming(first, a).is_ok());
		assert_eq!(
			limits.on_incoming(same_prefix, b).unwrap_err(),
			ConnectionLimitsError::MaxIncomingConnectionsPerIpExceeded
		);
		assert!(limits.on_incoming(other_prefix, c).is_ok());
	}

	/// Production limits: 128 pending, 16 per IP, 4 pending per IP. Eight
	/// addresses holding their pending share leave room for everyone else.
	#[test]
	fn a_few_addresses_cannot_fill_the_pending_pool() {
		let config = ConnectionLimitsConfig::default()
			.max_incoming_connections(Some(10_000))
			.max_pending_incoming_connections(Some(128))
			.max_incoming_connections_per_ip(Some(16))
			.max_pending_incoming_connections_per_ip(Some(4));
		let mut limits = ConnectionLimits::new(config);

		for host in 1..=8u8 {
			let ip = v4(203, 0, 113, host);
			for _ in 0..4 {
				assert!(limits.on_incoming(ConnectionId::random(), ip).is_ok());
			}
			assert_eq!(
				limits.on_incoming(ConnectionId::random(), ip).unwrap_err(),
				ConnectionLimitsError::MaxPendingIncomingConnectionsPerIpExceeded
			);
		}
		assert_eq!(limits.pending_incoming.len(), 32);

		let honest = [v4(198, 51, 100, 1), "2001:db8:aaaa::1".parse().unwrap()];
		for ip in honest {
			assert_eq!(limits.on_incoming(ConnectionId::random(), ip), Ok(None));
		}
	}

	#[test]
	fn established_connection_frees_its_pending_per_ip_slot() {
		let config = ConnectionLimitsConfig::default()
			.max_pending_incoming_connections_per_ip(Some(1))
			.max_incoming_connections_per_ip(Some(2));
		let mut limits = ConnectionLimits::new(config);
		let ip = v4(203, 0, 113, 9);

		let first = ConnectionId::random();
		assert!(limits.on_incoming(first, ip).is_ok());
		assert_eq!(
			limits.on_incoming(ConnectionId::random(), ip).unwrap_err(),
			ConnectionLimitsError::MaxPendingIncomingConnectionsPerIpExceeded
		);

		limits.accept_established_connection(first, true);
		let second = ConnectionId::random();
		assert!(limits.on_incoming(second, ip).is_ok());
		limits.accept_established_connection(second, true);
		assert_eq!(
			limits.on_incoming(ConnectionId::random(), ip).unwrap_err(),
			ConnectionLimitsError::MaxIncomingConnectionsPerIpExceeded
		);

		limits.on_connection_closed(first);
		limits.on_connection_closed(second);
		assert!(limits.pending_per_ip.is_empty());
		assert!(limits.incoming_per_ip.is_empty());
	}

	#[test]
	fn ipv6_pending_connections_are_grouped_by_slash_48() {
		let config =
			ConnectionLimitsConfig::default().max_pending_incoming_connections_per_ip(Some(1));
		let mut limits = ConnectionLimits::new(config);

		let a: IpAddr = "2001:db8:1:2::1".parse().unwrap();
		let same_48: IpAddr = "2001:db8:1:ffff::1".parse().unwrap();
		let other_48: IpAddr = "2001:db8:2::1".parse().unwrap();

		assert!(limits.on_incoming(ConnectionId::random(), a).is_ok());
		assert_eq!(
			limits.on_incoming(ConnectionId::random(), same_48).unwrap_err(),
			ConnectionLimitsError::MaxPendingIncomingConnectionsPerIpExceeded
		);
		assert!(limits.on_incoming(ConnectionId::random(), other_48).is_ok());
	}

	/// A full pool admits a newcomer from a lighter source by evicting the oldest
	/// pending connection of the heaviest one; a source already holding its share
	/// is refused.
	#[test]
	fn full_pending_pool_evicts_the_heaviest_source() {
		let config = ConnectionLimitsConfig::default().max_pending_incoming_connections(Some(4));
		let mut limits = ConnectionLimits::new(config);
		let heavy = v4(203, 0, 113, 1);
		let light = v4(203, 0, 113, 2);
		let newcomer = v4(203, 0, 113, 3);

		let heavy_first = ConnectionId::random();
		assert_eq!(limits.on_incoming(heavy_first, heavy), Ok(None));
		for _ in 0..2 {
			assert_eq!(limits.on_incoming(ConnectionId::random(), heavy), Ok(None));
		}
		let light_first = ConnectionId::random();
		assert_eq!(limits.on_incoming(light_first, light), Ok(None));
		assert_eq!(limits.pending_incoming.len(), 4);

		assert_eq!(limits.on_incoming(ConnectionId::random(), newcomer), Ok(Some(heavy_first)));
		assert_eq!(limits.pending_incoming.len(), 4);
		assert_eq!(limits.pending_per_ip[&heavy], 2);
		assert_eq!(limits.incoming_per_ip[&heavy], 2);

		// `heavy` still holds the most, so `light` may evict again, but not a third time.
		assert!(matches!(limits.on_incoming(ConnectionId::random(), light), Ok(Some(_))));
		assert_eq!(limits.pending_per_ip[&heavy], 1);
		assert_eq!(limits.pending_per_ip[&light], 2);
		assert_eq!(
			limits.on_incoming(ConnectionId::random(), light).unwrap_err(),
			ConnectionLimitsError::MaxIncomingConnectionsExceeded
		);
		assert!(limits.pending_incoming.contains_key(&light_first));
	}

	#[test]
	fn eviction_among_equal_sources_takes_the_oldest() {
		let config = ConnectionLimitsConfig::default().max_pending_incoming_connections(Some(3));
		let mut limits = ConnectionLimits::new(config);

		let oldest = ConnectionId::random();
		assert_eq!(limits.on_incoming(oldest, v4(203, 0, 113, 1)), Ok(None));
		assert_eq!(limits.on_incoming(ConnectionId::random(), v4(203, 0, 113, 2)), Ok(None));
		assert_eq!(limits.on_incoming(ConnectionId::random(), v4(203, 0, 113, 3)), Ok(None));

		assert_eq!(
			limits.on_incoming(ConnectionId::random(), v4(203, 0, 113, 4)),
			Ok(Some(oldest))
		);
		assert!(!limits.pending_incoming.contains_key(&oldest));
		assert!(!limits.connection_ips.contains_key(&oldest));
	}
}
