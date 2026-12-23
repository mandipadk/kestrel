//! What travels inside a link.
//!
//! Every reliable frame is *idempotent*: receiving it twice, or after a newer
//! one, changes nothing. That is what lets a frame be sent again on another
//! link whenever its first link looks unwell, without the two ends having to
//! agree on whether the first copy arrived.

use bytes::{Buf, BufMut, Bytes, BytesMut};

pub const DATA_HEADER: usize = 1 + 4 + 8 + 2;

const T_DATA: u8 = 1;
const T_DATA_FIN: u8 = 2;
const T_WINDOW: u8 = 3;
const T_STOP: u8 = 4;
const T_ACK: u8 = 5;
const T_PING: u8 = 6;
const T_DATAGRAM: u8 = 7;
const T_LIMIT: u8 = 8;
const T_RETIRE: u8 = 9;
const T_GOODBYE: u8 = 10;
/// From here to 0x7f: `[kind][u16 length][body]`, and an end that doesn't know
/// one passes over it. For things a peer can do without.
const T_OPTIONAL: u8 = 0x40;

#[derive(Clone, Debug, PartialEq, Eq)]
pub enum Frame {
    /// Bytes of a stream, by their place in it. `fin`: the stream ends here.
    Data {
        stream: u32,
        offset: u64,
        fin: bool,
        body: Bytes,
    },
    /// The peer may send this stream up to `max` bytes in all.
    Window { stream: u32, max: u64 },
    /// The receiver doesn't want any more of this stream.
    Stop { stream: u32 },
    /// Everything up to byte `upto` of *this link* was taken in, the last of
    /// it `delay_us` microseconds before this was sent.
    Ack { upto: u64, delay_us: u32 },
    /// Asks for an ack.
    Ping,
    /// One packet belonging to a stream: may be lost, late or out of order.
    Datagram { stream: u32, body: Bytes },
    /// Send no more than `upto` bytes in all on this link.
    Limit { upto: u64 },
    /// No more new data on this link, in either direction.
    Retire,
    /// The session is over.
    Goodbye,
    /// Something optional this end doesn't know.
    Unknown,
}

#[derive(Debug, PartialEq, Eq)]
pub struct Malformed(pub u8);

impl Frame {
    /// Whether the peer must ack the link bytes holding this frame. (Acks
    /// don't, or two idle ends would ack each other forever.)
    pub fn wants_ack(&self) -> bool {
        !matches!(self, Frame::Ack { .. })
    }

    pub fn encode(&self, out: &mut BytesMut) {
        match self {
            Frame::Data {
                stream,
                offset,
                fin,
                body,
            } => {
                out.put_u8(if *fin { T_DATA_FIN } else { T_DATA });
                out.put_u32_le(*stream);
                out.put_u64_le(*offset);
                out.put_u16_le(body.len() as u16);
                out.put_slice(body);
            }
            Frame::Window { stream, max } => {
                out.put_u8(T_WINDOW);
                out.put_u32_le(*stream);
                out.put_u64_le(*max);
            }
            Frame::Stop { stream } => {
                out.put_u8(T_STOP);
                out.put_u32_le(*stream);
            }
            Frame::Ack { upto, delay_us } => {
                out.put_u8(T_ACK);
                out.put_u64_le(*upto);
                out.put_u32_le(*delay_us);
            }
            Frame::Ping => out.put_u8(T_PING),
            Frame::Datagram { stream, body } => {
                out.put_u8(T_DATAGRAM);
                out.put_u32_le(*stream);
                out.put_u16_le(body.len() as u16);
                out.put_slice(body);
            }
            Frame::Limit { upto } => {
                out.put_u8(T_LIMIT);
                out.put_u64_le(*upto);
            }
            Frame::Retire => out.put_u8(T_RETIRE),
            Frame::Goodbye => out.put_u8(T_GOODBYE),
            Frame::Unknown => {
                out.put_u8(T_OPTIONAL);
                out.put_u16_le(0);
            }
        }
    }

    /// Takes one whole frame off the front of `buf`, or None if it isn't all
    /// there yet (`buf` is then left as it was).
    pub fn decode(buf: &mut BytesMut) -> Result<Option<(Frame, usize)>, Malformed> {
        let Some(&kind) = buf.first() else {
            return Ok(None);
        };
        let header = match kind {
            T_DATA | T_DATA_FIN => DATA_HEADER,
            T_WINDOW => 13,
            T_STOP => 5,
            T_ACK => 13,
            T_PING | T_RETIRE | T_GOODBYE => 1,
            T_DATAGRAM => 7,
            T_LIMIT => 9,
            T_OPTIONAL..=0x7f => 3,
            other => return Err(Malformed(other)),
        };
        if buf.len() < header {
            return Ok(None);
        }
        let body_len = match kind {
            T_DATA | T_DATA_FIN => u16::from_le_bytes([buf[13], buf[14]]) as usize,
            T_DATAGRAM => u16::from_le_bytes([buf[5], buf[6]]) as usize,
            T_OPTIONAL..=0x7f => u16::from_le_bytes([buf[1], buf[2]]) as usize,
            _ => 0,
        };
        let total = header + body_len;
        if buf.len() < total {
            buf.reserve(total - buf.len());
            return Ok(None);
        }
        buf.advance(1);
        let frame = match kind {
            T_DATA | T_DATA_FIN => {
                let stream = buf.get_u32_le();
                let offset = buf.get_u64_le();
                buf.advance(2);
                Frame::Data {
                    stream,
                    offset,
                    fin: kind == T_DATA_FIN,
                    body: take_body(buf, body_len),
                }
            }
            T_WINDOW => Frame::Window {
                stream: buf.get_u32_le(),
                max: buf.get_u64_le(),
            },
            T_STOP => Frame::Stop {
                stream: buf.get_u32_le(),
            },
            T_ACK => Frame::Ack {
                upto: buf.get_u64_le(),
                delay_us: buf.get_u32_le(),
            },
            T_PING => Frame::Ping,
            T_DATAGRAM => {
                let stream = buf.get_u32_le();
                buf.advance(2);
                Frame::Datagram {
                    stream,
                    body: take_body(buf, body_len),
                }
            }
            T_LIMIT => Frame::Limit {
                upto: buf.get_u64_le(),
            },
            T_RETIRE => Frame::Retire,
            T_OPTIONAL..=0x7f => {
                buf.advance(2 + body_len);
                Frame::Unknown
            }
            _ => Frame::Goodbye,
        };
        Ok(Some((frame, total)))
    }
}

/// All but the biggest bodies are copied out, so that keeping one (a stream
/// waiting for a missing piece) doesn't keep the whole read buffer it arrived
/// in, which may be many times its size.
fn take_body(buf: &mut BytesMut, len: usize) -> Bytes {
    if len < 16 * 1024 {
        let body = Bytes::copy_from_slice(&buf[..len]);
        buf.advance(len);
        body
    } else {
        buf.split_to(len).freeze()
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn every_frame_survives_the_wire_whole_or_in_pieces() {
        let frames = vec![
            Frame::Data {
                stream: 7,
                offset: u64::MAX - 1,
                fin: false,
                body: Bytes::from(vec![9u8; 5000]),
            },
            Frame::Data {
                stream: 8,
                offset: 0,
                fin: true,
                body: Bytes::new(),
            },
            Frame::Window { stream: 1, max: 99 },
            Frame::Stop { stream: 2 },
            Frame::Ack {
                upto: 1 << 40,
                delay_us: 12,
            },
            Frame::Ping,
            Frame::Datagram {
                stream: 4,
                body: Bytes::from_static(b"hi"),
            },
            Frame::Limit { upto: 5 },
            Frame::Retire,
            Frame::Goodbye,
        ];
        let mut wire = BytesMut::new();
        for f in &frames {
            f.encode(&mut wire);
        }
        let len = wire.len();
        let mut whole = wire.clone();
        let mut got = vec![];
        let mut used = 0;
        while let Some((f, n)) = Frame::decode(&mut whole).unwrap() {
            got.push(f);
            used += n;
        }
        assert_eq!(got, frames);
        assert_eq!(used, len);
        // one byte at a time
        let mut trickle = BytesMut::new();
        let mut got = vec![];
        for b in wire {
            trickle.put_u8(b);
            while let Some((f, _)) = Frame::decode(&mut trickle).unwrap() {
                got.push(f);
            }
        }
        assert_eq!(got, frames);
    }

    #[test]
    fn an_unknown_frame_is_an_error() {
        let mut buf = BytesMut::from(&[200u8, 1, 2][..]);
        assert_eq!(Frame::decode(&mut buf), Err(Malformed(200)));
    }
}
