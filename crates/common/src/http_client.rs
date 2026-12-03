//! Shared HTTP client settings for workers and sensors.

use std::error::Error as StdError;

/// A local API URL is trusted for plaintext only over a direct connection.
pub fn api_url_is_loopback(url: &reqwest::Url) -> bool {
    match url.host() {
        Some(url::Host::Ipv4(host)) => host.is_loopback(),
        Some(url::Host::Ipv6(host)) => host.is_loopback(),
        Some(url::Host::Domain("localhost")) => true,
        _ => false,
    }
}

pub fn validate_sensor_api_url(
    value: &str,
    insecure_http_origin: Option<&str>,
) -> crate::Result<reqwest::Url> {
    let error = crate::Error::configuration;
    let url = reqwest::Url::parse(value).map_err(|_| error("Invalid sensor API URL"))?;
    if url.host_str().is_none()
        || !url.username().is_empty()
        || url.password().is_some()
        || url.query().is_some()
        || url.fragment().is_some()
    {
        return Err(error(
            "Sensor API URL requires a host and must omit credentials, query, and fragment",
        ));
    }
    if url.scheme() == "https" {
        return Ok(url);
    }
    let approved = insecure_http_origin.and_then(|origin| reqwest::Url::parse(origin).ok());
    if url.scheme() == "http"
        && approved.is_some_and(|origin| {
            origin.path() == "/"
                && origin.query().is_none()
                && origin.fragment().is_none()
                && origin.username().is_empty()
                && origin.password().is_none()
                && origin.origin() == url.origin()
        })
    {
        return Ok(url);
    }
    Err(error(
        "Sensor API requires HTTPS or an exact match for sensor.insecure_artifact_http_origin",
    ))
}

pub fn build_api_http_client(
    api_url: &str,
    builder: impl Fn() -> reqwest::ClientBuilder,
) -> Result<reqwest::Client, reqwest::Error> {
    let direct = reqwest::Url::parse(api_url).is_ok_and(|url| api_url_is_loopback(&url));
    build_http_client(|| {
        if direct {
            builder().no_proxy()
        } else {
            builder()
        }
    })
}

/// Build a client for a previously validated sensor API URL.
pub fn build_sensor_api_http_client(
    api_url: &str,
    builder: impl Fn() -> reqwest::ClientBuilder,
) -> Result<reqwest::Client, reqwest::Error> {
    // Callers validate the exact plaintext origin before constructing a
    // sensor client. Keep its credentials off inherited forward proxies.
    let url = reqwest::Url::parse(api_url).ok();
    if url.as_ref().is_some_and(|url| url.scheme() == "http") {
        build_http_client(|| {
            let builder = builder().no_proxy();
            if url.as_ref().and_then(reqwest::Url::host_str) == Some("localhost") {
                builder.resolve_to_addrs(
                    "localhost",
                    &[
                        (std::net::Ipv6Addr::LOCALHOST, 0).into(),
                        (std::net::Ipv4Addr::LOCALHOST, 0).into(),
                    ],
                )
            } else {
                builder
            }
        })
    } else {
        build_api_http_client(api_url, builder)
    }
}

/// Keep platform trust, including private CAs. Only an empty platform trust
/// store permits a retry with the bundled Mozilla roots. Recreate the same
/// builder so the retry retains the caller's timeout and other HTTP settings.
pub(crate) fn build_http_client(
    builder: impl Fn() -> reqwest::ClientBuilder,
) -> Result<reqwest::Client, reqwest::Error> {
    match builder().build() {
        Ok(client) => Ok(client),
        Err(error) if empty_system_roots(&error) => {
            let certificates = webpki_root_certs::TLS_SERVER_ROOT_CERTS
                .iter()
                .map(|certificate| reqwest::Certificate::from_der(certificate.as_ref()))
                .collect::<Result<Vec<_>, _>>()?;
            builder().tls_certs_only(certificates).build()
        }
        Err(error) => Err(error),
    }
}

fn empty_system_roots(error: &reqwest::Error) -> bool {
    if !error.is_builder() {
        return false;
    }
    let mut source = error.source();
    while let Some(error) = source {
        // rustls-platform-verifier exposes this condition as General, rather
        // than a dedicated variant. Match its exact typed error, not arbitrary
        // builder failures or TLS verification errors from a request.
        if matches!(
            error.downcast_ref::<rustls::Error>(),
            Some(rustls::Error::General(message))
                if message == "No CA certificates were loaded from the system"
        ) {
            return true;
        }
        source = error.source();
    }
    false
}

#[cfg(test)]
mod tests {
    use super::*;
    use std::sync::atomic::{AtomicUsize, Ordering};

    #[tokio::test]
    async fn loopback_api_client_bypasses_a_configured_proxy() {
        assert_api_client_bypasses_proxy(false).await;
    }

    #[tokio::test]
    async fn approved_http_sensor_origin_bypasses_a_configured_proxy() {
        assert_api_client_bypasses_proxy(true).await;
    }

    async fn assert_api_client_bypasses_proxy(sensor: bool) {
        use tokio::io::{AsyncBufReadExt, AsyncWriteExt, BufReader};
        use tokio::net::TcpListener;

        let api = TcpListener::bind("127.0.0.1:0").await.unwrap();
        let proxy = TcpListener::bind("127.0.0.1:0").await.unwrap();
        let api_addr = api.local_addr().unwrap();
        let url = if sensor {
            format!("http://sensor.fixture.invalid:{}", api_addr.port())
        } else {
            format!("http://{api_addr}")
        };
        let proxy_url = format!("http://{}", proxy.local_addr().unwrap());
        let builder = || {
            reqwest::Client::builder()
                .resolve("sensor.fixture.invalid", api_addr)
                .proxy(reqwest::Proxy::all(&proxy_url).unwrap())
                .timeout(std::time::Duration::from_secs(2))
        };
        let client = if sensor {
            validate_sensor_api_url(&url, Some(&url)).unwrap();
            build_sensor_api_http_client(&url, builder)
        } else {
            build_api_http_client(&url, builder)
        }
        .unwrap();
        let server = tokio::spawn(async move {
            tokio::select! {
                connection = api.accept() => {
                    let (connection, _) = connection.unwrap();
                    let mut connection = BufReader::new(connection);
                    let mut line = String::new();
                    loop {
                        assert!(connection.read_line(&mut line).await.unwrap() > 0);
                        if line == "\r\n" { break; }
                        line.clear();
                    }
                    connection.get_mut().write_all(b"HTTP/1.1 204 No Content\r\nConnection: close\r\n\r\n").await.unwrap();
                }
                _ = proxy.accept() => panic!("direct API request reached the proxy"),
            }
        });
        let response = client.get(url).bearer_auth("fixture").send().await.unwrap();
        assert_eq!(response.status(), reqwest::StatusCode::NO_CONTENT);
        server.await.unwrap();
    }

    #[test]
    fn unrelated_builder_error_is_not_retried() {
        let attempts = AtomicUsize::new(0);
        let error = build_http_client(|| {
            attempts.fetch_add(1, Ordering::Relaxed);
            reqwest::Client::builder()
                .min_tls_version(reqwest::tls::Version::TLS_1_3)
                .max_tls_version(reqwest::tls::Version::TLS_1_2)
        })
        .unwrap_err();
        assert!(error.is_builder());
        assert!(!empty_system_roots(&error));
        assert_eq!(attempts.load(Ordering::Relaxed), 1);
    }

    #[test]
    fn empty_roots_retry_preserves_http_settings() {
        use std::io::Read;
        use std::net::TcpListener;
        use std::process::Command;
        use std::time::Duration;

        if let Ok(url) = std::env::var("ATTUNE_TLS_SETTINGS_TEST_URL") {
            let attempts = AtomicUsize::new(0);
            let mut headers = reqwest::header::HeaderMap::new();
            headers.insert("x-tls-test", "preserved".parse().unwrap());
            let client = build_http_client(|| {
                attempts.fetch_add(1, Ordering::Relaxed);
                reqwest::Client::builder()
                    .timeout(Duration::from_millis(100))
                    .default_headers(headers.clone())
                    .no_proxy()
                    .redirect(reqwest::redirect::Policy::none())
            })
            .unwrap();
            assert_eq!(attempts.load(Ordering::Relaxed), 2);
            let runtime = tokio::runtime::Builder::new_current_thread()
                .enable_all()
                .build()
                .unwrap();
            let error = runtime
                .block_on(async { client.get(url).send().await })
                .unwrap_err();
            assert!(error.is_timeout(), "fallback must retain the HTTP timeout");
            return;
        }

        let roots = tempfile::tempdir().unwrap();
        let bundle = roots.path().join("empty.pem");
        std::fs::write(&bundle, "").unwrap();
        let listener = TcpListener::bind("127.0.0.1:0").unwrap();
        let url = format!("http://{}", listener.local_addr().unwrap());
        listener.set_nonblocking(true).unwrap();
        let output = Command::new(std::env::current_exe().unwrap())
            .env_clear()
            .env("SSL_CERT_FILE", bundle)
            .env("SSL_CERT_DIR", roots.path())
            .env("ATTUNE_TLS_SETTINGS_TEST_URL", url)
            .args([
                "--exact",
                "http_client::tests::empty_roots_retry_preserves_http_settings",
                "--nocapture",
                "--test-threads=4",
            ])
            .output()
            .unwrap();
        roots.close().expect("remove owned empty trust store");
        assert!(
            output.status.success(),
            "{}\n{}",
            String::from_utf8_lossy(&output.stdout),
            String::from_utf8_lossy(&output.stderr)
        );
        let (mut socket, _) = listener.accept().unwrap();
        socket
            .set_read_timeout(Some(Duration::from_secs(5)))
            .unwrap();
        let mut request = String::new();
        socket.read_to_string(&mut request).unwrap();
        assert!(request
            .to_ascii_lowercase()
            .contains("x-tls-test: preserved"));
    }
}
