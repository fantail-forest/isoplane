use super::transfer::Input;
pub use super::transfer::Output;
use super::{
    tcp::{Endpoint, TcpSocket},
    ConnectionPermit,
};
use crate::wasm_sandbox::resources::Readiness;
use isoplane_contracts::guest::native_io::AddressFamily;
use std::sync::Arc;
use tokio::net::TcpStream;

#[derive(Clone)]
pub struct ConnectedPeer(Endpoint);

impl ConnectedPeer {
    pub fn new(stream: Arc<TcpStream>, permit: ConnectionPermit) -> Self {
        Self(Endpoint::connected(stream, permit))
    }

    pub fn input(self) -> Input {
        Input::new(self.0)
    }

    pub fn output(self) -> Output {
        Output::new(self.0)
    }

    pub(in crate::wasm_sandbox) fn tcp(self, family: AddressFamily) -> impl Readiness {
        TcpSocket::from_endpoint(family, self.0)
    }
}
