// Copyright (c) 2026 100monkeys.ai
// SPDX-License-Identifier: MIT
//! # SEAL v1 service envelope
//!
//! One AEGIS service calls another with a SEAL **service envelope**: the
//! caller's service token, issued by the SEAL issuer and bound to the
//! caller's Ed25519 key, plus a signature by that key over the request it
//! is making. Every receiver verifies the envelope with this crate (or the
//! TypeScript port in `sdk/typescript`, which passes the same vectors), and
//! writes no verifier of its own.
//!
//! - [`envelope`]: the envelope, its canonical message, signing, and its two
//!   wire forms (`seal-envelope-bin` gRPC metadata, the `Seal-Envelope` HTTP
//!   header).
//! - [`token`]: the service token's claims and the RFC 7638 thumbprint that
//!   binds it to a key (`cnf.jkt`).
//! - [`jwks`]: the issuer's published keys by `kid`, refreshed at most once
//!   per 30 seconds when a `kid` is unknown.
//! - [`verify`]: the seven checks, each refusal naming the check that failed.
//!
//! The specification is RFC Appendix G, "Service Envelope".

pub mod envelope;
pub mod jwks;
pub mod token;
pub mod verify;

pub use envelope::{payload_digest, ServiceEnvelope, SignedRequest, PROTOCOL};
pub use jwks::{IssuerKeys, JwksCache};
pub use token::{
    ed25519_thumbprint, ActClaims, Audience, Confirmation, ServiceClaims, SERVICE_TOKEN_TYP,
};
pub use verify::{
    Check, MemoryReplayStore, Refusal, ReplayStore, Request, RoleTable, VerifiedCaller, Verifier,
    VerifierConfig,
};

/// The gRPC binary metadata key that carries the envelope's JSON bytes.
pub const GRPC_METADATA_KEY: &str = "seal-envelope-bin";

/// The HTTP header that carries the envelope as base64url of its JSON.
pub const HTTP_HEADER: &str = "Seal-Envelope";

/// The `method` of an envelope carried on a gRPC call.
pub const GRPC_METHOD: &str = "GRPC";

/// The one route on which an envelope may carry an empty `security_token`:
/// the attestation that issues the token, where the envelope proves
/// possession of the key being bound.
pub const SERVICE_ATTEST_PATH: &str = "/v1/seal/service-attest";

/// How far an envelope's `timestamp` may be from the receiver's clock.
pub const MAX_SKEW_SECONDS: i64 = 30;

/// The longest a service token may live.
pub const MAX_TOKEN_LIFETIME_SECONDS: i64 = 3600;
