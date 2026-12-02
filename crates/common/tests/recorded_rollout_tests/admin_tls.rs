//! TLS frontend for the owned PostgreSQL fixtures, including the commit relay.
use base64::{engine::general_purpose::STANDARD, Engine};
use rustls::pki_types::{CertificateDer, PrivatePkcs8KeyDer};
use std::{io, path::Path, sync::Arc};
use tokio::{
    io::{AsyncReadExt, AsyncWriteExt},
    net::{TcpListener, TcpStream},
    sync::oneshot,
    task::{JoinHandle, JoinSet},
};
use tokio_rustls::TlsAcceptor;

#[path = "../../../../tests/fixtures/tls.rs"]
mod tls;

pub(super) struct PostgresTls {
    port: u16,
    stop: oneshot::Sender<()>,
    task: JoinHandle<io::Result<()>>,
}

impl PostgresTls {
    pub(super) async fn start(target: String) -> io::Result<Self> {
        let config = rustls::ServerConfig::builder_with_provider(Arc::new(
            rustls::crypto::aws_lc_rs::default_provider(),
        ))
        .with_safe_default_protocol_versions()
        .unwrap()
        .with_no_client_auth()
        .with_single_cert(
            vec![CertificateDer::from(
                STANDARD.decode(tls::SERVER_CERT).unwrap(),
            )],
            PrivatePkcs8KeyDer::from(STANDARD.decode(tls::SERVER_KEY).unwrap()).into(),
        )
        .unwrap();
        let acceptor = TlsAcceptor::from(Arc::new(config));
        let listener = TcpListener::bind("127.0.0.1:0").await?;
        let port = listener.local_addr()?.port();
        let (stop, mut shutdown) = oneshot::channel();
        let task = tokio::spawn(async move {
            let mut connections = JoinSet::new();
            let result = loop {
                tokio::select! {
                    _ = &mut shutdown => break Ok(()),
                    result = connections.join_next(), if !connections.is_empty() => {
                        if let Some(Err(error)) = result {
                            break Err(io::Error::other(error));
                        }
                    }
                    accepted = listener.accept() => {
                        let (client, _) = match accepted {
                            Ok(value) => value,
                            Err(error) => break Err(error),
                        };
                        connections.spawn(forward(client, acceptor.clone(), target.clone()));
                    }
                }
            };
            connections.shutdown().await;
            result
        });
        Ok(Self { port, stop, task })
    }

    pub(super) fn route(&self, url: &mut url::Url, ca: &Path) {
        url.set_host(Some("localhost")).unwrap();
        url.set_port(Some(self.port)).unwrap();
        url.set_query(None);
        url.query_pairs_mut()
            .append_pair("sslmode", "verify-full")
            .append_pair("sslrootcert", ca.to_str().unwrap());
    }

    pub(super) async fn shutdown(self) -> io::Result<()> {
        let _ = self.stop.send(());
        self.task.await.map_err(io::Error::other)?
    }
}

pub(super) fn write_ca(path: &Path) {
    std::fs::write(path, tls::CA).unwrap();
}

pub(super) fn database_target(f: &super::Fixture) -> String {
    let url = url::Url::parse(f.db.database_url()).unwrap();
    format!("{}:{}", url.host_str().unwrap(), url.port().unwrap_or(5432))
}

async fn forward(mut client: TcpStream, acceptor: TlsAcceptor, target: String) -> io::Result<()> {
    const SSL_REQUEST: [u8; 8] = [0, 0, 0, 8, 4, 210, 22, 47];
    let mut request = [0; 8];
    client.read_exact(&mut request).await?;
    if request != SSL_REQUEST {
        return Ok(());
    }
    client.write_all(b"S").await?;
    // Verification negatives terminate here, before opening a backend connection.
    let mut client = acceptor.accept(client).await?;
    let mut backend = TcpStream::connect(target).await?;
    tokio::io::copy_bidirectional(&mut client, &mut backend).await?;
    Ok(())
}
