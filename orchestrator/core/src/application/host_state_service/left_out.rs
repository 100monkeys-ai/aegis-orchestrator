//! What an apply or a plan says of the hosts it did not do: each by name, so
//! that three of four never reads as all.

use super::*;

/// How much of one host's reason the sentence repeats; the run holds it whole.
const REASON_CHARS: usize = 300;

/// The run in one sentence, or None when it did every host. `names`: each
/// host's name by its id in the run; a host with none is named by its id.
fn sentence(run: &HostStateRun, names: &BTreeMap<String, String>) -> Option<String> {
    let name = |id: &String| names.get(id).unwrap_or(id).clone();
    let done = run.hosts.iter().filter(|h| h.ok).count();
    let all = run.hosts.len() + run.skipped.len();
    if done == all {
        return None;
    }
    let act = if run.check { "checked" } else { "applied to" };
    let mut parts = vec![format!("{act} {done} of {all} hosts")];
    for host in run.hosts.iter().filter(|h| !h.ok) {
        let why = host.error.as_deref().unwrap_or("a resource failed");
        let why: String = why.chars().take(REASON_CHARS).collect();
        parts.push(format!("{} failed: {why}", name(&host.node_id)));
    }
    for (host, why) in &run.skipped {
        parts.push(format!("{}: {why}", name(host)));
    }
    Some(parts.join("; "))
}

impl HostStateService {
    /// `run` with its sentence, when it did not do every host.
    pub async fn told(&self, tenant: &TenantId, mut run: HostStateRun) -> HostStateRun {
        if run.skipped.is_empty() && run.hosts.iter().all(|h| h.ok) {
            return run;
        }
        run.summary = sentence(&run, &self.resolver.host_names(tenant).await);
        run
    }
}
