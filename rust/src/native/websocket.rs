use std::env;
use std::net::IpAddr;

use base64::Engine;
use base64::engine::general_purpose::STANDARD;
use http_body_util::Empty;
use hyper::body::Bytes;
use hyper::client::conn::http1;
use hyper::header::{HOST, HeaderValue, PROXY_AUTHORIZATION};
use hyper_util::rt::TokioIo;
use ipnet::IpNet;
use percent_encoding::percent_decode_str;
use tokio::net::TcpStream;
use tokio_tungstenite::tungstenite::handshake::client::Request;
use tokio_tungstenite::tungstenite::http::Uri;
use tokio_tungstenite::tungstenite::protocol::WebSocketConfig;
use tokio_tungstenite::{MaybeTlsStream, WebSocketStream};

pub(super) async fn open(
    request: Request,
    config: WebSocketConfig,
) -> Result<WebSocketStream<MaybeTlsStream<TcpStream>>, String> {
    let result = if let Some(proxy) = proxy_for(request.uri()) {
        let stream = connect_tunnel(request.uri(), &proxy).await?;
        tokio_tungstenite::client_async_tls_with_config(request, stream, Some(config), None).await
    } else {
        tokio_tungstenite::connect_async_with_config(request, Some(config), false).await
    };
    result.map(|(ws, _)| ws).map_err(|error| match error {
        tokio_tungstenite::tungstenite::Error::Http(response) => {
            format!("WebSocket upgrade rejected ({})", response.status())
        }
        _ => "Could not open the ACP WebSocket".into(),
    })
}

fn proxy_for(uri: &Uri) -> Option<String> {
    let host = uri.host()?;
    let port = uri.port_u16().unwrap_or(443);
    if uri.scheme_str() != Some("wss")
        || is_loopback(host)
        || env_value("no_proxy", "NO_PROXY")
            .is_some_and(|rules| rules.split(',').any(|rule| matches_rule(host, port, rule)))
    {
        return None;
    }
    env_value("https_proxy", "HTTPS_PROXY")
        .or_else(|| env_value("http_proxy", "HTTP_PROXY"))
        .or_else(|| env_value("all_proxy", "ALL_PROXY"))
}

fn env_value(lower: &str, upper: &str) -> Option<String> {
    [lower, upper]
        .into_iter()
        .filter_map(|name| env::var(name).ok())
        .find(|value| !value.trim().is_empty())
}

pub(super) fn is_loopback(host: &str) -> bool {
    host.trim_end_matches('.').eq_ignore_ascii_case("localhost")
        || unbracket(host)
            .parse::<IpAddr>()
            .is_ok_and(|ip| ip.to_canonical().is_loopback())
}

fn unbracket(host: &str) -> &str {
    host.strip_prefix('[')
        .and_then(|host| host.strip_suffix(']'))
        .unwrap_or(host)
}

fn matches_rule(host: &str, port: u16, rule: &str) -> bool {
    let mut rule = rule.trim();
    // An unbracketed IPv6 address never has a port suffix.
    if let Some((name, suffix)) = rule.rsplit_once(':')
        && (!name.contains(':') || name.ends_with(']'))
        && let Ok(rule_port) = suffix.parse::<u16>()
    {
        if rule_port != port {
            return false;
        }
        rule = name;
    }
    if rule == "*" {
        return true;
    }
    let rule = unbracket(rule);
    if let Ok(ip) = unbracket(host).parse::<IpAddr>() {
        return rule.parse::<IpAddr>().is_ok_and(|address| address == ip)
            || rule.parse::<IpNet>().is_ok_and(|net| net.contains(&ip));
    }
    let host = host.trim_end_matches('.').to_ascii_lowercase();
    let rule = rule.trim_matches('.').to_ascii_lowercase();
    !rule.is_empty()
        && (host == rule
            || host
                .strip_suffix(&rule)
                .is_some_and(|prefix| prefix.ends_with('.')))
}

async fn connect_tunnel(endpoint: &Uri, proxy: &str) -> Result<TcpStream, String> {
    let proxy = reqwest::Url::parse(proxy.trim()).map_err(|_| "Invalid ACP proxy URL")?;
    if proxy.scheme() != "http" {
        return Err("The ACP WebSocket proxy must use an http:// URL".into());
    }
    let host = proxy.host_str().ok_or("Invalid ACP proxy URL")?;
    let port = proxy.port().unwrap_or(80);
    let endpoint_host = endpoint.host().ok_or("Invalid ACP endpoint")?;
    let authority = format!("{endpoint_host}:{}", endpoint.port_u16().unwrap_or(443));
    // Build CONNECT independently so the endpoint bearer travels only inside TLS.
    let mut connect = hyper::Request::builder()
        .method(hyper::Method::CONNECT)
        .uri(authority.as_str())
        .header(HOST, authority.as_str())
        .body(Empty::<Bytes>::new())
        .map_err(|_| "Invalid ACP endpoint")?;
    if !proxy.username().is_empty() || proxy.password().is_some() {
        connect
            .headers_mut()
            .insert(PROXY_AUTHORIZATION, proxy_authorization(&proxy)?);
    }
    let stream = TcpStream::connect((unbracket(host), port))
        .await
        .map_err(|_| "Could not connect to the ACP proxy")?;
    let (mut sender, connection) = http1::handshake(TokioIo::new(stream))
        .await
        .map_err(|_| "Could not open the ACP proxy tunnel")?;
    let response = async move {
        let response = sender
            .send_request(connect)
            .await
            .map_err(|_| "Could not open the ACP proxy tunnel".to_owned())?;
        let status = response.status();
        if !status.is_success() {
            return Err(format!("ACP proxy rejected CONNECT ({status})"));
        }
        Ok(())
    };
    let (_, parts) = tokio::try_join!(response, async {
        connection
            .without_shutdown()
            .await
            .map_err(|_| "Could not open the ACP proxy tunnel".to_owned())
    })?;
    // The endpoint cannot send TLS data before the client's ClientHello.
    if !parts.read_buf.is_empty() {
        return Err("Unexpected data after the ACP proxy CONNECT response".into());
    }
    Ok(parts.io.into_inner())
}

fn proxy_authorization(proxy: &reqwest::Url) -> Result<HeaderValue, String> {
    let user: Vec<u8> = percent_decode_str(proxy.username()).collect();
    let password: Vec<u8> = percent_decode_str(proxy.password().unwrap_or_default()).collect();
    if user.contains(&b':') || user.iter().chain(&password).any(u8::is_ascii_control) {
        return Err("Invalid ACP proxy credentials".into());
    }
    let mut credentials = user;
    credentials.push(b':');
    credentials.extend(password);
    let mut value: HeaderValue = format!("Basic {}", STANDARD.encode(credentials))
        .parse()
        .map_err(|_| "Invalid ACP proxy credentials")?;
    value.set_sensitive(true);
    Ok(value)
}
