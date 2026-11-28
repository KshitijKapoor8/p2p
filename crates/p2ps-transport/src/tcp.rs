//! TLS 1.3 over TCP arm (NODELAY, fixed socket buffers) (DESIGN §4).

use crate::{Conn, ConnStats, PunchPlan, TlsMaterial, Transport, TransportConfig, TransportKind};
use p2ps_proto::{Chunk, Msg};
use std::io;
use std::net::SocketAddr;

pub struct TcpTransport {
    _private: (),
}

pub struct TcpConn {
    _private: (),
}

impl Transport for TcpTransport {
    type Conn = TcpConn;
    async fn bind(_addr: SocketAddr, _cfg: TransportConfig, _tls: TlsMaterial) -> io::Result<Self> {
        todo!()
    }
    async fn connect(&self, _remote: SocketAddr, _punch: Option<PunchPlan>) -> io::Result<TcpConn> {
        todo!()
    }
    async fn accept(&self) -> io::Result<(TcpConn, SocketAddr)> {
        todo!()
    }
    fn local_addr(&self) -> SocketAddr {
        todo!()
    }
    fn kind(&self) -> TransportKind {
        todo!()
    }
}

impl Conn for TcpConn {
    async fn send_ctrl(&self, _m: &Msg) -> io::Result<()> {
        todo!()
    }
    async fn send_chunk(&self, _c: &Chunk, _prio: i32) -> io::Result<()> {
        todo!()
    }
    async fn recv(&self) -> io::Result<Option<Msg>> {
        todo!()
    }
    fn stats(&self) -> ConnStats {
        todo!()
    }
    fn close(&self) {}
}
