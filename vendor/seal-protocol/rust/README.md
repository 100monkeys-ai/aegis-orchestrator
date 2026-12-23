# seal-protocol (Rust)

The SEAL v1 **service envelope**: what one platform service presents to another on every call, and the verifier every receiver runs. The specification is Appendix G of `RFC/seal-v1-specification.md`.

- `ServiceEnvelope::sign` signs a request: the method (`GRPC` or the HTTP verb), the gRPC path or HTTP path and query, and the body's bytes exactly as they are sent.
- `Verifier::verify` runs the seven checks and answers the verified caller, or a `Refusal` naming the check that failed. Log the refusal; answer only 401 or `UNAUTHENTICATED`.
- `Verifier::verify_possession` is the attestation endpoint's proof of possession, taken on `/v1/seal/service-attest` only.
- `JwksCache` holds the issuer's keys by `kid` and fetches an unknown `kid` at most once every 30 seconds.

The TypeScript SDK in `sdk/typescript` implements the same envelope. Both run `test-vectors/service-envelope.json`.

```sh
cargo fmt --check && cargo clippy --all-targets -- -D warnings && cargo test
```

The crate is not published. A consumer vendors a landed revision of this repository's trunk.
