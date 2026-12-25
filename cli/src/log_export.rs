// Copyright (c) 2026 100monkeys.ai
// SPDX-License-Identifier: AGPL-3.0
//! The node's logs, exported over OTLP (AEGIS ADR-057).
//!
//! # Architecture
//!
//! - **Layer:** Interface / Presentation Layer
//! - **Purpose:** Builds the exporter `init_logging` adds beside stdout

use aegis_orchestrator_core::domain::node_config::{
    LoggingConfig, NodeConfigManifest, OtlpProtocol,
};
use anyhow::{Context, Result};
use opentelemetry::KeyValue;
use opentelemetry_otlp::{LogExporter, WithExportConfig, WithHttpConfig, WithTonicConfig};
use opentelemetry_sdk::logs::{BatchConfigBuilder, BatchLogProcessor, SdkLoggerProvider};
use opentelemetry_sdk::Resource;
use std::time::Duration;

/// The provider that exports this node's logs, or `None` when no
/// `otlp_endpoint` is set. Records leave in batches from a thread of their
/// own, so a collector that does not answer holds up nothing.
pub(crate) fn provider(
    node: &NodeConfigManifest,
    cfg: &LoggingConfig,
) -> Result<Option<SdkLoggerProvider>> {
    let Some(endpoint) = &cfg.otlp_endpoint else {
        return Ok(None);
    };

    let exporter = match cfg.otlp_protocol {
        OtlpProtocol::Grpc => {
            let mut exporter_builder = LogExporter::builder()
                .with_tonic()
                .with_endpoint(endpoint.expose())
                .with_timeout(Duration::from_millis(cfg.batch.export_timeout_ms));

            let mut metadata = tonic::metadata::MetadataMap::new();
            for (k, v) in &cfg.otlp_headers {
                use std::str::FromStr;
                if let (Ok(key), Ok(val)) = (
                    tonic::metadata::MetadataKey::from_str(k),
                    tonic::metadata::MetadataValue::from_str(v.expose()),
                ) {
                    metadata.insert(key, val);
                }
            }
            if !metadata.is_empty() {
                exporter_builder = exporter_builder.with_metadata(metadata);
            }

            if let Some(ca) = &cfg.tls.ca_cert_path {
                let pem = std::fs::read(ca).with_context(|| {
                    format!(
                        "Failed to read OTLP gRPC CA certificate from path: {}",
                        ca.display()
                    )
                })?;
                let cert = tonic::transport::Certificate::from_pem(pem);
                let tls_config = tonic::transport::ClientTlsConfig::new().ca_certificate(cert);
                exporter_builder = exporter_builder.with_tls_config(tls_config);
            }

            exporter_builder
                .build()
                .context("Failed to build OTLP gRPC log exporter")?
        }
        OtlpProtocol::Http => {
            let mut exporter_builder = LogExporter::builder()
                .with_http()
                .with_endpoint(endpoint.expose())
                .with_timeout(Duration::from_millis(cfg.batch.export_timeout_ms));

            let mut headers = std::collections::HashMap::new();
            for (k, v) in &cfg.otlp_headers {
                headers.insert(k.clone(), v.expose().to_string());
            }
            if !headers.is_empty() {
                exporter_builder = exporter_builder.with_headers(headers);
            }

            exporter_builder
                .build()
                .context("Failed to build OTLP HTTP log exporter")?
        }
    };

    let batch_config = BatchConfigBuilder::default()
        .with_max_queue_size(cfg.batch.max_queue_size)
        .with_scheduled_delay(Duration::from_millis(cfg.batch.scheduled_delay_ms))
        .with_max_export_batch_size(cfg.batch.max_export_batch_size)
        .build();

    let processor = BatchLogProcessor::builder(exporter)
        .with_batch_config(batch_config)
        .build();

    Ok(Some(
        SdkLoggerProvider::builder()
            .with_log_processor(processor)
            .with_resource(resource(node, cfg))
            .build(),
    ))
}

/// What every exported record says about the node it came from. The
/// environment is the node's `metadata.labels.environment`: `AEGIS_ENV` names
/// the environment the CLI signs in to, not the one a node runs in.
fn resource(node: &NodeConfigManifest, cfg: &LoggingConfig) -> Resource {
    let service_name = cfg
        .service_name
        .clone()
        .unwrap_or_else(|| "aegis-orchestrator".to_string());
    let host_name = hostname::get()
        .map(|name| name.to_string_lossy().into_owned())
        .unwrap_or_default();
    let environment = node
        .metadata
        .labels
        .as_ref()
        .and_then(|labels| labels.get("environment"))
        .cloned()
        .unwrap_or_else(|| "production".to_string());

    Resource::builder_empty()
        .with_attributes([
            KeyValue::new("service.name", service_name),
            KeyValue::new("service.version", env!("CARGO_PKG_VERSION")),
            KeyValue::new("service.namespace", "aegis"),
            KeyValue::new("host.name", host_name),
            KeyValue::new("aegis.node_id", node.spec.node.id.clone()),
            KeyValue::new("deployment.environment", environment),
        ])
        .build()
}

#[cfg(test)]
mod tests {
    use super::*;
    use aegis_orchestrator_core::domain::node_config::ObservabilityConfig;
    use aegis_orchestrator_core::domain::secrets::SensitiveUrl;
    use opentelemetry_appender_tracing::layer::OpenTelemetryTracingBridge;
    use std::collections::HashMap;
    use std::io::{Read, Write};
    use std::net::{TcpListener, TcpStream};
    use std::sync::{mpsc, Arc, Mutex};
    use std::time::Instant;
    use tracing_subscriber::layer::SubscriberExt;

    const NODE_ID: &str = "550e8400-e29b-41d4-a716-446655440000";
    const WAIT: Duration = Duration::from_secs(20);

    /// A node that exports to `endpoint` over HTTP, or nowhere.
    fn node(endpoint: Option<&str>) -> NodeConfigManifest {
        let mut node = NodeConfigManifest::default();
        node.metadata.labels = None;
        node.spec.node.id = NODE_ID.to_string();
        node.spec.observability = Some(ObservabilityConfig {
            logging: Some(LoggingConfig {
                otlp_endpoint: endpoint.map(SensitiveUrl::new),
                otlp_protocol: OtlpProtocol::Http,
                ..Default::default()
            }),
            metrics: None,
            tracing: None,
        });
        node
    }

    fn logging(node: &NodeConfigManifest) -> &LoggingConfig {
        node.spec
            .observability
            .as_ref()
            .and_then(|o| o.logging.as_ref())
            .expect("the node logs")
    }

    /// The body of one HTTP request.
    fn body_of(stream: &mut TcpStream) -> Vec<u8> {
        let mut read = Vec::new();
        let mut chunk = [0u8; 4096];
        loop {
            if let Some(head) = read.windows(4).position(|w| w == b"\r\n\r\n") {
                let length = String::from_utf8_lossy(&read[..head])
                    .lines()
                    .filter_map(|line| line.split_once(':'))
                    .find(|(name, _)| name.eq_ignore_ascii_case("content-length"))
                    .map(|(_, value)| value.trim().parse::<usize>().unwrap())
                    .expect("the exporter names its length");
                if read.len() >= head + 4 + length {
                    return read.split_off(head + 4);
                }
            }
            let n = stream.read(&mut chunk).unwrap();
            assert!(n > 0, "the request ended early");
            read.extend_from_slice(&chunk[..n]);
        }
    }

    /// An OTLP collector: its address, and the bodies it is sent.
    fn collector() -> (String, mpsc::Receiver<Vec<u8>>) {
        let listener = TcpListener::bind("127.0.0.1:0").unwrap();
        let url = format!("http://{}/v1/logs", listener.local_addr().unwrap());
        let (sent, bodies) = mpsc::channel();
        std::thread::spawn(move || {
            for stream in listener.incoming() {
                let mut stream = stream.unwrap();
                let body = body_of(&mut stream);
                stream
                    .write_all(
                        b"HTTP/1.1 200 OK\r\ncontent-type: application/x-protobuf\r\n\
                          content-length: 0\r\nconnection: close\r\n\r\n",
                    )
                    .unwrap();
                if sent.send(body).is_err() {
                    break;
                }
            }
        });
        (url, bodies)
    }

    /// What the collector is sent when `node` logs one line.
    fn exported(node: &NodeConfigManifest, bodies: &mpsc::Receiver<Vec<u8>>) -> Vec<u8> {
        let provider = provider(node, logging(node))
            .unwrap()
            .expect("an endpoint is set");
        let subscriber =
            tracing_subscriber::registry().with(OpenTelemetryTracingBridge::new(&provider));
        tracing::subscriber::with_default(subscriber, || tracing::info!("a line to export"));
        provider.force_flush().unwrap();
        bodies.recv_timeout(WAIT).expect("the collector is sent it")
    }

    /// The text value of `key` in an encoded OTLP request: the key and its
    /// length, then the value's two tags, each followed by a length.
    fn attribute(body: &[u8], key: &str) -> Option<String> {
        let mut named = vec![key.len() as u8];
        named.extend_from_slice(key.as_bytes());
        let end = body.windows(named.len()).position(|w| w == named)? + named.len();
        let length = *body.get(end + 3)? as usize;
        String::from_utf8(body.get(end + 4..end + 4 + length)?.to_vec()).ok()
    }

    #[test]
    fn every_exported_record_says_which_node_it_came_from() {
        let (url, bodies) = collector();
        let mut node = node(Some(&url));
        let body = exported(&node, &bodies);

        let host = hostname::get().unwrap().to_string_lossy().into_owned();
        for (key, value) in [
            ("service.name", "aegis-orchestrator"),
            ("service.version", env!("CARGO_PKG_VERSION")),
            ("service.namespace", "aegis"),
            ("host.name", host.as_str()),
            ("aegis.node_id", NODE_ID),
            ("deployment.environment", "production"),
        ] {
            assert_eq!(attribute(&body, key).as_deref(), Some(value), "{key}");
        }

        node.metadata.labels = Some(HashMap::from([(
            "environment".to_string(),
            "staging".to_string(),
        )]));
        let body = exported(&node, &bodies);
        assert_eq!(
            attribute(&body, "deployment.environment").as_deref(),
            Some("staging")
        );
    }

    #[test]
    fn logs_are_exported_only_when_an_endpoint_is_set() {
        let nowhere = node(None);
        assert!(provider(&nowhere, logging(&nowhere)).unwrap().is_none());

        let (url, bodies) = collector();
        let line = b"a line to export";
        assert!(exported(&node(Some(&url)), &bodies)
            .windows(line.len())
            .any(|w| w == line));
    }

    /// The lines written to stdout, kept instead.
    #[derive(Clone, Default)]
    struct Stdout(Arc<Mutex<Vec<u8>>>);

    impl Write for Stdout {
        fn write(&mut self, line: &[u8]) -> std::io::Result<usize> {
            self.0.lock().unwrap().write(line)
        }
        fn flush(&mut self) -> std::io::Result<()> {
            Ok(())
        }
    }

    #[test]
    fn a_collector_that_cannot_be_reached_holds_up_no_line() {
        // A port that was free a moment ago: nothing answers on it.
        let closed = TcpListener::bind("127.0.0.1:0")
            .unwrap()
            .local_addr()
            .unwrap();
        let mut node = node(Some(&format!("http://{closed}/v1/logs")));
        if let Some(cfg) = node
            .spec
            .observability
            .as_mut()
            .and_then(|o| o.logging.as_mut())
        {
            // Far fewer places than lines, so the queue is full at once.
            cfg.batch.max_queue_size = 8;
            cfg.batch.max_export_batch_size = 4;
        }
        let provider = provider(&node, logging(&node)).unwrap().unwrap();

        let stdout = Stdout::default();
        let writer = stdout.clone();
        let subscriber = tracing_subscriber::registry()
            .with(tracing_subscriber::fmt::layer().with_writer(move || writer.clone()))
            .with(OpenTelemetryTracingBridge::new(&provider));

        let began = Instant::now();
        tracing::subscriber::with_default(subscriber, || {
            for n in 0..2000 {
                tracing::info!("line {n}.");
            }
            let _ = provider.force_flush();
            tracing::info!("the line after the failed export");
        });
        assert!(began.elapsed() < WAIT, "logging waited for the collector");

        let written = String::from_utf8(stdout.0.lock().unwrap().clone()).unwrap();
        for n in 0..2000 {
            assert!(written.contains(&format!("line {n}.")), "line {n} is lost");
        }
        assert!(written.contains("the line after the failed export"));
    }
}
