// Copyright (c) 2026 100monkeys.ai
// SPDX-License-Identifier: AGPL-3.0
//! ADR-117 §C bootstrap-on-first-enrollment plan.

use anyhow::{Context, Result};
use base64::Engine;
use serde::Serialize;
use std::fs;
use std::path::{Path, PathBuf};

#[derive(Debug, Clone, Copy)]
pub enum OutputFormat {
    Text,
    Json,
}

#[derive(Debug, Clone, Default)]
pub struct BootstrapPolicy {
    pub non_interactive: bool,
    pub force: bool,
    pub keep_existing: bool,
    pub dry_run: bool,
    pub minimal_config: bool,
}

#[derive(Debug, Clone, Serialize)]
pub enum Action {
    CreateDir { path: PathBuf },
    EnsurePerms { path: PathBuf, mode: u32 },
    GenerateConfig { path: PathBuf, minimal: bool },
    GenerateKeypair { path: PathBuf },
    InstallService { path: PathBuf, kind: ServiceKind },
}

#[derive(Debug, Clone, Serialize)]
pub enum ServiceKind {
    Systemd,
    Launchd,
    Nssm,
}

#[derive(Debug, Clone, Serialize)]
pub struct BootstrapPlan {
    pub state_dir: PathBuf,
    pub actions: Vec<Action>,
    pub controller_endpoint: String,
}

impl BootstrapPlan {
    pub fn detect(
        state_dir: Option<PathBuf>,
        token: &str,
        _policy: &BootstrapPolicy,
    ) -> Result<Self> {
        let dir = state_dir.unwrap_or_else(default_state_dir);
        let cep = extract_cep_claim(token).context("decode enrollment token")?;
        let mut actions = Vec::new();
        if !dir.exists() {
            actions.push(Action::CreateDir { path: dir.clone() });
        }
        actions.push(Action::EnsurePerms {
            path: dir.clone(),
            mode: 0o700,
        });
        let key_path = dir.join("node.key");
        if !key_path.exists() {
            actions.push(Action::GenerateKeypair { path: key_path });
        }
        let cfg_path = dir.join("aegis-config.yaml");
        if !cfg_path.exists() {
            actions.push(Action::GenerateConfig {
                path: cfg_path,
                minimal: false,
            });
        }
        // Note: node.token is intentionally NOT in the bootstrap plan. The
        // bootstrap step only prepares local FS state; the wire-side
        // attest+challenge handshake (see `enroll::run` → `handshake.rs`) is
        // what actually mints the NodeSecurityToken. Persisting `node.token`
        // before the handshake completes would leave a half-written
        // identity on disk that the daemon would happily try to use.
        if cfg!(target_os = "linux") {
            actions.push(Action::InstallService {
                path: systemd_unit_path(),
                kind: ServiceKind::Systemd,
            });
        } else if cfg!(target_os = "macos") {
            actions.push(Action::InstallService {
                path: launchd_plist_path(),
                kind: ServiceKind::Launchd,
            });
        } else if cfg!(target_os = "windows") {
            actions.push(Action::InstallService {
                path: PathBuf::from("aegis-edge.nssm.json"),
                kind: ServiceKind::Nssm,
            });
        }
        Ok(Self {
            state_dir: dir,
            actions,
            controller_endpoint: cep,
        })
    }
}

/// Conflict resolution decision for an existing on-disk artifact during
/// bootstrap. Computed by consulting [`BootstrapPolicy`] before each write
/// site so the operator's `--force` / `--keep-existing` / `--non-interactive`
/// flags actually drive behavior (prior to this wiring the flags were parsed
/// but ignored, so every run silently reused existing artifacts).
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub(crate) enum ConflictResolution {
    /// Use the existing on-disk artifact as-is.
    Reuse,
    /// Replace the existing artifact with a freshly generated one.
    Overwrite,
}

/// Decide what to do when an artifact exists at `path`.
///
/// Decision matrix (per ADR-117 §"Bootstrap on first enrollment"):
///
/// * `--force`           → always Overwrite. The key is replaced only when it
///   cannot be used (see [`run_bootstrap`]).
/// * `--keep-existing`   → Reuse if `is_reuse_safe`; error otherwise.
/// * `--non-interactive` (or no flags — interactive TUI is not yet
///   implemented, so the default conservative path is non-interactive) →
///   error: the operator must explicitly choose `--force` or
///   `--keep-existing`. This prevents a silent overwrite or a silent reuse
///   that may not match the operator's intent.
///
/// `--force` and `--keep-existing` are mutually exclusive at the CLI
/// surface; if both are set, `--force` wins (Overwrite is the safer
/// "make-it-match-the-token" outcome).
///
/// TODO(adr-117): interactive prompt path — when the daemon gets an
/// interactive TUI, the no-flags branch will prompt the operator instead
/// of erroring.
pub(crate) fn resolve_conflict(
    policy: &BootstrapPolicy,
    artifact: &str,
    path: &Path,
    is_reuse_safe: impl FnOnce() -> Result<()>,
) -> Result<ConflictResolution> {
    if policy.force {
        return Ok(ConflictResolution::Overwrite);
    }
    if policy.keep_existing {
        is_reuse_safe().with_context(|| {
            format!(
                "{} at {} cannot be kept; pass --force to replace it",
                artifact,
                path.display()
            )
        })?;
        return Ok(ConflictResolution::Reuse);
    }
    // Both unset: today we treat this as `--non-interactive` because the
    // interactive prompt path is not implemented (see TODO above). Either
    // way — explicit `--non-interactive` or the implicit default — refuse
    // to silently pick a side. Branch on `non_interactive` so the message
    // names the operator's actual state.
    if policy.non_interactive {
        anyhow::bail!(
            "{} already exists at {}; --non-interactive run cannot prompt — \
             pass --force to enroll again or --keep-existing to keep this enrollment",
            artifact,
            path.display()
        )
    } else {
        anyhow::bail!(
            "{} already exists at {}; interactive prompts are not yet implemented \
             — pass --force to enroll again or --keep-existing to keep this enrollment",
            artifact,
            path.display()
        )
    }
}

/// What a host enrolls with as a new node: its config names another tenant
/// than its token is for, and a node id and a key belong to one tenant.
/// Neither is stored before the controller's answer has passed every check;
/// until then the host keeps the key, the token and the config it has.
pub struct NewNode {
    pub node_id: String,
    pub key: ed25519_dalek::SigningKey,
}

/// Prepare the local state for the handshake. `Some`: the host enrolls as a
/// new node, with what the answer holds and not with what is on disk.
pub async fn run_bootstrap(
    plan: BootstrapPlan,
    policy: &BootstrapPolicy,
    output: OutputFormat,
    token: &str,
) -> Result<Option<NewNode>> {
    if policy.dry_run {
        match output {
            OutputFormat::Json => println!("{}", serde_json::to_string_pretty(&plan)?),
            OutputFormat::Text => {
                println!("dry-run: BootstrapPlan");
                println!("  state_dir: {}", plan.state_dir.display());
                println!("  controller_endpoint: {}", plan.controller_endpoint);
                for a in &plan.actions {
                    println!("  - {a:?}");
                }
            }
        }
        return Ok(None);
    }

    // A node id and a key belong to one tenant. A host whose config names
    // another tenant than the token is for enrolls there as a new node, and
    // only when `--force` says so. Asked before anything is written.
    let cfg_path = plan.state_dir.join("aegis-config.yaml");
    let moves = moves_to_another_tenant(&cfg_path, token);
    if let Some((from, to)) = &moves {
        anyhow::ensure!(
            policy.force && !policy.keep_existing,
            "this host's aegis-config.yaml names tenant '{from}', and the enrollment token is \
             for tenant '{to}'; pass --force, without --keep-existing, to enroll it there as a \
             new node, with a new node id and a new key"
        );
    }

    fs::create_dir_all(&plan.state_dir)
        .with_context(|| format!("create state dir {}", plan.state_dir.display()))?;
    set_dir_perms(&plan.state_dir, 0o700)?;

    if let Some((from, to)) = moves {
        // The host keeps its key, its token and its config until the
        // controller has answered (`enroll_with`), so a refusal leaves it as
        // it was. Only the enrollment token is stored, as at every try.
        let token_path = plan.state_dir.join("enrollment.jwt");
        super::grpc::atomic_write_secret(&token_path, token.as_bytes())?;
        eprintln!(
            "aegis edge: this host's config names tenant '{from}'. It enrolls in tenant '{to}' \
             as a new node, with a new node id and a new key."
        );
        say_bootstrapped(&plan, output);
        return Ok(Some(NewNode {
            node_id: uuid::Uuid::new_v4().to_string(),
            key: super::grpc::generate_signing_key(),
        }));
    }

    // Without a node.token this host is not enrolled: a key or a config here
    // was left by a try that did not finish, and this one goes on with it.
    // One that is enrolled keeps its config until the controller has answered;
    // the one `--force` writes is stored then (`replace_config`).
    let enrolled = plan.state_dir.join("node.token").exists();
    let policy = &BootstrapPolicy {
        keep_existing: policy.keep_existing || (!policy.force && !enrolled),
        ..policy.clone()
    };

    // The controller knows a host by its key, so a key that can be used is
    // kept, with `--force` too. Any other is replaced here, before the
    // controller is asked: the key on disk is always the one the host shows.
    let key_path = plan.state_dir.join("node.key");
    let usable = holds_key(&key_path)?;
    if key_path.exists() {
        resolve_conflict(policy, "node.key", &key_path, || {
            anyhow::ensure!(
                usable,
                "existing node.key is not 32 bytes long (Ed25519 seed)"
            );
            Ok(())
        })?;
    }
    if !usable {
        generate_ed25519_keypair(&key_path)?;
    }

    // Persist the enrollment token.
    let token_path = plan.state_dir.join("enrollment.jwt");
    super::grpc::atomic_write_secret(&token_path, token.as_bytes())?;

    // Emit a minimal or annotated config if missing — or, if present,
    // consult policy to decide whether to overwrite or reuse.
    //
    // Node identity contract: the daemon's `node_id` is a UUID v4 minted
    // here at first enrollment and persisted in `aegis-config.yaml`
    // `spec.node.id`. On re-enroll (config exists + reuse path) we read the
    // existing UUID back so the daemon keeps the same identity across
    // re-enrollments in one tenant; a host that enrolls in another tenant
    // has left above. The enrollment JWT's `sub` claim is operator display
    // metadata and is NEVER used as `node_id`.
    let existing_node_id = if cfg_path.exists() {
        read_node_id_from_config(&cfg_path).unwrap_or_default()
    } else {
        String::new()
    };
    let should_write_cfg = if cfg_path.exists() {
        let cfg_path_for_check = cfg_path.clone();
        let expected_endpoint = plan.controller_endpoint.clone();
        let resolution = resolve_conflict(policy, "aegis-config.yaml", &cfg_path, || {
            // Reuse-safety check: the existing config's controller endpoint
            // must match the `cep` claim of the new enrollment token.
            // Reusing a config that points at a different controller would
            // mean the daemon connects to one cluster while the operator
            // believes it enrolled into another — silent split-brain.
            let body = fs::read_to_string(&cfg_path_for_check)
                .with_context(|| format!("read {}", cfg_path_for_check.display()))?;
            let doc: serde_yaml::Value = serde_yaml::from_str(&body)
                .with_context(|| format!("parse {}", cfg_path_for_check.display()))?;
            let existing_ep = doc
                .get("spec")
                .and_then(|v| v.get("cluster"))
                .and_then(|v| v.get("controller"))
                .and_then(|v| v.get("endpoint"))
                .and_then(|v| v.as_str())
                .unwrap_or("");
            if existing_ep != expected_endpoint {
                anyhow::bail!(
                    "existing aegis-config.yaml controller endpoint '{}' does not \
                     match enrollment token endpoint '{}'",
                    existing_ep,
                    expected_endpoint
                );
            }
            Ok(())
        })?;
        // The handshake needs a node id, so a config without one is not kept.
        let kept = enrolled && !existing_node_id.is_empty();
        resolution == ConflictResolution::Overwrite && !kept
    } else {
        true
    };
    if should_write_cfg {
        // Reuse an existing UUID if present (re-enroll persistence contract);
        // otherwise mint a fresh one for first enrollment.
        let node_id = if !existing_node_id.is_empty() {
            existing_node_id
        } else {
            uuid::Uuid::new_v4().to_string()
        };
        write_config(
            &cfg_path,
            &plan.controller_endpoint,
            &node_id,
            policy.minimal_config,
        )?;
    }

    say_bootstrapped(&plan, output);
    Ok(None)
}

/// Say that the local state is ready for the handshake.
fn say_bootstrapped(plan: &BootstrapPlan, output: OutputFormat) {
    match output {
        OutputFormat::Json => {
            println!(
                "{}",
                serde_json::json!({
                    "ok": true,
                    "state_dir": plan.state_dir,
                    "controller_endpoint": plan.controller_endpoint,
                })
            );
        }
        OutputFormat::Text => {
            println!("aegis edge: bootstrap complete");
            println!("  state_dir: {}", plan.state_dir.display());
            println!("  controller_endpoint: {}", plan.controller_endpoint);
        }
    }
}

/// Write a config from the template, for `node_id` at the controller
/// `endpoint`.
fn write_config(cfg_path: &Path, endpoint: &str, node_id: &str, minimal: bool) -> Result<()> {
    // Host-aware capability detection (BUG 3 fix). The minimal template
    // intentionally skips probing — operators who pass `--minimal` know
    // what they're doing and the template ships static `[shell]` /
    // `["/"]` defaults. The annotated template gets the full probe so a
    // first-time operator's daemon advertises real capabilities instead
    // of a static lie.
    let body = if minimal {
        // Minimal: still substitute OS/arch so the wire frame carries
        // truthful values, but local_tools / mount_points stay static.
        include_str!("../../../templates/edge-config-minimal.yaml")
            .replace("{{CONTROLLER_ENDPOINT}}", endpoint)
            .replace("{{NODE_ID}}", node_id)
            .replace("{{OS}}", std::env::consts::OS)
            .replace("{{ARCH}}", std::env::consts::ARCH)
    } else {
        let det = super::host_detection::HostDetection::detect();
        include_str!("../../../templates/edge-config-with-examples.yaml")
            .replace("{{CONTROLLER_ENDPOINT}}", endpoint)
            .replace("{{NODE_ID}}", node_id)
            .replace("{{OS}}", &det.os)
            .replace("{{ARCH}}", &det.arch)
            .replace(
                "{{LOCAL_TOOLS}}",
                &yaml_inline_string_list(&det.local_tools),
            )
            .replace(
                "{{MOUNT_POINTS}}",
                &yaml_inline_string_list(&det.mount_points),
            )
    };
    super::grpc::atomic_write_secret(cfg_path, body.as_bytes())
}

/// Store the config of a host that was enrolled and has enrolled again with
/// `--force`, once the controller's answer has passed every check.
pub(super) fn replace_config(
    state_dir: &Path,
    endpoint: &str,
    node_id: &str,
    minimal: bool,
) -> Result<()> {
    let cfg_path = state_dir.join("aegis-config.yaml");
    write_config(&cfg_path, endpoint, node_id, minimal)
}

fn default_state_dir() -> PathBuf {
    if let Some(home) = dirs_next::home_dir() {
        home.join(".aegis").join("edge")
    } else {
        PathBuf::from(".aegis/edge")
    }
}

fn systemd_unit_path() -> PathBuf {
    if let Some(home) = dirs_next::home_dir() {
        home.join(".config")
            .join("systemd")
            .join("user")
            .join("aegis-edge.service")
    } else {
        PathBuf::from("aegis-edge.service")
    }
}

fn launchd_plist_path() -> PathBuf {
    if let Some(home) = dirs_next::home_dir() {
        home.join("Library")
            .join("LaunchAgents")
            .join("io.aegis.edge.plist")
    } else {
        PathBuf::from("io.aegis.edge.plist")
    }
}

/// Best-effort read of a previously persisted `spec.node.id` from
/// `aegis-config.yaml`. Returns an empty string when the file is malformed,
/// missing the field, or the value isn't a UUID — the caller treats that as
/// "mint a fresh one". A strict, error-returning reader lives in
/// `grpc::load_node_id_from_config` for the handshake-time path that MUST
/// have a valid UUID present.
fn read_node_id_from_config(cfg_path: &Path) -> Option<String> {
    let body = fs::read_to_string(cfg_path).ok()?;
    let doc: serde_yaml::Value = serde_yaml::from_str(&body).ok()?;
    let id = doc
        .get("spec")?
        .get("node")?
        .get("id")?
        .as_str()?
        .trim()
        .to_string();
    if id.is_empty() {
        return None;
    }
    uuid::Uuid::parse_str(&id).ok()?;
    Some(id)
}

/// The tenant the config at `cfg_path` names and the one `token` is for, when
/// both are known and they differ. A config that names none, as one written
/// before the first handshake, and a token without a `tid` claim count as no
/// change: the controller then decides, as it does for every enrollment.
fn moves_to_another_tenant(cfg_path: &Path, token: &str) -> Option<(String, String)> {
    let from = read_tenant_id_from_config(cfg_path)?;
    let to = extract_tid_claim(token)?;
    (from != to).then_some((from, to))
}

/// `spec.cluster.edge.tenant_id` of the config at `cfg_path`, which the last
/// handshake that passed wrote there.
fn read_tenant_id_from_config(cfg_path: &Path) -> Option<String> {
    let body = fs::read_to_string(cfg_path).ok()?;
    let doc: serde_yaml::Value = serde_yaml::from_str(&body).ok()?;
    let tenant = doc
        .get("spec")?
        .get("cluster")?
        .get("edge")?
        .get("tenant_id")?
        .as_str()?
        .trim()
        .to_string();
    (!tenant.is_empty()).then_some(tenant)
}

/// The `tid` claim of an enrollment token, if it has one. The handshake is
/// where a token without it is refused.
fn extract_tid_claim(token: &str) -> Option<String> {
    let claims = token.split('.').nth(1)?;
    let claims = base64::engine::general_purpose::URL_SAFE_NO_PAD
        .decode(claims)
        .ok()?;
    let claims: serde_json::Value = serde_json::from_slice(&claims).ok()?;
    let tenant = claims.get("tid")?.as_str()?.trim().to_string();
    (!tenant.is_empty()).then_some(tenant)
}

/// Render a list of strings as a YAML flow-sequence (e.g. `["a", "b"]`).
/// Used to inject host-detected `local_tools` / `mount_points` into the
/// bootstrap template via the `{{LOCAL_TOOLS}}` / `{{MOUNT_POINTS}}`
/// placeholders. Each element is wrapped in double quotes and inner quotes
/// are escaped — sufficient for the values we produce (tool names and
/// filesystem paths).
fn yaml_inline_string_list(items: &[String]) -> String {
    let escaped: Vec<String> = items
        .iter()
        .map(|s| format!("\"{}\"", s.replace('\\', "\\\\").replace('"', "\\\"")))
        .collect();
    format!("[{}]", escaped.join(", "))
}

fn extract_cep_claim(token: &str) -> Result<String> {
    let parts: Vec<&str> = token.split('.').collect();
    if parts.len() != 3 {
        anyhow::bail!("invalid token format");
    }
    let claims_b = base64::engine::general_purpose::URL_SAFE_NO_PAD
        .decode(parts[1])
        .context("decode claims")?;
    #[derive(serde::Deserialize)]
    struct C {
        cep: String,
    }
    let c: C = serde_json::from_slice(&claims_b).context("parse claims")?;
    Ok(c.cep)
}

/// Whether the file at `path` holds a key: an Ed25519 seed of 32 bytes. One
/// that is there and cannot be read is an error, so that it is not replaced.
fn holds_key(path: &Path) -> Result<bool> {
    match fs::read(path) {
        Ok(bytes) => Ok(bytes.len() == 32),
        Err(e) if e.kind() == std::io::ErrorKind::NotFound => Ok(false),
        Err(e) => Err(e).with_context(|| format!("read existing {}", path.display())),
    }
}

fn generate_ed25519_keypair(path: &Path) -> Result<()> {
    let signing_key = super::grpc::generate_signing_key();
    super::grpc::atomic_write_secret(path, &signing_key.to_bytes())?;
    let pub_bytes = signing_key.verifying_key().to_bytes();
    // `node.key.pub`, the file a rotation replaces.
    let pub_path = path.with_extension("key.pub");
    fs::write(&pub_path, pub_bytes)
        .with_context(|| format!("write pubkey to {}", pub_path.display()))?;
    Ok(())
}

#[cfg(unix)]
fn set_dir_perms(path: &Path, mode: u32) -> Result<()> {
    use std::os::unix::fs::PermissionsExt;
    let perms = fs::Permissions::from_mode(mode);
    fs::set_permissions(path, perms)?;
    Ok(())
}

#[cfg(not(unix))]
fn set_dir_perms(_path: &Path, _mode: u32) -> Result<()> {
    Ok(())
}

#[cfg(test)]
mod policy_tests {
    //! Regression coverage for the BootstrapPolicy flag wiring. Prior to this
    //! fix, `non_interactive`, `force`, and `keep_existing` were parsed by
    //! clap into `BootstrapPolicy` but never read by the bootstrap-plan
    //! execution. Operators driving CI / config-management runs silently got
    //! the implicit-reuse default regardless of the flags they passed. These
    //! tests pin each flag's contribution to the conflict-resolution decision.
    use super::*;
    use base64::Engine;
    use std::fs;

    fn make_token(cep: &str) -> String {
        // Build a minimal JWT-shaped string whose claims segment carries the
        // `cep` claim consumed by `extract_cep_claim`. Signature segment is
        // a placeholder — bootstrap never verifies it locally.
        let header = base64::engine::general_purpose::URL_SAFE_NO_PAD.encode(b"{}");
        let claims_json = format!("{{\"cep\":\"{cep}\"}}");
        let claims =
            base64::engine::general_purpose::URL_SAFE_NO_PAD.encode(claims_json.as_bytes());
        let sig = base64::engine::general_purpose::URL_SAFE_NO_PAD.encode(b"sig");
        format!("{header}.{claims}.{sig}")
    }

    fn write_existing_key(dir: &Path, bytes: &[u8]) {
        fs::create_dir_all(dir).unwrap();
        fs::write(dir.join("node.key"), bytes).unwrap();
    }

    fn write_existing_config(dir: &Path, endpoint: &str) {
        fs::create_dir_all(dir).unwrap();
        let body = format!("spec:\n  cluster:\n    controller:\n      endpoint: \"{endpoint}\"\n");
        fs::write(dir.join("aegis-config.yaml"), body).unwrap();
    }

    fn run_with_policy(dir: &Path, policy: BootstrapPolicy, token: &str) -> Result<()> {
        let plan = BootstrapPlan::detect(Some(dir.to_path_buf()), token, &policy)?;
        // tokio runtime to drive the async fn — keep the test body
        // synchronous-flavored by blocking here.
        let rt = tokio::runtime::Builder::new_current_thread()
            .enable_all()
            .build()
            .unwrap();
        rt.block_on(run_bootstrap(plan, &policy, OutputFormat::Text, token))
            .map(|_| ())
    }

    #[test]
    fn force_replaces_only_a_key_that_cannot_be_used() {
        for (existing, kept) in [(vec![7u8; 32], true), (vec![7u8; 16], false)] {
            let tmp = tempfile::tempdir().unwrap();
            write_existing_key(tmp.path(), &existing);
            let policy = BootstrapPolicy {
                force: true,
                ..Default::default()
            };
            run_with_policy(tmp.path(), policy, &make_token("controller.example:443"))
                .expect("--force must succeed when artifacts exist");
            let after = fs::read(tmp.path().join("node.key")).unwrap();
            assert_eq!(after.len(), 32);
            assert_eq!(after == existing, kept);
        }
    }

    /// The token is written to a file of its own and moved into place, so a
    /// file that was there before never holds it.
    #[test]
    fn the_enrollment_token_is_stored_as_a_new_file() {
        let tmp = tempfile::tempdir().unwrap();
        let stored = tmp.path().join("enrollment.jwt");
        let earlier = tmp.path().join("earlier");
        fs::write(&stored, "earlier").unwrap();
        fs::hard_link(&stored, &earlier).unwrap();

        let token = make_token("controller.example:443");
        run_with_policy(tmp.path(), BootstrapPolicy::default(), &token).unwrap();
        assert_eq!(fs::read_to_string(&stored).unwrap(), token);
        assert_eq!(fs::read_to_string(&earlier).unwrap(), "earlier");
    }

    #[test]
    fn keep_existing_reuses_valid_node_key() {
        // Regression: prior code silently reused any node.key. With wiring,
        // explicit `--keep-existing` is now the path that opts into reuse —
        // and the safety check (32 bytes) must pass.
        let tmp = tempfile::tempdir().unwrap();
        let placeholder = [42u8; 32];
        write_existing_key(tmp.path(), &placeholder);
        let policy = BootstrapPolicy {
            keep_existing: true,
            ..Default::default()
        };
        run_with_policy(tmp.path(), policy, &make_token("controller.example:443"))
            .expect("--keep-existing must accept a valid 32-byte node.key");
        let after = fs::read(tmp.path().join("node.key")).unwrap();
        assert_eq!(
            after, placeholder,
            "--keep-existing must NOT modify the key"
        );
    }

    #[test]
    fn keep_existing_errors_on_unsafe_reuse() {
        // A node.key that is not 32 bytes is not a valid Ed25519 seed.
        // Reusing it would mean the daemon fails at every connect.
        // `--keep-existing` must refuse this rather than silently keep it.
        let tmp = tempfile::tempdir().unwrap();
        let truncated = [1u8; 16]; // wrong length on purpose
        write_existing_key(tmp.path(), &truncated);
        let policy = BootstrapPolicy {
            keep_existing: true,
            ..Default::default()
        };
        let err = run_with_policy(tmp.path(), policy, &make_token("controller.example:443"))
            .expect_err("--keep-existing must reject a corrupt key");
        let msg = format!("{err:#}");
        assert!(
            msg.contains("unsafe") || msg.contains("32") || msg.contains("Ed25519"),
            "error must surface the unsafe-reuse reason: {msg}"
        );
    }

    #[test]
    fn keep_existing_errors_on_controller_endpoint_mismatch() {
        // Reuse-safety: an existing aegis-config.yaml whose controller
        // endpoint does NOT match the new enrollment token's `cep` claim
        // would silently split-brain the daemon (it would connect to the
        // old cluster while the operator believed enrollment moved it).
        let tmp = tempfile::tempdir().unwrap();
        write_existing_key(tmp.path(), &[7u8; 32]);
        write_existing_config(tmp.path(), "old-controller.example:443");
        let policy = BootstrapPolicy {
            keep_existing: true,
            ..Default::default()
        };
        let err = run_with_policy(
            tmp.path(),
            policy,
            &make_token("new-controller.example:443"),
        )
        .expect_err("--keep-existing must reject a mismatched controller endpoint");
        let msg = format!("{err:#}");
        assert!(
            msg.contains("does not") && msg.contains("match") && msg.contains("endpoint"),
            "error must name the endpoint mismatch: {msg}"
        );
    }

    /// A token for `tenant` at the controller `cep`.
    fn make_token_for_tenant(cep: &str, tenant: &str) -> String {
        let encode = |part: &[u8]| base64::engine::general_purpose::URL_SAFE_NO_PAD.encode(part);
        let claims = format!("{{\"cep\":\"{cep}\",\"tid\":\"{tenant}\"}}");
        format!(
            "{}.{}.{}",
            encode(b"{}"),
            encode(claims.as_bytes()),
            encode(b"sig")
        )
    }

    const CONTROLLER: &str = "controller.example:443";
    const PRIOR_NODE_ID: &str = "7f1c2b9e-52f4-4b54-9d0c-1f6a3e1f0a11";

    /// A host with a key and the node id [`PRIOR_NODE_ID`], whose config names
    /// `tenant`. With `enrolled` it has a node token too.
    fn write_host_of_tenant(dir: &Path, tenant: &str, enrolled: bool) {
        write_existing_key(dir, &[7u8; 32]);
        let body = format!(
            "spec:\n  node:\n    id: \"{PRIOR_NODE_ID}\"\n  cluster:\n    controller:\n      endpoint: \"{CONTROLLER}\"\n    edge:\n      tenant_id: \"{tenant}\"\n"
        );
        fs::write(dir.join("aegis-config.yaml"), body).unwrap();
        if enrolled {
            fs::write(dir.join("node.token"), "token").unwrap();
        }
    }

    /// A node id and a key belong to one tenant, so a host is not kept as it
    /// is for a token of another tenant.
    #[test]
    fn keep_existing_errors_when_the_token_names_another_tenant() {
        for enrolled in [true, false] {
            let tmp = tempfile::tempdir().unwrap();
            let dir = tmp.path();
            write_host_of_tenant(dir, "tenant-a", enrolled);
            let before = fs::read(dir.join("aegis-config.yaml")).unwrap();
            let policy = BootstrapPolicy {
                keep_existing: true,
                ..Default::default()
            };
            let token = make_token_for_tenant(CONTROLLER, "tenant-b");
            let err = run_with_policy(dir, policy, &token).expect_err("another tenant");
            let msg = format!("{err:#}");
            assert!(
                msg.contains("tenant-a") && msg.contains("tenant-b") && msg.contains("--force"),
                "{msg}"
            );
            assert_eq!(fs::read(dir.join("aegis-config.yaml")).unwrap(), before);
            assert_eq!(fs::read(dir.join("node.key")).unwrap(), [7u8; 32]);
            assert!(!dir.join("enrollment.jwt").exists(), "the token was stored");
        }
    }

    #[test]
    fn keep_existing_keeps_a_host_for_a_token_of_its_own_tenant() {
        let tmp = tempfile::tempdir().unwrap();
        let dir = tmp.path();
        write_host_of_tenant(dir, "tenant-a", true);
        let before = fs::read(dir.join("aegis-config.yaml")).unwrap();
        let policy = BootstrapPolicy {
            keep_existing: true,
            ..Default::default()
        };
        let token = make_token_for_tenant(CONTROLLER, "tenant-a");
        run_with_policy(dir, policy, &token).expect("its own tenant");
        assert_eq!(fs::read(dir.join("aegis-config.yaml")).unwrap(), before);
    }

    /// `--force` enrolls the host in the other tenant. Until the controller has
    /// answered, the host keeps the key and the config it has.
    #[test]
    fn force_into_another_tenant_replaces_nothing_before_the_controller_answers() {
        for enrolled in [true, false] {
            let tmp = tempfile::tempdir().unwrap();
            let dir = tmp.path();
            write_host_of_tenant(dir, "tenant-a", enrolled);
            let before = fs::read(dir.join("aegis-config.yaml")).unwrap();
            let policy = BootstrapPolicy {
                force: true,
                ..Default::default()
            };
            let token = make_token_for_tenant(CONTROLLER, "tenant-b");
            run_with_policy(dir, policy, &token).expect("--force enrolls it there");
            assert_eq!(fs::read(dir.join("aegis-config.yaml")).unwrap(), before);
            assert_eq!(fs::read(dir.join("node.key")).unwrap(), [7u8; 32]);
            assert_eq!(
                fs::read_to_string(dir.join("enrollment.jwt")).unwrap(),
                token
            );
        }
    }

    #[test]
    fn non_interactive_without_force_or_keep_errors_on_conflict() {
        // Regression: prior code silently reused. With wiring,
        // `--non-interactive` (without `--force` or `--keep-existing`) must
        // error rather than silently picking a side.
        let tmp = tempfile::tempdir().unwrap();
        write_existing_key(tmp.path(), &[0u8; 32]);
        fs::write(tmp.path().join("node.token"), "token").unwrap();
        let policy = BootstrapPolicy {
            non_interactive: true,
            ..Default::default()
        };
        let err = run_with_policy(tmp.path(), policy, &make_token("controller.example:443"))
            .expect_err("--non-interactive must refuse to silently resolve a conflict");
        let msg = format!("{err:#}");
        assert!(
            msg.contains("non-interactive")
                || msg.contains("--force")
                || msg.contains("--keep-existing"),
            "error must guide the operator to a flag: {msg}"
        );
    }

    #[test]
    fn no_flags_errors_on_conflict_until_interactive_tui_lands() {
        // With no flags set at all, the implicit default is conservative:
        // refuse to silently overwrite or reuse. This will change once the
        // interactive TUI is implemented (see TODO(adr-117) in resolve_conflict).
        let tmp = tempfile::tempdir().unwrap();
        write_existing_key(tmp.path(), &[0u8; 32]);
        fs::write(tmp.path().join("node.token"), "token").unwrap();
        let policy = BootstrapPolicy::default();
        let err = run_with_policy(tmp.path(), policy, &make_token("controller.example:443"))
            .expect_err("default policy must refuse silent conflict resolution");
        let msg = format!("{err:#}");
        assert!(
            msg.contains("interactive")
                || msg.contains("--force")
                || msg.contains("--keep-existing"),
            "default-flag error must mention available flags: {msg}"
        );
    }

    #[test]
    fn fresh_state_dir_succeeds_with_default_policy() {
        // Sanity: when there is NO conflict, the default policy must still
        // succeed. The flags only kick in when an artifact exists on disk.
        let tmp = tempfile::tempdir().unwrap();
        let policy = BootstrapPolicy::default();
        run_with_policy(tmp.path(), policy, &make_token("controller.example:443"))
            .expect("fresh state_dir must bootstrap with default policy");
        // Generated artifacts must be present.
        assert!(tmp.path().join("node.key").exists());
        assert!(tmp.path().join("aegis-config.yaml").exists());
    }
}

#[cfg(test)]
mod default_context_tests {
    //! ADR-157: a freshly enrolled edge is deny by default.

    fn contexts(template: &str) -> Vec<(String, Vec<String>)> {
        let rendered = [
            "NODE_ID",
            "CONTROLLER_ENDPOINT",
            "OS",
            "ARCH",
            "LOCAL_TOOLS",
            "MOUNT_POINTS",
        ]
        .iter()
        .fold(template.to_string(), |t, key| {
            t.replace(&format!("{{{{{key}}}}}"), "x")
        });
        let doc: serde_yaml::Value = serde_yaml::from_str(&rendered).expect("template parses");
        doc["spec"]["security_contexts"]
            .as_sequence()
            .expect("security_contexts")
            .iter()
            .map(|c| {
                (
                    c["name"].as_str().unwrap().to_string(),
                    c["capabilities"]
                        .as_sequence()
                        .unwrap()
                        .iter()
                        .map(|cap| cap["tool_pattern"].as_str().unwrap().to_string())
                        .collect(),
                )
            })
            .collect()
    }

    /// `mount_points` is what the host reports. The limit on the paths a tool
    /// may touch is `path_allowlist`, and the template names it.
    #[test]
    fn the_template_points_at_path_allowlist_to_limit_paths() {
        let template = include_str!("../../../templates/edge-config-with-examples.yaml");
        let (above, _) = template
            .split_once("mount_points: {{MOUNT_POINTS}}")
            .unwrap();
        let (_, comment) = above.split_once("local_tools: {{LOCAL_TOOLS}}").unwrap();
        assert!(comment.contains("path_allowlist"), "{comment}");
        assert!(comment.contains("does not run `fs.*`"), "{comment}");
        assert!(!comment.contains("MUST tighten"), "{comment}");
        // `Capability::allows` checks the list on `fs.*` calls only.
        assert!(comment.contains("`fs.*`"), "{comment}");
        assert!(comment.contains("`cmd.run`"), "{comment}");
    }

    /// The daemon warns at each start of a key that nothing reads, so the
    /// configuration an edge is given holds none.
    #[test]
    fn an_enrolled_edges_configuration_holds_no_key_that_nothing_reads() {
        use aegis_orchestrator_core::domain::node_config::NodeConfigManifest;

        let dir = tempfile::tempdir().unwrap();
        for minimal in [true, false] {
            let path = dir.path().join(format!("minimal-{minimal}.yaml"));
            super::write_config(&path, "controller.example:443", "node-1", minimal).unwrap();
            let yaml = std::fs::read_to_string(&path).unwrap();
            let unread = NodeConfigManifest::unread_keys(&yaml)
                .unwrap_or_else(|e| panic!("minimal {minimal}: {e}\n{yaml}"));
            assert!(unread.is_empty(), "minimal {minimal}: {unread:?}");
        }
    }

    #[test]
    fn every_tier_has_a_context_that_allows_only_host_facts() {
        for (name, template) in [
            (
                "minimal",
                include_str!("../../../templates/edge-config-minimal.yaml"),
            ),
            (
                "examples",
                include_str!("../../../templates/edge-config-with-examples.yaml"),
            ),
        ] {
            let got = contexts(template);
            let names: Vec<&str> = got.iter().map(|(n, _)| n.as_str()).collect();
            assert_eq!(
                names,
                ["zaru-free", "zaru-pro", "zaru-business", "zaru-enterprise"],
                "{name}: every tier a dispatch can name has a context"
            );
            for (ctx, patterns) in &got {
                assert_eq!(
                    patterns,
                    &["host.facts"],
                    "{name}/{ctx} grants only host.facts"
                );
            }
        }
    }
}
