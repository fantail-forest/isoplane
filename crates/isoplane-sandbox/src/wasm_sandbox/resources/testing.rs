//! Insert a connected test peer with an actual host quota permit.
pub use super::streams::{Input, Output};
use super::*;

#[derive(Clone)]
pub struct ConnectedPeer(Arc<Mutex<SocketState>>);

impl ConnectedPeer {
    pub fn new(stream: Arc<TcpStream>, permit: ConnectionPermit) -> Self {
        Self(Arc::new(Mutex::new(SocketState::Connected(Arc::new(
            Connection::new(stream, permit),
        )))))
    }
    pub fn input(self) -> Input {
        Input::new(self.0)
    }
    pub fn output(self) -> Output {
        Output::new(self.0)
    }
    pub fn install_input(self, table: &mut GuestResourceTable) -> Result<ResourceHandle, Error> {
        table.insert(Resource::Input(self.input()))
    }
    pub fn install_tcp(
        self,
        table: &mut GuestResourceTable,
        family: AddressFamily,
    ) -> Result<ResourceHandle, Error> {
        table.insert(Resource::Socket(Socket {
            family,
            no_delay: Arc::new(AtomicBool::new(false)),
            keep_alive: Arc::default(),
            buffer_sizes: Arc::default(),
            streams_taken: false,
            state: self.0,
            deferred: None,
            task: None,
        }))
    }
}
