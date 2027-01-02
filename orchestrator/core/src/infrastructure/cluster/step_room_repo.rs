// Copyright (c) 2026 100monkeys.ai
// SPDX-License-Identifier: AGPL-3.0
//! # The room servers have for steps, in PostgreSQL (migrations 128, 146, 196, 204, 210)
//!
//! What each node lends (`step_room_lent`), what is taken of it
//! (`step_room`) and which customer and which run was given room when
//! (`step_room_turn`, `step_room_run_turn`), for AEGIS ADR-152, Updates
//! `steps-by-size-2026-12-23` and `step-order-2026-12-31`. Asks are answered one at a
//! time under one advisory lock of their transaction,
//! so two members never give the same room away; it works through PgBouncer
//! in transaction pooling mode. All times are the database's.

use std::time::Duration;

use async_trait::async_trait;
use sqlx::postgres::{PgConnection, PgPool};
use sqlx::Row;
use uuid::Uuid;

use crate::domain::cluster::NodeId;
use crate::domain::step_room::{
    Choice, Found, InLine, Machine, Member, Room, Servers, StepAsk, StepRoomRepository, Waiting,
};
use crate::domain::tenant::TenantId;

/// Held by the transaction that gives room out.
pub const LOCK_SQL: &str = "SELECT pg_advisory_xact_lock(hashtextextended('aegis.step_room', 0))";

/// What a node lends, kept at its newest value.
pub const LEND_SQL: &str = r#"
INSERT INTO step_room_lent (node_id, cpu_millis, memory_bytes)
VALUES ($1, $2, $3)
ON CONFLICT (node_id) DO UPDATE SET
    cpu_millis   = EXCLUDED.cpu_millis,
    memory_bytes = EXCLUDED.memory_bytes,
    takes_steps  = true,
    lent_at      = now()
"#;

/// Whether a node can run a container now. What it lends stays as it is.
pub const TAKES_STEPS_SQL: &str = r#"
UPDATE step_room_lent SET takes_steps = $2::boolean WHERE node_id = $1
"#;

/// Whether a node is short of disk space for steps.
pub const SHORT_OF_DISK_SQL: &str = r#"
UPDATE step_room_lent SET short_of_disk = $2::boolean
WHERE node_id = $1
"#;

/// Every node a step could go to, with what is taken of it. With `$1` set,
/// that node alone: a node outside a cluster has no row in `cluster_nodes`.
/// A node whose lease ran out less than ten minutes ago still counts, as one
/// that takes no step now, and so does one that cannot run a container. A
/// node an operator drains takes none, and keeps those it has. One that no
/// operator has approved takes none. A live worker that has not said what it
/// lends is answered with no amounts. A controller and the relay run no steps.
pub const MEMBERS_SQL: &str = r#"
WITH nodes AS (
    SELECT $1::uuid AS node_id, true AS takes_steps,
           false AS drained
    WHERE $1::uuid IS NOT NULL
    UNION ALL
    SELECT n.node_id,
           n.status = 'active' AND n.lease_expires_at > now() AND EXISTS (
               SELECT 1 FROM registered_nodes r
               WHERE r.node_id = n.node_id AND r.registry_status = 'active'
           ) AS takes_steps,
           n.status = 'draining' AND n.lease_expires_at > now() AS drained
    FROM cluster_nodes n
    WHERE $1::uuid IS NULL
      AND n.lease_expires_at > now() - interval '10 minutes'
      AND n.role IN ('worker', 'hybrid')
), taken AS (
    SELECT r.node_id,
           sum(r.cpu_millis)::bigint   AS cpu_millis,
           sum(r.memory_bytes)::bigint AS memory_bytes
    FROM step_room r
    JOIN workflow_executions w ON w.id = r.execution_id
    WHERE r.node_id IS NOT NULL
      AND w.status IN ('pending', 'running')
    GROUP BY r.node_id
)
SELECT nodes.node_id,
       nodes.takes_steps AND COALESCE(l.takes_steps, true) AS takes_steps,
       nodes.drained AND COALESCE(l.takes_steps, true) AS drained,
       l.cpu_millis                  AS lent_cpu_millis,
       l.memory_bytes                AS lent_memory_bytes,
       COALESCE(l.short_of_disk, false) AS short_of_disk,
       COALESCE(t.cpu_millis, 0)     AS taken_cpu_millis,
       COALESCE(t.memory_bytes, 0)   AS taken_memory_bytes
FROM nodes
LEFT JOIN step_room_lent l ON l.node_id = nodes.node_id
LEFT JOIN taken t ON t.node_id = nodes.node_id
ORDER BY nodes.node_id
"#;

/// Ask, or ask again: the first ask's time is kept.
pub const ASK_SQL: &str = r#"
INSERT INTO step_room (
    execution_id, state_name, tenant_id, cpu_millis, memory_bytes, only_node_id
)
SELECT $1::uuid, $2::text, $3::text, $4::bigint, $5::bigint, $6::uuid
FROM workflow_executions w
WHERE w.id = $1 AND w.tenant_id = $3
ON CONFLICT (execution_id, state_name) DO UPDATE SET
    cpu_millis    = EXCLUDED.cpu_millis,
    memory_bytes  = EXCLUDED.memory_bytes,
    only_node_id  = EXCLUDED.only_node_id,
    last_asked_at = now()
RETURNING node_id, EXTRACT(EPOCH FROM now() - asked_at)::float8 AS waited
"#;

/// This state and the ones of unfinished runs that wait and asked again a
/// moment ago, the oldest first, each with what its customer and its run hold
/// and when each of the two was last given room. A team's workspace counts for the
/// person who owns the team, under the slug of that person's own workspace
/// (`TenantId::for_consumer_user`).
pub const LINE_SQL: &str = r#"
WITH live AS (
    SELECT r.execution_id, r.state_name, r.cpu_millis, r.memory_bytes,
           r.only_node_id, r.node_id, r.asked_at, r.last_asked_at,
           r.execution_id = $1::uuid AND r.state_name = $2::text AS mine,
           COALESCE(
               (SELECT 'u-' || replace(t.owner_user_id, '-', '')
                FROM teams t
                WHERE t.tenant_id = r.tenant_id
                ORDER BY t.created_at, t.id
                LIMIT 1),
               r.tenant_id
           ) AS customer
    FROM step_room r
    JOIN workflow_executions w ON w.id = r.execution_id
    WHERE w.status IN ('pending', 'running')
       OR (r.execution_id = $1 AND r.state_name = $2)
), held AS (
    SELECT customer,
           sum(cpu_millis)::bigint   AS cpu_millis,
           sum(memory_bytes)::bigint AS memory_bytes
    FROM live
    WHERE node_id IS NOT NULL
    GROUP BY customer
), run_held AS (
    SELECT execution_id,
           sum(cpu_millis)::bigint   AS cpu_millis,
           sum(memory_bytes)::bigint AS memory_bytes
    FROM live
    WHERE node_id IS NOT NULL
    GROUP BY execution_id
)
SELECT live.customer, live.mine,
       live.cpu_millis, live.memory_bytes, live.only_node_id,
       EXTRACT(EPOCH FROM now() - live.asked_at)::float8     AS waited,
       COALESCE(held.cpu_millis, 0)                          AS held_cpu_millis,
       COALESCE(held.memory_bytes, 0)                        AS held_memory_bytes,
       EXTRACT(EPOCH FROM now() - turn.given_at)::float8     AS given,
       EXTRACT(EPOCH FROM now() - turn.early_at)::float8     AS early,
       COALESCE(run_held.cpu_millis, 0)                      AS run_held_cpu_millis,
       COALESCE(run_held.memory_bytes, 0)                    AS run_held_memory_bytes,
       EXTRACT(EPOCH FROM now() - run_turn.given_at)::float8 AS run_given
FROM live
LEFT JOIN held ON held.customer = live.customer
LEFT JOIN step_room_turn turn ON turn.customer = live.customer
LEFT JOIN run_held ON run_held.execution_id = live.execution_id
LEFT JOIN step_room_run_turn run_turn ON run_turn.execution_id = live.execution_id
WHERE live.node_id IS NULL
  AND (live.mine OR live.last_asked_at > now() - interval '2 minutes')
ORDER BY live.asked_at, live.execution_id, live.state_name
"#;

/// The customer was given room now, `$2` for a long wait.
pub const TURN_SQL: &str = r#"
INSERT INTO step_room_turn (customer, given_at, early_at)
VALUES ($1, now(), CASE WHEN $2::boolean THEN now() END)
ON CONFLICT (customer) DO UPDATE SET
    given_at = EXCLUDED.given_at,
    early_at = COALESCE(EXCLUDED.early_at, step_room_turn.early_at)
"#;

/// A customer that was given no room for a day is as one that never was.
pub const FORGET_SQL: &str = r#"
DELETE FROM step_room_turn WHERE given_at < now() - interval '1 day'
"#;

/// The run was given room now.
pub const RUN_TURN_SQL: &str = r#"
INSERT INTO step_room_run_turn (execution_id, given_at)
VALUES ($1, now())
ON CONFLICT (execution_id) DO UPDATE SET given_at = EXCLUDED.given_at
"#;

/// A run that has ended takes no more turns, and one that was given no room
/// for a day is as one that never was. So the table holds unfinished runs
/// alone, and does not grow with all that ever ran.
pub const FORGET_RUNS_SQL: &str = r#"
DELETE FROM step_room_run_turn t
WHERE t.given_at < now() - interval '1 day'
   OR EXISTS (
       SELECT 1 FROM workflow_executions w
       WHERE w.id = t.execution_id
         AND w.status NOT IN ('pending', 'running')
   )
"#;

/// The state has its room on `$3`, or none and `$4` states before it.
pub const SETTLE_SQL: &str = r#"
UPDATE step_room SET node_id = $3::uuid, ahead = $4::bigint
WHERE execution_id = $1 AND state_name = $2
"#;

pub const GIVE_BACK_SQL: &str = r#"
DELETE FROM step_room
WHERE execution_id = $1 AND state_name = $2 AND tenant_id = $3
"#;

/// What a state took and where, while it has it.
pub const HELD_SQL: &str = r#"
SELECT node_id, cpu_millis, memory_bytes
FROM step_room
WHERE execution_id = $1 AND state_name = $2 AND tenant_id = $3
  AND node_id IS NOT NULL
"#;

/// The states that have room on a node, of the runs that count there.
pub const TAKEN_ON_SQL: &str = r#"
SELECT r.tenant_id, r.execution_id, r.state_name
FROM step_room r
JOIN workflow_executions w ON w.id = r.execution_id
WHERE r.node_id = $1
  AND w.status IN ('pending', 'running')
ORDER BY r.execution_id, r.state_name
"#;

/// The states of a run that have no room yet.
pub const WAITING_SQL: &str = r#"
SELECT state_name, cpu_millis, memory_bytes, asked_at, ahead,
       EXTRACT(EPOCH FROM now() - asked_at)::float8 AS waited
FROM step_room
WHERE execution_id = $1 AND tenant_id = $2 AND node_id IS NULL
ORDER BY asked_at, state_name
"#;

/// Every statement of this module, for the `pg_strict` regression test.
pub const STATEMENTS: [(&str, &str); 14] = [
    ("lock", LOCK_SQL),
    ("lend", LEND_SQL),
    ("takes_steps", TAKES_STEPS_SQL),
    ("members", MEMBERS_SQL),
    ("ask", ASK_SQL),
    ("line", LINE_SQL),
    ("settle", SETTLE_SQL),
    ("turn", TURN_SQL),
    ("forget", FORGET_SQL),
    ("run_turn", RUN_TURN_SQL),
    ("forget_runs", FORGET_RUNS_SQL),
    ("give_back", GIVE_BACK_SQL),
    ("taken_on", TAKEN_ON_SQL),
    ("waiting", WAITING_SQL),
];

fn stored(amount: u64) -> i64 {
    i64::try_from(amount).unwrap_or(i64::MAX)
}

fn room(cpu_millis: i64, memory_bytes: i64) -> Room {
    Room {
        cpu_millis: cpu_millis.max(0) as u64,
        memory_bytes: memory_bytes.max(0) as u64,
    }
}

fn seconds(seconds: f64) -> Duration {
    Duration::from_secs_f64(seconds.max(0.0))
}

/// Every state that waits, and the place of `ask` among them.
async fn read_line(
    connection: &mut PgConnection,
    ask: &StepAsk,
) -> anyhow::Result<(Vec<InLine>, usize)> {
    let rows = sqlx::query(LINE_SQL)
        .bind(ask.run)
        .bind(&ask.state)
        .fetch_all(connection)
        .await?;
    let mut line = Vec::with_capacity(rows.len());
    let mut place = None;
    for row in rows {
        if row.try_get::<bool, _>("mine")? {
            place = Some(line.len());
        }
        let only: Option<Uuid> = row.try_get("only_node_id")?;
        let given: Option<f64> = row.try_get("given")?;
        let early: Option<f64> = row.try_get("early")?;
        let run_given: Option<f64> = row.try_get("run_given")?;
        line.push(InLine {
            customer: row.try_get("customer")?,
            ask: room(row.try_get("cpu_millis")?, row.try_get("memory_bytes")?),
            only: only.map(NodeId),
            waited: seconds(row.try_get("waited")?),
            holds: room(
                row.try_get("held_cpu_millis")?,
                row.try_get("held_memory_bytes")?,
            ),
            given: given.map(seconds),
            early: early.map(seconds),
            run_holds: room(
                row.try_get("run_held_cpu_millis")?,
                row.try_get("run_held_memory_bytes")?,
            ),
            run_given: run_given.map(seconds),
        });
    }
    let Some(place) = place else {
        anyhow::bail!("{} of {} does not wait", ask.state, ask.run);
    };
    Ok((line, place))
}

pub struct PgStepRoomRepository {
    pool: PgPool,
    /// The one node there is, when this node is in no cluster.
    alone: Option<NodeId>,
}

impl PgStepRoomRepository {
    /// The room of the cluster's members, or of `alone` when the node is in
    /// no cluster.
    pub fn new(pool: PgPool, alone: Option<NodeId>) -> Self {
        Self { pool, alone }
    }

    async fn read_servers(&self, connection: &mut PgConnection) -> anyhow::Result<Servers> {
        let rows = sqlx::query(MEMBERS_SQL)
            .bind(self.alone.map(|node| node.0))
            .fetch_all(connection)
            .await?;
        let mut servers = Servers::default();
        for row in rows {
            let takes_steps: bool = row.try_get("takes_steps")?;
            let lent_cpu: Option<i64> = row.try_get("lent_cpu_millis")?;
            let lent_memory: Option<i64> = row.try_get("lent_memory_bytes")?;
            let (Some(cpu), Some(memory)) = (lent_cpu, lent_memory) else {
                servers.one_is_silent |= takes_steps;
                continue;
            };
            servers.members.push(Member {
                node_id: NodeId(row.try_get("node_id")?),
                lends: room(cpu, memory),
                taken: room(
                    row.try_get("taken_cpu_millis")?,
                    row.try_get("taken_memory_bytes")?,
                ),
                takes_steps,
                drained: row.try_get("drained")?,
                short_of_disk: row.try_get("short_of_disk")?,
            });
        }
        Ok(servers)
    }
}

#[async_trait]
impl StepRoomRepository for PgStepRoomRepository {
    async fn lend(&self, node: NodeId, room: Room) -> anyhow::Result<()> {
        sqlx::query(LEND_SQL)
            .bind(node.0)
            .bind(stored(room.cpu_millis))
            .bind(stored(room.memory_bytes))
            .execute(&self.pool)
            .await?;
        Ok(())
    }

    async fn takes_steps(&self, node: NodeId, takes: bool) -> anyhow::Result<()> {
        sqlx::query(TAKES_STEPS_SQL)
            .bind(node.0)
            .bind(takes)
            .execute(&self.pool)
            .await?;
        Ok(())
    }

    async fn servers(&self) -> anyhow::Result<Servers> {
        let mut connection = self.pool.acquire().await?;
        self.read_servers(&mut connection).await
    }

    async fn take(&self, ask: &StepAsk) -> anyhow::Result<Found> {
        let mut tx = self.pool.begin().await?;
        sqlx::query(LOCK_SQL).execute(&mut *tx).await?;
        let mine = sqlx::query(ASK_SQL)
            .bind(ask.run)
            .bind(&ask.state)
            .bind(ask.tenant_id.as_str())
            .bind(stored(ask.room.cpu_millis))
            .bind(stored(ask.room.memory_bytes))
            .bind(ask.only.map(|node| node.0))
            .fetch_optional(&mut *tx)
            .await?
            .ok_or_else(|| anyhow::anyhow!("workflow execution {} has no record", ask.run))?;
        let waited = seconds(mine.try_get("waited")?);
        let has: Option<Uuid> = mine.try_get("node_id")?;

        let mut servers = self.read_servers(&mut tx).await?;
        if let Some(member) = servers
            .members
            .iter()
            .find(|m| Some(m.node_id.0) == has && (m.takes_steps || m.drained))
        {
            let choice = Choice::On(member.node_id);
            tx.commit().await?;
            return Ok(Found { choice, waited });
        }
        if has.is_some() {
            // Its server left: it asks as any other, and is not among the
            // ones that took room.
            sqlx::query(SETTLE_SQL)
                .bind(ask.run)
                .bind(&ask.state)
                .bind(None::<Uuid>)
                .bind(None::<i64>)
                .execute(&mut *tx)
                .await?;
        }
        let (line, place) = read_line(&mut tx, ask).await?;
        let turn = servers.turn(&line, place);
        servers.ahead = turn.ahead;
        let choice = servers.choose(&ask.room, ask.only);
        let (node, ahead) = match choice {
            Choice::On(node) => (Some(node.0), None),
            _ => (None, Some(stored(servers.ahead.len() as u64))),
        };
        sqlx::query(SETTLE_SQL)
            .bind(ask.run)
            .bind(&ask.state)
            .bind(node)
            .bind(ahead)
            .execute(&mut *tx)
            .await?;
        if node.is_some() {
            sqlx::query(TURN_SQL)
                .bind(&line[place].customer)
                .bind(turn.early)
                .execute(&mut *tx)
                .await?;
            sqlx::query(RUN_TURN_SQL)
                .bind(ask.run)
                .execute(&mut *tx)
                .await?;
            sqlx::query(FORGET_SQL).execute(&mut *tx).await?;
            sqlx::query(FORGET_RUNS_SQL).execute(&mut *tx).await?;
        }
        tx.commit().await?;
        Ok(Found { choice, waited })
    }

    async fn held(
        &self,
        tenant: &TenantId,
        run: Uuid,
        state: &str,
    ) -> anyhow::Result<Option<(NodeId, Room)>> {
        sqlx::query(HELD_SQL)
            .bind(run)
            .bind(state)
            .bind(tenant.as_str())
            .fetch_optional(&self.pool)
            .await?
            .map(|row| {
                let took = room(row.try_get("cpu_millis")?, row.try_get("memory_bytes")?);
                Ok((NodeId(row.try_get("node_id")?), took))
            })
            .transpose()
    }

    async fn give_back(&self, tenant: &TenantId, run: Uuid, state: &str) -> anyhow::Result<()> {
        sqlx::query(GIVE_BACK_SQL)
            .bind(run)
            .bind(state)
            .bind(tenant.as_str())
            .execute(&self.pool)
            .await?;
        Ok(())
    }

    async fn taken_on(&self, node: NodeId) -> anyhow::Result<Vec<(TenantId, Uuid, String)>> {
        sqlx::query(TAKEN_ON_SQL)
            .bind(node.0)
            .fetch_all(&self.pool)
            .await?
            .into_iter()
            .map(|row| {
                let tenant: String = row.try_get("tenant_id")?;
                let tenant = TenantId::new(tenant).map_err(|e| anyhow::anyhow!("{e}"))?;
                let run = row.try_get("execution_id")?;
                Ok((tenant, run, row.try_get("state_name")?))
            })
            .collect()
    }

    async fn waiting(&self, tenant: &TenantId, run: Uuid) -> anyhow::Result<Vec<Waiting>> {
        let rows = sqlx::query(WAITING_SQL)
            .bind(run)
            .bind(tenant.as_str())
            .fetch_all(&self.pool)
            .await?;
        rows.into_iter()
            .map(|row| {
                let ahead: Option<i64> = row.try_get("ahead")?;
                Ok(Waiting {
                    state: row.try_get("state_name")?,
                    room: room(row.try_get("cpu_millis")?, row.try_get("memory_bytes")?),
                    since: row.try_get("asked_at")?,
                    waited: seconds(row.try_get("waited")?),
                    ahead: ahead.map(|n| n.max(0) as u64),
                })
            })
            .collect()
    }
}

#[async_trait]
impl crate::domain::step_room::ShortOfDisk for PgStepRoomRepository {
    async fn short_of_disk(&self, node: NodeId, short: bool) -> anyhow::Result<()> {
        let told = sqlx::query(SHORT_OF_DISK_SQL)
            .bind(node.0)
            .bind(short)
            .execute(&self.pool)
            .await?;
        anyhow::ensure!(
            told.rows_affected() == 1,
            "node {node} has not said what it lends to steps"
        );
        Ok(())
    }
}

/// What this machine has: its CPUs and memory as its container engine reports
/// them, and what its kernel says is available now. `None` when either does
/// not say.
pub async fn read_machine(docker: &bollard::Docker) -> Option<Machine> {
    let info = match docker.info().await {
        Ok(info) => info,
        Err(e) => {
            tracing::error!(error = %e, "The container engine does not say what this machine has");
            return None;
        }
    };
    // A container reads its host's figures here.
    let available = tokio::fs::read_to_string("/proc/meminfo")
        .await
        .ok()
        .as_deref()
        .and_then(available_memory);
    let positive = |figure: Option<i64>| figure.and_then(|n| u64::try_from(n).ok());
    Some(Machine {
        total: Room {
            cpu_millis: positive(info.ncpu)?.saturating_mul(1_000),
            memory_bytes: positive(info.mem_total)?,
        },
        available_memory_bytes: available?,
    })
}

/// `MemAvailable` of `/proc/meminfo`, in bytes.
fn available_memory(meminfo: &str) -> Option<u64> {
    let line = meminfo
        .lines()
        .find_map(|line| line.strip_prefix("MemAvailable:"))?;
    let kib: u64 = line.trim().strip_suffix("kB")?.trim().parse().ok()?;
    kib.checked_mul(1_024)
}

#[cfg(test)]
mod tests {
    use super::available_memory;

    #[test]
    fn the_memory_the_kernel_calls_available_is_read_in_bytes() {
        let text = "MemTotal:        7930000 kB\nMemFree:          300000 kB\nMemAvailable:    2097152 kB\n";
        assert_eq!(available_memory(text), Some(2 * 1_073_741_824));
        assert_eq!(available_memory("MemTotal: 7930000 kB\n"), None);
    }
}
