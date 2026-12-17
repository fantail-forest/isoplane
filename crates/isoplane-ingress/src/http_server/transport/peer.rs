//! Hyper applies backpressure while the guest has not requested an upload.
//! Watch the same socket for peer loss even when body polling is suspended.
//! Only Hyper consumes bytes. No extra descriptor or background task is needed.
use super::HttpError;
use std::{
    io,
    pin::Pin,
    sync::Arc,
    task::{ready, Context, Poll},
};
use tokio::io::{AsyncRead, Interest, ReadBuf};
use tokio::net::tcp::OwnedReadHalf;

struct Peer {
    read: OwnedReadHalf,
    #[cfg(any(test, not(target_os = "linux")))]
    progress: tokio::sync::Notify,
}

#[derive(Clone)]
pub(super) struct Reader(Arc<Peer>);

impl Reader {
    pub(super) fn new(read: OwnedReadHalf) -> Self {
        Self(Arc::new(Peer {
            read,
            #[cfg(any(test, not(target_os = "linux")))]
            progress: tokio::sync::Notify::new(),
        }))
    }

    pub(super) async fn disconnected(&self) -> HttpError {
        match self.wait().await {
            Ok(()) => HttpError::Disconnected,
            Err(error) => match error.kind() {
                io::ErrorKind::ConnectionReset
                | io::ErrorKind::ConnectionAborted
                | io::ErrorKind::NotConnected
                | io::ErrorKind::UnexpectedEof => HttpError::Disconnected,
                _ => HttpError::Io(error),
            },
        }
    }

    #[cfg(target_os = "linux")]
    async fn wait(&self) -> io::Result<()> {
        // Tokio includes read-close in priority readiness. This avoids
        // waking repeatedly on regular data the guest has yet to pull.
        // HTTP/1 has no out-of-band data, so either event ends this transport.
        loop {
            let ready = self
                .0
                .read
                .ready(Interest::PRIORITY | Interest::ERROR)
                .await?;
            if ready.is_read_closed() || ready.is_error() || ready.is_priority() {
                return Ok(());
            }
        }
    }

    #[cfg(not(target_os = "linux"))]
    async fn wait(&self) -> io::Result<()> {
        self.wait_readable().await
    }

    #[cfg(any(test, not(target_os = "linux")))]
    async fn wait_readable(&self) -> io::Result<()> {
        let socket = self.0.read.as_ref();
        loop {
            let ready = socket.ready(Interest::READABLE | Interest::ERROR).await?;
            if ready.is_read_closed() || ready.is_error() || socket.peek(&mut [0]).await? == 0 {
                return Ok(());
            }
            // Payload still awaiting a pull must remain in the socket.
            // Persistent readability cannot tell us anything more until
            // the decoder consumes some bytes.
            self.0.progress.notified().await;
        }
    }
}

impl AsyncRead for Reader {
    fn poll_read(
        self: Pin<&mut Self>,
        cx: &mut Context<'_>,
        buf: &mut ReadBuf<'_>,
    ) -> Poll<io::Result<()>> {
        let read = &self.0.read;
        loop {
            ready!(read.as_ref().poll_read_ready(cx))?;
            match read.try_read_buf(buf) {
                Err(error) if error.kind() == io::ErrorKind::WouldBlock => continue,
                result => {
                    #[cfg(any(test, not(target_os = "linux")))]
                    self.0.progress.notify_one();
                    return Poll::Ready(result.map(drop));
                }
            }
        }
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use tokio::{
        io::{AsyncReadExt, AsyncWriteExt},
        net::{TcpListener, TcpStream},
    };

    #[tokio::test]
    async fn watching_a_socket_never_drains_a_queued_upload() {
        let listener = TcpListener::bind("127.0.0.1:0").await.unwrap();
        let mut peer = TcpStream::connect(listener.local_addr().unwrap())
            .await
            .unwrap();
        let (socket, _) = listener.accept().await.unwrap();
        let (read, _write) = socket.into_split();
        let observer = Reader::new(read);
        let mut reader = observer.clone();
        peer.write_all(b"data").await.unwrap();
        observer.0.read.readable().await.unwrap();
        let watching = observer.wait_readable();
        tokio::pin!(watching);
        assert!(futures::poll!(&mut watching).is_pending());
        let mut upload = [0; 4];
        reader.read_exact(&mut upload).await.unwrap();
        assert_eq!(&upload, b"data");
        assert!(futures::poll!(&mut watching).is_pending());
        drop(peer);
        tokio::time::timeout(std::time::Duration::from_secs(5), watching)
            .await
            .expect("EOF after upload")
            .unwrap();
    }
}
