// Copyright (c) NVIDIA CORPORATION
// SPDX-License-Identifier: Apache-2.0

//! The Publish client and server generated from the proto, and the token
//! helpers.  kata-device-plugin serves the call and passes the token to the
//! one container that receives the fabric (see [`crate::ENDPOINT_ENV`] and
//! [`crate::TOKEN_ENV`]).  A Fabric Manager client in that container
//! publishes with the token.

use tonic::metadata::errors::InvalidMetadataValue;
use tonic::metadata::{MetadataMap, MetadataValue};
use tonic::{Request, Status};

pub use crate::v1::fabric_view_service_client::FabricViewServiceClient;
pub use crate::v1::fabric_view_service_server::{FabricViewService, FabricViewServiceServer};
use crate::TOKEN_METADATA_KEY;

/// Attaches the token to a request under the key [`check_token`] reads.
/// Fails only for a token that is not valid metadata, which the plugin never
/// issues.  The value is marked sensitive so that HTTP/2 header compression
/// does not index it: a peer on the same connection could recover an indexed
/// value byte by byte.
pub fn with_token<T>(
    mut request: Request<T>,
    token: &str,
) -> Result<Request<T>, InvalidMetadataValue> {
    let mut value: MetadataValue<_> = token.parse()?;
    value.set_sensitive(true);
    request.metadata_mut().insert(TOKEN_METADATA_KEY, value);
    Ok(request)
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

    fn accept(request: Request<()>) -> Result<(), Status> {
        check_token(request.metadata(), "s3cret")
    }

    #[test]
    fn the_issued_token_is_accepted() {
        let request = with_token(Request::new(()), "s3cret").unwrap();
        assert!(request
            .metadata()
            .get(TOKEN_METADATA_KEY)
            .unwrap()
            .is_sensitive());
        assert!(accept(request).is_ok());
    }

    #[test]
    fn a_wrong_missing_or_malformed_token_is_unauthenticated() {
        for token in ["", "s3cres", "s3cret ", "S3CRET", "s3cret-and-more"] {
            let status = accept(with_token(Request::new(()), token).unwrap()).unwrap_err();
            assert_eq!(status.code(), Code::Unauthenticated, "{token:?}");
        }
        let status = accept(Request::new(())).unwrap_err();
        assert_eq!(status.code(), Code::Unauthenticated);
        // The two messages differ because a missing token and a wrong token
        // need different fixes.
        assert_eq!(status.message(), "fabric view token missing");
        assert_eq!(
            accept(with_token(Request::new(()), "s3cres").unwrap())
                .unwrap_err()
                .message(),
            "fabric view token wrong"
        );
        // A line break is not valid metadata; the plugin issues no such token.
        assert!(with_token(Request::new(()), "line\nbreak").is_err());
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
