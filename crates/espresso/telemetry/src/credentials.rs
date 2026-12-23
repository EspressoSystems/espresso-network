//! How a request carries the node's token.
//!
//! A token signed with a BLS key is a few hundred bytes and rides in the `Authorization` header.
//! One signed with an SLH-DSA key is about 23 KB. The load balancer in front of the auth proxy
//! refuses a header over 16 KB, so such a token is sent at the front of the body instead.

use std::{fmt, time::Duration};

use anyhow::Context;
use async_trait::async_trait;
use bytes::Bytes;
use http::{
    HeaderMap, HeaderValue, Request, Response,
    header::{AUTHORIZATION, InvalidHeaderValue},
};
use opentelemetry_http::{HttpClient, HttpError};
use reqwest::redirect;

/// Header of a request whose body starts with the token: the token's length in bytes. The rest of
/// the body is the payload that `Content-Type` and `Content-Encoding` describe.
pub const TOKEN_LENGTH_HEADER: &str = "x-espresso-token-length";

/// The longest token sent as a header: half of what the load balancer allows one header.
const MAX_HEADER_TOKEN_LEN: usize = 8 * 1024;

/// What the OTLP exporter gives a request when its client is not replaced.
const LOG_EXPORT_TIMEOUT: Duration = Duration::from_secs(10);

/// Splits the body of a request that carries its token into the token and the payload.
/// `token_length` is the value of [`TOKEN_LENGTH_HEADER`].
///
/// `None` if the body does not start with that many bytes of text.
pub fn split_token_from_body<'a>(
    token_length: &str,
    body: &'a [u8],
) -> Option<(&'a str, &'a [u8])> {
    let (token, payload) = body.split_at_checked(token_length.parse().ok()?)?;
    Some((std::str::from_utf8(token).ok()?, payload))
}

/// Where requests carry the token.
#[derive(Clone)]
pub(crate) enum Credentials {
    /// `Authorization: Bearer <token>`.
    Header(String),
    Body(BodyToken),
}

/// A token sent at the front of each request body, with its length in [`TOKEN_LENGTH_HEADER`].
#[derive(Clone)]
pub(crate) struct BodyToken(Bytes);

impl Credentials {
    pub(crate) fn new(jwt: String) -> Self {
        if jwt.len() <= MAX_HEADER_TOKEN_LEN {
            Self::Header(jwt)
        } else {
            Self::Body(BodyToken(jwt.into()))
        }
    }

    /// Adds the token to a request with these `headers` and returns the body to send.
    pub(crate) fn attach(
        &self,
        headers: &mut HeaderMap,
        body: Bytes,
    ) -> Result<Bytes, InvalidHeaderValue> {
        match self {
            Self::Header(jwt) => {
                headers.insert(AUTHORIZATION, HeaderValue::from_str(&bearer(jwt))?);
                Ok(body)
            },
            Self::Body(token) => Ok(token.attach(headers, &body)),
        }
    }

    /// The redirects a client may follow with these credentials.
    pub(crate) fn redirect_policy(&self) -> redirect::Policy {
        match self {
            Self::Header(_) => redirect::Policy::default(),
            Self::Body(_) => BodyToken::redirect_policy(),
        }
    }
}

pub(crate) fn bearer(jwt: &str) -> String {
    format!("Bearer {jwt}")
}

impl BodyToken {
    /// No redirect is followed: a client drops `Authorization` when one leads to another host, but
    /// would send the body, and the token in it, there.
    fn redirect_policy() -> redirect::Policy {
        redirect::Policy::none()
    }

    fn attach(&self, headers: &mut HeaderMap, body: &[u8]) -> Bytes {
        headers.insert(TOKEN_LENGTH_HEADER, self.0.len().into());
        [&self.0[..], body].concat().into()
    }

    /// An HTTP client for the OTLP exporter that sends this token with every request.
    ///
    /// The exporter builds its requests itself and only lets a caller add headers, so the token
    /// reaches the body through the client.
    pub(crate) fn log_export_client(self) -> anyhow::Result<impl HttpClient> {
        // A blocking client starts a runtime of its own, which panics on a thread that is already
        // in one.
        let client = std::thread::spawn(|| {
            reqwest::blocking::Client::builder()
                .timeout(LOG_EXPORT_TIMEOUT)
                .redirect(Self::redirect_policy())
                .build()
        })
        .join()
        .map_err(|_| anyhow::anyhow!("log export client thread panicked"))?
        .context("build log export client")?;
        Ok(BodyTokenClient {
            client,
            token: self,
        })
    }
}

struct BodyTokenClient {
    client: reqwest::blocking::Client,
    token: BodyToken,
}

/// Sends as the exporter's own blocking client does, so its retries see the same errors. Only a
/// redirect differs: it is returned to the exporter, which fails the export, and is not followed.
#[async_trait]
impl HttpClient for BodyTokenClient {
    async fn send_bytes(&self, request: Request<Bytes>) -> Result<Response<Bytes>, HttpError> {
        let (mut parts, body) = request.into_parts();
        let body = self.token.attach(&mut parts.headers, &body);
        let request = Request::from_parts(parts, body).try_into()?;

        let mut response = self.client.execute(request)?.error_for_status()?;
        let headers = std::mem::take(response.headers_mut());
        let mut http_response = Response::builder()
            .status(response.status())
            .body(response.bytes()?)?;
        *http_response.headers_mut() = headers;
        Ok(http_response)
    }
}

impl fmt::Debug for BodyTokenClient {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        f.debug_struct("BodyTokenClient").finish_non_exhaustive()
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn a_short_token_rides_in_the_authorization_header() {
        let credentials = Credentials::new("a.b.c".into());
        let mut headers = HeaderMap::new();

        let body = credentials
            .attach(&mut headers, Bytes::from_static(b"payload"))
            .unwrap();

        assert_eq!(body, "payload");
        assert_eq!(headers[AUTHORIZATION], "Bearer a.b.c");
        assert!(!headers.contains_key(TOKEN_LENGTH_HEADER));
    }

    #[test]
    fn a_long_token_rides_at_the_front_of_the_body() {
        let jwt = "t".repeat(MAX_HEADER_TOKEN_LEN + 1);
        let credentials = Credentials::new(jwt.clone());
        let mut headers = HeaderMap::new();

        let body = credentials
            .attach(&mut headers, Bytes::from_static(b"\x00payload\xff"))
            .unwrap();

        assert!(!headers.contains_key(AUTHORIZATION));
        let length = headers[TOKEN_LENGTH_HEADER].to_str().unwrap();
        assert_eq!(length, jwt.len().to_string());
        assert_eq!(
            split_token_from_body(length, &body),
            Some((jwt.as_str(), &b"\x00payload\xff"[..]))
        );
    }

    #[test]
    fn a_token_of_the_header_limit_still_rides_in_the_header() {
        let credentials = Credentials::new("t".repeat(MAX_HEADER_TOKEN_LEN));
        assert!(matches!(credentials, Credentials::Header(_)));
    }

    #[test]
    fn a_body_without_the_stated_token_does_not_split() {
        assert_eq!(split_token_from_body("3", b"ab"), None);
        assert_eq!(split_token_from_body("-1", b"abc"), None);
        assert_eq!(split_token_from_body("three", b"abc"), None);
        assert_eq!(split_token_from_body("2", b"\xff\xfepayload"), None);
        assert_eq!(split_token_from_body("3", b"abc"), Some(("abc", &b""[..])));
    }
}
