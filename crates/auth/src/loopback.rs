//! Receives the answer of a browser sign-in on a local port.

use std::io;
use tokio::io::AsyncReadExt;
use tokio::net::{TcpListener, TcpStream, ToSocketAddrs};
use tokio::task::JoinSet;

const MAX_REQUEST: usize = 8192;

/// Reads every connection at the same time. Browsers open spare ones that stay silent, and waiting on one of those
/// would leave the request with the answer unread.
pub struct LoopbackReceiver {
    listener: TcpListener,
    reading: JoinSet<Option<(TcpStream, String)>>,
}

impl LoopbackReceiver {
    pub async fn bind(address: impl ToSocketAddrs) -> io::Result<Self> {
        Ok(Self { listener: TcpListener::bind(address).await?, reading: JoinSet::new() })
    }

    /// The next request, with the connection to answer it on. Dropping the future loses nothing: it can be polled
    /// with a time limit and called again.
    pub async fn next(&mut self) -> io::Result<(TcpStream, String)> {
        loop {
            tokio::select! {
                accepted = self.listener.accept() => {
                    let (socket, _) = accepted?;
                    self.reading.spawn(read_request(socket));
                }
                Some(read) = self.reading.join_next() => {
                    if let Ok(Some(request)) = read {
                        return Ok(request);
                    }
                }
            }
        }
    }
}

/// The head of an HTTP request; `None` when the connection closes without one.
async fn read_request(mut socket: TcpStream) -> Option<(TcpStream, String)> {
    let mut request = Vec::new();
    let mut chunk = [0u8; 2048];
    while !request.windows(4).any(|end| end == b"\r\n\r\n") {
        let read = socket.read(&mut chunk).await.ok()?;
        if read == 0 || request.len() + read > MAX_REQUEST {
            return None;
        }
        request.extend_from_slice(&chunk[..read]);
    }
    Some((socket, String::from_utf8_lossy(&request).into_owned()))
}

#[cfg(test)]
mod tests {
    use super::*;
    use std::time::Duration;
    use tokio::io::AsyncWriteExt;

    #[tokio::test]
    async fn a_silent_connection_does_not_hold_back_the_answer() {
        let mut receiver = LoopbackReceiver::bind("127.0.0.1:0").await.unwrap();
        let address = receiver.listener.local_addr().unwrap();
        let _silent = TcpStream::connect(address).await.unwrap();
        // Nothing yet: the time limit of the caller must not lose the connection already taken
        assert!(tokio::time::timeout(Duration::from_millis(50), receiver.next()).await.is_err());
        let closed = TcpStream::connect(address).await.unwrap();
        drop(closed);

        let mut browser = TcpStream::connect(address).await.unwrap();
        browser.write_all(b"GET /callback?code=1 HTTP/1.1\r\n").await.unwrap();
        assert!(tokio::time::timeout(Duration::from_millis(50), receiver.next()).await.is_err());
        browser.write_all(b"Host: localhost\r\n\r\n").await.unwrap();

        let (_, request) = tokio::time::timeout(Duration::from_secs(5), receiver.next()).await.unwrap().unwrap();
        assert!(request.starts_with("GET /callback?code=1 "));
    }
}
