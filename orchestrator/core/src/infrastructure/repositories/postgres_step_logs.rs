// Copyright (c) 2026 100monkeys.ai
// SPDX-License-Identifier: AGPL-3.0
//! Where the tries of runs' steps and their logs are kept (AEGIS ADR-050 E5;
//! zaru ITEM-2054): in PostgreSQL (migration 137), or in memory on a node
//! without a database, where a restart forgets them.

use crate::domain::repository::RepositoryError;
use crate::domain::step_log::{
    Begun, LogBatch, LogPiece, LogStream, NewTry, Server, StepLogs, StepPhase, TryRecord,
    KEPT_DAYS, KEPT_FIRST, KEPT_LAST, KEPT_PIECES_EACH_END, PIECE,
};
use crate::domain::tenant::TenantId;
use async_trait::async_trait;
use chrono::{DateTime, Duration, Utc};
use sqlx::postgres::{PgPool, PgRow};
use sqlx::Row;
use uuid::Uuid;

/// Why a try that nobody ended was closed when the step began again.
const LEFT_OPEN: &str = "This try was cut off, most likely by a restart of its server. The step \
                         was started again.";

/// The most pieces one read answers.
const MOST_PIECES: i64 = 4096;

fn end_of(piece: &LogPiece) -> u64 {
    piece.at + piece.text.len() as u64
}

/// Whether `piece` is in the middle of a log of `written` bytes, which is not
/// kept.
fn in_the_middle(piece: &LogPiece, written: u64) -> bool {
    piece.at >= KEPT_FIRST && end_of(piece) + KEPT_LAST <= written
}

// ─── PostgreSQL ───────────────────────────────────────────────────────────────

pub struct PostgresStepLogs {
    pool: PgPool,
}

impl PostgresStepLogs {
    pub fn new(pool: PgPool) -> Self {
        Self { pool }
    }
}

const TRY_COLUMNS: &str = "id, state_name, step_name, visit, attempt, phase, phase_since, \
     server_id, server_name, container_id, image, cpu_millis, memory, accepted_at, started_at, \
     ended_at, exit_code, error, written, left_out, output_expired";

fn unreadable(what: &str, value: &str) -> RepositoryError {
    RepositoryError::Serialization(format!("a step's log has the unknown {what} '{value}'"))
}

fn try_of(row: &PgRow) -> Result<TryRecord, RepositoryError> {
    let phase: String = row.try_get("phase")?;
    Ok(TryRecord {
        log: row.try_get("id")?,
        state_name: row.try_get("state_name")?,
        step_name: row.try_get("step_name")?,
        visit: row.try_get::<i32, _>("visit")? as u32,
        attempt: row.try_get::<i32, _>("attempt")? as u32,
        phase: StepPhase::parse(&phase).ok_or_else(|| unreadable("phase", &phase))?,
        phase_since: row.try_get("phase_since")?,
        server: Server {
            id: row.try_get("server_id")?,
            name: row.try_get("server_name")?,
        },
        container_id: row.try_get("container_id")?,
        image: row.try_get("image")?,
        cpu_millis: row
            .try_get::<Option<i32>, _>("cpu_millis")?
            .map(|millis| millis as u32),
        memory: row.try_get("memory")?,
        accepted_at: row.try_get("accepted_at")?,
        started_at: row.try_get("started_at")?,
        ended_at: row.try_get("ended_at")?,
        exit_code: row.try_get("exit_code")?,
        error: row.try_get("error")?,
        written: row.try_get::<i64, _>("written")? as u64,
        left_out: row.try_get::<i64, _>("left_out")? as u64,
        expired: row.try_get("output_expired")?,
    })
}

fn piece_of(row: &PgRow) -> Result<LogPiece, RepositoryError> {
    let stream: String = row.try_get("stream")?;
    Ok(LogPiece {
        at: row.try_get::<i64, _>("at")? as u64,
        stream: LogStream::parse(&stream).ok_or_else(|| unreadable("stream", &stream))?,
        time: row.try_get("printed_at")?,
        text: row.try_get("text")?,
    })
}

#[async_trait]
impl StepLogs for PostgresStepLogs {
    async fn begin(&self, new: &NewTry) -> Result<Begun, RepositoryError> {
        let mut tx = self.pool.begin().await?;
        // Two tries of one step never take the same number.
        sqlx::query("SELECT pg_advisory_xact_lock(hashtextextended($1, 0))")
            .bind(format!(
                "step-log:{}:{}:{}",
                new.execution_id, new.state_name, new.step_name
            ))
            .execute(&mut *tx)
            .await?;
        if new.taken_over {
            let open = sqlx::query(
                "SELECT id, visit, attempt, written, stdout_told, stderr_told \
                 FROM workflow_step_tries \
                 WHERE execution_id = $1 AND state_name = $2 AND step_name = $3 \
                   AND call = $4 AND tenant_id = $5 AND ended_at IS NULL \
                 ORDER BY accepted_at DESC LIMIT 1",
            )
            .bind(new.execution_id)
            .bind(&new.state_name)
            .bind(&new.step_name)
            .bind(&new.call)
            .bind(new.tenant_id.as_str())
            .fetch_optional(&mut *tx)
            .await?;
            if let Some(row) = open {
                let begun = Begun {
                    log: row.try_get("id")?,
                    visit: row.try_get::<i32, _>("visit")? as u32,
                    attempt: row.try_get::<i32, _>("attempt")? as u32,
                    written: row.try_get::<i64, _>("written")? as u64,
                    stdout: row.try_get::<i64, _>("stdout_told")? as u64,
                    stderr: row.try_get::<i64, _>("stderr_told")? as u64,
                };
                tx.commit().await?;
                return Ok(begun);
            }
        }
        sqlx::query(
            "UPDATE workflow_step_tries SET ended_at = now(), error = $4 \
             WHERE execution_id = $1 AND state_name = $2 AND step_name = $3 \
               AND tenant_id = $5 AND ended_at IS NULL",
        )
        .bind(new.execution_id)
        .bind(&new.state_name)
        .bind(&new.step_name)
        .bind(LEFT_OPEN)
        .bind(new.tenant_id.as_str())
        .execute(&mut *tx)
        .await?;
        // The worker tells that it enters a state before it asks for its step.
        let visit: i32 = sqlx::query_scalar(
            "SELECT GREATEST(1, count(*))::int FROM execution_events \
             WHERE execution_id = $1 AND event_type = 'WorkflowStateEntered' \
               AND event_payload->>'state_name' = $2",
        )
        .bind(new.execution_id)
        .bind(&new.state_name)
        .fetch_one(&mut *tx)
        .await?;
        let log = Uuid::new_v4();
        let attempt: i32 = sqlx::query_scalar(
            "INSERT INTO workflow_step_tries \
                 (id, execution_id, tenant_id, state_name, step_name, visit, attempt, call, \
                  phase, server_id, server_name, image, cpu_millis, memory) \
             SELECT $1, $2, $3, $4, $5, $6, COALESCE(max(attempt), 0) + 1, $7, \
                  $8, $9, $10, $11, $12, $13 \
             FROM workflow_step_tries \
             WHERE execution_id = $2 AND state_name = $4 AND step_name = $5 AND visit = $6 \
             RETURNING attempt",
        )
        .bind(log)
        .bind(new.execution_id)
        .bind(new.tenant_id.as_str())
        .bind(&new.state_name)
        .bind(&new.step_name)
        .bind(visit)
        .bind(&new.call)
        .bind(StepPhase::Preparing.as_str())
        .bind(&new.server.id)
        .bind(&new.server.name)
        .bind(&new.image)
        .bind(new.cpu_millis.map(|millis| millis as i32))
        .bind(&new.memory)
        .fetch_one(&mut *tx)
        .await?;
        tx.commit().await?;
        Ok(Begun {
            log,
            visit: visit as u32,
            attempt: attempt as u32,
            written: 0,
            stdout: 0,
            stderr: 0,
        })
    }

    async fn write(&self, log: Uuid, batch: &LogBatch) -> Result<bool, RepositoryError> {
        let mut tx = self.pool.begin().await?;
        let before: Option<i64> = sqlx::query_scalar(
            "SELECT written FROM workflow_step_tries WHERE id = $1 AND ended_at IS NULL FOR UPDATE",
        )
        .bind(log)
        .fetch_optional(&mut *tx)
        .await?;
        let Some(before) = before else {
            return Ok(false);
        };
        let written = before.max(batch.written as i64);
        let mut left_out = written - before;
        if !batch.pieces.is_empty() {
            let pieces = &batch.pieces;
            let added: Vec<i32> = sqlx::query_scalar(
                "INSERT INTO workflow_step_output (log_id, at, stream, bytes, text, printed_at) \
                 SELECT $1, p.at, p.stream, octet_length(p.text), p.text, p.printed_at \
                 FROM unnest($2::bigint[], $3::text[], $4::text[], $5::timestamptz[]) \
                      AS p(at, stream, text, printed_at) \
                 ON CONFLICT (log_id, at) DO NOTHING RETURNING bytes",
            )
            .bind(log)
            .bind(pieces.iter().map(|p| p.at as i64).collect::<Vec<_>>())
            .bind(pieces.iter().map(|p| p.stream.as_str()).collect::<Vec<_>>())
            .bind(pieces.iter().map(|p| p.text.as_str()).collect::<Vec<_>>())
            .bind(pieces.iter().map(|p| p.time).collect::<Vec<_>>())
            .fetch_all(&mut *tx)
            .await?;
            left_out -= added.into_iter().map(i64::from).sum::<i64>();
        }
        if written as u64 > KEPT_FIRST + KEPT_LAST {
            let removed: Vec<i32> = sqlx::query_scalar(
                "DELETE FROM workflow_step_output \
                 WHERE log_id = $1 AND at >= $2 AND at + bytes <= $3 RETURNING bytes",
            )
            .bind(log)
            .bind(KEPT_FIRST as i64)
            .bind(written - KEPT_LAST as i64)
            .fetch_all(&mut *tx)
            .await?;
            left_out += removed.into_iter().map(i64::from).sum::<i64>();
        }
        // No piece is empty, so a shorter log has fewer pieces than are kept.
        if written > 2 * KEPT_PIECES_EACH_END as i64 {
            // Between the last piece of the beginning and the first of the
            // end. While there are fewer, one of them is NULL or they are the
            // wrong way round, and nothing is removed.
            let removed: Vec<i32> = sqlx::query_scalar(
                "DELETE FROM workflow_step_output \
                 WHERE log_id = $1 \
                   AND at > (SELECT at FROM workflow_step_output WHERE log_id = $1 \
                             ORDER BY at LIMIT 1 OFFSET $2) \
                   AND at < (SELECT at FROM workflow_step_output WHERE log_id = $1 \
                             ORDER BY at DESC LIMIT 1 OFFSET $2) \
                 RETURNING bytes",
            )
            .bind(log)
            .bind(KEPT_PIECES_EACH_END as i64 - 1)
            .fetch_all(&mut *tx)
            .await?;
            left_out += removed.into_iter().map(i64::from).sum::<i64>();
        }
        let end = batch.end.as_ref();
        sqlx::query(
            "UPDATE workflow_step_tries SET \
                 written = $2, left_out = left_out + $3, \
                 stdout_told = GREATEST(stdout_told, $4), \
                 stderr_told = GREATEST(stderr_told, $5), \
                 phase = COALESCE($6, phase), phase_since = COALESCE($7, phase_since), \
                 container_id = COALESCE($8, container_id), \
                 started_at = COALESCE(started_at, $9), \
                 ended_at = $10, exit_code = $11, error = $12 \
             WHERE id = $1",
        )
        .bind(log)
        .bind(written)
        .bind(left_out)
        .bind(batch.stdout as i64)
        .bind(batch.stderr as i64)
        .bind(batch.phase.map(|(phase, _)| phase.as_str()))
        .bind(batch.phase.map(|(_, since)| since))
        .bind(batch.container.as_ref().map(|(id, _)| id.as_str()))
        .bind(batch.container.as_ref().map(|(_, since)| *since))
        .bind(end.map(|end| end.at))
        .bind(end.and_then(|end| end.exit_code))
        .bind(end.and_then(|end| end.error.as_deref()))
        .execute(&mut *tx)
        .await?;
        tx.commit().await?;
        Ok(true)
    }

    async fn tries_of(
        &self,
        tenant: &TenantId,
        execution: Uuid,
    ) -> Result<Vec<TryRecord>, RepositoryError> {
        sqlx::query(&format!(
            "SELECT {TRY_COLUMNS} FROM workflow_step_tries \
             WHERE execution_id = $1 AND tenant_id = $2 \
             ORDER BY accepted_at, visit, attempt"
        ))
        .bind(execution)
        .bind(tenant.as_str())
        .fetch_all(&self.pool)
        .await?
        .iter()
        .map(try_of)
        .collect()
    }

    async fn find(
        &self,
        tenant: &TenantId,
        execution: Uuid,
        log: Uuid,
    ) -> Result<Option<TryRecord>, RepositoryError> {
        sqlx::query(&format!(
            "SELECT {TRY_COLUMNS} FROM workflow_step_tries \
             WHERE id = $1 AND execution_id = $2 AND tenant_id = $3"
        ))
        .bind(log)
        .bind(execution)
        .bind(tenant.as_str())
        .fetch_optional(&self.pool)
        .await?
        .as_ref()
        .map(try_of)
        .transpose()
    }

    async fn pieces(
        &self,
        log: Uuid,
        from: u64,
        most: usize,
    ) -> Result<Vec<LogPiece>, RepositoryError> {
        // No piece is longer than PIECE, so one that holds `from` begins
        // less than that before it.
        let rows = sqlx::query(
            "SELECT at, stream, text, printed_at FROM ( \
                 SELECT at, stream, text, printed_at, \
                        sum(bytes) OVER (ORDER BY at) - bytes AS before \
                 FROM ( \
                     SELECT at, stream, text, printed_at, bytes FROM workflow_step_output \
                     WHERE log_id = $1 AND at > $2 AND at + bytes > $3 \
                     ORDER BY at LIMIT $4 \
                 ) near \
             ) counted WHERE before < $5 ORDER BY at",
        )
        .bind(log)
        .bind(from as i64 - PIECE as i64)
        .bind(from as i64)
        .bind(MOST_PIECES)
        .bind(most.max(1) as i64)
        .fetch_all(&self.pool)
        .await?;
        rows.iter().map(piece_of).collect()
    }

    async fn sweep(&self, now: DateTime<Utc>) -> Result<u64, RepositoryError> {
        let mut tx = self.pool.begin().await?;
        let old: Vec<Uuid> = sqlx::query_scalar(
            "UPDATE workflow_step_tries t SET output_expired = true \
             WHERE NOT t.output_expired AND ( \
                 COALESCE(t.ended_at, t.accepted_at) < $1 \
                 OR (t.accepted_at < $2 AND NOT EXISTS ( \
                     SELECT 1 FROM workflow_executions w WHERE w.id = t.execution_id))) \
             RETURNING t.id",
        )
        .bind(now - Duration::days(KEPT_DAYS))
        .bind(now - Duration::days(1))
        .fetch_all(&mut *tx)
        .await?;
        sqlx::query("DELETE FROM workflow_step_output WHERE log_id = ANY($1)")
            .bind(&old)
            .execute(&mut *tx)
            .await?;
        // The try itself says how a step of a run went for as long as there
        // is that run.
        sqlx::query(
            "DELETE FROM workflow_step_tries t \
             WHERE t.accepted_at < $1 AND NOT EXISTS ( \
                 SELECT 1 FROM workflow_executions w WHERE w.id = t.execution_id)",
        )
        .bind(now - Duration::days(2 * KEPT_DAYS))
        .execute(&mut *tx)
        .await?;
        tx.commit().await?;
        Ok(old.len() as u64)
    }
}

// ─── In memory ────────────────────────────────────────────────────────────────

struct Held {
    execution: Uuid,
    tenant: TenantId,
    call: Option<String>,
    stdout: u64,
    stderr: u64,
    record: TryRecord,
    pieces: Vec<LogPiece>,
}

/// The tries of a node without a database. It reads no event of a run, so
/// every visit of a state is its first.
#[derive(Default)]
pub struct InMemoryStepLogs {
    tries: parking_lot::Mutex<Vec<Held>>,
}

#[async_trait]
impl StepLogs for InMemoryStepLogs {
    async fn begin(&self, new: &NewTry) -> Result<Begun, RepositoryError> {
        let mut tries = self.tries.lock();
        let now = Utc::now();
        let mut attempt = 1;
        for held in tries.iter_mut().filter(|held| {
            held.execution == new.execution_id
                && held.record.state_name == new.state_name
                && held.record.step_name == new.step_name
        }) {
            if held.tenant == new.tenant_id && held.record.ended_at.is_none() {
                if new.taken_over && held.call == new.call {
                    return Ok(Begun {
                        log: held.record.log,
                        visit: held.record.visit,
                        attempt: held.record.attempt,
                        written: held.record.written,
                        stdout: held.stdout,
                        stderr: held.stderr,
                    });
                }
                held.record.ended_at = Some(now);
                held.record.error = Some(LEFT_OPEN.to_string());
            }
            attempt = held.record.attempt + 1;
        }
        let log = Uuid::new_v4();
        tries.push(Held {
            execution: new.execution_id,
            tenant: new.tenant_id.clone(),
            call: new.call.clone(),
            stdout: 0,
            stderr: 0,
            record: TryRecord {
                log,
                state_name: new.state_name.clone(),
                step_name: new.step_name.clone(),
                visit: 1,
                attempt,
                phase: StepPhase::Preparing,
                phase_since: now,
                server: new.server.clone(),
                container_id: None,
                image: new.image.clone(),
                cpu_millis: new.cpu_millis,
                memory: new.memory.clone(),
                accepted_at: now,
                started_at: None,
                ended_at: None,
                exit_code: None,
                error: None,
                written: 0,
                left_out: 0,
                expired: false,
            },
            pieces: Vec::new(),
        });
        Ok(Begun {
            log,
            visit: 1,
            attempt,
            written: 0,
            stdout: 0,
            stderr: 0,
        })
    }

    async fn write(&self, log: Uuid, batch: &LogBatch) -> Result<bool, RepositoryError> {
        let mut tries = self.tries.lock();
        let Some(held) = tries
            .iter_mut()
            .find(|held| held.record.log == log && held.record.ended_at.is_none())
        else {
            return Ok(false);
        };
        let written = held.record.written.max(batch.written);
        for piece in &batch.pieces {
            if let Err(place) = held.pieces.binary_search_by_key(&piece.at, |p| p.at) {
                held.pieces.insert(place, piece.clone());
            }
        }
        held.pieces.retain(|piece| !in_the_middle(piece, written));
        let end = held.pieces.len().saturating_sub(KEPT_PIECES_EACH_END);
        if end > KEPT_PIECES_EACH_END {
            held.pieces.drain(KEPT_PIECES_EACH_END..end);
        }
        let kept: u64 = held.pieces.iter().map(|p| p.text.len() as u64).sum();
        held.stdout = held.stdout.max(batch.stdout);
        held.stderr = held.stderr.max(batch.stderr);
        let record = &mut held.record;
        record.written = written;
        record.left_out = written - kept;
        if let Some((phase, since)) = batch.phase {
            (record.phase, record.phase_since) = (phase, since);
        }
        if let Some((id, since)) = &batch.container {
            record.container_id = Some(id.clone());
            record.started_at.get_or_insert(*since);
        }
        if let Some(end) = &batch.end {
            record.ended_at = Some(end.at);
            record.exit_code = end.exit_code;
            record.error = end.error.clone();
        }
        Ok(true)
    }

    async fn tries_of(
        &self,
        tenant: &TenantId,
        execution: Uuid,
    ) -> Result<Vec<TryRecord>, RepositoryError> {
        Ok(self
            .tries
            .lock()
            .iter()
            .filter(|held| held.execution == execution && &held.tenant == tenant)
            .map(|held| held.record.clone())
            .collect())
    }

    async fn find(
        &self,
        tenant: &TenantId,
        execution: Uuid,
        log: Uuid,
    ) -> Result<Option<TryRecord>, RepositoryError> {
        let tries = self.tries_of(tenant, execution).await?;
        Ok(tries.into_iter().find(|record| record.log == log))
    }

    async fn pieces(
        &self,
        log: Uuid,
        from: u64,
        most: usize,
    ) -> Result<Vec<LogPiece>, RepositoryError> {
        let tries = self.tries.lock();
        let mut bytes = 0;
        Ok(tries
            .iter()
            .filter(|held| held.record.log == log)
            .flat_map(|held| &held.pieces)
            .filter(|piece| end_of(piece) > from)
            .take_while(|piece| {
                let more = bytes < most.max(1);
                bytes += piece.text.len();
                more
            })
            .cloned()
            .collect())
    }

    async fn sweep(&self, now: DateTime<Utc>) -> Result<u64, RepositoryError> {
        let mut removed = 0;
        for held in self.tries.lock().iter_mut() {
            let last = held.record.ended_at.unwrap_or(held.record.accepted_at);
            if !held.record.expired && last < now - Duration::days(KEPT_DAYS) {
                held.record.expired = true;
                held.pieces = Vec::new();
                removed += 1;
            }
        }
        Ok(removed)
    }
}
