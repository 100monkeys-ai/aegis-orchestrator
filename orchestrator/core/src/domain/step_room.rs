// Copyright (c) 2026 100monkeys.ai
// SPDX-License-Identifier: AGPL-3.0
//! # The room servers have for steps (AEGIS ADR-152, Update `steps-by-size-2026-12-23`)
//!
//! A member lends an amount of CPU and memory to workflow steps, beside
//! whatever else it runs. A container state runs, with its services, on a
//! member whose lent amounts cover what the state asks for, less what the
//! states already there asked for. A state no member could hold is refused;
//! one that only finds the members busy waits.
//!
//! Of the states that wait, the next is one of the customer whose states hold
//! the least room now, and of that customer's runs, one of the run that holds
//! the least, so that the many steps of one never keep the others out. A state
//! that waited long goes first all the same ([`Servers::turn`]), and room is
//! kept free until it has enough ([`Servers::choose`]).
//!
//! What a member lends and what is taken of it are kept in one place, the
//! [`StepRoomRepository`]; anything that wants to know how much room a
//! server has for steps reads it there.

use std::cmp::Reverse;
use std::collections::HashMap;
use std::time::Duration;

use async_trait::async_trait;
use uuid::Uuid;

use crate::domain::cluster::NodeId;
use crate::domain::runtime::ContainerResources;
use crate::domain::tenant::TenantId;
use crate::domain::workflow::{StateKind, Workflow, WorkflowState};

/// What a step or service that names no CPU counts as, and is limited to.
pub const UNNAMED_CPU_MILLIS: u64 = 1_000;

/// What a step or service that names no memory counts as, and is limited to.
pub const UNNAMED_MEMORY_BYTES: u64 = 2 * GIB;

/// How long a state waits for room before it fails: long enough for the
/// pipelines one cut starts to run one after another on the server that can
/// hold their steps.
pub const WAITS_AT_MOST: Duration = Duration::from_secs(6 * 3600);

/// How long a state waits before it goes ahead of customers that hold less.
/// A customer has one such turn in this time, so a long queue of its own
/// gains it nothing.
pub const WAITED_LONG: Duration = Duration::from_secs(600);

/// The memory a server keeps for production where no operator said what it
/// lends, out of what is available when its core starts.
pub const KEPT_MEMORY_BYTES: u64 = 2 * GIB;

/// The CPU it keeps then.
pub const KEPT_CPU_MILLIS: u64 = 1_000;

const GIB: u64 = 1_073_741_824;
const MIB: u64 = 1_048_576;

/// What core reads of its own machine when it starts.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub struct Machine {
    pub total: Room,
    /// What the kernel says new work could use.
    pub available_memory_bytes: u64,
}

impl Machine {
    /// What it lends to steps when no operator said: the memory available now
    /// less [`KEPT_MEMORY_BYTES`], and never more than half of all it has,
    /// since the rest of production may start after core; every CPU but
    /// [`KEPT_CPU_MILLIS`]. Nothing when either leaves nothing.
    pub fn lends(&self) -> Room {
        let lent = Room {
            cpu_millis: self.total.cpu_millis.saturating_sub(KEPT_CPU_MILLIS),
            memory_bytes: self
                .available_memory_bytes
                .saturating_sub(KEPT_MEMORY_BYTES)
                .min(self.total.memory_bytes / 2),
        };
        if lent.cpu_millis == 0 || lent.memory_bytes == 0 {
            return Room::default();
        }
        lent
    }
}

/// An amount of CPU and memory.
#[derive(Debug, Clone, Copy, Default, PartialEq, Eq, serde::Serialize)]
pub struct Room {
    pub cpu_millis: u64,
    pub memory_bytes: u64,
}

impl Room {
    /// What a container with `resources` may use: what it names, and the
    /// unnamed amounts for what it does not.
    pub fn of(resources: Option<&ContainerResources>) -> Self {
        let named_cpu = resources.and_then(|r| r.cpu).filter(|cpu| *cpu > 0);
        let named_memory = resources
            .and_then(|r| r.memory.as_deref())
            .and_then(memory_bytes);
        Self {
            cpu_millis: named_cpu.map_or(UNNAMED_CPU_MILLIS, u64::from),
            memory_bytes: named_memory.unwrap_or(UNNAMED_MEMORY_BYTES),
        }
    }

    /// Whether `ask` fits in this amount.
    pub fn holds(&self, ask: &Room) -> bool {
        self.cpu_millis >= ask.cpu_millis && self.memory_bytes >= ask.memory_bytes
    }

    pub fn plus(self, other: Room) -> Room {
        Room {
            cpu_millis: self.cpu_millis.saturating_add(other.cpu_millis),
            memory_bytes: self.memory_bytes.saturating_add(other.memory_bytes),
        }
    }

    pub fn less(self, other: Room) -> Room {
        Room {
            cpu_millis: self.cpu_millis.saturating_sub(other.cpu_millis),
            memory_bytes: self.memory_bytes.saturating_sub(other.memory_bytes),
        }
    }

    /// How large a part of this amount `part` is, by CPU or by memory,
    /// whichever is more; comparable between parts of the same amount.
    fn share(&self, part: &Room) -> u128 {
        let cpu = u128::from(part.cpu_millis) * u128::from(self.memory_bytes);
        let memory = u128::from(part.memory_bytes) * u128::from(self.cpu_millis);
        cpu.max(memory)
    }
}

impl std::fmt::Display for Room {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        let decimal = |n: u64, unit: u64| {
            let tenths = n.saturating_mul(10) / unit;
            if tenths.is_multiple_of(10) {
                (tenths / 10).to_string()
            } else {
                format!("{}.{}", tenths / 10, tenths % 10)
            }
        };
        if self.memory_bytes >= GIB {
            write!(f, "{} GiB", decimal(self.memory_bytes, GIB))?;
        } else {
            write!(f, "{} MiB", self.memory_bytes / MIB)?;
        }
        let cpus = decimal(self.cpu_millis, 1_000);
        let noun = if cpus == "1" { "CPU" } else { "CPUs" };
        write!(f, " and {cpus} {noun}")
    }
}

/// The bytes a memory limit names (`"512Mi"`, `"2g"`, `"1073741824"`);
/// `None` when it names no positive amount.
pub fn memory_bytes(text: &str) -> Option<u64> {
    let text = text.trim().to_lowercase();
    let units: [(&str, u64); 9] = [
        ("gi", GIB),
        ("mi", MIB),
        ("ki", 1_024),
        ("gb", GIB),
        ("mb", MIB),
        ("kb", 1_024),
        ("g", GIB),
        ("m", MIB),
        ("k", 1_024),
    ];
    let (number, unit) = units
        .iter()
        .find_map(|(suffix, unit)| text.strip_suffix(suffix).map(|n| (n, *unit)))
        .unwrap_or((text.as_str(), 1));
    number
        .trim()
        .parse::<u64>()
        .ok()
        .and_then(|n| n.checked_mul(unit))
        .filter(|bytes| *bytes > 0)
}

/// Room for any `most` of `steps` together: the largest amounts of CPU, and
/// the largest of memory, since these may be of different steps.
fn at_once(steps: &[Room], most: usize) -> Room {
    let largest = |amount: fn(&Room) -> u64| {
        let mut amounts: Vec<u64> = steps.iter().map(amount).collect();
        amounts.sort_unstable_by(|a, b| b.cmp(a));
        amounts.into_iter().take(most).fold(0, u64::saturating_add)
    };
    Room {
        cpu_millis: largest(|room| room.cpu_millis),
        memory_bytes: largest(|room| room.memory_bytes),
    }
}

/// What `state` asks for: its step, or as many of its parallel steps as run at
/// once, and its services. `None` for a state that runs no container step.
pub fn asked_by(state: &WorkflowState) -> Option<Room> {
    let steps = match &state.kind {
        StateKind::ContainerRun { resources, .. } => Room::of(resources.as_ref()),
        StateKind::ParallelContainerRun {
            steps,
            max_parallel,
            ..
        } => {
            let rooms: Vec<Room> = steps
                .iter()
                .map(|step| Room::of(step.resources.as_ref()))
                .collect();
            at_once(
                &rooms,
                max_parallel.map_or(rooms.len(), |most| most as usize),
            )
        }
        _ => return None,
    };
    Some(state.services.iter().fold(steps, |sum, service| {
        sum.plus(Room::of(service.resources.as_ref()))
    }))
}

/// A server as a state looking for room sees it.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub struct Member {
    pub node_id: NodeId,
    /// What it lends to steps when no step is there.
    pub lends: Room,
    /// What the states already there asked for.
    pub taken: Room,
    /// Whether it takes a step now. A member that is draining, whose lease ran
    /// out a moment ago or that cannot run a container does not, and still counts for what the largest
    /// server could hold: a core that restarts comes back.
    pub takes_steps: bool,
    /// Whether an operator drains it and it can still run a container. It
    /// then goes on with the states that have room there, and with those that
    /// may run on no other server (ADR-152, Update `node-drain-2027-01-01`).
    pub drained: bool,
    /// Whether less of its disk is free than it keeps free of steps. It is
    /// given no new state then, and the states already there go on.
    pub short_of_disk: bool,
}

impl Member {
    /// Whether a state that has no room yet, and may run on `only` alone if
    /// it is named, may be given room on it now.
    fn takes_a_step_now(&self, only: Option<NodeId>) -> bool {
        let takes = self.takes_steps || (self.drained && only == Some(self.node_id));
        takes && !self.short_of_disk
    }
}

/// A state that waits, as the one that gives room out sees it.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct InLine {
    /// Who it is for: its workspace, or the own workspace of the person who
    /// owns that one, so that a person with many workspaces counts once.
    pub customer: String,
    pub ask: Room,
    pub only: Option<NodeId>,
    pub waited: Duration,
    /// What the customer's states have on all servers together.
    pub holds: Room,
    /// How long ago the customer was last given room, if it is known.
    pub given: Option<Duration>,
    /// How long ago a state of the customer last went ahead for a long wait.
    pub early: Option<Duration>,
    /// What the states of its run have on all servers together.
    pub run_holds: Room,
    /// How long ago its run was last given room, if it is known.
    pub run_given: Option<Duration>,
}

impl InLine {
    /// Whether its customer's oldest state, which this is, goes ahead of all
    /// ordinary turns now.
    fn goes_early(&self) -> bool {
        self.waited >= WAITED_LONG && self.early.is_none_or(|ago| ago >= WAITED_LONG)
    }
}

/// What comes before one state that waits.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct Turn {
    /// The one whose turn is first comes first.
    pub ahead: Vec<Ahead>,
    /// Whether it goes ahead of others because it waited long.
    pub early: bool,
}

/// A state whose turn comes before this one's.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub struct Ahead {
    pub ask: Room,
    pub only: Option<NodeId>,
    /// Whether it goes ahead because it waited long. Room is then kept free
    /// for it until there is enough.
    pub early: bool,
}

/// Every server and every state whose turn comes first, read together.
#[derive(Debug, Clone, Default, PartialEq, Eq)]
pub struct Servers {
    pub members: Vec<Member>,
    /// The one whose turn is first comes first.
    pub ahead: Vec<Ahead>,
    /// Whether a live member has not said what it lends yet, as while the
    /// members of a cluster are updated one after another. Nothing is then
    /// called too large for every server.
    pub one_is_silent: bool,
}

/// Where a state goes.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum Choice {
    On(NodeId),
    /// Some server could hold it, and none has the room now. `most_free` is
    /// the roomiest server's.
    Full {
        most_free: Room,
    },
    /// No server could hold it even with nothing else there. `most` is the
    /// most one lends.
    TooLarge {
        most: Option<Room>,
    },
}

fn by_room(room: &Room) -> (u64, u64) {
    (room.memory_bytes, room.cpu_millis)
}

fn admits(only: Option<NodeId>, member: &Member) -> bool {
    only.is_none_or(|node| node == member.node_id)
}

/// Of the servers that take steps and have room for `ask` in what is `free`
/// there, the one with the most memory left, by its place.
fn roomiest(free: &[(&Member, Room)], ask: &Room, only: Option<NodeId>) -> Option<usize> {
    free.iter()
        .enumerate()
        .filter(|(_, (m, free))| m.takes_a_step_now(only) && admits(only, m) && free.holds(ask))
        .max_by(|(_, (a, x)), (_, (b, y))| {
            by_room(x)
                .cmp(&by_room(y))
                .then(b.node_id.0.cmp(&a.node_id.0))
        })
        .map(|(at, _)| at)
}

impl Servers {
    fn admitted(&self, only: Option<NodeId>) -> impl Iterator<Item = &Member> {
        self.members.iter().filter(move |m| admits(only, m))
    }

    /// The most one server lends, when none could hold `ask`.
    pub fn too_large(&self, ask: &Room, only: Option<NodeId>) -> Option<Choice> {
        if self.one_is_silent || self.admitted(only).any(|m| m.lends.holds(ask)) {
            return None;
        }
        Some(Choice::TooLarge {
            most: self.admitted(only).map(|m| m.lends).max_by_key(by_room),
        })
    }

    /// What comes before the state at `place` of `line`, which lists every
    /// state that waits, the oldest first.
    ///
    /// The customer that holds the smallest part of what the servers lend
    /// goes first; of two that hold the same, the one that was given room
    /// longest ago; then the oldest state. The runs of one customer take
    /// turns in the same way, for the places its states have in the line, so
    /// that their order changes nothing for other customers.
    ///
    /// Before all of these goes, for each customer, its oldest state once it
    /// has waited [`WAITED_LONG`], unless the customer had such a turn within
    /// that time: a large state is reached although others keep asking for
    /// little. Of such states the oldest goes first, and only the states that
    /// were there before it can be older, so each has its turn.
    pub fn turn(&self, line: &[InLine], place: usize) -> Turn {
        let lent = self
            .members
            .iter()
            .fold(Room::default(), |sum, m| sum.plus(m.lends));
        // The places of each customer's states, the oldest first.
        let mut customers: HashMap<&str, Vec<usize>> = HashMap::new();
        for (at, state) in line.iter().enumerate() {
            customers.entry(&state.customer).or_default().push(at);
        }
        let since = |given: Option<Duration>| Reverse(given.unwrap_or(Duration::MAX));
        // Whether a state has an ordinary turn, then what orders those.
        let mut turns = vec![(true, 0, since(None), 0); line.len()];
        for places in customers.values() {
            let mut places = places.as_slice();
            if line[places[0]].goes_early() {
                turns[places[0]] = (false, 0, since(None), places[0]);
                places = &places[1..];
            }
            let mut by_run = places.to_vec();
            by_run.sort_by_key(|at| {
                let state = &line[*at];
                (lent.share(&state.run_holds), since(state.run_given), *at)
            });
            for (at, place) in by_run.into_iter().zip(places) {
                let state = &line[at];
                turns[at] = (true, lent.share(&state.holds), since(state.given), *place);
            }
        }
        let mut ahead: Vec<usize> = (0..line.len())
            .filter(|at| turns[*at] < turns[place])
            .collect();
        ahead.sort_by_key(|at| turns[*at]);
        Turn {
            ahead: ahead
                .into_iter()
                .map(|at| Ahead {
                    ask: line[at].ask,
                    only: line[at].only,
                    early: !turns[at].0,
                })
                .collect(),
            early: !turns[place].0,
        }
    }

    /// What each server has free once the states ahead have theirs. A state
    /// ahead that fits somewhere now will be given its room when it next
    /// asks, so that much is left for it. One that fits nowhere now leaves
    /// the room to others, unless it waited long: then every server that
    /// could hold it keeps what gets free, until it is enough. So room stands
    /// empty only for a state that waited long, and small states never keep a
    /// large one out.
    fn free_after_those_ahead(&self) -> Vec<(&Member, Room)> {
        let mut free: Vec<(&Member, Room)> = self
            .members
            .iter()
            .map(|m| (m, m.lends.less(m.taken)))
            .collect();
        for ahead in &self.ahead {
            if let Some(at) = roomiest(&free, &ahead.ask, ahead.only) {
                free[at].1 = free[at].1.less(ahead.ask);
            } else if ahead.early {
                for (member, left) in &mut free {
                    if admits(ahead.only, member) && member.lends.holds(&ahead.ask) {
                        *left = left.less(ahead.ask);
                    }
                }
            }
        }
        free
    }

    /// The server `ask` goes to: of those with room for it beside what is
    /// kept for the states ahead, the one with the most memory left.
    pub fn choose(&self, ask: &Room, only: Option<NodeId>) -> Choice {
        if let Some(too_large) = self.too_large(ask, only) {
            return too_large;
        }
        let free = self.free_after_those_ahead();
        match roomiest(&free, ask, only) {
            Some(at) => Choice::On(free[at].0.node_id),
            None => Choice::Full {
                most_free: free
                    .iter()
                    .filter(|(m, _)| m.takes_a_step_now(only) && admits(only, m))
                    .map(|(_, free)| *free)
                    .max_by_key(by_room)
                    .unwrap_or_default(),
            },
        }
    }
}

impl Servers {
    /// Whether `ask` finds no server now and would find one if none were short
    /// of disk space.
    pub fn waits_for_disk(&self, ask: &Room, only: Option<NodeId>) -> bool {
        let mut with_disk = self.clone();
        for member in &mut with_disk.members {
            member.short_of_disk = false;
        }
        !matches!(self.choose(ask, only), Choice::On(_))
            && matches!(with_disk.choose(ask, only), Choice::On(_))
    }
}

/// The refusal of a state no server could hold.
pub fn too_large_sentence(state: &str, ask: &Room, services: usize, most: Option<Room>) -> String {
    let asks = asks_sentence(state, ask, services);
    match most {
        Some(most) => format!(
            "{asks}. The most a server here lends to one step is {most}. Ask for less, or ask an operator for a larger server."
        ),
        None => format!("{asks}. No server here lends room to steps; ask an operator."),
    }
}

/// What a waiting state waits for.
pub fn full_sentence(state: &str, ask: &Room, services: usize, most_free: Room) -> String {
    format!(
        "{}. It waits: the most a server has free now is {most_free}.",
        asks_sentence(state, ask, services)
    )
}

/// What a state waits for when its server is short of disk space; when it does
/// not wait any longer, its failure.
pub fn short_of_disk_sentence(state: &str, ask: &Room, services: usize, waits: bool) -> String {
    let asks = asks_sentence(state, ask, services);
    if waits {
        return format!("{asks}. It waits: the server with room for it is low on disk space.");
    }
    format!(
        "{asks}. It waited {} minutes, and the server with room for it is low on disk space. Run it again later.",
        WAITS_AT_MOST.as_secs() / 60
    )
}

/// A state that waits, as its run's status tells it. The room it waits for
/// comes last: Zaru adds since when to the end of the sentence.
pub fn waiting_sentence(waiting: &Waiting) -> String {
    let place = match waiting.ahead {
        None => String::new(),
        Some(0) => ", the next in line,".to_string(),
        Some(1) => ", with 1 step before it,".to_string(),
        Some(n) => format!(", with {n} steps before it,"),
    };
    let waited = match waiting.waited.as_secs() / 60 {
        0 => "less than a minute".to_string(),
        1 => "1 minute".to_string(),
        n => format!("{n} minutes"),
    };
    format!(
        "Step {}{place} has waited {waited} for a server with {} free.",
        waiting.state, waiting.room
    )
}

/// The failure of a state that waited as long as one may.
pub fn waited_sentence(state: &str, ask: &Room, services: usize, most_free: Room) -> String {
    format!(
        "{}. No server had that much free for {} minutes; the most free now is {most_free}. Run it again later, or ask for less.",
        asks_sentence(state, ask, services),
        WAITS_AT_MOST.as_secs() / 60
    )
}

/// The refusal of an image build that its server never has room for: `most` is
/// what that server lends.
pub fn build_too_large_sentence(state: &str, ask: &Room, most: Option<Room>) -> String {
    let why = match most.filter(|most| *most != Room::default()) {
        Some(most) => format!(
            "The server that builds images lends at most {most}. Ask an operator for more room there, or for a smaller limit for builds."
        ),
        None => "The server that was to build it lends no room; ask an operator.".to_string(),
    };
    format!("The build in step {state} needs {ask}. {why}")
}

/// The end of an image build that waited for room for `waited` and did not
/// start.
pub fn build_waited_sentence(
    state: &str,
    ask: &Room,
    waited: Duration,
    most_free: Option<Room>,
) -> String {
    let now = most_free.map_or_else(String::new, |free| format!("; it has {free} free now"));
    format!(
        "The build in step {state} needs {ask}. Its server did not have that much free for {} minutes{now}. Run it again later.",
        waited.as_secs().div_ceil(60)
    )
}

/// The refusal of a step or a service on a server its state has no room on.
pub fn elsewhere_sentence(state: &str) -> String {
    format!("Step {state} was given room on another server than the one it reached. Run it again.")
}

/// The refusal of a step or a service that its state's room does not hold.
pub fn outside_its_room_sentence(state: &str) -> String {
    format!(
        "Step {state} does not fit in the room it was given: its workflow was changed while the run went on, or the step is still running from before. Run it again."
    )
}

/// Why a state whose image only one server has does not start there: `choice`
/// is what it found on that server, and `waits` whether it asks again.
pub fn one_server_sentence(
    state: &str,
    ask: &Room,
    services: usize,
    choice: &Choice,
    waits: bool,
) -> String {
    let why = match choice {
        Choice::Full { most_free } if waits => {
            format!("It waits: that server has {most_free} free now.")
        }
        Choice::Full { most_free } => format!(
            "That server did not have that much free for {} minutes; it has {most_free} free now. Run it again later, or ask for less.",
            WAITS_AT_MOST.as_secs() / 60
        ),
        Choice::TooLarge { most: Some(most) } => format!(
            "That server lends at most {most} to one step. Ask for less, or ask an operator for more room there."
        ),
        Choice::TooLarge { most: None } | Choice::On(_) => {
            "That server takes no steps now; ask an operator.".to_string()
        }
    };
    format!(
        "{}. It uses an image its run built, which only one server has. {why}",
        asks_sentence(state, ask, services)
    )
}

fn asks_sentence(state: &str, ask: &Room, services: usize) -> String {
    match services {
        0 => format!("Step {state} asks for {ask}"),
        1 => format!("Step {state} asks for {ask}, its service included"),
        n => format!("Step {state} asks for {ask}, its {n} services included"),
    }
}

/// The limits a container with `resources` runs under: its own, and the
/// unnamed amounts for what it does not name.
pub fn limits_of(resources: Option<&ContainerResources>) -> ContainerResources {
    let room = Room::of(resources);
    ContainerResources {
        cpu: Some(u32::try_from(room.cpu_millis).unwrap_or(u32::MAX)),
        memory: Some(
            resources
                .and_then(|r| r.memory.clone())
                .filter(|named| memory_bytes(named).is_some())
                .unwrap_or_else(|| format!("{}Gi", UNNAMED_MEMORY_BYTES / GIB)),
        ),
        timeout: resources.and_then(|r| r.timeout),
    }
}

/// The first state of `workflow`, by name, that no server could hold, as the
/// sentence its run is refused with.
pub fn workflow_refusal(workflow: &Workflow, servers: &Servers) -> Option<String> {
    let mut states: Vec<_> = workflow.spec.states.iter().collect();
    states.sort_by(|(a, _), (b, _)| a.as_str().cmp(b.as_str()));
    states.into_iter().find_map(|(name, state)| {
        let ask = asked_by(state)?;
        match servers.too_large(&ask, None)? {
            Choice::TooLarge { most } => Some(too_large_sentence(
                name.as_str(),
                &ask,
                state.services.len(),
                most,
            )),
            _ => None,
        }
    })
}

/// One state of one run asking for room.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct StepAsk {
    pub tenant_id: TenantId,
    pub run: Uuid,
    pub state: String,
    pub room: Room,
    /// The one server it may run on, because its image exists only there
    /// (ADR-174 D6).
    pub only: Option<NodeId>,
}

/// What an ask found.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub struct Found {
    pub choice: Choice,
    /// How long the state has waited, by the store's clock.
    pub waited: Duration,
}

/// A state that has no room yet.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct Waiting {
    pub state: String,
    pub room: Room,
    /// When it first asked.
    pub since: chrono::DateTime<chrono::Utc>,
    /// How long ago that is, by the store's clock.
    pub waited: Duration,
    /// How many states went before it when it last asked, if it is known.
    pub ahead: Option<u64>,
}

/// Where a server says that it is short of disk space for steps.
#[async_trait]
pub trait ShortOfDisk: Send + Sync {
    async fn short_of_disk(&self, node: NodeId, short: bool) -> anyhow::Result<()>;
}

/// What each member lends and what is taken of it.
#[async_trait]
pub trait StepRoomRepository: Send + Sync {
    /// `node` lends `room` from now on, and takes steps.
    async fn lend(&self, node: NodeId, room: Room) -> anyhow::Result<()>;
    /// Whether `node` takes steps from now on: `false` while it cannot run a
    /// container. It lends what it lent.
    async fn takes_steps(&self, node: NodeId, takes: bool) -> anyhow::Result<()>;
    /// Every server a step could go to.
    async fn servers(&self) -> anyhow::Result<Servers>;
    /// Take room for `ask`, or a place among the waiting. Two asks are never
    /// given the same room, whichever members they come through. Asked again
    /// by a state that has its room, the answer is the same server while it
    /// takes steps or is drained.
    async fn take(&self, ask: &StepAsk) -> anyhow::Result<Found>;
    /// What `state` of `run` took, and the server it is on; `None` when it
    /// has no room.
    async fn held(
        &self,
        tenant: &TenantId,
        run: Uuid,
        state: &str,
    ) -> anyhow::Result<Option<(NodeId, Room)>>;
    /// Give back what a state took, or its place among the waiting.
    async fn give_back(&self, tenant: &TenantId, run: Uuid, state: &str) -> anyhow::Result<()>;
    /// The states of unfinished runs that have room on `node`, each with its
    /// workspace and its run.
    async fn taken_on(&self, node: NodeId) -> anyhow::Result<Vec<(TenantId, Uuid, String)>>;
    /// The states of `run` that wait now, the longest first.
    async fn waiting(&self, tenant: &TenantId, run: Uuid) -> anyhow::Result<Vec<Waiting>>;
}

#[cfg(test)]
mod tests {
    use super::*;

    fn room(gib: u64, cpus: u64) -> Room {
        Room {
            cpu_millis: cpus * 1_000,
            memory_bytes: gib * GIB,
        }
    }

    fn member(n: u128, lends: Room, taken: Room) -> Member {
        Member {
            node_id: NodeId(Uuid::from_u128(n)),
            lends,
            taken,
            takes_steps: true,
            drained: false,
            short_of_disk: false,
        }
    }

    fn servers(members: Vec<Member>) -> Servers {
        Servers {
            members,
            ..Default::default()
        }
    }

    const NOTHING: Room = Room {
        cpu_millis: 0,
        memory_bytes: 0,
    };

    #[test]
    fn a_step_never_goes_to_a_server_that_lends_less_than_it_asks_for() {
        let small = member(1, room(3, 1), NOTHING);
        let large = member(2, room(20, 6), room(16, 5));
        let both = servers(vec![small, large]);
        assert_eq!(both.choose(&room(4, 1), None), Choice::On(large.node_id));
        assert_eq!(
            both.choose(&room(8, 4), None),
            Choice::Full {
                most_free: room(4, 1)
            },
            "the small server is idle and still not chosen"
        );
        assert_eq!(
            both.choose(&room(2, 2), None),
            Choice::Full {
                most_free: room(4, 1)
            },
            "CPU counts as memory does"
        );
    }

    #[test]
    fn a_server_short_of_disk_space_takes_no_new_step_and_none_is_too_large_for_it() {
        let small = member(1, room(8, 4), NOTHING);
        let mut large = member(2, room(20, 8), NOTHING);
        large.short_of_disk = true;
        let both = servers(vec![small, large]);
        assert_eq!(both.choose(&room(2, 1), None), Choice::On(small.node_id));
        assert!(!both.waits_for_disk(&room(2, 1), None));
        let ask = room(16, 4);
        assert_eq!(
            both.choose(&ask, None),
            Choice::Full {
                most_free: room(8, 4)
            }
        );
        assert!(both.waits_for_disk(&ask, None));
        assert!(!both.waits_for_disk(&ask, Some(small.node_id)));

        // Taken already: it waits for room and not for the disk alone.
        large.taken = room(10, 4);
        assert!(!servers(vec![small, large]).waits_for_disk(&ask, None));
    }

    #[test]
    fn of_the_servers_with_room_the_one_with_the_most_memory_left_takes_it() {
        let busy = member(1, room(20, 8), room(14, 2));
        let idle = member(2, room(8, 4), NOTHING);
        assert_eq!(
            servers(vec![busy, idle]).choose(&room(2, 1), None),
            Choice::On(idle.node_id)
        );
    }

    #[test]
    fn a_step_too_large_for_every_server_is_said_to_be_with_the_numbers() {
        let here = servers(vec![
            member(1, room(3, 1), NOTHING),
            member(2, room(12, 6), room(12, 6)),
        ]);
        let ask = room(16, 8);
        let Choice::TooLarge { most } = here.choose(&ask, None) else {
            panic!("16 GiB fits no server here");
        };
        assert_eq!(
            too_large_sentence("CHECK", &ask, 0, most),
            "Step CHECK asks for 16 GiB and 8 CPUs. The most a server here lends to one step is 12 GiB and 6 CPUs. Ask for less, or ask an operator for a larger server."
        );
    }

    /// zaru Q-139: production's three small servers name `0` CPUs and `0` GiB.
    #[test]
    fn a_server_that_lends_nothing_is_never_given_a_step() {
        let smallest = Room {
            cpu_millis: 1,
            memory_bytes: 1,
        };
        let refused = Choice::TooLarge {
            most: Some(NOTHING),
        };
        let small = member(1, NOTHING, NOTHING);
        let busy = servers(vec![small, member(2, room(16, 7), room(16, 7))]);
        assert!(
            matches!(busy.choose(&smallest, None), Choice::Full { .. }),
            "the smallest step waits for the large server"
        );
        assert_eq!(
            busy.choose(&smallest, Some(small.node_id)),
            refused,
            "nor a step whose image only the small server has"
        );
        assert_eq!(servers(vec![small]).choose(&smallest, None), refused);
    }

    #[test]
    fn a_large_server_that_restarts_makes_a_step_wait_and_refuses_nothing() {
        let mut large = member(2, room(20, 8), NOTHING);
        large.takes_steps = false;
        let here = servers(vec![member(1, room(3, 1), NOTHING), large]);
        assert!(matches!(
            here.choose(&room(16, 8), None),
            Choice::Full { .. }
        ));
    }

    #[test]
    fn nothing_is_too_large_while_a_member_has_not_said_what_it_lends() {
        let here = Servers {
            one_is_silent: true,
            ..servers(vec![member(1, room(3, 1), NOTHING)])
        };
        assert!(matches!(
            here.choose(&room(16, 8), None),
            Choice::Full { .. }
        ));
        assert!(matches!(here.choose(&room(2, 1), None), Choice::On(_)));
    }

    #[test]
    fn room_a_step_ahead_cannot_use_goes_to_one_that_fits() {
        let small = member(1, room(3, 2), NOTHING);
        let large = member(2, room(20, 8), room(8, 2));
        let here = Servers {
            ahead: vec![Ahead {
                ask: room(16, 4),
                only: None,
                early: false,
            }],
            ..servers(vec![small, large])
        };
        assert_eq!(here.choose(&room(4, 1), None), Choice::On(large.node_id));
    }

    #[test]
    fn a_step_ahead_that_fits_keeps_its_room_on_the_one_server_it_goes_to() {
        let first = member(1, room(8, 4), NOTHING);
        let second = member(2, room(6, 4), NOTHING);
        let here = Servers {
            ahead: vec![Ahead {
                ask: room(5, 2),
                only: None,
                early: false,
            }],
            ..servers(vec![first, second])
        };
        assert_eq!(here.choose(&room(6, 4), None), Choice::On(second.node_id));
        assert_eq!(
            here.choose(&room(7, 1), None),
            Choice::Full {
                most_free: room(6, 4)
            }
        );
    }

    #[test]
    fn small_steps_leave_the_room_a_large_one_that_waited_long_waits_for() {
        let small = member(1, room(3, 2), NOTHING);
        let large = member(2, room(20, 8), room(8, 2));
        let here = Servers {
            ahead: vec![Ahead {
                ask: room(16, 4),
                only: None,
                early: true,
            }],
            ..servers(vec![small, large])
        };
        assert_eq!(here.choose(&room(2, 1), None), Choice::On(small.node_id));
        assert!(
            matches!(here.choose(&room(4, 1), None), Choice::Full { .. }),
            "the large server's free room is the earlier step's"
        );
    }

    #[test]
    fn a_waiting_step_says_how_long_it_has_waited_and_how_many_go_before_it() {
        let waiting = |waited, ahead| {
            waiting_sentence(&Waiting {
                state: "CHECK".to_string(),
                room: room(8, 4),
                since: chrono::DateTime::UNIX_EPOCH,
                waited: Duration::from_secs(waited),
                ahead,
            })
        };
        assert_eq!(
            waiting(750, Some(3)),
            "Step CHECK, with 3 steps before it, has waited 12 minutes for a server with 8 GiB and 4 CPUs free."
        );
        assert_eq!(
            waiting(60, Some(1)),
            "Step CHECK, with 1 step before it, has waited 1 minute for a server with 8 GiB and 4 CPUs free."
        );
        assert_eq!(
            waiting(59, Some(0)),
            "Step CHECK, the next in line, has waited less than a minute for a server with 8 GiB and 4 CPUs free."
        );
        assert_eq!(
            waiting(7_200, None),
            "Step CHECK has waited 120 minutes for a server with 8 GiB and 4 CPUs free."
        );
    }

    fn in_line(customer: &str, ask: Room, waited: u64, holds: Room) -> InLine {
        InLine {
            customer: customer.to_string(),
            ask,
            only: None,
            waited: Duration::from_secs(waited),
            holds,
            given: None,
            early: None,
            run_holds: NOTHING,
            run_given: None,
        }
    }

    /// `state`, of a run that holds `holds` and had room `given` seconds ago.
    fn of_run(state: InLine, holds: Room, given: Option<u64>) -> InLine {
        InLine {
            run_holds: holds,
            run_given: given.map(Duration::from_secs),
            ..state
        }
    }

    fn asks(turn: &Turn) -> Vec<Room> {
        turn.ahead.iter().map(|ahead| ahead.ask).collect()
    }

    #[test]
    fn the_customer_that_holds_the_least_goes_first_and_its_own_steps_by_age() {
        let here = servers(vec![member(1, room(8, 4), room(6, 3))]);
        let line = [
            in_line("busy", room(1, 1), 300, room(6, 3)),
            in_line("busy", room(2, 1), 200, room(6, 3)),
            in_line("idle", room(3, 1), 0, NOTHING),
        ];
        assert!(asks(&here.turn(&line, 2)).is_empty());
        assert_eq!(asks(&here.turn(&line, 0)), [room(3, 1)]);
        assert_eq!(asks(&here.turn(&line, 1)), [room(3, 1), room(1, 1)]);
    }

    #[test]
    fn the_runs_of_a_customer_take_turns_as_customers_do() {
        let here = servers(vec![member(1, room(16, 8), room(8, 4))]);
        let step = |gib, waited| in_line("one", room(gib, 1), waited, room(8, 4));
        let line = [
            of_run(step(1, 300), room(8, 4), Some(100)),
            of_run(step(2, 200), NOTHING, Some(5)),
            of_run(step(3, 100), NOTHING, Some(50)),
            of_run(step(4, 50), NOTHING, Some(50)),
            of_run(step(5, 0), NOTHING, None),
        ];
        assert!(asks(&here.turn(&line, 4)).is_empty(), "it never had room");
        assert_eq!(asks(&here.turn(&line, 2)), [room(5, 1)]);
        assert_eq!(asks(&here.turn(&line, 3)), [room(5, 1), room(3, 1)]);
        assert_eq!(
            asks(&here.turn(&line, 0)),
            [room(5, 1), room(3, 1), room(4, 1), room(2, 1)],
            "the run that holds the most goes last, however old its step"
        );
    }

    #[test]
    fn the_turns_of_a_customers_runs_change_nothing_for_other_customers() {
        let here = servers(vec![member(1, room(16, 8), room(8, 4))]);
        let line = [
            of_run(in_line("a", room(1, 1), 300, room(4, 2)), room(4, 2), None),
            of_run(in_line("b", room(2, 1), 200, room(4, 2)), room(4, 2), None),
            of_run(in_line("a", room(3, 1), 100, room(4, 2)), NOTHING, None),
        ];
        assert!(asks(&here.turn(&line, 2)).is_empty());
        assert_eq!(asks(&here.turn(&line, 1)), [room(3, 1)]);
        assert_eq!(asks(&here.turn(&line, 0)), [room(3, 1), room(2, 1)]);
    }

    #[test]
    fn what_a_customer_holds_is_its_larger_part_of_the_cpu_or_the_memory() {
        let here = servers(vec![member(1, room(8, 4), room(4, 4))]);
        let line = [
            in_line("cpu", room(1, 1), 60, room(1, 3)),
            in_line("memory", room(2, 1), 0, room(3, 1)),
        ];
        assert_eq!(asks(&here.turn(&line, 0)), [room(2, 1)]);
        assert!(asks(&here.turn(&line, 1)).is_empty());
    }

    #[test]
    fn of_customers_that_hold_the_same_the_one_served_longest_ago_goes_first() {
        let here = servers(vec![member(1, room(8, 4), NOTHING)]);
        let mut line = [
            in_line("just now", room(1, 1), 300, NOTHING),
            in_line("before", room(2, 1), 200, NOTHING),
            in_line("never", room(3, 1), 0, NOTHING),
        ];
        line[0].given = Some(Duration::from_secs(5));
        line[1].given = Some(Duration::from_secs(50));
        assert!(asks(&here.turn(&line, 2)).is_empty());
        assert_eq!(asks(&here.turn(&line, 1)), [room(3, 1)]);
        assert_eq!(asks(&here.turn(&line, 0)), [room(3, 1), room(2, 1)]);
    }

    #[test]
    fn a_step_that_waited_long_goes_first_whatever_its_customer_holds() {
        let here = servers(vec![member(1, room(8, 4), room(6, 3))]);
        let mut line = [
            in_line("busy", room(8, 4), 600, room(6, 3)),
            in_line("busy", room(1, 1), 600, room(6, 3)),
            in_line("idle", room(2, 1), 599, NOTHING),
        ];
        let first = here.turn(&line, 0);
        assert!(first.early);
        assert!(asks(&first).is_empty());
        assert!(!here.turn(&line, 1).early, "its customer's oldest alone");
        let after = here.turn(&line, 2);
        assert_eq!(asks(&after), [room(8, 4)]);
        assert!(after.ahead[0].early, "its room is kept for it");

        line[0].early = Some(Duration::from_secs(599));
        let again = here.turn(&line, 0);
        assert!(!again.early, "once in ten minutes for each customer");
        assert_eq!(asks(&again), [room(2, 1)]);
    }

    #[test]
    fn a_step_whose_image_is_on_one_server_waits_for_that_server_alone() {
        let full = member(1, room(8, 4), room(8, 4));
        let idle = member(2, room(20, 8), NOTHING);
        let here = servers(vec![full, idle]);
        assert!(matches!(
            here.choose(&room(4, 1), Some(full.node_id)),
            Choice::Full { .. }
        ));
        assert_eq!(
            here.choose(&room(10, 1), Some(full.node_id)),
            Choice::TooLarge {
                most: Some(room(8, 4))
            },
            "refused by that server's amounts alone"
        );
    }

    #[test]
    fn what_names_no_size_counts_as_one_cpu_and_two_gib() {
        assert_eq!(Room::of(None), room(2, 1));
        let half = ContainerResources {
            cpu: Some(500),
            memory: None,
            timeout: None,
        };
        assert_eq!(
            Room::of(Some(&half)),
            Room {
                cpu_millis: 500,
                memory_bytes: 2 * GIB
            }
        );
    }

    #[test]
    fn a_memory_limit_is_read_in_every_form_the_engine_takes() {
        for (text, bytes) in [
            ("512Mi", 512 * MIB),
            ("2g", 2 * GIB),
            ("2GB", 2 * GIB),
            ("1024k", MIB),
            ("1073741824", GIB),
        ] {
            assert_eq!(memory_bytes(text), Some(bytes), "{text}");
        }
        for none in ["", "lots", "0", "-1g"] {
            assert_eq!(memory_bytes(none), None, "{none:?}");
        }
    }

    /// Nobody has to remember a line for production to be safe.
    #[test]
    fn a_server_nobody_described_keeps_a_reserve_for_production() {
        let machine = |total: Room, available_gib: u64| Machine {
            total,
            available_memory_bytes: available_gib * GIB,
        };
        assert_eq!(
            machine(room(7, 2), 5).lends(),
            room(3, 1),
            "what is free now less 2 GiB, and all CPUs but one"
        );
        assert_eq!(
            machine(room(32, 8), 30).lends(),
            room(16, 7),
            "never more than half: at core's start, production may not be up yet"
        );
        assert!(!machine(room(7, 2), 5).lends().holds(&room(8, 1)));
        assert_eq!(machine(room(7, 2), 2).lends(), NOTHING);
        assert_eq!(machine(room(16, 1), 15).lends(), NOTHING, "no CPU to spare");
    }

    #[test]
    fn an_amount_is_written_as_a_person_reads_it() {
        assert_eq!(room(1, 1).to_string(), "1 GiB and 1 CPU");
        let odd = Room {
            cpu_millis: 1_500,
            memory_bytes: GIB + GIB / 2,
        };
        assert_eq!(odd.to_string(), "1.5 GiB and 1.5 CPUs");
        let little = Room {
            cpu_millis: 500,
            memory_bytes: 512 * MIB,
        };
        assert_eq!(little.to_string(), "512 MiB and 0.5 CPUs");
    }
}
