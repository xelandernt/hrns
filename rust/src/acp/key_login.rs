use std::{env, time::Duration};

use reqwest::{Client, Url, header::CONTENT_TYPE, redirect::Policy};
use serde_json::json;

use super::types::ApiKeyEndpoint;

#[derive(Clone)]
pub(crate) struct RemoteApiKeyLogin {
    origin: Url,
    token: String,
}

impl RemoteApiKeyLogin {
    pub(crate) fn new(websocket_url: &str, token: &str) -> Option<Self> {
        let mut origin = Url::parse(websocket_url).ok()?;
        if origin.scheme() != "wss" || token.is_empty() || origin.host().is_none() {
            return None;
        }
        origin.set_scheme("https").ok()?;
        origin.set_path("/");
        origin.set_query(None);
        origin.set_fragment(None);
        Some(Self {
            origin,
            token: token.to_owned(),
        })
    }

    pub(super) fn submission_url(&self, endpoint: &ApiKeyEndpoint) -> Option<Url> {
        if !endpoint.path.starts_with('/') || endpoint.path.starts_with("//") {
            return None;
        }
        let url = self.origin.join(&endpoint.path).ok()?;
        (url.origin() == self.origin.origin()
            && url.query().is_none()
            && url.fragment().is_none()
            && url.username().is_empty()
            && url.password().is_none())
        .then_some(url)
    }

    pub(super) async fn submit(&self, endpoint: ApiKeyEndpoint, key: String) -> Result<(), String> {
        let url = self
            .submission_url(&endpoint)
            .ok_or("Invalid API-key login endpoint")?;
        let mut builder = Client::builder()
            .https_only(true)
            .redirect(Policy::none())
            .timeout(Duration::from_secs(30));
        if env::var_os("SSL_CERT_FILE").is_some() || env::var_os("SSL_CERT_DIR").is_some() {
            // The ACP WebSocket uses these same configured roots through rustls-native-certs.
            let roots = rustls_native_certs::load_native_certs();
            let certs = roots
                .certs
                .iter()
                .map(|certificate| reqwest::Certificate::from_der(certificate.as_ref()))
                .collect::<Result<Vec<_>, _>>()
                .map_err(|_| "Could not load the configured TLS roots")?;
            if certs.is_empty() {
                return Err("No certificates found in the configured TLS roots".into());
            }
            builder = builder.tls_certs_only(certs);
        }
        let client = builder
            .build()
            .map_err(|_| "Could not start API-key sign-in")?;
        let body = json!({"providerId": endpoint.provider_id, "apiKey": key}).to_string();
        let response = client
            .post(url)
            .bearer_auth(&self.token)
            .header(CONTENT_TYPE, "application/json")
            .body(body)
            .send()
            .await
            .map_err(|_| "Could not complete API-key sign-in")?;
        if response.status().as_u16() == 204 {
            Ok(())
        } else {
            // Responses come from the server and can contain sensitive input.
            Err(format!(
                "API-key sign-in failed (HTTP {})",
                response.status().as_u16()
            ))
        }
    }
}
