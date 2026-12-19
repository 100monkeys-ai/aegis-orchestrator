// Copyright (c) 2026 100monkeys.ai
// SPDX-License-Identifier: AGPL-3.0
//! A host whose provider drops outbound SMTP (AEGIS ADR-125's Update of
//! 2026-12-17): the SMTP connection times out, and the refusal says so,
//! naming the port and this host, and offers no other port to try. The
//! egress probe found 465 and 587 both blocked from the production
//! members, so a hint naming another port would mislead.

#[path = "support/mail_standins.rs"]
mod mail_standins;

use aegis_orchestrator_core::domain::credential::{MailSecurity, MailboxSettings};
use aegis_orchestrator_core::domain::secrets::SensitiveString;
use aegis_orchestrator_core::infrastructure::mail::{
    smtp, AdmissionError, AdmittedTarget, BoxedMailStream, MailAuth, MailConnector, MailProtocol,
    MailTarget,
};
use async_trait::async_trait;

/// Admits every endpoint and times out every SMTP connection, as a dropped
/// port does.
struct DroppedSmtp;

#[async_trait]
impl MailConnector for DroppedSmtp {
    async fn admit(&self, target: MailTarget) -> Result<AdmittedTarget, AdmissionError> {
        Ok(AdmittedTarget {
            target,
            addrs: Vec::new(),
        })
    }

    async fn connect(&self, admitted: &AdmittedTarget) -> std::io::Result<BoxedMailStream> {
        assert_eq!(admitted.target.protocol, MailProtocol::Smtp);
        Err(std::io::Error::new(
            std::io::ErrorKind::TimedOut,
            "connect timed out",
        ))
    }

    async fn start_tls(
        &self,
        stream: BoxedMailStream,
        _host: &str,
    ) -> std::io::Result<BoxedMailStream> {
        Ok(stream)
    }
}

/// Refuses every SMTP connection outright, as a host with nothing
/// listening does.
struct RefusedSmtp;

#[async_trait]
impl MailConnector for RefusedSmtp {
    async fn admit(&self, target: MailTarget) -> Result<AdmittedTarget, AdmissionError> {
        Ok(AdmittedTarget {
            target,
            addrs: Vec::new(),
        })
    }

    async fn connect(&self, _admitted: &AdmittedTarget) -> std::io::Result<BoxedMailStream> {
        Err(std::io::Error::new(
            std::io::ErrorKind::ConnectionRefused,
            "connection refused",
        ))
    }

    async fn start_tls(
        &self,
        stream: BoxedMailStream,
        _host: &str,
    ) -> std::io::Result<BoxedMailStream> {
        Ok(stream)
    }
}

fn settings(port: u16) -> MailboxSettings {
    MailboxSettings {
        address: "someone@example.test".to_string(),
        display_name: None,
        imap_host: "imap.example.test".to_string(),
        imap_port: 993,
        imap_security: MailSecurity::Tls,
        smtp_host: "smtp.example.test".to_string(),
        smtp_port: port,
        smtp_security: MailSecurity::Tls,
        username: "someone@example.test".to_string(),
    }
}

async fn refusal(connector: &dyn MailConnector, port: u16) -> String {
    let s = settings(port);
    let admitted = connector
        .admit(MailTarget {
            protocol: MailProtocol::Smtp,
            host: s.smtp_host.clone(),
            port,
            security: MailSecurity::Tls,
        })
        .await
        .expect("admitted");
    let auth = MailAuth::Password(SensitiveString::new("pw-not-shown"));
    smtp::check(connector, &admitted, &s, &auth)
        .await
        .expect_err("the connection never opens")
        .reply
}

fn this_host() -> String {
    hostname::get()
        .expect("this host has a name")
        .to_string_lossy()
        .into_owned()
}

#[tokio::test]
async fn a_timed_out_smtp_connection_says_outbound_smtp_is_blocked_from_this_host() {
    for port in [465u16, 587] {
        let reply = refusal(&DroppedSmtp, port).await;
        assert!(
            reply.contains(&format!(
                "outbound SMTP to port {port} is blocked from this host ({})",
                this_host()
            )),
            "the refusal does not name the blocked port and this host: {reply}"
        );
        assert!(
            reply.contains(&format!("smtp.example.test:{port}")),
            "the refusal does not name the server: {reply}"
        );
        let other = if port == 465 { 587 } else { 465 };
        assert!(
            !reply.contains(&other.to_string()),
            "the refusal names another port to try: {reply}"
        );
        assert!(
            !reply.to_lowercase().contains("try"),
            "the refusal suggests a retry: {reply}"
        );
        assert!(!reply.contains("pw-not-shown"));
    }
}

#[tokio::test]
async fn a_refused_smtp_connection_does_not_claim_the_port_is_blocked() {
    let reply = refusal(&RefusedSmtp, 465).await;
    assert!(
        reply.contains("connect to smtp.example.test:465 failed"),
        "{reply}"
    );
    assert!(!reply.contains("blocked"), "{reply}");
}
