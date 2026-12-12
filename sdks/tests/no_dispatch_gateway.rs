// The SDK does not call /v1/dispatch-gateway. That route is an agent
// container's channel to the orchestrator that launched it, served only
// with the execution's dispatch token and never on the public API domain;
// a generate_text posting a payload with no `type` to it could never parse.
#[test]
fn the_sdk_does_not_call_the_dispatch_gateway() {
    let client = include_str!("../src/client.rs");
    assert!(!client.contains("dispatch-gateway"));
    assert!(!client.contains("fn generate_text"));
}
