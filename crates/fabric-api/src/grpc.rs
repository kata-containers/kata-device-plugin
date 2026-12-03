// Copyright (c) NVIDIA CORPORATION
// SPDX-License-Identifier: Apache-2.0

//! The Publish client and server generated from the proto, the client's
//! [`Target`], and the token check.  kata-device-plugin serves the call and
//! passes the token to the one container that receives the fabric (see
//! [`crate::ENDPOINT_ENV`] and [`crate::TOKEN_ENV`]).  A Fabric Manager
//! client in that container publishes with the token.

use std::fmt;
use std::time::Duration;

use tonic::metadata::errors::InvalidMetadataValue;
use tonic::metadata::{Ascii, MetadataMap, MetadataValue};
use tonic::transport::{Endpoint, Uri};
use tonic::{Request, Status};

pub use crate::v1::fabric_view_service_client::FabricViewServiceClient;
pub use crate::v1::fabric_view_service_server::{FabricViewService, FabricViewServiceServer};
use crate::v1::FabricView;
use crate::TOKEN_METADATA_KEY;

/// Why a Publish call was not made or did not succeed.
#[derive(Debug)]
pub enum PublishError {
    /// The endpoint is not `http://host:port`.
    Endpoint(String),
    /// The token is not valid gRPC metadata, which the plugin never issues.
    Token(InvalidMetadataValue),
    /// The connection failed.
    Transport(tonic::transport::Error),
    /// The plugin answered with an error: a wrong token, or a view it cannot
    /// keep.
    Status(Status),
}

impl fmt::Display for PublishError {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        match self {
            Self::Endpoint(e) => write!(f, "endpoint: {e}"),
            Self::Token(e) => write!(f, "token: {e}"),
            Self::Transport(e) => write!(f, "endpoint: {e}"),
            Self::Status(status) => write!(f, "{status}"),
        }
    }
}

impl std::error::Error for PublishError {}

/// The client end of the Publish call.  [`Target::new`] reports a malformed
/// endpoint or token before any call, so a caller can reject them before it
/// changes Fabric Manager.
#[derive(Clone, Debug)]
pub struct Target {
    endpoint: Endpoint,
    token: MetadataValue<Ascii>,
}

impl Target {
    /// `endpoint` is `http://host:port`.  The connect timeout bounds an
    /// endpoint that drops packets, and the request timeout bounds a plugin
    /// that accepts the connection but does not answer.
    pub fn new(endpoint: &str, token: &str) -> Result<Self, PublishError> {
        const TIMEOUT: Duration = Duration::from_secs(10);
        let uri: Uri = endpoint
            .parse()
            .map_err(|e| PublishError::Endpoint(format!("{e}")))?;
        check_endpoint(&uri).map_err(|e| PublishError::Endpoint(e.to_owned()))?;
        let endpoint = Endpoint::from(uri)
            .connect_timeout(TIMEOUT)
            .timeout(TIMEOUT);
        let token = token_value(token).map_err(PublishError::Token)?;
        Ok(Self { endpoint, token })
    }

    /// The endpoint, for the log line of the caller.
    pub fn endpoint(&self) -> &Uri {
        self.endpoint.uri()
    }

    /// One Publish call.  Nothing stays connected.
    pub async fn publish(&self, view: FabricView) -> Result<(), PublishError> {
        let channel = self
            .endpoint
            .connect()
            .await
            .map_err(PublishError::Transport)?;
        let mut request = Request::new(view);
        request
            .metadata_mut()
            .insert(TOKEN_METADATA_KEY, self.token.clone());
        FabricViewServiceClient::new(channel)
            .publish(request)
            .await
            .map_err(PublishError::Status)?;
        Ok(())
    }
}

/// The plugin serves plain HTTP/2 on one port, so a URI with another scheme,
/// without a port or with a path names no plugin.  tonic connects to such a
/// URI, and the error would then come after the caller changed Fabric
/// Manager.
fn check_endpoint(uri: &Uri) -> Result<(), &'static str> {
    if uri.scheme_str() != Some("http") {
        return Err("the scheme is not http");
    }
    if uri.host().is_none() || uri.port().is_none() {
        return Err("no host:port");
    }
    if !matches!(uri.path(), "" | "/") || uri.query().is_some() {
        return Err("a path or query after host:port");
    }
    Ok(())
}

/// The value is marked sensitive so that HTTP/2 header compression does not
/// index it: a peer on the same connection could recover an indexed value
/// byte by byte.
fn token_value(token: &str) -> Result<MetadataValue<Ascii>, InvalidMetadataValue> {
    let mut value: MetadataValue<Ascii> = token.parse()?;
    value.set_sensitive(true);
    Ok(value)
}

/// Accepts only request metadata that carries `expected`.  This is a function
/// and not an interceptor because the plugin's token rotates, so the server
/// compares under the lock that also replaces the view.  The comparison reads
/// every byte, so its number of operations does not depend on the position of
/// the first wrong byte.
pub fn check_token(metadata: &MetadataMap, expected: &str) -> Result<(), Status> {
    match metadata.get(TOKEN_METADATA_KEY) {
        Some(value) if same(value.as_bytes(), expected.as_bytes()) => Ok(()),
        Some(_) => Err(Status::unauthenticated("fabric view token wrong")),
        None => Err(Status::unauthenticated("fabric view token missing")),
    }
}

/// Equality without an early exit on the first differing byte.
fn same(a: &[u8], b: &[u8]) -> bool {
    a.len() == b.len() && a.iter().zip(b).fold(0u8, |acc, (x, y)| acc | (x ^ y)) == 0
}

#[cfg(test)]
mod tests {
    use super::*;
    use tonic::Code;

    /// The metadata [`Target::publish`] sends with `token`.
    fn sent(token: &str) -> MetadataMap {
        let mut metadata = MetadataMap::new();
        metadata.insert(TOKEN_METADATA_KEY, token_value(token).unwrap());
        metadata
    }

    fn accept(metadata: &MetadataMap) -> Result<(), Status> {
        check_token(metadata, "s3cret")
    }

    #[test]
    fn the_issued_token_is_accepted() {
        let metadata = sent("s3cret");
        assert!(metadata.get(TOKEN_METADATA_KEY).unwrap().is_sensitive());
        assert!(accept(&metadata).is_ok());
    }

    #[test]
    fn a_wrong_missing_or_malformed_token_is_unauthenticated() {
        for token in ["", "s3cres", "s3cret ", "S3CRET", "s3cret-and-more"] {
            let status = accept(&sent(token)).unwrap_err();
            assert_eq!(status.code(), Code::Unauthenticated, "{token:?}");
        }
        let status = accept(&MetadataMap::new()).unwrap_err();
        assert_eq!(status.code(), Code::Unauthenticated);
        // The two messages differ because a missing token and a wrong token
        // need different fixes.
        assert_eq!(status.message(), "fabric view token missing");
        assert_eq!(
            accept(&sent("s3cres")).unwrap_err().message(),
            "fabric view token wrong"
        );
        // A line break is not valid metadata; the plugin issues no such token.
        assert!(token_value("line\nbreak").is_err());
    }

    #[test]
    fn a_malformed_endpoint_or_token_is_refused_before_any_call() {
        let target = Target::new("http://10.0.0.7:9877", "s3cret").unwrap();
        assert_eq!(target.endpoint().to_string(), "http://10.0.0.7:9877/");
        assert!(target.token.is_sensitive());
        assert!(Target::new("http://[::1]:9877/", "s3cret").is_ok());
        assert!(Target::new("http://plugin.kata-system:9877", "s3cret").is_ok());
        for endpoint in [
            "http://10.0.0.7:98 77",
            "unix:///run/kata-device-plugin/view.sock",
            "10.0.0.7:9877",
            "https://10.0.0.7:9877",
            "ftp://10.0.0.7:9877",
            "http://10.0.0.7",
            "http://10.0.0.7:9877/view",
            "http://10.0.0.7:9877?unit=gpu",
            "http://",
        ] {
            let refused = Target::new(endpoint, "s3cret").unwrap_err();
            assert!(matches!(refused, PublishError::Endpoint(_)), "{endpoint}");
            assert!(refused.to_string().starts_with("endpoint: "), "{endpoint}");
        }
        let token = Target::new("http://10.0.0.7:9877", "line\nbreak").unwrap_err();
        assert!(matches!(token, PublishError::Token(_)), "{token}");
        assert!(token.to_string().starts_with("token: "));
        let refused = PublishError::Status(Status::unauthenticated("fabric view token wrong"));
        assert!(refused.to_string().contains("fabric view token wrong"));
    }

    #[test]
    fn same_compares_whole_slices() {
        assert!(same(b"", b""));
        assert!(same(b"abc", b"abc"));
        assert!(!same(b"abc", b"abd"));
        assert!(!same(b"abc", b"ab"));
        assert!(!same(b"ab", b"abc"));
    }
}
