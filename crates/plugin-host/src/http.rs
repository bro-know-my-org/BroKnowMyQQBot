//! Capability-checked HTTP execution for BPP plugins.

use std::{
    collections::{BTreeMap, BTreeSet},
    env,
    net::{IpAddr, Ipv4Addr, Ipv6Addr, SocketAddr},
    sync::Arc,
    time::Duration,
};

use async_trait::async_trait;
use plugin_api::{
    HttpPermission, HttpRequest, HttpResponse, is_valid_http_credential_name,
    url_path_matches_prefix,
};
use reqwest::{
    Method,
    header::{AUTHORIZATION, HeaderName, HeaderValue, LOCATION},
    redirect::Policy,
};
use secrecy::{ExposeSecret as _, SecretString};
use thiserror::Error;
use tokio::net::lookup_host;
use url::{Host, Url};
use zeroize::Zeroizing;

const MAX_REQUEST_BODY_BYTES: usize = 256 * 1024;
pub(crate) const MAX_REQUEST_HEADERS: usize = 64;
pub(crate) const MAX_REQUEST_HEADER_BYTES: usize = 32 * 1024;
const MAX_BEARER_CREDENTIAL_BYTES: usize = 8 * 1024;
pub(crate) const MAX_UPLOAD_RESPONSE_BYTES: u64 = 128 * 1024;
const MAX_RESPONSE_BYTES: u64 = 1024 * 1024;
const MAX_TIMEOUT_MS: u64 = 15_000;
const MAX_REDIRECTS: usize = 3;
const MAX_DNS_CONNECTION_CANDIDATES: usize = 16;
const MAX_RESPONSE_HEADERS: usize = 64;
const MAX_RESPONSE_HEADER_BYTES: usize = 32 * 1024;
const HTTP_BEARER_ENV_PREFIX: &str = "BKMQB_PLUGIN_HTTP_BEARER_";

#[derive(Debug, Error)]
pub enum HttpExecutionError {
    #[error("invalid plugin HTTP request: {0}")]
    InvalidRequest(String),
    #[error("plugin HTTP request is not authorized: {0}")]
    Denied(String),
    #[error("plugin HTTP DNS resolution failed: {0}")]
    Dns(String),
    #[error("plugin HTTP target resolved to a non-public address")]
    NonPublicAddress,
    #[error("plugin HTTP transport failed: {0}")]
    Transport(String),
    #[error("plugin HTTP response exceeds its configured limit")]
    ResponseTooLarge,
}

#[async_trait]
pub trait HttpExecutor: Send + Sync + 'static {
    async fn execute(
        &self,
        permissions: &[HttpPermission],
        granted_capabilities: &BTreeSet<String>,
        request: &HttpRequest,
    ) -> Result<HttpResponse, HttpExecutionError>;

    /// Host-built GET or POST. Custom executors may retain their stricter request limits.
    async fn execute_transfer(
        &self,
        permissions: &[HttpPermission],
        granted_capabilities: &BTreeSet<String>,
        request: HttpRequest,
        upload: Option<Arc<[u8]>>,
    ) -> Result<HttpResponse, HttpExecutionError> {
        validate_transfer(&request, upload.as_deref())?;
        let url = Url::parse(&request.url)
            .map_err(|e| HttpExecutionError::InvalidRequest(e.to_string()))?;
        authorized_target(&url, &request.method, permissions, granted_capabilities)?;
        for name in request.headers.keys() {
            validate_request_header(name)?;
        }
        let mut request = request;
        request.body = upload.map(|data| data.to_vec());
        let limit = request.max_response_bytes;
        let response = self
            .execute(permissions, granted_capabilities, &request)
            .await?;
        let header_bytes = response.headers.iter().fold(0usize, |n, (k, v)| {
            n.saturating_add(k.len()).saturating_add(v.len())
        });
        if response.body.len() as u64 > limit
            || response.headers.len() > MAX_RESPONSE_HEADERS
            || header_bytes > MAX_RESPONSE_HEADER_BYTES
        {
            return Err(HttpExecutionError::ResponseTooLarge);
        }
        Ok(response)
    }
}

#[derive(Default)]
pub struct SecureHttpExecutor {
    bearer_credentials: BTreeMap<String, SecretString>,
}

impl std::fmt::Debug for SecureHttpExecutor {
    fn fmt(&self, formatter: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        formatter
            .debug_struct("SecureHttpExecutor")
            .field("bearer_credential_count", &self.bearer_credentials.len())
            .finish()
    }
}

impl SecureHttpExecutor {
    pub fn from_environment() -> Result<Self, HttpExecutionError> {
        let mut bearer_credentials = BTreeMap::new();
        for (raw_name, raw_value) in env::vars_os() {
            let Some(name) = raw_name.to_str() else {
                continue;
            };
            let Some(suffix) = name.strip_prefix(HTTP_BEARER_ENV_PREFIX) else {
                continue;
            };
            let credential = suffix.to_ascii_lowercase();
            if suffix.is_empty()
                || suffix.bytes().any(|byte| {
                    !byte.is_ascii_uppercase() && !byte.is_ascii_digit() && byte != b'_'
                })
                || !is_valid_http_credential_name(&credential)
            {
                return Err(HttpExecutionError::InvalidRequest(format!(
                    "environment variable `{name}` has an invalid named HTTP credential suffix"
                )));
            }
            let value_bytes = Zeroizing::new(raw_value.into_encoded_bytes());
            let value = std::str::from_utf8(&value_bytes).map_err(|_| {
                HttpExecutionError::InvalidRequest(format!(
                    "environment variable `{name}` is not valid Unicode"
                ))
            })?;
            validate_bearer_credential_value(&credential, value)?;
            bearer_credentials.insert(
                credential,
                SecretString::from(value.to_owned().into_boxed_str()),
            );
        }
        Ok(Self { bearer_credentials })
    }

    pub fn with_bearer_credential(
        mut self,
        name: impl Into<String>,
        value: SecretString,
    ) -> Result<Self, HttpExecutionError> {
        let name = name.into();
        if !is_valid_http_credential_name(&name) {
            return Err(HttpExecutionError::InvalidRequest(
                "named HTTP credential has an invalid name".to_owned(),
            ));
        }
        validate_bearer_credential_value(&name, value.expose_secret())?;
        self.bearer_credentials.insert(name, value);
        Ok(self)
    }
}

#[async_trait]
impl HttpExecutor for SecureHttpExecutor {
    async fn execute(
        &self,
        permissions: &[HttpPermission],
        granted_capabilities: &BTreeSet<String>,
        request: &HttpRequest,
    ) -> Result<HttpResponse, HttpExecutionError> {
        validate_request_limits(request, MAX_REQUEST_BODY_BYTES, MAX_RESPONSE_BYTES)?;
        self.send_request(permissions, granted_capabilities, request, None)
            .await
    }

    async fn execute_transfer(
        &self,
        permissions: &[HttpPermission],
        granted_capabilities: &BTreeSet<String>,
        request: HttpRequest,
        upload: Option<Arc<[u8]>>,
    ) -> Result<HttpResponse, HttpExecutionError> {
        validate_transfer(&request, upload.as_deref())?;
        self.send_request(
            permissions,
            granted_capabilities,
            &request,
            upload.map(bytes::Bytes::from_owner),
        )
        .await
    }
}

impl SecureHttpExecutor {
    async fn send_request(
        &self,
        permissions: &[HttpPermission],
        granted_capabilities: &BTreeSet<String>,
        request: &HttpRequest,
        mut upload: Option<bytes::Bytes>,
    ) -> Result<HttpResponse, HttpExecutionError> {
        let method = Method::from_bytes(request.method.as_bytes())
            .map_err(|error| HttpExecutionError::InvalidRequest(error.to_string()))?;
        let mut url = Url::parse(&request.url)
            .map_err(|error| HttpExecutionError::InvalidRequest(error.to_string()))?;
        let deadline = tokio::time::Instant::now() + Duration::from_millis(request.timeout_ms);
        let mut redirects = 0_usize;

        loop {
            let remaining = deadline
                .checked_duration_since(tokio::time::Instant::now())
                .ok_or_else(|| HttpExecutionError::Transport("request timed out".to_owned()))?;
            let (host, port, permission) =
                authorized_target(&url, method.as_str(), permissions, granted_capabilities)?;
            let addresses = tokio::time::timeout(remaining, resolve_public_addresses(&host, port))
                .await
                .map_err(|_| {
                    HttpExecutionError::Transport("DNS resolution timed out".to_owned())
                })??;
            let remaining = deadline
                .checked_duration_since(tokio::time::Instant::now())
                .ok_or_else(|| HttpExecutionError::Transport("request timed out".to_owned()))?;
            let client = reqwest::Client::builder()
                .https_only(true)
                .no_proxy()
                .redirect(Policy::none())
                .timeout(remaining)
                .resolve_to_addrs(&host, &addresses)
                .build()
                .map_err(|error| HttpExecutionError::Transport(error.to_string()))?;
            let mut builder = client.request(method.clone(), url.clone());
            for (name, value) in &request.headers {
                validate_request_header(name)?;
                let name = HeaderName::from_bytes(name.as_bytes())
                    .map_err(|error| HttpExecutionError::InvalidRequest(error.to_string()))?;
                let value = HeaderValue::from_str(value)
                    .map_err(|error| HttpExecutionError::InvalidRequest(error.to_string()))?;
                builder = builder.header(name, value);
            }
            if let Some(credential) = &permission.credential {
                let value = bearer_authorization_value(&self.bearer_credentials, credential)?;
                validate_credential_injection_limits(request, &value)?;
                builder = builder.header(AUTHORIZATION, value);
            }
            if let Some(body) = upload.take() {
                builder = builder.body(body);
            } else if let Some(body) = &request.body {
                builder = builder.body(body.clone());
            }
            let response = builder
                .send()
                .await
                .map_err(|error| HttpExecutionError::Transport(error.to_string()))?;

            if matches!(method, Method::GET | Method::HEAD) && response.status().is_redirection() {
                if let Some(location) = response.headers().get(LOCATION) {
                    if redirects >= MAX_REDIRECTS {
                        return Err(HttpExecutionError::Denied(
                            "redirect limit exceeded".to_owned(),
                        ));
                    }
                    let location = location.to_str().map_err(|_| {
                        HttpExecutionError::InvalidRequest(
                            "redirect location is not valid UTF-8".to_owned(),
                        )
                    })?;
                    url = url
                        .join(location)
                        .map_err(|error| HttpExecutionError::InvalidRequest(error.to_string()))?;
                    redirects += 1;
                    continue;
                }
            }

            return read_response(response, request.max_response_bytes).await;
        }
    }
}

async fn read_response(
    mut response: reqwest::Response,
    response_limit: u64,
) -> Result<HttpResponse, HttpExecutionError> {
    if response
        .content_length()
        .is_some_and(|length| length > response_limit)
    {
        return Err(HttpExecutionError::ResponseTooLarge);
    }
    let headers = response_headers(response.headers())?;
    let status = response.status().as_u16();
    let final_url = response.url().to_string();
    let mut body = Vec::new();
    while let Some(chunk) = response
        .chunk()
        .await
        .map_err(|error| HttpExecutionError::Transport(error.to_string()))?
    {
        if body.len().saturating_add(chunk.len())
            > usize::try_from(response_limit).unwrap_or(usize::MAX)
        {
            return Err(HttpExecutionError::ResponseTooLarge);
        }
        body.extend_from_slice(&chunk);
    }
    Ok(HttpResponse {
        status,
        final_url,
        headers,
        body,
    })
}

fn bearer_authorization_value(
    credentials: &BTreeMap<String, SecretString>,
    credential: &str,
) -> Result<HeaderValue, HttpExecutionError> {
    let secret = credentials.get(credential).ok_or_else(|| {
        HttpExecutionError::Denied(format!(
            "named bearer credential `{credential}` is unavailable"
        ))
    })?;
    let authorization =
        SecretString::from(format!("Bearer {}", secret.expose_secret()).into_boxed_str());
    let mut value = HeaderValue::from_str(authorization.expose_secret()).map_err(|_| {
        HttpExecutionError::InvalidRequest(format!(
            "named bearer credential `{credential}` cannot be represented as an HTTP header"
        ))
    })?;
    value.set_sensitive(true);
    Ok(value)
}

fn validate_bearer_credential_value(
    credential: &str,
    value: &str,
) -> Result<(), HttpExecutionError> {
    if value.trim().is_empty() {
        return Err(HttpExecutionError::InvalidRequest(format!(
            "named HTTP credential `{credential}` is empty"
        )));
    }
    if value.len() > MAX_BEARER_CREDENTIAL_BYTES {
        return Err(HttpExecutionError::InvalidRequest(format!(
            "named HTTP credential `{credential}` exceeds {MAX_BEARER_CREDENTIAL_BYTES} bytes"
        )));
    }
    let authorization = SecretString::from(format!("Bearer {value}").into_boxed_str());
    HeaderValue::from_str(authorization.expose_secret()).map_err(|_| {
        HttpExecutionError::InvalidRequest(format!(
            "named HTTP credential `{credential}` cannot be represented as an HTTP header"
        ))
    })?;
    Ok(())
}

fn validate_credential_injection_limits(
    request: &HttpRequest,
    authorization: &HeaderValue,
) -> Result<(), HttpExecutionError> {
    let request_header_bytes = request.headers.iter().fold(
        AUTHORIZATION
            .as_str()
            .len()
            .saturating_add(authorization.as_bytes().len()),
        |total, (name, value)| total.saturating_add(name.len()).saturating_add(value.len()),
    );
    if request.headers.len() >= MAX_REQUEST_HEADERS
        || request_header_bytes > MAX_REQUEST_HEADER_BYTES
    {
        return Err(HttpExecutionError::InvalidRequest(
            "request headers exceed the configured limit after credential injection".to_owned(),
        ));
    }
    Ok(())
}

fn validate_transfer(
    request: &HttpRequest,
    upload: Option<&[u8]>,
) -> Result<(), HttpExecutionError> {
    use crate::assets::MAX_ASSET_BYTES;
    let response_limit = match (request.method.as_str(), upload) {
        ("GET", None) => MAX_ASSET_BYTES as u64,
        ("POST", Some(data)) if data.len() <= MAX_ASSET_BYTES => MAX_UPLOAD_RESPONSE_BYTES,
        _ => {
            return Err(HttpExecutionError::InvalidRequest(
                "invalid HTTP transfer".into(),
            ));
        }
    };
    if request.body.is_some() {
        return Err(HttpExecutionError::InvalidRequest(
            "inline transfer body".into(),
        ));
    }
    validate_request_limits(request, 0, response_limit)
}

fn validate_request_limits(
    request: &HttpRequest,
    body_limit: usize,
    response_limit: u64,
) -> Result<(), HttpExecutionError> {
    if request.timeout_ms == 0 || request.timeout_ms > MAX_TIMEOUT_MS {
        return Err(HttpExecutionError::InvalidRequest(format!(
            "timeout_ms must be between 1 and {MAX_TIMEOUT_MS}"
        )));
    }
    if request.max_response_bytes == 0 || request.max_response_bytes > response_limit {
        return Err(HttpExecutionError::InvalidRequest(format!(
            "max_response_bytes must be between 1 and {response_limit}"
        )));
    }
    if request
        .body
        .as_ref()
        .is_some_and(|body| body.len() > body_limit)
    {
        return Err(HttpExecutionError::InvalidRequest(format!(
            "request body exceeds {body_limit} bytes"
        )));
    }
    let request_header_bytes = request
        .headers
        .iter()
        .fold(0_usize, |total, (name, value)| {
            total.saturating_add(name.len()).saturating_add(value.len())
        });
    if request.headers.len() > MAX_REQUEST_HEADERS
        || request_header_bytes > MAX_REQUEST_HEADER_BYTES
    {
        return Err(HttpExecutionError::InvalidRequest(
            "request headers exceed the configured limit".to_owned(),
        ));
    }
    Ok(())
}

fn authorized_target<'a>(
    url: &Url,
    method: &str,
    permissions: &'a [HttpPermission],
    granted_capabilities: &BTreeSet<String>,
) -> Result<(String, u16, &'a HttpPermission), HttpExecutionError> {
    if url.scheme() != "https"
        || !url.username().is_empty()
        || url.password().is_some()
        || url.fragment().is_some()
    {
        return Err(HttpExecutionError::Denied(
            "only credential-free HTTPS URLs without fragments are allowed".to_owned(),
        ));
    }
    let Some(Host::Domain(host)) = url.host() else {
        return Err(HttpExecutionError::Denied(
            "HTTP targets must use DNS names, not IP literals".to_owned(),
        ));
    };
    let port = url.port_or_known_default().ok_or_else(|| {
        HttpExecutionError::InvalidRequest("URL does not provide a port".to_owned())
    })?;
    let mut matching_permissions = permissions.iter().filter(|permission| {
        permission.host == host
            && permission.port == port
            && permission.methods.contains(method)
            && permission
                .path_prefixes
                .iter()
                .any(|prefix| path_matches(url.path(), prefix))
    });
    let Some(permission) = matching_permissions.next() else {
        return Err(HttpExecutionError::Denied(format!(
            "{method} {host}:{port}{} is outside the manifest allowlist",
            url.path()
        )));
    };
    if matching_permissions.any(|other| other.credential != permission.credential) {
        return Err(HttpExecutionError::Denied(
            "HTTP target matches permissions with conflicting named credentials".to_owned(),
        ));
    }
    if !granted_capabilities.contains("http.request")
        || !granted_capabilities.contains(&permission.capability())
    {
        return Err(HttpExecutionError::Denied(
            "administrator did not grant the HTTP target".to_owned(),
        ));
    }
    if permission
        .credential_capability()
        .is_some_and(|capability| !granted_capabilities.contains(&capability))
    {
        return Err(HttpExecutionError::Denied(
            "administrator did not grant the named HTTP credential".to_owned(),
        ));
    }
    Ok((host.to_owned(), port, permission))
}

fn path_matches(path: &str, prefix: &str) -> bool {
    url_path_matches_prefix(path, prefix)
}

fn validate_request_header(name: &str) -> Result<(), HttpExecutionError> {
    let lower = name.to_ascii_lowercase();
    if matches!(
        lower.as_str(),
        "authorization"
            | "connection"
            | "content-length"
            | "cookie"
            | "host"
            | "proxy-authorization"
            | "proxy-connection"
            | "te"
            | "trailer"
            | "transfer-encoding"
            | "upgrade"
    ) {
        return Err(HttpExecutionError::Denied(format!(
            "request header `{name}` is controlled by the Host"
        )));
    }
    Ok(())
}

async fn resolve_public_addresses(
    host: &str,
    port: u16,
) -> Result<Vec<SocketAddr>, HttpExecutionError> {
    let addresses = lookup_host((host, port))
        .await
        .map_err(|error| HttpExecutionError::Dns(error.to_string()))?;
    select_public_addresses(addresses)
}

fn select_public_addresses(
    addresses: impl IntoIterator<Item = SocketAddr>,
) -> Result<Vec<SocketAddr>, HttpExecutionError> {
    let mut candidates = Vec::with_capacity(MAX_DNS_CONNECTION_CANDIDATES);
    for address in addresses {
        if !is_public_ip(address.ip()) {
            return Err(HttpExecutionError::NonPublicAddress);
        }
        if candidates.len() < MAX_DNS_CONNECTION_CANDIDATES {
            candidates.push(address);
        } else if candidates.iter().all(|candidate| {
            candidate.ip().to_canonical().is_ipv4() != address.ip().to_canonical().is_ipv4()
        }) {
            // Keep a fallback for the other family even if it appears late in the DNS results.
            candidates[MAX_DNS_CONNECTION_CANDIDATES - 1] = address;
        }
    }
    if candidates.is_empty() {
        return Err(HttpExecutionError::Dns(
            "DNS returned no addresses".to_owned(),
        ));
    }
    Ok(candidates)
}

fn is_public_ip(address: IpAddr) -> bool {
    match address {
        IpAddr::V4(address) => is_public_ipv4(address),
        IpAddr::V6(address) => is_public_ipv6(address),
    }
}

fn is_public_ipv4(address: Ipv4Addr) -> bool {
    let [a, b, c, _] = address.octets();
    !(a == 0
        || a == 10
        || a == 127
        || (a == 100 && (64..=127).contains(&b))
        || (a == 169 && b == 254)
        || (a == 172 && (16..=31).contains(&b))
        || (a == 192 && b == 0 && c == 0)
        || (a == 192 && b == 88 && c == 99)
        || (a == 192 && b == 0 && c == 2)
        || (a == 192 && b == 168)
        || (a == 198 && (b == 18 || b == 19))
        || (a == 198 && b == 51 && c == 100)
        || (a == 203 && b == 0 && c == 113)
        || a >= 224)
}

fn is_public_ipv6(address: Ipv6Addr) -> bool {
    if let Some(address) = address.to_ipv4() {
        return is_public_ipv4(address);
    }
    let segments = address.segments();
    !(address.is_unspecified()
        || address.is_loopback()
        || address.is_multicast()
        || segments[0] & 0xfe00 == 0xfc00
        || segments[0] & 0xffc0 == 0xfe80
        || segments[0] & 0xffc0 == 0xfec0
        || (segments[0] == 0x0064 && segments[1] == 0xff9b && matches!(segments[2], 0 | 1))
        || (segments[0] == 0x2001 && segments[1] <= 0x01ff)
        || (segments[0] == 0x2001 && segments[1] == 0x0db8)
        || segments[0] == 0x2002
        || (segments[0] & 0xfff0 == 0x3ff0))
}

fn response_headers(
    source: &reqwest::header::HeaderMap,
) -> Result<BTreeMap<String, String>, HttpExecutionError> {
    if source.len() > MAX_RESPONSE_HEADERS {
        return Err(HttpExecutionError::ResponseTooLarge);
    }
    let mut total = 0_usize;
    let mut headers = BTreeMap::new();
    for (name, value) in source {
        total = total
            .saturating_add(name.as_str().len())
            .saturating_add(value.as_bytes().len());
        if total > MAX_RESPONSE_HEADER_BYTES {
            return Err(HttpExecutionError::ResponseTooLarge);
        }
        if let Ok(value) = value.to_str() {
            headers.insert(name.as_str().to_owned(), value.to_owned());
        }
    }
    Ok(headers)
}

#[cfg(test)]
mod tests {
    use std::{
        collections::{BTreeMap, BTreeSet},
        net::{IpAddr, SocketAddr},
        str::FromStr,
    };

    use plugin_api::{HttpPermission, HttpRequest};
    use reqwest::header::HeaderValue;
    use secrecy::{ExposeSecret as _, SecretString};
    use url::Url;

    use super::{
        HttpExecutionError, MAX_BEARER_CREDENTIAL_BYTES, MAX_DNS_CONNECTION_CANDIDATES,
        MAX_REQUEST_HEADERS, SecureHttpExecutor, authorized_target, bearer_authorization_value,
        is_public_ip, select_public_addresses, validate_credential_injection_limits,
    };

    #[tokio::test]
    async fn transfer_limits_do_not_relax_http_request_or_target_grants() {
        use super::HttpExecutor as _;
        let executor = SecureHttpExecutor::default();
        let mut request = HttpRequest {
            method: "GET".into(),
            url: "https://api.example.com/v1/image".into(),
            headers: BTreeMap::new(),
            body: None,
            timeout_ms: 5000,
            max_response_bytes: 8 * 1024 * 1024,
        };
        let mut target = permission();
        target.methods.insert("POST".into());
        let permissions = [target];
        let grants = BTreeSet::from(["http.request".into()]);
        for method in ["GET", "POST"] {
            request.method = method.into();
            if method == "POST" {
                request.body = Some(vec![0; 300_000]);
                request.max_response_bytes = 4096;
            }
            assert!(matches!(
                executor.execute(&permissions, &grants, &request).await,
                Err(HttpExecutionError::InvalidRequest(_))
            ));
            let upload = request.body.take().map(std::sync::Arc::<[u8]>::from);
            assert!(matches!(
                executor
                    .execute_transfer(&permissions, &grants, request.clone(), upload.clone())
                    .await,
                Err(HttpExecutionError::Denied(_))
            ));
            request.max_response_bytes += 8 * 1024 * 1024;
            assert!(matches!(
                executor
                    .execute_transfer(&permissions, &grants, request.clone(), upload)
                    .await,
                Err(HttpExecutionError::InvalidRequest(_))
            ));
        }
    }

    fn permission() -> HttpPermission {
        HttpPermission {
            host: "api.example.com".to_owned(),
            port: 443,
            methods: BTreeSet::from(["GET".to_owned()]),
            path_prefixes: BTreeSet::from(["/v1/".to_owned()]),
            credential: None,
        }
    }

    #[test]
    fn target_requires_exact_granted_host_method_and_path() {
        let permission = permission();
        let grants = BTreeSet::from(["http.request".to_owned(), permission.capability()]);
        let allowed = Url::parse("https://api.example.com/v1/status").unwrap();
        assert!(
            authorized_target(&allowed, "GET", std::slice::from_ref(&permission), &grants).is_ok()
        );

        for denied in [
            "http://api.example.com/v1/status",
            "https://api.example.com.evil.test/v1/status",
            "https://api.example.com/v2/status",
            "https://127.0.0.1/v1/status",
        ] {
            let denied = Url::parse(denied).unwrap();
            assert!(
                authorized_target(&denied, "GET", std::slice::from_ref(&permission), &grants)
                    .is_err()
            );
        }
        assert!(authorized_target(&allowed, "POST", &[permission], &grants).is_err());
    }

    #[test]
    fn named_bearer_permission_requires_an_explicit_grant() {
        let mut permission = permission();
        permission.credential = Some("github_issue".to_owned());
        let url = Url::parse("https://api.example.com/v1/issues").unwrap();
        let mut grants = BTreeSet::from(["http.request".to_owned(), permission.capability()]);
        assert!(
            authorized_target(&url, "GET", std::slice::from_ref(&permission), &grants).is_err()
        );
        grants.insert(permission.credential_capability().unwrap());
        assert!(authorized_target(&url, "GET", std::slice::from_ref(&permission), &grants).is_ok());
    }

    #[test]
    fn conflicting_matching_credentials_are_rejected_defensively() {
        let mut first = permission();
        first.credential = Some("github_issue".to_owned());
        let mut second = permission();
        second.path_prefixes = BTreeSet::from(["/v1/issues/".to_owned()]);
        second.credential = Some("other_token".to_owned());
        let url = Url::parse("https://api.example.com/v1/issues/new").unwrap();
        let grants = BTreeSet::from([
            "http.request".to_owned(),
            first.capability(),
            first.credential_capability().unwrap(),
            second.credential_capability().unwrap(),
        ]);
        assert!(authorized_target(&url, "GET", &[first, second], &grants).is_err());
    }

    #[test]
    fn programmatic_credentials_enforce_name_and_value_contracts() {
        let secret = || SecretString::from("token".to_owned().into_boxed_str());
        assert!(
            SecureHttpExecutor::default()
                .with_bearer_credential("github_issue", secret())
                .is_ok()
        );
        assert!(
            SecureHttpExecutor::default()
                .with_bearer_credential("GITHUB_ISSUE", secret())
                .is_err()
        );
        assert!(
            SecureHttpExecutor::default()
                .with_bearer_credential(
                    "github_issue",
                    SecretString::from(" ".to_owned().into_boxed_str()),
                )
                .is_err()
        );
        assert!(
            SecureHttpExecutor::default()
                .with_bearer_credential(
                    "github_issue",
                    SecretString::from("token\r\nforged: value".to_owned().into_boxed_str()),
                )
                .is_err()
        );
        assert!(
            SecureHttpExecutor::default()
                .with_bearer_credential(
                    "github_issue",
                    SecretString::from(
                        "x".repeat(MAX_BEARER_CREDENTIAL_BYTES + 1).into_boxed_str(),
                    ),
                )
                .is_err()
        );
    }

    #[test]
    fn host_builds_a_sensitive_bearer_header_without_returning_the_secret() {
        let credentials = BTreeMap::from([(
            "github_issue".to_owned(),
            SecretString::from("github_pat_test".to_owned().into_boxed_str()),
        )]);
        let value = bearer_authorization_value(&credentials, "github_issue").unwrap();
        assert!(value.is_sensitive());
        assert_eq!(value.to_str().unwrap(), "Bearer github_pat_test");
        assert_eq!(
            credentials["github_issue"].expose_secret(),
            "github_pat_test"
        );
    }

    #[test]
    fn credential_injection_obeys_the_total_header_count_limit() {
        let mut request = HttpRequest {
            method: "GET".to_owned(),
            url: "https://api.example.com/v1/issues".to_owned(),
            headers: (0..MAX_REQUEST_HEADERS)
                .map(|index| (format!("x-header-{index}"), "value".to_owned()))
                .collect(),
            body: None,
            timeout_ms: 1_000,
            max_response_bytes: 1_024,
        };
        let authorization = HeaderValue::from_static("Bearer token");
        assert!(validate_credential_injection_limits(&request, &authorization).is_err());
        request.headers.pop_last();
        assert!(validate_credential_injection_limits(&request, &authorization).is_ok());
    }

    #[test]
    fn dns_connection_candidates_preserve_order_and_include_both_families() {
        let ipv4 = (1..=16).map(|last| SocketAddr::from(([8, 8, 4, last], 443)));
        let ipv6 =
            (1..=9).map(|last| SocketAddr::from(([0x2606, 0x4700, 0, 0, 0, 0, 0, last], 443)));
        let addresses: Vec<_> = ipv4.chain(ipv6).collect();
        let limit = MAX_DNS_CONNECTION_CANDIDATES;
        let candidates = select_public_addresses(addresses.iter().copied()).unwrap();
        assert_eq!(candidates.len(), limit);
        assert_eq!(candidates[..limit - 1], addresses[..limit - 1]);
        assert_eq!(candidates[limit - 1], addresses[16]);
    }

    #[test]
    fn dns_connection_candidates_accept_the_limit_and_cap_single_family_results() {
        let addresses: Vec<_> = (1..=17)
            .map(|last| SocketAddr::from(([8, 8, 4, last], 443)))
            .collect();
        let boundary = &addresses[..MAX_DNS_CONNECTION_CANDIDATES];
        assert_eq!(
            select_public_addresses(boundary.iter().copied()).unwrap(),
            boundary
        );
        assert_eq!(
            select_public_addresses(addresses.iter().copied()).unwrap(),
            boundary
        );
    }

    #[test]
    fn dns_connection_candidates_reject_non_public_tail_addresses() {
        let public = SocketAddr::from(([8, 8, 8, 8], 443));
        for tail in ["127.0.0.1:443", "[::1]:443", "[::ffff:10.0.0.1]:443"] {
            let addresses = std::iter::repeat_n(public, MAX_DNS_CONNECTION_CANDIDATES + 8)
                .chain([tail.parse().unwrap()]);
            assert!(matches!(
                select_public_addresses(addresses),
                Err(HttpExecutionError::NonPublicAddress)
            ));
        }
    }

    #[test]
    fn dns_connection_candidates_reject_empty_results() {
        assert!(matches!(
            select_public_addresses([]),
            Err(HttpExecutionError::Dns(message)) if message == "DNS returned no addresses"
        ));
    }

    #[test]
    fn rejects_private_local_metadata_and_documentation_addresses() {
        for address in [
            "0.0.0.0",
            "10.0.0.1",
            "100.64.0.1",
            "127.0.0.1",
            "169.254.169.254",
            "172.16.0.1",
            "192.168.0.1",
            "198.18.0.1",
            "203.0.113.1",
            "::1",
            "fc00::1",
            "fe80::1",
            "2001:db8::1",
        ] {
            assert!(
                !is_public_ip(IpAddr::from_str(address).unwrap()),
                "{address}"
            );
        }
        for address in ["1.1.1.1", "8.8.8.8", "2606:4700:4700::1111"] {
            assert!(
                is_public_ip(IpAddr::from_str(address).unwrap()),
                "{address}"
            );
        }
    }
}
