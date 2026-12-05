// Copyright (c) 2026 100monkeys.ai
// SPDX-License-Identifier: AGPL-3.0
//! `aegis edge install-host`: install this executable as a managed host's
//! edge daemon, enrolling it first when it is not yet enrolled (ADR-157 D10).
//!
//! A hub ships a release's executable to a spoke and runs this command there
//! as root, so the release installs itself:
//!
//! - the executable is copied to `/usr/local/bin/aegis` by a rename, so a
//!   running daemon is never written over;
//! - a host with no `node.token` under `/var/lib/aegis-edge/state` is
//!   enrolled with the token on standard input (never in arguments a
//!   process list shows); an enrolled host ignores its input;
//! - the configuration declares the `host-admin` security context, the one
//!   context on a managed host (`host.*` and `cmd.run`);
//! - the root unit `aegis-edge.service` is written, enabled, and restarted
//!   when anything above changed.
//!
//! It prints one JSON line: the node id, and what it changed. This replaces
//! the platform's `scripts/cluster/edge-host.sh`, the per-host manual act D1
//! names, once a hub exists.

use std::path::{Path, PathBuf};

use anyhow::{bail, Context, Result};
use clap::Args;
use serde_json::json;
use tokio::io::AsyncReadExt;

use crate::output::OutputFormat;

pub const DEFAULT_STATE_DIR: &str = "/var/lib/aegis-edge/state";
pub const DEFAULT_BINARY: &str = "/usr/local/bin/aegis";
pub const DEFAULT_UNIT: &str = "/etc/systemd/system/aegis-edge.service";

#[derive(Debug, Args)]
pub struct InstallHostArgs {
    #[arg(long, default_value = DEFAULT_STATE_DIR)]
    pub state_dir: PathBuf,
    #[arg(long, default_value = DEFAULT_BINARY)]
    pub binary: PathBuf,
    #[arg(long, default_value = DEFAULT_UNIT)]
    pub unit: PathBuf,
}

/// The root unit a managed host runs its daemon under.
pub fn unit_text(binary: &Path, state_dir: &Path) -> String {
    format!(
        "[Unit]\nDescription=AEGIS edge daemon (ADR-157)\nWants=network-online.target\n\
         After=network-online.target\n\n[Service]\nExecStart={} edge daemon --state-dir {}\n\
         Restart=always\nRestartSec=5\nEnvironment=RUST_LOG=info\n\n[Install]\n\
         WantedBy=multi-user.target\n",
        binary.display(),
        state_dir.display()
    )
}

/// Copy `from` to `to` by a rename beside it, when their bytes differ.
/// True when it copied.
pub fn install_binary(from: &Path, to: &Path) -> Result<bool> {
    use std::os::unix::fs::PermissionsExt;
    let new = std::fs::read(from).with_context(|| format!("read {}", from.display()))?;
    if std::fs::read(to).ok().as_deref() == Some(new.as_slice()) {
        return Ok(false);
    }
    if let Some(dir) = to.parent() {
        std::fs::create_dir_all(dir)?;
    }
    let staged = to.with_extension("aegis-new");
    std::fs::write(&staged, &new).with_context(|| format!("write {}", staged.display()))?;
    std::fs::set_permissions(&staged, std::fs::Permissions::from_mode(0o755))?;
    std::fs::rename(&staged, to).with_context(|| format!("rename onto {}", to.display()))?;
    Ok(true)
}

/// Declare `host-admin` as the configuration's one security context, unless
/// it is already declared. True when it changed the file.
pub fn declare_host_admin(config: &Path) -> Result<bool> {
    let text =
        std::fs::read_to_string(config).with_context(|| format!("read {}", config.display()))?;
    let mut doc: serde_yaml::Value = serde_yaml::from_str(&text)?;
    let spec = doc
        .get_mut("spec")
        .and_then(serde_yaml::Value::as_mapping_mut)
        .context("the configuration has no spec")?;
    let declared = spec
        .get("security_contexts")
        .and_then(serde_yaml::Value::as_sequence)
        .is_some_and(|cs| {
            cs.iter()
                .any(|c| c.get("name").and_then(serde_yaml::Value::as_str) == Some("host-admin"))
        });
    if declared {
        return Ok(false);
    }
    let host_admin: serde_yaml::Value = serde_yaml::from_str(
        "- name: host-admin\n  description: \"Host state on a managed AEGIS host: host.* and cmd.run\"\n  capabilities:\n    - tool_pattern: \"host.*\"\n    - tool_pattern: \"cmd.run\"\n  deny_list: []\n",
    )?;
    spec.insert("security_contexts".into(), host_admin);
    std::fs::write(config, serde_yaml::to_string(&doc)?)?;
    Ok(true)
}

fn systemctl(args: &[&str]) -> Result<()> {
    let status = std::process::Command::new("systemctl")
        .args(args)
        .status()
        .context("run systemctl")?;
    if !status.success() {
        bail!("systemctl {} failed: {status}", args.join(" "));
    }
    Ok(())
}

pub async fn run(args: InstallHostArgs) -> Result<()> {
    let mut input = String::new();
    tokio::io::stdin()
        .read_to_string(&mut input)
        .await
        .context("read standard input")?;
    let token = input.trim().to_string();

    let me = std::env::current_exe().context("find this executable")?;
    let installed = install_binary(&me, &args.binary)?;

    let token_path = args.state_dir.join("node.token");
    let enrolled_already = std::fs::read_to_string(&token_path).is_ok_and(|t| !t.trim().is_empty());
    let enrolled = if enrolled_already {
        false
    } else {
        if token.is_empty() {
            bail!("this host is not enrolled and no enrollment token was given on standard input");
        }
        std::fs::create_dir_all(&args.state_dir)?;
        {
            use std::os::unix::fs::PermissionsExt;
            std::fs::set_permissions(&args.state_dir, std::fs::Permissions::from_mode(0o700))?;
        }
        super::enroll::run(
            super::enroll::EnrollArgs {
                token: token.into(),
                state_dir: Some(args.state_dir.clone()),
                non_interactive: true,
                force: false,
                keep_existing: false,
                dry_run: false,
                minimal: true,
                no_service: true,
            },
            OutputFormat::Text,
        )
        .await
        .context("enroll")?;
        true
    };
    let declared = declare_host_admin(&args.state_dir.join("aegis-config.yaml"))?;

    let unit = unit_text(&args.binary, &args.state_dir);
    let unit_changed = std::fs::read_to_string(&args.unit).ok().as_deref() != Some(unit.as_str());
    if unit_changed {
        std::fs::write(&args.unit, &unit)
            .with_context(|| format!("write {}", args.unit.display()))?;
        systemctl(&["daemon-reload"])?;
    }
    let restarted = installed || enrolled || declared || unit_changed;
    if restarted {
        systemctl(&["enable", "aegis-edge.service"])?;
        systemctl(&["restart", "aegis-edge.service"])?;
    }
    let node_token = super::grpc::load_node_security_token(&args.state_dir)?;
    let node_id = super::grpc::node_id_from_token(&node_token)?;
    println!(
        "{}",
        json!({
            "node_id": node_id,
            "installed": installed,
            "enrolled": enrolled,
            "host_admin_declared": declared,
            "restarted": restarted,
        })
    );
    Ok(())
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn the_binary_is_installed_by_a_rename_and_only_when_it_differs() {
        let dir = tempfile::tempdir().unwrap();
        let release = dir.path().join("release");
        let target = dir.path().join("bin/aegis");
        std::fs::write(&release, b"v2").unwrap();
        assert!(install_binary(&release, &target).unwrap());
        assert_eq!(std::fs::read(&target).unwrap(), b"v2");
        assert!(
            !install_binary(&release, &target).unwrap(),
            "unchanged the second time"
        );
        assert!(!target.with_extension("aegis-new").exists());
    }

    #[test]
    fn host_admin_replaces_the_enrollment_default_once() {
        let dir = tempfile::tempdir().unwrap();
        let config = dir.path().join("aegis-config.yaml");
        std::fs::write(
            &config,
            "apiVersion: 100monkeys.ai/v1\nkind: NodeConfig\nspec:\n  security_contexts:\n    - name: zaru-free\n      capabilities:\n        - tool_pattern: \"*\"\n",
        )
        .unwrap();
        assert!(declare_host_admin(&config).unwrap());
        let text = std::fs::read_to_string(&config).unwrap();
        assert!(
            text.contains("host-admin") && !text.contains("zaru-free"),
            "{text}"
        );
        assert!(!declare_host_admin(&config).unwrap(), "declared once");
    }

    #[test]
    fn the_unit_runs_the_daemon_as_root_from_the_installed_binary() {
        let unit = unit_text(Path::new(DEFAULT_BINARY), Path::new(DEFAULT_STATE_DIR));
        assert!(unit.contains(
            "ExecStart=/usr/local/bin/aegis edge daemon --state-dir /var/lib/aegis-edge/state"
        ));
        assert!(unit.contains("WantedBy=multi-user.target"));
    }
}
