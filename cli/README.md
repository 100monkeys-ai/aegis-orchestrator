# aegis-orchestrator

[![Crates.io](https://img.shields.io/crates/v/aegis-orchestrator.svg)](https://crates.io/crates/aegis-orchestrator)
[![Docs.rs](https://docs.rs/aegis-orchestrator/badge.svg)](https://docs.rs/aegis-orchestrator)
[![License: AGPL-3.0](https://img.shields.io/badge/license-AGPL%203.0-blue.svg)](https://www.gnu.org/licenses/agpl-3.0)
[![Documentation](https://img.shields.io/badge/docs-docs.100monkeys.ai-brightgreen.svg)](https://docs.100monkeys.ai)

The `aegis` CLI and daemon binary for the [100monkeys.ai AEGIS](https://docs.100monkeys.ai) platform — a secure, serverless runtime for autonomous AI agents.
For the complete command reference, use [the canonical docs](https://docs.100monkeys.ai/docs/reference/cli).

## Install

```bash
cargo install aegis-orchestrator
```

Or build from source:

```bash
git clone https://github.com/100monkeys-ai/aegis-orchestrator
cd aegis-orchestrator
cargo build --release -p aegis-orchestrator
```

## Quick Start

```bash
# 1. Start the daemon
aegis daemon start

# 2. Deploy an agent
aegis agent deploy agent.yaml

# 3. Run a task
aegis task execute my-agent --input "Summarise the README"

# 4. Use machine-readable output for automation
aegis --output json agent list
aegis --output yaml workflow describe my-workflow

# 5. Stream logs
aegis agent logs my-agent

# 6. Stop the daemon
aegis daemon stop
```

## Output Formats

Scriptable commands support a global `--output <text|table|json|yaml>` flag.
Use `json` or `yaml` for automation, and keep the default text/table output for operator workflows.

Examples:

```bash
aegis --output json daemon status
aegis --output json task list
aegis --output yaml config show
```

Streaming and interactive commands remain text-only in this pass, including:
`aegis init`, `aegis up`, `aegis down`, `aegis restart`, `aegis uninstall`,
`aegis task logs`, `aegis agent logs`, and `aegis workflow logs`.

`aegis config generate` now uses `--out <path>` for the destination file:

```bash
aegis config generate --out ./aegis-config.yaml
```

## Command Surface

Implemented top-level commands: `daemon`, `task`, `node`, `config`, `agent`, `workflow`, `update`, `init`, `down`, `up`, `restart`, `status`, `uninstall`.

`aegis node leave` currently exists in the CLI surface, but it returns the baseline-protocol error and should not be documented as a working workflow.

Use the docs reference for current subcommands, flags, and behavior.

### Debug Logging

```bash
# Enable verbose structured logs (includes bootstrap.py stdout/stderr)
RUST_LOG=debug aegis daemon start

# Or via config (aegis-config.yaml)
spec:
  observability:
    logging:
      level: debug   # trace | debug | info | warn | error
```

## Configuration

The daemon is configured via `aegis-config.yaml` in the working directory:

```yaml
apiVersion: 100monkeys.ai/v1
kind: NodeConfig
metadata:
  name: my-node
spec:
  node:
    id: my-node-001
    type: edge
  max_execution_list_limit: 1000
  llm_providers:
    - name: local
      type: ollama
      endpoint: http://localhost:11434
      enabled: true
      models:
        - alias: default
          model: phi3:mini
          capabilities: [code, reasoning]
  llm_selection:
    strategy: prefer-local
    default_provider: local
  platform: # required: the listener the temporal worker reports run events to
    port: 50057
    ca_key:
      source: file # made on the first start
      path: /var/lib/aegis/platform-ca.key
    first_certificates:
      source: volumes
      services:
        temporal-worker: /var/lib/aegis/platform/temporal-worker
  temporal:
    address: temporal:7233
    namespace: default
    task_queue: aegis-agents
    max_connection_retries: 30
```

See the [Node Config Reference](https://docs.100monkeys.ai/docs/reference/node-config) for all fields.

## A detailed plan or apply

`plan` and `apply` of `aegis host-state` and `aegis provider-state` take
`--verbose`, which asks the server for its detailed report
(`verbosity: detailed`):

```bash
aegis --output json host-state plan core --verbose
```

The command first asks the server whether the tool takes `verbosity`. If it
does not yet, nothing is planned or applied, no approval is requested, and the
command says to run it again without `--verbose`. Use `--output json` to see
the whole report: the text output keeps to its short lines.

## Managed hosts: hubs and spokes

A hub is an edge daemon whose configuration declares the `ssh-hub`
capability. It reaches its spokes over SSH, with a pinned host key and a
private key read from the tenant's host-state secrets for each run. Through a
hub, the controller applies host state on spokes, replaces their edge daemons
(`POST /v1/edge/daemon-releases`), and bootstraps new hosts
(`POST /v1/edge/spokes/{id}/bootstrap`). A daemon is never replaced by its
own hub.

A host bootstrapped with `"ssh_hub": true` comes up as a hub: its
configuration declares `ssh-hub`, and its `host-admin` security context
allows `host.*`, `cmd.run` and `ssh.*`. A host bootstrapped without that
option gets `host.*` and `cmd.run` only. Each release reconciles the context
with the configuration, so a hub stays a hub.

### The first hub: one manual step

No hub exists yet to bootstrap the first one, so declare it by hand, once, as
root on an enrolled edge host:

```bash
sudo /usr/local/bin/aegis edge install-host --ssh-hub < /dev/null
```

This sets `spec.cluster.edge.capabilities.ssh_hub: true` in
`/var/lib/aegis-edge/state/aegis-config.yaml`, adds `ssh.*` to its
`host-admin` context, and restarts `aegis-edge.service`. After that, every
host is installed, released and bootstrapped through a hub, with no manual
step.

### Hub rings: hubs that heal their own ring

A tenant may declare an ordered **hub ring** over its hubs
(`POST /v1/edge/rings` with `name`, `members` in ring order, and optional
`grace_seconds` and `hold_seconds`, default 120 and 600). Each member is
reached by the member before it, the first by the last.

- **Trust first.** A ring is declared only when every member is already a
  spoke of every other member's hub: one spoke entry per (hub, member), each
  with `daemon` set to the member, its pinned host key, and the hub's key path.
  Authorize each hub's public key on every member with a `HostState`. Healing
  only chooses among these entries; it never pins or adds a key.
- **Healing.** A member whose hub has been down past the grace is reached by
  its nearest live predecessor; when the declared hub has been back past the
  hold, it reaches the member again. No member is ever its own hub.
- **Evidence.** `GET /v1/edge/rings/{id}` shows each member's live state and
  the hub that reaches it now; `GET /v1/edge/rings/{id}/moves` lists every
  re-home and restore, each sealed in the ring's digest chain and written to
  the audit log.
- **Releases and bootstraps** of a ring member go through the hub that reaches
  it now. A release over a target replaces live daemons and lists the others
  as skipped; name a host alone to release it while its daemon is down.

## Documentation

| Resource | Link |
| --- | --- |
| Getting Started | [docs.100monkeys.ai/docs/getting-started](https://docs.100monkeys.ai/docs/getting-started) |
| CLI Reference | [docs.100monkeys.ai/docs/reference/cli](https://docs.100monkeys.ai/docs/reference/cli) |
| Node Config Reference | [docs.100monkeys.ai/docs/reference/node-config](https://docs.100monkeys.ai/docs/reference/node-config) |
| Agent Manifest Reference | [docs.100monkeys.ai/docs/reference/agent-manifest](https://docs.100monkeys.ai/docs/reference/agent-manifest) |
| Deploying Agents | [docs.100monkeys.ai/docs/agents/deploying-agents](https://docs.100monkeys.ai/docs/agents/deploying-agents) |
| Docker Deployment | [docs.100monkeys.ai/docs/deployment/docker](https://docs.100monkeys.ai/docs/deployment/docker) |
| Firecracker Deployment | [docs.100monkeys.ai/docs/deployment/firecracker](https://docs.100monkeys.ai/docs/deployment/firecracker) |
| Local Testing | [docs.100monkeys.ai/docs/agents/local-testing](https://docs.100monkeys.ai/docs/agents/local-testing) |

## Related Crates

| Crate | Description |
| --- | --- |
| [`aegis-orchestrator-core`](https://crates.io/crates/aegis-orchestrator-core) | Domain logic and runtime primitives |
| [`aegis-orchestrator-swarm`](https://crates.io/crates/aegis-orchestrator-swarm) | Swarm coordination |
| [`aegis-orchestrator-sdk`](https://crates.io/crates/aegis-orchestrator-sdk) | Rust SDK for agent authors |

## License

Copyright © 2026 100monkeys AI, Inc.

Licensed under the [GNU Affero General Public License v3.0](https://www.gnu.org/licenses/agpl-3.0) (AGPL-3.0).
