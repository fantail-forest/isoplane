use isoplane_sandbox::wasm_sandbox::{testing::TcpConnector, ConnectionOwner, Connector};
use parking_lot::Mutex;
use std::net::SocketAddr;

#[derive(Default)]
pub struct RecordingConnections {
    pub calls: Mutex<Vec<(ConnectionOwner, SocketAddr)>>,
    pub substitute: Option<SocketAddr>,
}

#[async_trait::async_trait]
impl Connector for RecordingConnections {
    async fn connect(
        &self,
        owner: &ConnectionOwner,
        destination: SocketAddr,
    ) -> std::io::Result<tokio::net::TcpStream> {
        self.calls.lock().push((owner.clone(), destination));
        TcpConnector
            .connect(owner, self.substitute.unwrap_or(destination))
            .await
    }
}
