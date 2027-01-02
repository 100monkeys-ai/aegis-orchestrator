// Copyright (c) 2026 100monkeys.ai
// SPDX-License-Identifier: AGPL-3.0
//! What `aegis task` and `aegis workflow executions` share of archived runs:
//! archiving one, bringing it back, and the list of them.

use aegis_orchestrator_core::domain::run_archive::RunKind;
use anyhow::Result;
use colored::Colorize;
use serde::Serialize;
use uuid::Uuid;

use crate::daemon::client::ArchivedRunInfo;
use crate::daemon::DaemonClient;
use crate::output::{render_serialized, OutputFormat};

#[derive(Serialize)]
struct ArchiveOutput {
    execution_id: Uuid,
    archived: bool,
    /// `false`: it was so already.
    changed: bool,
}

#[derive(Serialize)]
struct ArchivedRunsOutput {
    count: usize,
    runs: Vec<ArchivedRunInfo>,
}

pub(super) async fn set_archived(
    client: &DaemonClient,
    kind: RunKind,
    execution_id: Uuid,
    archived: bool,
    output_format: OutputFormat,
) -> Result<()> {
    let changed = client
        .set_run_archived(kind, execution_id, archived)
        .await?;
    if output_format.is_structured() {
        return render_serialized(
            output_format,
            &ArchiveOutput {
                execution_id,
                archived,
                changed,
            },
        );
    }
    let said = match (archived, changed) {
        (true, true) => "archived. Its record and its log stay readable by its id",
        (true, false) => "was archived already",
        (false, true) => "is back in the lists",
        (false, false) => "was not archived",
    };
    println!("{}", format!("✓ Execution {execution_id} {said}").green());
    Ok(())
}

pub(super) async fn list_archived(
    client: &DaemonClient,
    kind: RunKind,
    limit: usize,
    output_format: OutputFormat,
) -> Result<()> {
    let runs = client.list_archived_runs(kind, limit).await?;
    if output_format.is_structured() {
        return render_serialized(
            output_format,
            &ArchivedRunsOutput {
                count: runs.len(),
                runs,
            },
        );
    }
    if runs.is_empty() {
        println!("{}", "No archived runs found".yellow());
        return Ok(());
    }
    println!("{} archived runs:", runs.len());
    for run in runs {
        println!(
            "  {} - {} - archived {} by {}",
            run.execution_id,
            run.status,
            run.archived_at,
            run.archived_by.as_deref().unwrap_or("nobody known")
        );
    }
    Ok(())
}
