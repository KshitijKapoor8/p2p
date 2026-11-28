//! Wire protocol (DESIGN §6). FROZEN at interface-freeze commit.
//!
//! Frame: `| ver u8 | type u8 | len u32 BE | body |`. Hand-rolled big-endian encoding.

use bytes::Bytes;
use std::io;
use tokio::io::{AsyncRead, AsyncReadExt, AsyncWrite, AsyncWriteExt};

pub const VERSION: u8 = 1;
pub const HEADER_LEN: usize = 6;
/// Hard cap on a frame body; larger frames are a protocol error.
pub const MAX_BODY: u32 = 16 * 1024 * 1024;

pub type PeerId = u32;
pub type Seq = u32;

pub const T_HELLO: u8 = 1;
pub const T_BUFFERMAP: u8 = 2;
pub const T_REQUEST: u8 = 3;
pub const T_CHUNK: u8 = 4;
pub const T_HAVE: u8 = 5;

#[derive(Clone, Copy, Debug, PartialEq, Eq)]
#[repr(u8)]
pub enum Role {
    Source = 0,
    Peer = 1,
}

#[derive(Clone, Debug, PartialEq, Eq)]
pub struct Chunk {
    /// Sender CLOCK_MONOTONIC ns at enqueue time.
    pub sent_ns: u64,
    pub seq: Seq,
    /// Source publish time (CLOCK_MONOTONIC ns).
    pub pub_ns: u64,
    /// 0 at the source, +1 per re-serve.
    pub hop: u8,
    pub payload: Bytes,
}

#[derive(Clone, Debug, PartialEq, Eq)]
pub enum Msg {
    Hello {
        peer_id: PeerId,
        role: Role,
        listen_port: u16,
    },
    BufferMap {
        sent_ns: u64,
        base_seq: Seq,
        nbits: u16,
        bitmap: Vec<u8>,
    },
    Request {
        sent_ns: u64,
        seq: Seq,
    },
    Chunk(Chunk),
    Have {
        sent_ns: u64,
        seq: Seq,
    },
}

impl Msg {
    pub fn type_byte(&self) -> u8 {
        match self {
            Msg::Hello { .. } => T_HELLO,
            Msg::BufferMap { .. } => T_BUFFERMAP,
            Msg::Request { .. } => T_REQUEST,
            Msg::Chunk(_) => T_CHUNK,
            Msg::Have { .. } => T_HAVE,
        }
    }
    pub fn is_data(&self) -> bool {
        matches!(self, Msg::Chunk(_))
    }
    pub fn type_name(&self) -> &'static str {
        match self {
            Msg::Hello { .. } => "hello",
            Msg::BufferMap { .. } => "buffermap",
            Msg::Request { .. } => "request",
            Msg::Chunk(_) => "chunk",
            Msg::Have { .. } => "have",
        }
    }
}

/// Build a buffer map covering `[base, base+nbits)` from a membership predicate.
pub fn make_bitmap(base: Seq, nbits: u16, has: impl Fn(Seq) -> bool) -> Vec<u8> {
    let mut v = vec![0u8; (nbits as usize).div_ceil(8)];
    for i in 0..nbits as u32 {
        if has(base + i) {
            v[(i / 8) as usize] |= 1 << (i % 8);
        }
    }
    v
}

/// Iterate seqs set in a buffer map.
pub fn bitmap_seqs(base: Seq, nbits: u16, bitmap: &[u8]) -> impl Iterator<Item = Seq> + '_ {
    (0..nbits as u32)
        .filter(move |i| {
            bitmap
                .get((i / 8) as usize)
                .is_some_and(|b| b & (1 << (i % 8)) != 0)
        })
        .map(move |i| base + i)
}

fn err(msg: &str) -> io::Error {
    io::Error::new(io::ErrorKind::InvalidData, msg.to_string())
}

/// Encode a full frame (header + body) appended to `out`.
pub fn encode(m: &Msg, out: &mut Vec<u8>) {
    let start = out.len();
    out.extend_from_slice(&[VERSION, m.type_byte(), 0, 0, 0, 0]);
    match m {
        Msg::Hello {
            peer_id,
            role,
            listen_port,
        } => {
            out.extend_from_slice(&peer_id.to_be_bytes());
            out.push(*role as u8);
            out.extend_from_slice(&listen_port.to_be_bytes());
        }
        Msg::BufferMap {
            sent_ns,
            base_seq,
            nbits,
            bitmap,
        } => {
            out.extend_from_slice(&sent_ns.to_be_bytes());
            out.extend_from_slice(&base_seq.to_be_bytes());
            out.extend_from_slice(&nbits.to_be_bytes());
            out.extend_from_slice(bitmap);
        }
        Msg::Request { sent_ns, seq } | Msg::Have { sent_ns, seq } => {
            out.extend_from_slice(&sent_ns.to_be_bytes());
            out.extend_from_slice(&seq.to_be_bytes());
        }
        Msg::Chunk(c) => {
            out.extend_from_slice(&c.sent_ns.to_be_bytes());
            out.extend_from_slice(&c.seq.to_be_bytes());
            out.extend_from_slice(&c.pub_ns.to_be_bytes());
            out.push(c.hop);
            out.extend_from_slice(&(c.payload.len() as u32).to_be_bytes());
            out.extend_from_slice(&c.payload);
        }
    }
    let len = (out.len() - start - HEADER_LEN) as u32;
    out[start + 2..start + 6].copy_from_slice(&len.to_be_bytes());
}

pub fn encode_vec(m: &Msg) -> Vec<u8> {
    let mut v = Vec::new();
    encode(m, &mut v);
    v
}

/// Parse a header; returns (type, body_len).
pub fn decode_header(h: &[u8; HEADER_LEN]) -> io::Result<(u8, u32)> {
    if h[0] != VERSION {
        return Err(err("bad protocol version"));
    }
    let len = u32::from_be_bytes([h[2], h[3], h[4], h[5]]);
    if len > MAX_BODY {
        return Err(err("frame too large"));
    }
    Ok((h[1], len))
}

struct Rd<'a>(&'a [u8]);
impl Rd<'_> {
    fn take(&mut self, n: usize) -> io::Result<&[u8]> {
        if self.0.len() < n {
            return Err(err("truncated body"));
        }
        let (a, b) = self.0.split_at(n);
        self.0 = b;
        Ok(a)
    }
    fn u8(&mut self) -> io::Result<u8> {
        Ok(self.take(1)?[0])
    }
    fn u16(&mut self) -> io::Result<u16> {
        Ok(u16::from_be_bytes(self.take(2)?.try_into().unwrap()))
    }
    fn u32(&mut self) -> io::Result<u32> {
        Ok(u32::from_be_bytes(self.take(4)?.try_into().unwrap()))
    }
    fn u64(&mut self) -> io::Result<u64> {
        Ok(u64::from_be_bytes(self.take(8)?.try_into().unwrap()))
    }
}

/// Decode a body of the given type. `body` is consumed exactly; trailing bytes are an error.
pub fn decode_body(ty: u8, body: Bytes) -> io::Result<Msg> {
    let mut r = Rd(&body);
    let m = match ty {
        T_HELLO => {
            let peer_id = r.u32()?;
            let role = match r.u8()? {
                0 => Role::Source,
                1 => Role::Peer,
                _ => return Err(err("bad role")),
            };
            Msg::Hello {
                peer_id,
                role,
                listen_port: r.u16()?,
            }
        }
        T_BUFFERMAP => {
            let sent_ns = r.u64()?;
            let base_seq = r.u32()?;
            let nbits = r.u16()?;
            let bitmap = r.take((nbits as usize).div_ceil(8))?.to_vec();
            Msg::BufferMap {
                sent_ns,
                base_seq,
                nbits,
                bitmap,
            }
        }
        T_REQUEST => Msg::Request {
            sent_ns: r.u64()?,
            seq: r.u32()?,
        },
        T_HAVE => Msg::Have {
            sent_ns: r.u64()?,
            seq: r.u32()?,
        },
        T_CHUNK => {
            let sent_ns = r.u64()?;
            let seq = r.u32()?;
            let pub_ns = r.u64()?;
            let hop = r.u8()?;
            let plen = r.u32()? as usize;
            let off = body.len() - r.0.len();
            r.take(plen)?;
            Msg::Chunk(Chunk {
                sent_ns,
                seq,
                pub_ns,
                hop,
                payload: body.slice(off..off + plen),
            })
        }
        _ => return Err(err("unknown message type")),
    };
    if !r.0.is_empty() {
        return Err(err("trailing bytes"));
    }
    Ok(m)
}

/// Decode one frame from a complete buffer. Returns the message and bytes consumed.
pub fn decode(buf: &[u8]) -> io::Result<(Msg, usize)> {
    if buf.len() < HEADER_LEN {
        return Err(err("short header"));
    }
    let (ty, len) = decode_header(buf[..HEADER_LEN].try_into().unwrap())?;
    let end = HEADER_LEN + len as usize;
    if buf.len() < end {
        return Err(err("short body"));
    }
    let body = Bytes::copy_from_slice(&buf[HEADER_LEN..end]);
    Ok((decode_body(ty, body)?, end))
}

/// Read one frame. `Ok(None)` on clean EOF at a frame boundary.
pub async fn read_frame<R: AsyncRead + Unpin>(r: &mut R) -> io::Result<Option<(Msg, usize)>> {
    let mut h = [0u8; HEADER_LEN];
    match r.read_exact(&mut h).await {
        Ok(_) => {}
        Err(e) if e.kind() == io::ErrorKind::UnexpectedEof => return Ok(None),
        Err(e) => return Err(e),
    }
    let (ty, len) = decode_header(&h)?;
    let mut body = vec![0u8; len as usize];
    r.read_exact(&mut body).await?;
    Ok(Some((
        decode_body(ty, Bytes::from(body))?,
        HEADER_LEN + len as usize,
    )))
}

/// Write one frame; returns bytes written. Does not flush.
pub async fn write_frame<W: AsyncWrite + Unpin>(w: &mut W, m: &Msg) -> io::Result<usize> {
    let v = encode_vec(m);
    w.write_all(&v).await?;
    Ok(v.len())
}

#[cfg(test)]
mod tests {
    use super::*;

    fn samples() -> Vec<Msg> {
        vec![
            Msg::Hello {
                peer_id: 7,
                role: Role::Peer,
                listen_port: 4433,
            },
            Msg::BufferMap {
                sent_ns: 123,
                base_seq: 40,
                nbits: 10,
                bitmap: make_bitmap(40, 10, |s| s % 3 == 0),
            },
            Msg::Request {
                sent_ns: u64::MAX,
                seq: 9,
            },
            Msg::Have { sent_ns: 1, seq: 2 },
            Msg::Chunk(Chunk {
                sent_ns: 5,
                seq: 77,
                pub_ns: 99,
                hop: 3,
                payload: Bytes::from(vec![0xAB; 1000]),
            }),
        ]
    }

    #[test]
    fn roundtrip_all() {
        for m in samples() {
            let v = encode_vec(&m);
            let (d, n) = decode(&v).unwrap();
            assert_eq!(d, m);
            assert_eq!(n, v.len());
        }
    }

    #[test]
    fn bitmap_roundtrip() {
        let bm = make_bitmap(100, 17, |s| s == 100 || s == 108 || s == 116);
        let got: Vec<_> = bitmap_seqs(100, 17, &bm).collect();
        assert_eq!(got, vec![100, 108, 116]);
    }

    #[test]
    fn rejects_bad_version_and_truncation() {
        let mut v = encode_vec(&Msg::Have { sent_ns: 1, seq: 2 });
        assert!(decode(&v[..v.len() - 1]).is_err());
        v[0] = 9;
        assert!(decode(&v).is_err());
    }

    #[test]
    fn rejects_trailing_and_unknown() {
        let mut v = encode_vec(&Msg::Have { sent_ns: 1, seq: 2 });
        v.push(0);
        let len = (v.len() - HEADER_LEN) as u32;
        v[2..6].copy_from_slice(&len.to_be_bytes());
        assert!(decode(&v).is_err());
        v[1] = 200;
        assert!(decode(&v).is_err());
    }

    #[test]
    fn decode_never_panics_on_prefixes() {
        for m in samples() {
            let v = encode_vec(&m);
            for i in 0..v.len() {
                let _ = decode(&v[..i]);
            }
        }
    }

    #[tokio::test]
    async fn async_stream_roundtrip() {
        let (mut a, mut b) = tokio::io::duplex(1 << 16);
        for m in samples() {
            write_frame(&mut a, &m).await.unwrap();
        }
        drop(a);
        let mut got = vec![];
        while let Some((m, _)) = read_frame(&mut b).await.unwrap() {
            got.push(m);
        }
        assert_eq!(got, samples());
    }
}
