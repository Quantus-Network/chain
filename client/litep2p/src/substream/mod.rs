// Copyright 2020 Parity Technologies (UK) Ltd.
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

//! Substream-related helper code.

use crate::{
	codec::ProtocolCodec, error::SubstreamError, transport::tcp, types::SubstreamId, PeerId,
};

#[cfg(feature = "websocket")]
use crate::transport::websocket;

use bytes::{Buf, Bytes, BytesMut};
use futures::{Sink, Stream};
use tokio::io::{AsyncRead, AsyncWrite, AsyncWriteExt, ReadBuf};
use unsigned_varint::{decode, encode};

use std::{
	collections::{hash_map::Entry, HashMap, VecDeque},
	fmt,
	future::Future,
	hash::Hash,
	io::ErrorKind,
	pin::Pin,
	task::{Context, Poll},
	time::Duration,
};

/// Logging target for the file.
const LOG_TARGET: &str = "litep2p::substream";

/// How long a frame may stay incomplete once a read has stalled in the middle of it.
///
/// The reader keeps the bytes of a frame it has received so far until the frame is
/// complete. Without a deadline a peer that declares a frame and withholds its last
/// byte keeps every byte it did send resident until the connection closes, on every
/// protocol that keeps a substream open without its own read timeout (notifications,
/// bitswap). The deadline is measured from the first stall of the frame, not from its
/// last byte, so trickling bytes does not extend it. It is generous enough for an
/// honest peer to finish the largest frame any protocol accepts over a slow link.
pub const PARTIAL_FRAME_TIMEOUT: Duration = Duration::from_secs(60);

/// How long queued frames may go without the transport accepting a single byte of them.
///
/// Once the remote stops reading, the multiplexer window fills and every frame queued
/// on the substream stays in memory while the peer looks connected. Unlike
/// [`PARTIAL_FRAME_TIMEOUT`] the deadline restarts whenever bytes are written: a slow
/// reader is legitimate and costs at most the 64 KiB backpressure boundary, so only a
/// peer that makes no progress at all is cut off.
pub const WRITE_STALL_TIMEOUT: Duration = Duration::from_secs(60);

/// Arm `deadline` for `timeout` if it is not armed yet, and report whether it has passed.
fn poll_deadline(
	deadline: &mut Option<Pin<Box<tokio::time::Sleep>>>,
	timeout: Duration,
	cx: &mut Context<'_>,
) -> Poll<()> {
	deadline
		.get_or_insert_with(|| Box::pin(tokio::time::sleep(timeout)))
		.as_mut()
		.poll(cx)
}

macro_rules! poll_flush {
	($substream:expr, $cx:ident) => {{
		match $substream {
			SubstreamType::Tcp(substream) => Pin::new(substream).poll_flush($cx),
			#[cfg(feature = "websocket")]
			SubstreamType::WebSocket(substream) => Pin::new(substream).poll_flush($cx),
			#[cfg(test)]
			SubstreamType::Mock(_) => unreachable!(),
			#[cfg(test)]
			SubstreamType::Io(substream) => Pin::new(substream).poll_flush($cx),
		}
	}};
}

macro_rules! poll_write {
	($substream:expr, $cx:ident, $frame:expr) => {{
		match $substream {
			SubstreamType::Tcp(substream) => Pin::new(substream).poll_write($cx, $frame),
			#[cfg(feature = "websocket")]
			SubstreamType::WebSocket(substream) => Pin::new(substream).poll_write($cx, $frame),
			#[cfg(test)]
			SubstreamType::Mock(_) => unreachable!(),
			#[cfg(test)]
			SubstreamType::Io(substream) => Pin::new(substream).poll_write($cx, $frame),
		}
	}};
}

macro_rules! poll_read {
	($substream:expr, $cx:ident, $buffer:expr) => {{
		match $substream {
			SubstreamType::Tcp(substream) => Pin::new(substream).poll_read($cx, $buffer),
			#[cfg(feature = "websocket")]
			SubstreamType::WebSocket(substream) => Pin::new(substream).poll_read($cx, $buffer),
			#[cfg(test)]
			SubstreamType::Mock(_) => unreachable!(),
			#[cfg(test)]
			SubstreamType::Io(substream) => Pin::new(substream).poll_read($cx, $buffer),
		}
	}};
}

macro_rules! poll_shutdown {
	($substream:expr, $cx:ident) => {{
		match $substream {
			SubstreamType::Tcp(substream) => Pin::new(substream).poll_shutdown($cx),
			#[cfg(feature = "websocket")]
			SubstreamType::WebSocket(substream) => Pin::new(substream).poll_shutdown($cx),
			#[cfg(test)]
			SubstreamType::Mock(substream) => {
				let _ = Pin::new(substream).poll_close($cx);
				todo!();
			},
			#[cfg(test)]
			SubstreamType::Io(substream) => Pin::new(substream).poll_shutdown($cx),
		}
	}};
}

macro_rules! delegate_poll_next {
	($substream:expr, $cx:ident) => {{
		#[cfg(test)]
		if let SubstreamType::Mock(inner) = $substream {
			return Pin::new(inner).poll_next($cx);
		}
	}};
}

macro_rules! delegate_poll_ready {
	($substream:expr, $cx:ident) => {{
		#[cfg(test)]
		if let SubstreamType::Mock(inner) = $substream {
			return Pin::new(inner).poll_ready($cx);
		}
	}};
}

macro_rules! delegate_start_send {
	($substream:expr, $item:ident) => {{
		#[cfg(test)]
		if let SubstreamType::Mock(inner) = $substream {
			return Pin::new(inner).start_send($item);
		}
	}};
}

macro_rules! delegate_poll_flush {
	($substream:expr, $cx:ident) => {{
		#[cfg(test)]
		if let SubstreamType::Mock(inner) = $substream {
			return Pin::new(inner).poll_flush($cx);
		}
	}};
}

macro_rules! check_size {
	($max_size:expr, $size:expr) => {{
		if let Some(max_size) = $max_size {
			if $size > max_size {
				return Err(SubstreamError::IoError(ErrorKind::PermissionDenied).into());
			}
		}
	}};
}

/// Substream type.
enum SubstreamType {
	Tcp(tcp::Substream),
	#[cfg(feature = "websocket")]
	WebSocket(websocket::Substream),
	#[cfg(test)]
	Mock(Box<dyn crate::mock::substream::Substream>),
	/// In-memory duplex, used to exercise framing without a socket.
	#[cfg(test)]
	Io(tokio::io::DuplexStream),
}

impl fmt::Debug for SubstreamType {
	fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
		match self {
			Self::Tcp(_) => write!(f, "Tcp"),
			#[cfg(feature = "websocket")]
			Self::WebSocket(_) => write!(f, "WebSocket"),
			#[cfg(test)]
			Self::Mock(_) => write!(f, "Mock"),
			#[cfg(test)]
			Self::Io(_) => write!(f, "Io"),
		}
	}
}

/// Backpressure boundary for `Sink`.
const BACKPRESSURE_BOUNDARY: usize = 65536;

/// `Litep2p` substream type.
///
/// Implements [`tokio::io::AsyncRead`]/[`tokio::io::AsyncWrite`] traits which can be wrapped
/// in a `Framed` to implement a custom codec.
///
/// In case a codec for the protocol was specified,
/// [`Sink::send()`](futures::Sink)/[`Stream::next()`](futures::Stream) are also provided which
/// implement the necessary framing to read/write codec-encoded messages from the underlying socket.
pub struct Substream {
	/// Remote peer ID.
	peer: PeerId,

	// Inner substream.
	substream: SubstreamType,

	/// Substream ID.
	substream_id: SubstreamId,

	/// Protocol codec.
	codec: ProtocolCodec,

	/// Tighter limit on the frames read from this substream than the codec's, if any.
	/// See [`Self::limit_reads_to()`].
	max_read_size: Option<usize>,

	pending_out_frames: VecDeque<Bytes>,
	pending_out_bytes: usize,
	pending_out_frame: Option<Bytes>,

	read_buffer: BytesMut,
	offset: usize,
	pending_frames: VecDeque<BytesMut>,
	current_frame_size: Option<usize>,

	/// Deadline of the frame being read: armed the first time a read stalls with a
	/// frame in progress, cleared when the frame is emitted. See
	/// [`PARTIAL_FRAME_TIMEOUT`].
	frame_deadline: Option<Pin<Box<tokio::time::Sleep>>>,

	/// Deadline for the transport to accept more of the queued frames: armed when a
	/// write stalls, cleared whenever bytes are written. See [`WRITE_STALL_TIMEOUT`].
	write_deadline: Option<Pin<Box<tokio::time::Sleep>>>,

	size_vec: BytesMut,
}

impl fmt::Debug for Substream {
	fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
		f.debug_struct("Substream")
			.field("peer", &self.peer)
			.field("substream_id", &self.substream_id)
			.field("codec", &self.codec)
			.field("protocol", &self.substream)
			.finish()
	}
}

impl Substream {
	/// Create new [`Substream`].
	fn new(
		peer: PeerId,
		substream_id: SubstreamId,
		substream: SubstreamType,
		codec: ProtocolCodec,
	) -> Self {
		Self {
			peer,
			substream,
			codec,
			max_read_size: None,
			substream_id,
			read_buffer: BytesMut::zeroed(1024),
			offset: 0usize,
			pending_frames: VecDeque::new(),
			current_frame_size: None,
			frame_deadline: None,
			write_deadline: None,
			pending_out_bytes: 0usize,
			pending_out_frames: VecDeque::new(),
			pending_out_frame: None,
			size_vec: BytesMut::zeroed(10),
		}
	}

	/// Create new [`Substream`] for TCP.
	pub(crate) fn new_tcp(
		peer: PeerId,
		substream_id: SubstreamId,
		substream: tcp::Substream,
		codec: ProtocolCodec,
	) -> Self {
		tracing::trace!(target: LOG_TARGET, ?peer, ?codec, "create new substream for tcp");

		Self::new(peer, substream_id, SubstreamType::Tcp(substream), codec)
	}

	/// Create new [`Substream`] for WebSocket.
	#[cfg(feature = "websocket")]
	pub(crate) fn new_websocket(
		peer: PeerId,
		substream_id: SubstreamId,
		substream: websocket::Substream,
		codec: ProtocolCodec,
	) -> Self {
		tracing::trace!(target: LOG_TARGET, ?peer, ?codec, "create new substream for websocket");

		Self::new(peer, substream_id, SubstreamType::WebSocket(substream), codec)
	}

	/// Create new [`Substream`] for mocking.
	#[cfg(test)]
	pub(crate) fn new_mock(
		peer: PeerId,
		substream_id: SubstreamId,
		substream: Box<dyn crate::mock::substream::Substream>,
	) -> Self {
		tracing::trace!(target: LOG_TARGET, ?peer, "create new substream for mocking");

		Self::new(peer, substream_id, SubstreamType::Mock(substream), ProtocolCodec::Unspecified)
	}

	/// Create new [`Substream`] over an in-memory duplex, framed with `codec`.
	#[cfg(test)]
	pub(crate) fn new_io(
		peer: PeerId,
		substream_id: SubstreamId,
		io: tokio::io::DuplexStream,
		codec: ProtocolCodec,
	) -> Self {
		Self::new(peer, substream_id, SubstreamType::Io(io), codec)
	}

	/// Reject inbound frames above `max_size`, from their length prefix, even if the
	/// codec allows larger frames. `None` leaves the current limit as it is.
	///
	/// A protocol's codec is shared by both directions, but what a peer may send is
	/// often much smaller than what it may receive: a request-response protocol accepts
	/// large responses and small requests. Frames the local node writes are unaffected.
	pub fn limit_reads_to(&mut self, max_size: Option<usize>) {
		self.max_read_size = match (self.max_read_size, max_size) {
			(Some(current), Some(new)) => Some(current.min(new)),
			(current, new) => new.or(current),
		};
	}

	/// Remove the limit set with [`Self::limit_reads_to()`], leaving the codec's limit.
	pub fn clear_read_limit(&mut self) {
		self.max_read_size = None;
	}

	/// Largest frame accepted from the peer: the codec's limit, tightened by
	/// [`Self::limit_reads_to()`].
	fn max_read_size(&self, codec_max_size: Option<usize>) -> Option<usize> {
		match (self.max_read_size, codec_max_size) {
			(Some(read), Some(codec)) => Some(read.min(codec)),
			(read, codec) => read.or(codec),
		}
	}

	/// The frame being read stayed incomplete past [`PARTIAL_FRAME_TIMEOUT`].
	fn partial_frame_timed_out(&self) -> SubstreamError {
		tracing::debug!(
			target: LOG_TARGET,
			peer = ?self.peer,
			substream_id = ?self.substream_id,
			received = self.read_buffer.len(),
			declared = ?self.current_frame_size,
			"frame stayed incomplete past the partial-frame deadline",
		);
		SubstreamError::IoError(ErrorKind::TimedOut)
	}

	/// The transport accepted none of the queued frames for [`WRITE_STALL_TIMEOUT`].
	fn write_stalled(&self) -> SubstreamError {
		tracing::debug!(
			target: LOG_TARGET,
			peer = ?self.peer,
			substream_id = ?self.substream_id,
			queued = self.pending_out_bytes,
			"remote peer has not read from the substream past the write-stall deadline",
		);
		SubstreamError::IoError(ErrorKind::TimedOut)
	}

	/// Close the substream.
	pub async fn close(self) {
		let _ = match self.substream {
			SubstreamType::Tcp(mut substream) => substream.shutdown().await,
			#[cfg(feature = "websocket")]
			SubstreamType::WebSocket(mut substream) => substream.shutdown().await,
			#[cfg(test)]
			SubstreamType::Mock(mut substream) => {
				let _ = futures::SinkExt::close(&mut substream).await;
				Ok(())
			},
			#[cfg(test)]
			SubstreamType::Io(mut substream) => substream.shutdown().await,
		};
	}

	/// Send identity payload to remote peer.
	async fn send_identity_payload<T: AsyncWrite + Unpin>(
		io: &mut T,
		payload_size: usize,
		payload: Bytes,
	) -> Result<(), SubstreamError> {
		if payload.len() != payload_size {
			return Err(SubstreamError::IoError(ErrorKind::PermissionDenied));
		}

		io.write_all(&payload).await.map_err(|_| SubstreamError::ConnectionClosed)?;

		// Flush the stream.
		io.flush().await.map_err(From::from)
	}

	/// Send unsigned varint payload to remote peer.
	async fn send_unsigned_varint_payload<T: AsyncWrite + Unpin>(
		io: &mut T,
		bytes: Bytes,
		max_size: Option<usize>,
	) -> Result<(), SubstreamError> {
		if let Some(max_size) = max_size {
			if bytes.len() > max_size {
				return Err(SubstreamError::IoError(ErrorKind::PermissionDenied));
			}
		}

		// Write the length of the frame.
		let mut buffer = unsigned_varint::encode::usize_buffer();
		let encoded_len = unsigned_varint::encode::usize(bytes.len(), &mut buffer).len();
		io.write_all(&buffer[..encoded_len]).await?;

		// Write the frame.
		io.write_all(bytes.as_ref()).await?;

		// Flush the stream.
		io.flush().await.map_err(From::from)
	}

	/// Send framed data to remote peer.
	///
	/// This function may be faster than the provided [`futures::Sink`] implementation for
	/// [`Substream`] as it has direct access to the API of the underlying socket as opposed
	/// to going through [`tokio::io::AsyncWrite`].
	///
	/// # Cancel safety
	///
	/// This method is not cancellation safe. If that is required, use the provided
	/// [`futures::Sink`] implementation.
	///
	/// # Panics
	///
	/// Panics if no codec is provided.
	pub async fn send_framed(&mut self, bytes: Bytes) -> Result<(), SubstreamError> {
		tracing::trace!(
			target: LOG_TARGET,
			peer = ?self.peer,
			codec = ?self.codec,
			frame_len = ?bytes.len(),
			"send framed"
		);

		match &mut self.substream {
			#[cfg(test)]
			SubstreamType::Mock(ref mut substream) => futures::SinkExt::send(substream, bytes).await,
			SubstreamType::Tcp(ref mut substream) => match self.codec {
				ProtocolCodec::Unspecified => panic!("codec is unspecified"),
				ProtocolCodec::Identity(payload_size) =>
					Self::send_identity_payload(substream, payload_size, bytes).await,
				ProtocolCodec::UnsignedVarint(max_size) =>
					Self::send_unsigned_varint_payload(substream, bytes, max_size).await,
			},
			#[cfg(feature = "websocket")]
			SubstreamType::WebSocket(ref mut substream) => match self.codec {
				ProtocolCodec::Unspecified => panic!("codec is unspecified"),
				ProtocolCodec::Identity(payload_size) =>
					Self::send_identity_payload(substream, payload_size, bytes).await,
				ProtocolCodec::UnsignedVarint(max_size) =>
					Self::send_unsigned_varint_payload(substream, bytes, max_size).await,
			},
			#[cfg(test)]
			SubstreamType::Io(ref mut substream) => match self.codec {
				ProtocolCodec::Unspecified => panic!("codec is unspecified"),
				ProtocolCodec::Identity(payload_size) =>
					Self::send_identity_payload(substream, payload_size, bytes).await,
				ProtocolCodec::UnsignedVarint(max_size) =>
					Self::send_unsigned_varint_payload(substream, bytes, max_size).await,
			},
		}
	}
}

impl tokio::io::AsyncRead for Substream {
	fn poll_read(
		mut self: Pin<&mut Self>,
		cx: &mut Context<'_>,
		buf: &mut tokio::io::ReadBuf<'_>,
	) -> Poll<std::io::Result<()>> {
		poll_read!(&mut self.substream, cx, buf)
	}
}

impl tokio::io::AsyncWrite for Substream {
	fn poll_write(
		mut self: Pin<&mut Self>,
		cx: &mut Context<'_>,
		buf: &[u8],
	) -> Poll<Result<usize, std::io::Error>> {
		poll_write!(&mut self.substream, cx, buf)
	}

	fn poll_flush(
		mut self: Pin<&mut Self>,
		cx: &mut Context<'_>,
	) -> Poll<Result<(), std::io::Error>> {
		poll_flush!(&mut self.substream, cx)
	}

	fn poll_shutdown(
		mut self: Pin<&mut Self>,
		cx: &mut Context<'_>,
	) -> Poll<Result<(), std::io::Error>> {
		poll_shutdown!(&mut self.substream, cx)
	}
}

enum ReadError {
	Overflow,
	NotEnoughBytes,
	DecodeError,
}

// Return the payload size and the number of bytes it took to encode it
fn read_payload_size(buffer: &[u8]) -> Result<(usize, usize), ReadError> {
	let max_len = encode::usize_buffer().len();

	for i in 0..std::cmp::min(buffer.len(), max_len) {
		if decode::is_last(buffer[i]) {
			match decode::usize(&buffer[..=i]) {
				Err(_) => return Err(ReadError::DecodeError),
				Ok(size) => return Ok((size.0, i + 1)),
			}
		}
	}

	match buffer.len() < max_len {
		true => Err(ReadError::NotEnoughBytes),
		false => Err(ReadError::Overflow),
	}
}

impl Stream for Substream {
	type Item = Result<BytesMut, SubstreamError>;

	fn poll_next(self: Pin<&mut Self>, cx: &mut Context<'_>) -> Poll<Option<Self::Item>> {
		let this = Pin::into_inner(self);

		// `MockSubstream` implements `Stream` so calls to `poll_next()` must be delegated
		delegate_poll_next!(&mut this.substream, cx);

		loop {
			match this.codec {
				ProtocolCodec::Identity(payload_size) => {
					let mut read_buf =
						ReadBuf::new(&mut this.read_buffer[this.offset..payload_size]);

					let result = match poll_read!(&mut this.substream, cx, &mut read_buf) {
						Poll::Ready(result) => result,
						Poll::Pending if this.offset == 0 => return Poll::Pending,
						Poll::Pending => {
							futures::ready!(poll_deadline(
								&mut this.frame_deadline,
								PARTIAL_FRAME_TIMEOUT,
								cx
							));
							return Poll::Ready(Some(Err(this.partial_frame_timed_out())));
						},
					};
					match result {
						Ok(_) => {
							let nread = read_buf.filled().len();
							if nread == 0 {
								tracing::trace!(
									target: LOG_TARGET,
									peer = ?this.peer,
									"read zero bytes, substream closed"
								);
								return Poll::Ready(None);
							}

							this.offset = this.offset.saturating_add(nread);

							if this.offset == payload_size {
								let mut payload = std::mem::replace(
									&mut this.read_buffer,
									BytesMut::zeroed(payload_size),
								);
								payload.truncate(payload_size);
								this.offset = 0usize;
								this.frame_deadline = None;

								return Poll::Ready(Some(Ok(payload)));
							}
						},
						Err(error) => return Poll::Ready(Some(Err(error.into()))),
					}
				},
				ProtocolCodec::UnsignedVarint(max_size) => {
					let max_size = this.max_read_size(max_size);
					loop {
						// return all pending frames first
						if let Some(frame) = this.pending_frames.pop_front() {
							return Poll::Ready(Some(Ok(frame)));
						}

						match this.current_frame_size.take() {
							Some(frame_size) => {
								// Read into a fixed chunk and append what arrived. The buffer
								// tracks received bytes, not the length the peer declared.
								let mut chunk = [0u8; 8 * 1024];
								let remaining = frame_size.saturating_sub(this.read_buffer.len());
								if remaining == 0 {
									let out_frame =
										std::mem::replace(&mut this.read_buffer, BytesMut::new());
									this.offset = 0;
									this.frame_deadline = None;
									return Poll::Ready(Some(Ok(out_frame)));
								}
								let to_read = remaining.min(chunk.len());
								let mut read_buf = ReadBuf::new(&mut chunk[..to_read]);
								// Put the length back before the read. `poll_read` may return
								// `Pending`, and the next poll would otherwise parse payload
								// bytes as a new length prefix.
								this.current_frame_size = Some(frame_size);

								let result =
									match poll_read!(&mut this.substream, cx, &mut read_buf) {
										Poll::Ready(result) => result,
										Poll::Pending => {
											futures::ready!(poll_deadline(
												&mut this.frame_deadline,
												PARTIAL_FRAME_TIMEOUT,
												cx
											));
											return Poll::Ready(Some(Err(
												this.partial_frame_timed_out()
											)));
										},
									};
								match result {
									Err(_error) => return Poll::Ready(None),
									Ok(_) => {
										let nread = match read_buf.filled().len() {
											0 => return Poll::Ready(None),
											nread => nread,
										};

										this.read_buffer.extend_from_slice(&chunk[..nread]);

										if this.read_buffer.len() == frame_size {
											let out_frame = std::mem::replace(
												&mut this.read_buffer,
												BytesMut::new(),
											);
											this.offset = 0;
											this.current_frame_size = None;
											this.frame_deadline = None;
											return Poll::Ready(Some(Ok(out_frame)));
										} else {
											continue;
										}
									},
								}
							},
							None => {
								let mut read_buf =
									ReadBuf::new(&mut this.size_vec[this.offset..this.offset + 1]);

								let result =
									match poll_read!(&mut this.substream, cx, &mut read_buf) {
										Poll::Ready(result) => result,
										// Between frames nothing is held, so an idle
										// substream never times out here.
										Poll::Pending if this.offset == 0 => return Poll::Pending,
										Poll::Pending => {
											futures::ready!(poll_deadline(
												&mut this.frame_deadline,
												PARTIAL_FRAME_TIMEOUT,
												cx
											));
											return Poll::Ready(Some(Err(
												this.partial_frame_timed_out()
											)));
										},
									};
								match result {
									Err(_error) => return Poll::Ready(None),
									Ok(_) => {
										if read_buf.filled().is_empty() {
											return Poll::Ready(None);
										}
										this.offset += 1;

										match read_payload_size(&this.size_vec[..this.offset]) {
											Err(ReadError::NotEnoughBytes) => continue,
											Err(_) =>
												return Poll::Ready(Some(Err(
													SubstreamError::ReadFailure(Some(
														this.substream_id,
													)),
												))),
											Ok((size, num_bytes)) => {
												debug_assert_eq!(num_bytes, this.offset);

												if let Some(max_size) = max_size {
													if size > max_size {
														return Poll::Ready(Some(Err(
															SubstreamError::ReadFailure(Some(
																this.substream_id,
															)),
														)));
													}
												}

												this.offset = 0;
												// Handle empty payloads detected as 0-length frame.
												// The offset must be cleared to 0 to not interfere
												// with next framing.
												if size == 0 {
													this.frame_deadline = None;
													return Poll::Ready(Some(Ok(BytesMut::new())));
												}

												// Do not reserve `size`. A length prefix with no
												// payload would otherwise commit that many bytes.
												this.read_buffer.clear();
												this.current_frame_size = Some(size);
											},
										}
									},
								}
							},
						}
					}
				},
				ProtocolCodec::Unspecified => panic!("codec is unspecified"),
			}
		}
	}
}

// TODO: https://github.com/paritytech/litep2p/issues/341 this code can definitely be optimized
impl Sink<Bytes> for Substream {
	type Error = SubstreamError;

	fn poll_ready(mut self: Pin<&mut Self>, cx: &mut Context<'_>) -> Poll<Result<(), Self::Error>> {
		// `MockSubstream` implements `Sink` so calls to `poll_ready()` must be delegated
		delegate_poll_ready!(&mut self.substream, cx);

		if self.pending_out_bytes >= BACKPRESSURE_BOUNDARY {
			// This attempts to empty 'pending_out_frames' into the socket.
			match futures::Sink::poll_flush(self.as_mut(), cx) {
				Poll::Ready(Ok(())) => {},
				Poll::Ready(Err(e)) => return Poll::Ready(Err(e)),
				Poll::Pending => {
					// Still flushing. We cannot accept new data yet.
					return Poll::Pending;
				},
			}
		}

		Poll::Ready(Ok(()))
	}

	fn start_send(mut self: Pin<&mut Self>, item: Bytes) -> Result<(), Self::Error> {
		// `MockSubstream` implements `Sink` so calls to `start_send()` must be delegated
		delegate_start_send!(&mut self.substream, item);

		tracing::trace!(
			target: LOG_TARGET,
			peer = ?self.peer,
			substream_id = ?self.substream_id,
			data_len = item.len(),
			"Substream::start_send()",
		);

		match self.codec {
			ProtocolCodec::Identity(payload_size) => {
				if item.len() != payload_size {
					return Err(SubstreamError::IoError(ErrorKind::PermissionDenied));
				}

				self.pending_out_bytes += item.len();
				self.pending_out_frames.push_back(item);
			},
			ProtocolCodec::UnsignedVarint(max_size) => {
				check_size!(max_size, item.len());

				let len = {
					let mut buffer = unsigned_varint::encode::usize_buffer();
					let len = unsigned_varint::encode::usize(item.len(), &mut buffer);
					BytesMut::from(len)
				};

				self.pending_out_bytes += len.len() + item.len();
				self.pending_out_frames.push_back(len.freeze());
				self.pending_out_frames.push_back(item);
			},
			ProtocolCodec::Unspecified => panic!("codec is unspecified"),
		}

		Ok(())
	}

	fn poll_flush(mut self: Pin<&mut Self>, cx: &mut Context<'_>) -> Poll<Result<(), Self::Error>> {
		// `MockSubstream` implements `Sink` so calls to `poll_flush()` must be delegated
		delegate_poll_flush!(&mut self.substream, cx);

		loop {
			let mut pending_frame = match self.pending_out_frame.take() {
				Some(frame) => frame,
				None => match self.pending_out_frames.pop_front() {
					Some(frame) => frame,
					None => break,
				},
			};

			match poll_write!(&mut self.substream, cx, &pending_frame) {
				Poll::Ready(Err(error)) => return Poll::Ready(Err(error.into())),
				// The frame is still queued, so the sink is not flushed. Reporting `Ready`
				// here would also defeat the backpressure in `poll_ready()`, letting
				// `pending_out_frames` grow without bound for a peer that stops reading.
				Poll::Pending => {
					self.pending_out_frame = Some(pending_frame);
					futures::ready!(poll_deadline(
						&mut self.write_deadline,
						WRITE_STALL_TIMEOUT,
						cx
					));
					return Poll::Ready(Err(self.write_stalled()));
				},
				Poll::Ready(Ok(nwritten)) => {
					self.write_deadline = None;
					pending_frame.advance(nwritten);

					// The number of pending bytes is reduced by the number of bytes written
					// to ensure that backpressure is properly handled.
					self.pending_out_bytes = self.pending_out_bytes.saturating_sub(nwritten);

					if !pending_frame.is_empty() {
						self.pending_out_frame = Some(pending_frame);
					}
				},
			}
		}

		poll_flush!(&mut self.substream, cx).map_err(From::from)
	}

	fn poll_close(mut self: Pin<&mut Self>, cx: &mut Context<'_>) -> Poll<Result<(), Self::Error>> {
		poll_shutdown!(&mut self.substream, cx).map_err(From::from)
	}
}

/// Substream set key.
pub trait SubstreamSetKey: Hash + Unpin + fmt::Debug + PartialEq + Eq + Copy {}

impl<K: Hash + Unpin + fmt::Debug + PartialEq + Eq + Copy> SubstreamSetKey for K {}

/// Substream set.
// TODO: https://github.com/paritytech/litep2p/issues/342 remove this.
#[derive(Debug, Default)]
pub struct SubstreamSet<K, S>
where
	K: SubstreamSetKey,
	S: Stream<Item = Result<BytesMut, SubstreamError>> + Unpin,
{
	substreams: HashMap<K, S>,
}

impl<K, S> SubstreamSet<K, S>
where
	K: SubstreamSetKey,
	S: Stream<Item = Result<BytesMut, SubstreamError>> + Unpin,
{
	/// Create new [`SubstreamSet`].
	pub fn new() -> Self {
		Self { substreams: HashMap::new() }
	}

	/// Add new substream to the set.
	pub fn insert(&mut self, key: K, substream: S) {
		match self.substreams.entry(key) {
			Entry::Vacant(entry) => {
				entry.insert(substream);
			},
			Entry::Occupied(_) => {
				tracing::error!(?key, "substream already exists");
				debug_assert!(false);
			},
		}
	}

	/// Remove substream from the set.
	pub fn remove(&mut self, key: &K) -> Option<S> {
		self.substreams.remove(key)
	}

	/// Get mutable reference to stored substream.
	#[cfg(test)]
	pub fn get_mut(&mut self, key: &K) -> Option<&mut S> {
		self.substreams.get_mut(key)
	}

	/// Get size of [`SubstreamSet`].
	pub fn len(&self) -> usize {
		self.substreams.len()
	}

	/// Check if [`SubstreamSet`] is empty.
	pub fn is_empty(&self) -> bool {
		self.substreams.is_empty()
	}
}

impl<K, S> Stream for SubstreamSet<K, S>
where
	K: SubstreamSetKey,
	S: Stream<Item = Result<BytesMut, SubstreamError>> + Unpin,
{
	type Item = (K, <S as Stream>::Item);

	fn poll_next(self: Pin<&mut Self>, cx: &mut Context<'_>) -> Poll<Option<Self::Item>> {
		let inner = Pin::into_inner(self);

		for (key, mut substream) in inner.substreams.iter_mut() {
			match Pin::new(&mut substream).poll_next(cx) {
				Poll::Pending => continue,
				Poll::Ready(Some(data)) => return Poll::Ready(Some((*key, data))),
				Poll::Ready(None) =>
					return Poll::Ready(Some((*key, Err(SubstreamError::ConnectionClosed)))),
			}
		}

		Poll::Pending
	}
}

#[cfg(test)]
mod tests {
	use super::*;
	use crate::{mock::substream::MockSubstream, PeerId};
	use futures::{SinkExt, StreamExt};
	use tokio::io::AsyncReadExt;

	#[test]
	fn add_substream() {
		let mut set = SubstreamSet::<PeerId, MockSubstream>::new();

		let peer = PeerId::random();
		let substream = MockSubstream::new();
		set.insert(peer, substream);

		let peer = PeerId::random();
		let substream = MockSubstream::new();
		set.insert(peer, substream);
	}

	#[test]
	#[should_panic]
	#[cfg(debug_assertions)]
	fn add_same_peer_twice() {
		let mut set = SubstreamSet::<PeerId, MockSubstream>::new();

		let peer = PeerId::random();
		let substream1 = MockSubstream::new();
		let substream2 = MockSubstream::new();

		set.insert(peer, substream1);
		set.insert(peer, substream2);
	}

	#[test]
	fn remove_substream() {
		let mut set = SubstreamSet::<PeerId, MockSubstream>::new();

		let peer1 = PeerId::random();
		let substream1 = MockSubstream::new();
		set.insert(peer1, substream1);

		let peer2 = PeerId::random();
		let substream2 = MockSubstream::new();
		set.insert(peer2, substream2);

		assert!(set.remove(&peer1).is_some());
		assert!(set.remove(&peer2).is_some());
		assert!(set.remove(&PeerId::random()).is_none());
	}

	#[tokio::test]
	async fn poll_data_from_substream() {
		let mut set = SubstreamSet::<PeerId, MockSubstream>::new();

		let peer = PeerId::random();
		let mut substream = MockSubstream::new();
		substream
			.expect_poll_next()
			.times(1)
			.return_once(|_| Poll::Ready(Some(Ok(BytesMut::from(&b"hello"[..])))));
		substream
			.expect_poll_next()
			.times(1)
			.return_once(|_| Poll::Ready(Some(Ok(BytesMut::from(&b"world"[..])))));
		substream.expect_poll_next().returning(|_| Poll::Pending);
		set.insert(peer, substream);

		let value = set.next().await.unwrap();
		assert_eq!(value.0, peer);
		assert_eq!(value.1.unwrap(), BytesMut::from(&b"hello"[..]));

		let value = set.next().await.unwrap();
		assert_eq!(value.0, peer);
		assert_eq!(value.1.unwrap(), BytesMut::from(&b"world"[..]));

		assert!(futures::poll!(set.next()).is_pending());
	}

	#[tokio::test]
	async fn substream_closed() {
		let mut set = SubstreamSet::<PeerId, MockSubstream>::new();

		let peer = PeerId::random();
		let mut substream = MockSubstream::new();
		substream
			.expect_poll_next()
			.times(1)
			.return_once(|_| Poll::Ready(Some(Ok(BytesMut::from(&b"hello"[..])))));
		substream.expect_poll_next().times(1).return_once(|_| Poll::Ready(None));
		substream.expect_poll_next().returning(|_| Poll::Pending);
		set.insert(peer, substream);

		let value = set.next().await.unwrap();
		assert_eq!(value.0, peer);
		assert_eq!(value.1.unwrap(), BytesMut::from(&b"hello"[..]));

		match set.next().await {
			Some((exited_peer, Err(SubstreamError::ConnectionClosed))) => {
				assert_eq!(peer, exited_peer);
			},
			_ => panic!("inavlid event received"),
		}
	}

	#[tokio::test]
	async fn get_mut_substream() {
		let _ = tracing_subscriber::fmt()
			.with_env_filter(tracing_subscriber::EnvFilter::from_default_env())
			.try_init();

		let mut set = SubstreamSet::<PeerId, MockSubstream>::new();

		let peer = PeerId::random();
		let mut substream = MockSubstream::new();
		substream
			.expect_poll_next()
			.times(1)
			.return_once(|_| Poll::Ready(Some(Ok(BytesMut::from(&b"hello"[..])))));
		substream.expect_poll_ready().times(1).return_once(|_| Poll::Ready(Ok(())));
		substream.expect_start_send().times(1).return_once(|_| Ok(()));
		substream.expect_poll_flush().times(1).return_once(|_| Poll::Ready(Ok(())));
		substream
			.expect_poll_next()
			.times(1)
			.return_once(|_| Poll::Ready(Some(Ok(BytesMut::from(&b"world"[..])))));
		substream.expect_poll_next().returning(|_| Poll::Pending);
		set.insert(peer, substream);

		let value = set.next().await.unwrap();
		assert_eq!(value.0, peer);
		assert_eq!(value.1.unwrap(), BytesMut::from(&b"hello"[..]));

		let substream = set.get_mut(&peer).unwrap();
		substream.send(vec![1, 2, 3, 4].into()).await.unwrap();

		let value = set.next().await.unwrap();
		assert_eq!(value.0, peer);
		assert_eq!(value.1.unwrap(), BytesMut::from(&b"world"[..]));

		// try to get non-existent substream
		assert!(set.get_mut(&PeerId::random()).is_none());
	}

	#[tokio::test]
	async fn poll_data_from_two_substreams() {
		let mut set = SubstreamSet::<PeerId, MockSubstream>::new();

		// prepare first substream
		let peer1 = PeerId::random();
		let mut substream1 = MockSubstream::new();
		substream1
			.expect_poll_next()
			.times(1)
			.return_once(|_| Poll::Ready(Some(Ok(BytesMut::from(&b"hello"[..])))));
		substream1
			.expect_poll_next()
			.times(1)
			.return_once(|_| Poll::Ready(Some(Ok(BytesMut::from(&b"world"[..])))));
		substream1.expect_poll_next().returning(|_| Poll::Pending);
		set.insert(peer1, substream1);

		// prepare second substream
		let peer2 = PeerId::random();
		let mut substream2 = MockSubstream::new();
		substream2
			.expect_poll_next()
			.times(1)
			.return_once(|_| Poll::Ready(Some(Ok(BytesMut::from(&b"siip"[..])))));
		substream2
			.expect_poll_next()
			.times(1)
			.return_once(|_| Poll::Ready(Some(Ok(BytesMut::from(&b"huup"[..])))));
		substream2.expect_poll_next().returning(|_| Poll::Pending);
		set.insert(peer2, substream2);

		let expected: Vec<Vec<(PeerId, BytesMut)>> = vec![
			vec![
				(peer1, BytesMut::from(&b"hello"[..])),
				(peer1, BytesMut::from(&b"world"[..])),
				(peer2, BytesMut::from(&b"siip"[..])),
				(peer2, BytesMut::from(&b"huup"[..])),
			],
			vec![
				(peer1, BytesMut::from(&b"hello"[..])),
				(peer2, BytesMut::from(&b"siip"[..])),
				(peer1, BytesMut::from(&b"world"[..])),
				(peer2, BytesMut::from(&b"huup"[..])),
			],
			vec![
				(peer2, BytesMut::from(&b"siip"[..])),
				(peer2, BytesMut::from(&b"huup"[..])),
				(peer1, BytesMut::from(&b"hello"[..])),
				(peer1, BytesMut::from(&b"world"[..])),
			],
			vec![
				(peer1, BytesMut::from(&b"hello"[..])),
				(peer2, BytesMut::from(&b"siip"[..])),
				(peer2, BytesMut::from(&b"huup"[..])),
				(peer1, BytesMut::from(&b"world"[..])),
			],
		];

		// poll values
		let mut values = Vec::new();

		for _ in 0..4 {
			let value = set.next().await.unwrap();
			values.push((value.0, value.1.unwrap()));
		}

		let mut correct_found = false;

		for set in expected {
			if values == set {
				correct_found = true;
				break;
			}
		}

		if !correct_found {
			panic!("invalid set generated");
		}

		// rest of the calls return `Poll::Pending`
		for _ in 0..10 {
			assert!(futures::poll!(set.next()).is_pending());
		}
	}

	fn framed_substream(io: tokio::io::DuplexStream, max_size: Option<usize>) -> Substream {
		Substream::new_io(
			PeerId::random(),
			SubstreamId::from(0usize),
			io,
			ProtocolCodec::UnsignedVarint(max_size),
		)
	}

	fn length_prefix(len: usize) -> Vec<u8> {
		let mut buffer = unsigned_varint::encode::usize_buffer();
		unsigned_varint::encode::usize(len, &mut buffer).to_vec()
	}

	#[tokio::test]
	async fn flush_is_pending_until_every_queued_frame_is_written() {
		let (server, mut client) = tokio::io::duplex(1024);
		let mut substream = framed_substream(server, Some(1024 * 1024));

		// Four frames of 1 KiB each; the duplex holds 1 KiB, so the peer must read before
		// the flush can complete.
		for _ in 0..4 {
			substream.start_send_unpin(Bytes::from(vec![7u8; 1024])).unwrap();
		}
		assert!(futures::poll!(SinkExt::flush(&mut substream)).is_pending());

		let mut sink = vec![0u8; 4 * (1024 + 2)];
		let reader = tokio::spawn(async move {
			client.read_exact(&mut sink).await.unwrap();
			sink
		});

		SinkExt::flush(&mut substream).await.unwrap();
		assert!(reader.await.unwrap().ends_with(&[7u8; 1024]));
	}

	#[tokio::test]
	async fn backpressure_stops_accepting_frames_while_the_peer_does_not_read() {
		let (server, _client) = tokio::io::duplex(1024);
		let mut substream = framed_substream(server, Some(1024 * 1024));

		// Queue more than `BACKPRESSURE_BOUNDARY` without the peer reading any of it.
		for _ in 0..(BACKPRESSURE_BOUNDARY / 1024 + 1) {
			substream.start_send_unpin(Bytes::from(vec![7u8; 1024])).unwrap();
		}

		assert!(futures::poll!(futures::future::poll_fn(|cx| substream.poll_ready_unpin(cx)))
			.is_pending());
	}

	/// A peer that stops reading fails the flush once `WRITE_STALL_TIMEOUT` passes
	/// without a byte being written, however much is queued.
	#[tokio::test(start_paused = true)]
	async fn flush_fails_when_the_peer_stops_reading() {
		let (server, _client) = tokio::io::duplex(1024);
		let mut substream = framed_substream(server, Some(1024 * 1024));
		substream.start_send_unpin(Bytes::from(vec![7u8; 4096])).unwrap();

		assert!(futures::poll!(SinkExt::flush(&mut substream)).is_pending());
		tokio::time::advance(WRITE_STALL_TIMEOUT - Duration::from_secs(1)).await;
		assert!(futures::poll!(SinkExt::flush(&mut substream)).is_pending());
		tokio::time::advance(Duration::from_secs(1)).await;
		assert!(matches!(
			futures::poll!(SinkExt::flush(&mut substream)),
			Poll::Ready(Err(SubstreamError::IoError(ErrorKind::TimedOut)))
		));
	}

	/// A peer that reads slowly but steadily keeps resetting the deadline, even though
	/// the queue never empties.
	#[tokio::test(start_paused = true)]
	async fn slow_but_steady_reader_never_stalls_the_flush() {
		let (server, mut client) = tokio::io::duplex(1024);
		let mut substream = framed_substream(server, Some(1024 * 1024));
		substream.start_send_unpin(Bytes::from(vec![7u8; 64 * 1024])).unwrap();

		let mut chunk = vec![0u8; 1024];
		for _ in 0..8 {
			assert!(futures::poll!(SinkExt::flush(&mut substream)).is_pending());
			tokio::time::advance(WRITE_STALL_TIMEOUT - Duration::from_secs(1)).await;
			client.read_exact(&mut chunk).await.unwrap();
		}
		assert!(futures::poll!(SinkExt::flush(&mut substream)).is_pending());
	}

	/// `limit_reads_to` rejects a frame above the read limit from its prefix even
	/// though the codec would accept it, admits frames up to the limit, and leaves
	/// writes at the codec's limit.
	#[tokio::test]
	async fn read_limit_tightens_the_codec_for_inbound_frames_only() {
		let (mut client, server) = tokio::io::duplex(4096);
		let mut substream = framed_substream(server, Some(1024));
		substream.limit_reads_to(Some(16));
		// Looser or absent limits do not loosen it.
		substream.limit_reads_to(Some(64));
		substream.limit_reads_to(None);

		let mut frame = length_prefix(16);
		frame.extend_from_slice(&[7u8; 16]);
		client.write_all(&frame).await.unwrap();
		assert_eq!(substream.next().await.unwrap().unwrap().as_ref(), &[7u8; 16]);

		// Only the prefix is sent: the rejection must not wait for a payload.
		client.write_all(&length_prefix(17)).await.unwrap();
		assert!(matches!(substream.next().await, Some(Err(SubstreamError::ReadFailure(Some(_))))));

		// The local node may still write frames up to the codec's limit.
		substream.send_framed(Bytes::from(vec![1u8; 1024])).await.unwrap();
		let mut prefix = [0u8; 2];
		client.read_exact(&mut prefix).await.unwrap();
		assert_eq!(unsigned_varint::decode::usize(&prefix).unwrap().0, 1024);
	}

	#[tokio::test]
	async fn declared_length_without_payload_does_not_allocate_the_frame() {
		let (mut client, server) = tokio::io::duplex(64);
		let mut substream = framed_substream(server, Some(1024 * 1024));
		let declared = 1024 * 1024;

		client.write_all(&length_prefix(declared)).await.unwrap();

		let pending =
			tokio::time::timeout(std::time::Duration::from_millis(50), substream.next()).await;
		assert!(pending.is_err());
		assert_eq!(substream.read_buffer.len(), 0);
		assert!(substream.read_buffer.capacity() < declared);
	}

	#[tokio::test]
	async fn partial_payload_allocates_only_received_bytes() {
		let (mut client, server) = tokio::io::duplex(64);
		let mut substream = framed_substream(server, Some(1024 * 1024));
		let declared = 10_000usize;

		client.write_all(&length_prefix(declared)).await.unwrap();
		client.write_all(&[1, 2, 3]).await.unwrap();

		let pending =
			tokio::time::timeout(std::time::Duration::from_millis(50), substream.next()).await;
		assert!(pending.is_err());
		assert_eq!(substream.read_buffer.len(), 3);
		assert!(substream.read_buffer.capacity() < declared);
		assert_eq!(&substream.read_buffer[..], &[1, 2, 3]);
	}

	#[tokio::test]
	async fn full_frames_round_trip() {
		let (mut client, server) = tokio::io::duplex(64);
		let mut substream = framed_substream(server, Some(1024));

		client.write_all(&length_prefix(5)).await.unwrap();
		client.write_all(b"hello").await.unwrap();
		client.write_all(&length_prefix(0)).await.unwrap();
		client.write_all(&length_prefix(2)).await.unwrap();
		client.write_all(b"yo").await.unwrap();

		assert_eq!(substream.next().await.unwrap().unwrap(), BytesMut::from(&b"hello"[..]));
		assert!(substream.next().await.unwrap().unwrap().is_empty());
		assert_eq!(substream.next().await.unwrap().unwrap(), BytesMut::from(&b"yo"[..]));
	}

	#[tokio::test]
	async fn oversized_length_is_rejected_without_allocating_it() {
		let (mut client, server) = tokio::io::duplex(64);
		let mut substream = framed_substream(server, Some(8));

		client.write_all(&length_prefix(1024 * 1024)).await.unwrap();

		assert!(substream.next().await.unwrap().is_err());
		assert!(substream.read_buffer.capacity() < 1024 * 1024);
	}

	/// A body read that returns `Pending` must keep the parsed length. The next poll
	/// continues that frame instead of treating the payload as a new length prefix.
	#[tokio::test]
	async fn frame_length_survives_pending_reads() {
		let payload = [0x00, b'a', b'b', b'c', b'd'];

		let (mut client, server) = tokio::io::duplex(64);
		let mut substream = framed_substream(server, Some(1024));
		client.write_all(&length_prefix(payload.len())).await.unwrap();
		assert!(tokio::time::timeout(std::time::Duration::from_millis(50), substream.next())
			.await
			.is_err());
		assert_eq!(substream.current_frame_size, Some(payload.len()));
		assert!(substream.read_buffer.is_empty());
		client.write_all(&payload).await.unwrap();
		let frame = tokio::time::timeout(std::time::Duration::from_secs(1), substream.next())
			.await
			.expect("the frame continues after the pending read")
			.unwrap()
			.unwrap();
		assert_eq!(frame, BytesMut::from(&payload[..]));
		assert!(substream.current_frame_size.is_none());

		let (mut client, server) = tokio::io::duplex(64);
		let mut substream = framed_substream(server, Some(1024));
		client.write_all(&length_prefix(payload.len())).await.unwrap();
		client.write_all(&payload[..2]).await.unwrap();
		assert!(tokio::time::timeout(std::time::Duration::from_millis(50), substream.next())
			.await
			.is_err());
		assert_eq!(substream.current_frame_size, Some(payload.len()));
		assert_eq!(&substream.read_buffer[..], &payload[..2]);
		client.write_all(&payload[2..]).await.unwrap();
		let frame = tokio::time::timeout(std::time::Duration::from_secs(1), substream.next())
			.await
			.expect("the frame continues after the partial body")
			.unwrap()
			.unwrap();
		assert_eq!(frame, BytesMut::from(&payload[..]));
		assert!(substream.current_frame_size.is_none());
	}

	fn timed_out(result: Poll<Option<Result<BytesMut, SubstreamError>>>) -> bool {
		matches!(result, Poll::Ready(Some(Err(SubstreamError::IoError(ErrorKind::TimedOut)))))
	}

	/// A frame that stalls short of its declared length fails once
	/// `PARTIAL_FRAME_TIMEOUT` has passed since the stall, whether the peer stopped
	/// one byte short of the body or inside a multi-byte length prefix. Trickling
	/// bytes in does not push the deadline back.
	#[tokio::test(start_paused = true)]
	async fn incomplete_frame_times_out() {
		let (mut client, server) = tokio::io::duplex(64);
		let mut substream = framed_substream(server, Some(1024));
		let payload = [7u8; 40];
		client.write_all(&length_prefix(payload.len())).await.unwrap();
		client.write_all(&payload[..payload.len() - 2]).await.unwrap();

		assert!(futures::poll!(substream.next()).is_pending());
		assert_eq!(substream.read_buffer.len(), payload.len() - 2);
		tokio::time::advance(PARTIAL_FRAME_TIMEOUT / 2).await;
		assert!(futures::poll!(substream.next()).is_pending());
		// Another byte halfway through, one short of the frame, does not restart
		// the clock.
		client.write_all(&payload[..1]).await.unwrap();
		assert!(futures::poll!(substream.next()).is_pending());
		assert_eq!(substream.read_buffer.len(), payload.len() - 1);
		tokio::time::advance(PARTIAL_FRAME_TIMEOUT / 2).await;
		assert!(timed_out(futures::poll!(substream.next())));

		// Half a length prefix is a frame in progress too.
		let (mut client, server) = tokio::io::duplex(64);
		let mut substream = framed_substream(server, Some(1024 * 1024));
		client.write_all(&length_prefix(300)[..1]).await.unwrap();
		assert!(futures::poll!(substream.next()).is_pending());
		tokio::time::advance(PARTIAL_FRAME_TIMEOUT).await;
		assert!(timed_out(futures::poll!(substream.next())));
	}

	/// Idle time between frames is not counted, and a frame that completes clears
	/// its deadline so the next frame gets a full one.
	#[tokio::test(start_paused = true)]
	async fn complete_frames_and_idle_substreams_never_time_out() {
		let (mut client, server) = tokio::io::duplex(64);
		let mut substream = framed_substream(server, Some(1024));

		assert!(futures::poll!(substream.next()).is_pending());
		tokio::time::advance(PARTIAL_FRAME_TIMEOUT * 10).await;
		assert!(futures::poll!(substream.next()).is_pending());
		assert!(substream.frame_deadline.is_none());

		// First frame stalls for most of its deadline, then completes.
		client.write_all(&length_prefix(3)).await.unwrap();
		client.write_all(&[1, 2]).await.unwrap();
		assert!(futures::poll!(substream.next()).is_pending());
		tokio::time::advance(PARTIAL_FRAME_TIMEOUT - Duration::from_secs(1)).await;
		client.write_all(&[3]).await.unwrap();
		assert_eq!(substream.next().await.unwrap().unwrap(), BytesMut::from(&[1u8, 2, 3][..]));
		assert!(substream.frame_deadline.is_none());

		// The second frame's stall is measured from scratch.
		client.write_all(&length_prefix(2)).await.unwrap();
		assert!(futures::poll!(substream.next()).is_pending());
		tokio::time::advance(PARTIAL_FRAME_TIMEOUT - Duration::from_secs(1)).await;
		assert!(futures::poll!(substream.next()).is_pending());
		client.write_all(&[4, 5]).await.unwrap();
		assert_eq!(substream.next().await.unwrap().unwrap(), BytesMut::from(&[4u8, 5][..]));

		// An empty frame clears the deadline too.
		client.write_all(&length_prefix(0)).await.unwrap();
		assert!(substream.next().await.unwrap().unwrap().is_empty());
		assert!(substream.frame_deadline.is_none());
	}

	/// The fixed-size codec holds a partial payload the same way and gets the same
	/// deadline.
	#[tokio::test(start_paused = true)]
	async fn incomplete_identity_frame_times_out() {
		let (mut client, server) = tokio::io::duplex(64);
		let mut substream = Substream::new(
			PeerId::random(),
			SubstreamId::from(0usize),
			SubstreamType::Io(server),
			ProtocolCodec::Identity(32),
		);

		assert!(futures::poll!(substream.next()).is_pending());
		tokio::time::advance(PARTIAL_FRAME_TIMEOUT * 10).await;
		assert!(futures::poll!(substream.next()).is_pending());

		client.write_all(&[9u8; 31]).await.unwrap();
		assert!(futures::poll!(substream.next()).is_pending());
		tokio::time::advance(PARTIAL_FRAME_TIMEOUT).await;
		assert!(timed_out(futures::poll!(substream.next())));

		let (mut client, server) = tokio::io::duplex(64);
		let mut substream = Substream::new(
			PeerId::random(),
			SubstreamId::from(0usize),
			SubstreamType::Io(server),
			ProtocolCodec::Identity(4),
		);
		client.write_all(&[1, 2]).await.unwrap();
		assert!(futures::poll!(substream.next()).is_pending());
		tokio::time::advance(PARTIAL_FRAME_TIMEOUT / 2).await;
		client.write_all(&[3, 4]).await.unwrap();
		assert_eq!(substream.next().await.unwrap().unwrap(), BytesMut::from(&[1u8, 2, 3, 4][..]));
		assert!(substream.frame_deadline.is_none());
	}
}
