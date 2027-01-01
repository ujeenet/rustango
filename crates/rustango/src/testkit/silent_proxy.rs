//! A proxy before a live database that can go silent with its connections
//! open, as a lost machine or network does.

use std::sync::atomic::{AtomicBool, Ordering};
use std::sync::Arc;
use std::time::Duration;

use tokio::io::{AsyncRead, AsyncReadExt as _, AsyncWrite, AsyncWriteExt as _};
use tokio::net::{TcpListener, TcpStream};

pub(crate) struct SilentProxy {
    /// The database's URL through this proxy.
    pub(crate) url: String,
    silent: Arc<AtomicBool>,
}

impl SilentProxy {
    pub(crate) async fn before(url: &str) -> Self {
        let (head, rest) = url.rsplit_once('@').expect("a URL with a login");
        let (place, path) = rest.split_once('/').expect("a URL with a database");
        let listener = TcpListener::bind("127.0.0.1:0").await.unwrap();
        let port = listener.local_addr().unwrap().port();
        let silent = Arc::new(AtomicBool::new(false));
        let (place, quiet) = (place.to_owned(), Arc::clone(&silent));
        tokio::spawn(async move {
            while let Ok((client, _)) = listener.accept().await {
                let Ok(server) = TcpStream::connect(&place).await else {
                    continue;
                };
                let (from_client, to_client) = client.into_split();
                let (from_server, to_server) = server.into_split();
                tokio::spawn(pass(from_client, to_server, Arc::clone(&quiet)));
                tokio::spawn(pass(from_server, to_client, Arc::clone(&quiet)));
            }
        });
        Self {
            url: format!("{head}@127.0.0.1:{port}/{path}"),
            silent,
        }
    }

    /// Pass nothing on from now on, or everything again.
    pub(crate) fn silence(&self, on: bool) {
        self.silent.store(on, Ordering::SeqCst);
    }
}

async fn pass(
    mut from: impl AsyncRead + Unpin,
    mut to: impl AsyncWrite + Unpin,
    silent: Arc<AtomicBool>,
) {
    let mut buf = vec![0; 16 * 1024];
    while let Ok(n @ 1..) = from.read(&mut buf).await {
        while silent.load(Ordering::SeqCst) {
            tokio::time::sleep(Duration::from_millis(20)).await;
        }
        if to.write_all(&buf[..n]).await.is_err() {
            return;
        }
    }
}
