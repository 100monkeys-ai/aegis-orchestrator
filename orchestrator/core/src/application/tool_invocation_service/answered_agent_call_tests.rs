//! An agent's call that waited for its person's answer (ADR-126) and the
//! profiles of its run (AEGIS ADR-140 D7), from the call to the request the
//! gateway receives.

use super::*;

impl World {
    /// The agent's run as its start wrote it: `input`.
    fn agent_run(&self, input: Value) {
        let mut runs = self.h.executions.0.lock().unwrap();
        for run in runs.values_mut() {
            run.input.input = input.clone();
        }
    }

    /// The agent's run that chose the older connection, on `profile` and
    /// bounded by `bound`.
    fn agent_run_on(&self, profile: uuid::Uuid, bound: Option<uuid::Uuid>) {
        let mut input = self.choosing();
        input["profile"] = json!(profile.to_string());
        if let Some(bound) = bound {
            input["profile_bounds"] = json!([bound.to_string()]);
        }
        self.agent_run(input);
    }

    /// The agent's call of `PUSH_FILES` in its run, answered "once" after
    /// `meanwhile`: its card as it was decided.
    async fn agent_call(&self, meanwhile: impl FnOnce()) -> ToolApprovalRequest {
        let token = self
            .h
            .session_for(self.h.agent_id, self.h.execution, &["*"])
            .await;
        let answer = self
            .h
            .route_with_meta(&token, PUSH_FILES, None)
            .await
            .expect("the gate answers");
        assert_eq!(answer["status"], "approval_pending", "{answer}");
        let card = self
            .card(self.h.execution.0)
            .await
            .expect("the call waits for an answer");
        meanwhile();
        approve_once(&self.h, &self.approvals, &card).await
    }
}

/// Every profile of the run lists the tool when the call is made, not only
/// when its card was: a tool taken off either list meanwhile is not called.
#[tokio::test(flavor = "multi_thread", worker_threads = 2)]
async fn an_answered_agent_call_runs_only_a_tool_every_profile_of_its_run_lists() {
    let (all, reads) = (vec!["github.*"], vec!["github.get_file"]);
    for (of_own, of_bound) in [(&reads, &all), (&all, &reads)] {
        let w = World::new().await;
        let (own, bound) = (uuid::Uuid::new_v4(), uuid::Uuid::new_v4());
        let named = |id: uuid::Uuid, tools: &Vec<&'static str>| Named {
            id,
            connection: Some(w.chosen),
            tools: tools.clone(),
        };
        w.profiles.set(vec![named(own, &all), named(bound, &all)]);
        w.agent_run_on(own, Some(bound));

        let decided = w
            .agent_call(|| {
                w.profiles
                    .set(vec![named(own, of_own), named(bound, of_bound)])
            })
            .await;

        assert!(decided.error.is_some(), "the call was made");
        assert!(w.sent().is_empty(), "a request went out");
    }
}

/// The connections are asked for again when the call is made: one that either
/// profile of the run no longer holds, whether it holds none or another now,
/// is not used.
#[tokio::test(flavor = "multi_thread", worker_threads = 2)]
async fn an_answered_agent_call_uses_only_a_connection_every_profile_still_holds() {
    let another = CredentialBindingId(uuid::Uuid::new_v4());
    for case in 0..4 {
        let (own_changes, holds_another) = (case % 2 == 0, case >= 2);
        let w = World::new().await;
        let (own, bound) = (uuid::Uuid::new_v4(), uuid::Uuid::new_v4());
        let named = |id: uuid::Uuid, connection: Option<CredentialBindingId>| Named {
            id,
            connection,
            tools: vec!["github.*"],
        };
        let held = Some(w.chosen);
        let now = holds_another.then_some(another);
        let (of_own, of_bound) = match own_changes {
            true => (now, held),
            false => (held, now),
        };
        w.profiles.set(vec![named(own, held), named(bound, held)]);
        w.agent_run_on(own, Some(bound));

        let decided = w
            .agent_call(|| {
                w.profiles
                    .set(vec![named(own, of_own), named(bound, of_bound)])
            })
            .await;

        assert!(decided.error.is_some(), "case {case}: the call was made");
        assert!(w.sent().is_empty(), "case {case}: a request went out");
    }
}

/// A profile of the run that cannot be read as its person's when the call is
/// made, the run's own or one bounding it, lets nothing through.
#[tokio::test(flavor = "multi_thread", worker_threads = 2)]
async fn an_answered_agent_call_of_a_run_whose_profile_cannot_be_read_is_not_made() {
    for own_is_gone in [true, false] {
        let w = World::new().await;
        let (own, bound) = (uuid::Uuid::new_v4(), uuid::Uuid::new_v4());
        let named = |id: uuid::Uuid| Named {
            id,
            connection: Some(w.chosen),
            tools: vec!["github.*"],
        };
        w.profiles.set(vec![named(own), named(bound)]);
        w.agent_run_on(own, Some(bound));
        let left = match own_is_gone {
            true => bound,
            false => own,
        };

        let decided = w.agent_call(|| w.profiles.set(vec![named(left)])).await;

        assert!(decided.error.is_some(), "{own_is_gone}: the call was made");
        assert!(w.sent().is_empty(), "{own_is_gone}: a request went out");
    }
}

/// A run whose profiles are as they were, and a run on no profile, are
/// answered as before: the call goes out with the connection the run chose.
#[tokio::test(flavor = "multi_thread", worker_threads = 2)]
async fn an_answered_agent_call_of_an_unchanged_or_of_no_profile_is_made_as_before() {
    for on_a_profile in [true, false] {
        let w = World::new().await;
        if on_a_profile {
            let profile = uuid::Uuid::new_v4();
            w.profiles.set(vec![Named {
                id: profile,
                connection: Some(w.chosen),
                tools: vec!["github.*"],
            }]);
            w.agent_run_on(profile, None);
        } else {
            w.agent_run(w.choosing());
        }

        let decided = w.agent_call(|| {}).await;

        assert_eq!(decided.error, None, "on a profile: {on_a_profile}");
        assert_eq!(
            credentials_received(&w.stub),
            vec![GITHUB_CHOSEN.to_string()],
            "on a profile: {on_a_profile}"
        );
    }
}

/// Of two connections the run chose, the call is made with the one its
/// profile still holds when the answer comes.
#[tokio::test(flavor = "multi_thread", worker_threads = 2)]
async fn an_answered_agent_call_keeps_the_connection_its_profile_still_holds() {
    let w = World::new().await;
    let other = w
        .vault
        .bind(
            &w.h.tenant,
            USER,
            GITHUB,
            CredentialType::Secret,
            &[("value", "Mk17-github-other-token")],
            &[],
        )
        .await;
    let profile = uuid::Uuid::new_v4();
    w.profiles.set(vec![Named {
        id: profile,
        connection: Some(w.chosen),
        tools: vec!["github.*"],
    }]);
    w.agent_run(json!({
        "contexts": { GITHUB: [w.chosen.0.to_string(), other.0.to_string()] },
        "profile": profile.to_string(),
    }));

    let decided = w.agent_call(|| {}).await;

    assert_eq!(decided.error, None, "the call was not made");
    assert_eq!(
        credentials_received(&w.stub),
        vec![GITHUB_CHOSEN.to_string()],
        "the call went out with another connection"
    );
}
