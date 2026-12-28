//! A results server's URL rules and GET construction, shared by brokkr's
//! bench client and the results server's deploy probe. The two URL rules
//! accept different inputs on purpose; each caller supplies its own config to
//! [`agent`].

use straumr_tls::TlsConnector;
use straumr_tls::tls::{ClientConfig, ClientPolicy, RootCertStore, Trust};
use ureq::http::Uri;
use ureq::http::uri::{Authority, InvalidUri, PathAndQuery};
use ureq::unversioned::resolver::DefaultResolver;
use ureq::unversioned::transport::{ConnectProxyConnector, Connector, TcpConnector};

use brokkr_bench_store::wire;

enum UrlError {
    Parse(InvalidUri),
    Scheme,
    Host,
    Credentials,
    Port,
}

fn http_uri(value: &str, allow_credentials: bool) -> Result<Uri, UrlError> {
    let uri: Uri = value.parse().map_err(UrlError::Parse)?;
    if !matches!(uri.scheme_str(), Some("http" | "https")) {
        return Err(UrlError::Scheme);
    }
    let authority = uri
        .authority()
        .filter(|authority| !authority.host().is_empty())
        .ok_or(UrlError::Host)?
        .as_str();
    let host_port = match authority.rsplit_once('@') {
        Some(_) if !allow_credentials => return Err(UrlError::Credentials),
        Some((_, host_port)) => host_port,
        None => authority,
    };
    // The HTTP parser reports an invalid port as absent, which can make
    // the client fall back to a scheme's default and reach another service.
    // A colon inside brackets belongs to the IPv6 host.
    let explicit = host_port
        .rsplit_once(':')
        .map(|(_, port)| port)
        .filter(|port| !port.contains(']'));
    if explicit.is_some_and(|port| port.parse::<u16>().is_err()) {
        return Err(UrlError::Port);
    }
    Ok(uri)
}

/// The name shown to the user and the endpoint built from a configured base.
///
/// # Errors
///
/// A message naming what is wrong, without the URL.
pub fn from_base(value: &str) -> Result<(String, Uri), String> {
    let base = http_uri(value, false).map_err(|error| match error {
        UrlError::Parse(error) => format!("not a URL: {error}"),
        UrlError::Scheme => "must be an http:// or https:// URL".to_owned(),
        UrlError::Host => "names no host".to_owned(),
        UrlError::Credentials => {
            "URL carries credentials; a results server has no authentication".to_owned()
        }
        UrlError::Port => "URL has a port that is not a number from 0 to 65535".to_owned(),
    })?;
    if base.query().is_some() || value.contains('#') {
        return Err("URL must have no query or fragment".to_owned());
    }
    // The existing key accepts port 0 and treats every path as a prefix.
    // Even a prefix ending in the route itself has that meaning.
    let prefix = base.path().trim_end_matches('/');
    let shown = format!(
        "{}://{}{prefix}",
        base.scheme_str().unwrap_or_default(),
        base.authority().map_or("", Authority::as_str)
    );
    let path = format!("{prefix}{}", wire::PATH);
    Ok((shown, with_path_and_query(base, path)?))
}

/// Parse deploy's complete identity URL before any restart can run.
///
/// # Errors
///
/// A message naming what is wrong, without the URL.
pub fn from_identity_url(value: &str) -> Result<Uri, String> {
    // The original value can contain userinfo even when parsing fails.
    if value.contains(['?', '#']) {
        return Err("url has a query or fragment; deploy adds its own probe".to_owned());
    }
    // Deploy accepted userinfo before; its diagnostics never print the URL.
    let uri = http_uri(value, true).map_err(|error| match error {
        UrlError::Parse(error) => format!("url does not parse: {error}"),
        UrlError::Scheme => "url is not http or https".to_owned(),
        UrlError::Host => "url names no host".to_owned(),
        UrlError::Credentials => "url carries credentials".to_owned(),
        UrlError::Port => "url has a port that is not a number from 0 to 65535".to_owned(),
    })?;
    // Any path a proxy routes to the identity route is acceptable. The
    // probe answer, not the path's spelling, proves which server answered.
    Ok(uri)
}

fn with_path_and_query(uri: Uri, value: String) -> Result<Uri, String> {
    let mut parts = uri.into_parts();
    parts.path_and_query =
        Some(PathAndQuery::try_from(value).map_err(|e| format!("invalid endpoint path: {e}"))?);
    Uri::from_parts(parts).map_err(|e| format!("invalid endpoint: {e}"))
}

/// The identity URL with deploy's probe nonce as its query.
///
/// # Errors
///
/// The nonce makes no valid path and query.
pub fn with_probe(uri: &Uri, probe: &str) -> Result<Uri, String> {
    let path_and_query = format!("{}?{}{probe}", uri.path(), wire::PROBE_QUERY_PREFIX);
    with_path_and_query(uri.clone(), path_and_query)
}

/// Build a blocking agent with the caller's proxy policy and bundled Mozilla roots.
///
/// # Errors
///
/// A message naming why TLS cannot be set up. It fails for an `http` URL too:
/// the agent is built before it sees one.
pub fn agent(config: ureq::config::Config) -> Result<ureq::Agent, String> {
    let tls = Trust::roots(RootCertStore::mozilla())
        .and_then(|trust| ClientConfig::builder(ClientPolicy::public(), trust).build())
        .and_then(|tls| TlsConnector::new(&tls))
        .map_err(|e| format!("TLS cannot be set up: {e}"))?;
    let chain =
        ().chain(ConnectProxyConnector::default())
            .chain(TcpConnector::default())
            .chain(tls);
    Ok(ureq::Agent::with_parts(
        config,
        chain,
        DefaultResolver::default(),
    ))
}

/// A GET carrying the wire protocol header.
#[must_use]
pub fn get(agent: &ureq::Agent, uri: Uri) -> ureq::RequestBuilder<ureq::typestate::WithoutBody> {
    agent
        .get(uri)
        .header(wire::PROTOCOL_HEADER, wire::PROTOCOL_VERSION.to_string())
}

#[test]
#[allow(clippy::unwrap_used)]
fn https_starts_tls_and_rejects_a_plain_http_response() {
    use std::io::{Read, Write};
    use std::time::Duration;

    let listener = std::net::TcpListener::bind("127.0.0.1:0").unwrap();
    let addr = listener.local_addr().unwrap();
    let timeout = Duration::from_secs(5);
    let peer = std::thread::spawn(move || {
        let (mut stream, _) = listener.accept().unwrap();
        stream.set_read_timeout(Some(timeout)).unwrap();
        let mut header = [0; 5];
        stream.read_exact(&mut header).unwrap();
        assert_eq!(header[0], 22); // TLS handshake record
        let mut record = vec![0; usize::from(u16::from_be_bytes([header[3], header[4]]))];
        stream.read_exact(&mut record).unwrap();
        stream
            .write_all(b"HTTP/1.1 200 OK\r\nContent-Length: 0\r\n\r\n")
            .unwrap();
    });
    let client = agent(
        ureq::Agent::config_builder()
            .proxy(None)
            .timeout_global(Some(timeout))
            .build(),
    )
    .unwrap();
    let error = client
        .get(format!("https://{addr}/bench"))
        .call()
        .unwrap_err();
    assert!(
        matches!(
            straumr_tls::UreqFailure::of(&error),
            Some(straumr_tls::UreqFailure::Peer(
                straumr_tls::tls::Error::NotTls
            ))
        ),
        "{error:?}"
    );
    peer.join().unwrap();
}
