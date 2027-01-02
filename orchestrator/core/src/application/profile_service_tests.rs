// Copyright (c) 2026 100monkeys.ai
// SPDX-License-Identifier: AGPL-3.0
//! The profile service (AEGIS ADR-140 D1 to D5) over the in-memory store, a
//! fixed set of the owner's bindings, a security context like the
//! deployment's `zaru-free` and a small tool catalogue.

use std::sync::{Arc, Mutex};

use async_trait::async_trait;
use chrono::Utc;
use serde_json::{json, Value};

use super::{
    AvailableTool, ProfileBindingSource, ProfileDraft, ProfileError, ProfilePatch, ProfileService,
    ProfileToolCatalogue,
};
use crate::domain::credential::{
    CalendarSettings, CredentialBindingId, CredentialMetadata, CredentialProvider, CredentialScope,
    CredentialStatus, CredentialType, MailSecurity, MailboxSettings, UserCredentialBinding,
};
use crate::domain::iam::{IdentityKind, UserIdentity, ZaruTier};
use crate::domain::profile::{narrow_refusal, ProfileId, NAME_TAKEN_REFUSAL, REPOSITORY_REFUSAL};
use crate::domain::secrets::SecretPath;
use crate::domain::security_context::repository::SecurityContextRepository;
use crate::domain::security_context::{Capability, SecurityContext, SecurityContextMetadata};
use crate::domain::tenant::TenantId;
use crate::infrastructure::repositories::postgres_profile::InMemoryProfileRepository;
use crate::infrastructure::security_context::InMemorySecurityContextRepository;

const OWNER: &str = "owner-sub";
const OTHER: &str = "other-sub";

fn person(sub: &str) -> UserIdentity {
    UserIdentity {
        sub: sub.into(),
        realm_slug: "zaru-consumer".into(),
        email: None,
        email_verified: false,
        name: None,
        identity_kind: IdentityKind::ConsumerUser {
            zaru_tier: ZaruTier::Free,
            tenant_id: tenant_of(sub),
        },
    }
}

fn tenant_of(sub: &str) -> TenantId {
    TenantId::for_consumer_user(sub).expect("per-user tenant id")
}

fn binding(
    owner: &str,
    label: &str,
    credential_type: CredentialType,
    provider: &str,
) -> UserCredentialBinding {
    UserCredentialBinding {
        id: CredentialBindingId::new(),
        owner_user_id: owner.to_string(),
        tenant_id: tenant_of(owner),
        credential_type,
        provider: CredentialProvider::new(provider),
        secret_path: SecretPath::new("aegis-system", "kv", "test/key"),
        scope: CredentialScope::Personal,
        status: CredentialStatus::Active,
        metadata: CredentialMetadata {
            label: label.to_string(),
            tags: None,
            service_url: None,
            external_account_id: None,
            oauth_scopes: None,
            mailbox: None,
            reach: None,
            calendar: None,
            credential_template: None,
            secret_replaced_at: None,
            app: None,
        },
        grants: Vec::new(),
        created_at: Utc::now(),
        updated_at: Utc::now(),
    }
}

fn mailbox_settings(address: &str) -> MailboxSettings {
    MailboxSettings {
        address: address.to_string(),
        display_name: None,
        imap_host: "imap.example.com".into(),
        imap_port: 993,
        imap_security: MailSecurity::Tls,
        smtp_host: "smtp.example.com".into(),
        smtp_port: 465,
        smtp_security: MailSecurity::Tls,
        username: address.to_string(),
    }
}

/// The owner's Gmail (an OAuth binding with mail and calendar settings), a
/// second mailbox by IMAP, a GitHub binding, and another person's mailbox.
struct Bindings {
    gmail: UserCredentialBinding,
    imap: UserCredentialBinding,
    github: UserCredentialBinding,
    others: UserCredentialBinding,
}

fn bindings() -> Bindings {
    let mut gmail = binding(OWNER, "Gmail", CredentialType::OAuth2, "google");
    gmail.metadata.mailbox = Some(mailbox_settings("owner@example.com"));
    gmail.metadata.calendar = Some(CalendarSettings {
        server: "https://apidata.googleusercontent.com/caldav/v2/".into(),
        principal: "owner@example.com/user".into(),
        address: "owner@example.com".into(),
    });
    let mut imap = binding(OWNER, "Work mail", CredentialType::Mailbox, "imap");
    imap.metadata.mailbox = Some(mailbox_settings("owner@work.example"));
    let github = binding(OWNER, "GitHub", CredentialType::OAuth2, "github");
    let mut others = binding(OTHER, "Theirs", CredentialType::Mailbox, "imap");
    others.metadata.mailbox = Some(mailbox_settings("other@example.com"));
    Bindings {
        gmail,
        imap,
        github,
        others,
    }
}

/// The bindings every person holds, changeable by a test.
struct HeldBindings(Mutex<Vec<UserCredentialBinding>>);

#[async_trait]
impl ProfileBindingSource for HeldBindings {
    /// Every binding the person holds, in whichever tenant: the profile
    /// service keeps only the profile's own (Zaru ADR-0085 S5).
    async fn owner_bindings(
        &self,
        _tenant_id: &TenantId,
        user_sub: &str,
    ) -> anyhow::Result<Vec<UserCredentialBinding>> {
        Ok(self
            .0
            .lock()
            .unwrap()
            .iter()
            .filter(|b| b.owner_user_id == user_sub)
            .cloned()
            .collect())
    }
}

struct Catalogue;

impl ProfileToolCatalogue for Catalogue {
    fn builtin_tools(&self) -> Vec<(String, String)> {
        [
            ("mail.list", "Lists threads."),
            ("mail.reply", "Replies in a thread."),
            ("mail.send", "Sends a message."),
            ("mail.delete", "Deletes a thread."),
            ("calendar.list", "Lists events."),
            ("calendar.create", "Creates an event."),
            ("cmd.run", "Runs a command."),
        ]
        .into_iter()
        .map(|(n, d)| (n.to_string(), d.to_string()))
        .collect()
    }
    fn capability_names(&self) -> Vec<String> {
        vec!["github.create_issue".into(), "aegis.git.push".into()]
    }
    fn requires_approval(&self, tool_name: &str) -> bool {
        matches!(
            tool_name,
            "mail.send" | "mail.reply" | "mail.delete" | "calendar.create" | "github.create_issue"
        )
    }
}

fn capability(pattern: &str) -> Capability {
    Capability {
        tool_pattern: pattern.to_string(),
        path_allowlist: None,
        command_allowlist: None,
        subcommand_allowlist: None,
        domain_allowlist: None,
        max_response_size: None,
        rate_limit: None,
        max_concurrent: None,
        env_var_denylist: None,
    }
}

/// Like the deployment's `zaru-free`: the mail tools by name but
/// `mail.delete`, the calendar by family, GitHub by pattern.
async fn contexts() -> Arc<dyn SecurityContextRepository> {
    let repo = InMemorySecurityContextRepository::new();
    repo.save(SecurityContext {
        name: "zaru-free".into(),
        description: "test".into(),
        capabilities: [
            "mail.list",
            "mail.reply",
            "mail.send",
            "calendar.*",
            "github.*",
        ]
        .into_iter()
        .map(capability)
        .collect(),
        deny_list: Vec::new(),
        metadata: SecurityContextMetadata {
            created_at: Utc::now(),
            updated_at: Utc::now(),
            version: 1,
        },
    })
    .await
    .unwrap();
    Arc::new(repo)
}

struct Harness {
    service: ProfileService,
    held: Arc<HeldBindings>,
    b: Bindings,
}

async fn harness() -> Harness {
    let b = bindings();
    let held = Arc::new(HeldBindings(Mutex::new(vec![
        b.gmail.clone(),
        b.imap.clone(),
        b.github.clone(),
        b.others.clone(),
    ])));
    let service = ProfileService::new(
        Arc::new(InMemoryProfileRepository::new()),
        held.clone(),
        contexts().await,
        Arc::new(Catalogue),
        None,
    );
    Harness { service, held, b }
}

/// A draft; one that names no `tools` confirms its empty list (P1), as the
/// tests written before P1 made profiles without tools.
fn draft(mut value: Value) -> ProfileDraft {
    if value.get("tools").is_none() {
        value["confirm_none"] = Value::Bool(true);
    }
    serde_json::from_value(value).expect("the draft parses")
}

/// A patch; one of a profile whose list may be empty confirms it (P1).
fn patch(mut value: Value) -> ProfilePatch {
    if value
        .get("tools")
        .is_none_or(|tools| tools.as_array().is_some_and(Vec::is_empty))
    {
        value["confirm_none"] = Value::Bool(true);
    }
    serde_json::from_value(value).expect("the patch parses")
}

fn id_of(b: &UserCredentialBinding) -> String {
    b.id.0.to_string()
}

fn refused(result: Result<impl std::fmt::Debug, ProfileError>) -> String {
    match result {
        Err(ProfileError::Refused(sentence)) => sentence,
        other => panic!("expected a refusal, got {other:?}"),
    }
}

/// D1, D3: the owner makes, reads, lists, changes and deletes a profile;
/// another person reads, changes and deletes none of it.
#[tokio::test]
async fn the_owner_makes_reads_lists_changes_and_deletes_a_profile() {
    let h = harness().await;
    let (owner, tenant) = (person(OWNER), tenant_of(OWNER));
    let made = h
        .service
        .create(
            &owner,
            &tenant,
            draft(json!({
                "name": " Fundraising ",
                "bindings": [id_of(&h.b.gmail), id_of(&h.b.imap), id_of(&h.b.github)],
                "tools": ["mail.reply", "calendar.*"],
                "notes_workspace": "fundraising",
                "instructions": "Keep replies short.",
            })),
        )
        .await
        .expect("the profile is made");
    let id = made.profile.id;
    assert_eq!(made.profile.name, "Fundraising");
    assert_eq!(made.profile.bindings.len(), 3, "two mailboxes and GitHub");
    assert_eq!(
        made.profile.tools.as_strings(),
        vec!["mail.reply", "calendar.*"]
    );

    let read = h.service.get(&owner, &tenant, &id).await.expect("read");
    assert_eq!(read.profile, made.profile);
    assert!(read.bindings.iter().all(|b| b.state == "active"));
    assert_eq!(read.bindings[0].label.as_deref(), Some("Gmail"));

    let changed = h
        .service
        .update(
            &owner,
            &tenant,
            &id,
            patch(json!({"name": "Replies", "tools": [], "instructions": null})),
        )
        .await
        .expect("changed");
    assert_eq!(changed.profile.name, "Replies");
    assert!(changed.profile.tools.0.is_empty());
    assert_eq!(changed.profile.instructions, None);
    assert_eq!(
        changed.profile.notes_workspace.as_deref(),
        Some("fundraising")
    );

    let listed = h.service.list(&owner, &tenant).await.expect("listed");
    assert_eq!(listed.len(), 1);
    assert_eq!(listed[0].profile.name, "Replies");

    let (other, other_tenant) = (person(OTHER), tenant_of(OTHER));
    let mut answered_other = Vec::new();
    answered_other.push(h.service.get(&other, &other_tenant, &id).await.err());
    answered_other.push(
        h.service
            .update(&other, &other_tenant, &id, patch(json!({"name": "Mine"})))
            .await
            .err(),
    );
    answered_other.push(h.service.delete(&other, &other_tenant, &id).await.err());
    assert!(
        answered_other
            .iter()
            .all(|answer| answer == &Some(ProfileError::NotFound)),
        "another person's calls were not answered as for no profile: {answered_other:?}"
    );
    assert!(h
        .service
        .list(&other, &other_tenant)
        .await
        .unwrap()
        .is_empty());

    h.service
        .delete(&owner, &tenant, &id)
        .await
        .expect("deleted");
    assert_eq!(
        h.service.get(&owner, &tenant, &id).await.err(),
        Some(ProfileError::NotFound)
    );
    assert!(h.service.list(&owner, &tenant).await.unwrap().is_empty());
}

/// D1: another person's binding, and the owner's own revoked one, are
/// refused at create and at update.
#[tokio::test]
async fn a_binding_not_the_owners_own_active_one_is_refused() {
    let h = harness().await;
    let (owner, tenant) = (person(OWNER), tenant_of(OWNER));
    let theirs = id_of(&h.b.others);
    let sentence = refused(
        h.service
            .create(
                &owner,
                &tenant,
                draft(json!({"name": "A", "bindings": [theirs]})),
            )
            .await,
    );
    assert_eq!(
        sentence,
        format!("'{theirs}' is not an active connection of yours.")
    );

    h.held.0.lock().unwrap()[1].status = CredentialStatus::Revoked;
    let revoked = id_of(&h.b.imap);
    let mut sentences = vec![refused(
        h.service
            .create(
                &owner,
                &tenant,
                draft(json!({"name": "B", "bindings": [revoked]})),
            )
            .await,
    )];
    let made = h
        .service
        .create(
            &owner,
            &tenant,
            draft(json!({"name": "C", "bindings": [id_of(&h.b.gmail)]})),
        )
        .await
        .expect("made over an active binding");
    sentences.push(refused(
        h.service
            .update(
                &owner,
                &tenant,
                &made.profile.id,
                patch(json!({"bindings": [id_of(&h.b.gmail), revoked]})),
            )
            .await,
    ));
    let expected = format!("'{revoked}' is not an active connection of yours.");
    assert!(
        sentences.iter().all(|s| s == &expected),
        "a revoked binding was not refused with its sentence: {sentences:?}"
    );
}

/// D1: a name the owner already uses, ignoring case, is refused; another
/// person may use it.
#[tokio::test]
async fn a_name_taken_ignoring_case_is_refused() {
    let h = harness().await;
    let (owner, tenant) = (person(OWNER), tenant_of(OWNER));
    let first = h
        .service
        .create(&owner, &tenant, draft(json!({"name": "Fundraising"})))
        .await
        .expect("made");
    let second = h
        .service
        .create(&owner, &tenant, draft(json!({"name": "Other"})))
        .await
        .expect("made");
    let sentences = vec![
        refused(
            h.service
                .create(&owner, &tenant, draft(json!({"name": "FUNDRAISING"})))
                .await,
        ),
        refused(
            h.service
                .update(
                    &owner,
                    &tenant,
                    &second.profile.id,
                    patch(json!({"name": "fundraising "})),
                )
                .await,
        ),
    ];
    assert!(
        sentences.iter().all(|s| s == NAME_TAKEN_REFUSAL),
        "a taken name was not refused: {sentences:?}"
    );
    h.service
        .update(
            &owner,
            &tenant,
            &first.profile.id,
            patch(json!({"name": "fundraising"})),
        )
        .await
        .expect("a profile keeps its own name in another case");
    h.service
        .create(
            &person(OTHER),
            &tenant_of(OTHER),
            draft(json!({"name": "Fundraising"})),
        )
        .await
        .expect("another person may use the name");
}

/// D2: a pattern the owner's security context does not admit for the
/// profile's bindings is refused with D2's sentence: a tool the plan does
/// not allow, a family outside the bindings', a family the plan reaches
/// nothing of; the plan's own tools are accepted.
#[tokio::test]
async fn a_pattern_the_plan_does_not_allow_is_refused_with_the_narrowing_sentence() {
    let h = harness().await;
    let (owner, tenant) = (person(OWNER), tenant_of(OWNER));
    let mailbox_and_github = json!([id_of(&h.b.imap), id_of(&h.b.github)]);
    let mut wrong = Vec::new();
    for pattern in [
        "mail.delete",
        "calendar.*",
        "cmd.run",
        "githubx.*",
        "githubx.list",
    ] {
        let answer = h
            .service
            .create(
                &owner,
                &tenant,
                draft(json!({"name": pattern, "bindings": mailbox_and_github, "tools": [pattern]})),
            )
            .await;
        match answer {
            Err(ProfileError::Refused(sentence)) if sentence == narrow_refusal(pattern) => {}
            other => wrong.push(format!("{pattern}: {other:?}")),
        }
    }
    assert!(
        wrong.is_empty(),
        "patterns not refused with D2's sentence: {wrong:?}"
    );
    assert_eq!(
        narrow_refusal("mail.delete"),
        "A profile can only narrow the tools your plan allows; mail.delete is not one of them."
    );
    h.service
        .create(
            &owner,
            &tenant,
            draft(json!({
                "name": "Allowed",
                "bindings": mailbox_and_github,
                "tools": ["mail.reply", "mail.*", "github.*", "github.create_issue"],
            })),
        )
        .await
        .expect("patterns the plan allows are accepted");
}

/// D3 (the grant's R1): the tools the plan admits for the bindings'
/// families, `gated` for a gated one; a remote server's family answered by
/// its named capabilities and one wildcard entry.
#[tokio::test]
async fn available_tools_answers_only_admitted_tools_with_their_gate() {
    let h = harness().await;
    let (owner, tenant) = (person(OWNER), tenant_of(OWNER));
    let tools = h
        .service
        .available_tools(
            &owner,
            &tenant,
            &json!([id_of(&h.b.gmail), id_of(&h.b.github)]),
        )
        .await
        .expect("answered");
    let tool =
        |name: &str, family: &str, gated: bool| (name.to_string(), family.to_string(), gated);
    let answered: Vec<(String, String, bool)> = tools
        .iter()
        .map(|t: &AvailableTool| (t.name.clone(), t.family.clone(), t.gated))
        .collect();
    assert_eq!(
        answered,
        vec![
            tool("mail.list", "mail", false),
            tool("mail.reply", "mail", true),
            tool("mail.send", "mail", true),
            tool("calendar.list", "calendar", false),
            tool("calendar.create", "calendar", true),
            tool("github.create_issue", "github", true),
            tool("github.*", "github", false),
        ],
        "mail.delete and cmd.run must not be offered; gated tools must say so"
    );
    let theirs = id_of(&h.b.others);
    assert_eq!(
        refused(
            h.service
                .available_tools(&owner, &tenant, &json!([theirs]))
                .await
        ),
        format!("'{theirs}' is not an active connection of yours.")
    );
}

/// D4: a binding revoked or deleted after the profile was made stays in it
/// and is answered `removed` on read; the profile is not changed, and its
/// owner may still rename it and drop the binding by an update.
#[tokio::test]
async fn a_removed_binding_is_answered_removed_on_read() {
    let h = harness().await;
    let (owner, tenant) = (person(OWNER), tenant_of(OWNER));
    let made = h
        .service
        .create(
            &owner,
            &tenant,
            draft(json!({
                "name": "Mail",
                "bindings": [id_of(&h.b.gmail), id_of(&h.b.imap), id_of(&h.b.github)],
            })),
        )
        .await
        .expect("made");
    {
        let mut held = h.held.0.lock().unwrap();
        held[1].revoke();
        held.retain(|b| b.id != h.b.github.id);
    }
    let read = h
        .service
        .get(&owner, &tenant, &made.profile.id)
        .await
        .expect("read");
    let states: Vec<(CredentialBindingId, &str)> = read
        .bindings
        .iter()
        .map(|b| (b.binding_id, b.state))
        .collect();
    assert_eq!(
        states,
        vec![
            (h.b.gmail.id, "active"),
            (h.b.imap.id, "removed"),
            (h.b.github.id, "removed"),
        ],
        "a revoked or deleted binding was not answered removed"
    );
    assert_eq!(read.profile.bindings, made.profile.bindings);
    h.service
        .update(
            &owner,
            &tenant,
            &made.profile.id,
            patch(json!({"name": "Renamed"})),
        )
        .await
        .expect("a profile holding a removed binding can still be renamed");
    let dropped = h
        .service
        .update(
            &owner,
            &tenant,
            &made.profile.id,
            patch(json!({"bindings": [id_of(&h.b.gmail)]})),
        )
        .await
        .expect("the removed rows are dropped by an update");
    assert_eq!(dropped.profile.bindings, vec![h.b.gmail.id]);
}

/// D1: a repository default that is not one of the owner's is refused.
#[tokio::test]
async fn a_repository_not_the_owners_is_refused() {
    let h = harness().await;
    let sentence = refused(
        h.service
            .create(
                &person(OWNER),
                &tenant_of(OWNER),
                draft(json!({"name": "Code", "repository": ProfileId::new().to_string()})),
            )
            .await,
    );
    assert_eq!(sentence, REPOSITORY_REFUSAL);
}

/// AEGIS ADR-140 D6: a run on a profile is given its active bindings as the
/// per-server map, mailboxes under `imap` (two of one profile told apart per
/// call by `mailbox`), calendar accounts under `caldav`, every other binding
/// under its provider; a removed binding is left out; another person's
/// profile, or one deleted, is answered as none.
#[tokio::test]
async fn a_run_on_a_profile_is_given_its_active_bindings_per_server() {
    use super::RunProfiles;
    let h = harness().await;
    let (owner, tenant) = (person(OWNER), tenant_of(OWNER));
    let made = h
        .service
        .create(
            &owner,
            &tenant,
            draft(json!({
                "name": "Fundraising",
                "bindings": [id_of(&h.b.gmail), id_of(&h.b.imap), id_of(&h.b.github)],
                "tools": ["mail.reply"],
            })),
        )
        .await
        .expect("made");
    let id = made.profile.id.0;
    let mut complaints = Vec::new();
    let contexts = h
        .service
        .contexts_of(&tenant, Some(OWNER), id)
        .await
        .expect("the owner's profile is read");
    let expected = json!({
        "imap": [id_of(&h.b.gmail), id_of(&h.b.imap)],
        "caldav": [id_of(&h.b.gmail)],
        "github": [id_of(&h.b.github)],
    });
    if Value::Object(contexts) != expected {
        complaints.push("the profile's bindings were not written per server".to_string());
    }
    let admission = h
        .service
        .admission_of(&tenant, Some(OWNER), id)
        .await
        .expect("admission read");
    for (tool, admitted) in [
        ("mail.reply", true),
        ("mail.send", false),
        ("calendar.create", false),
        ("github.create_issue", false),
        ("web.search", true),
        ("aegis.task.execute", false),
    ] {
        if admission.admits(tool) != admitted {
            complaints.push(format!("{tool} admitted: {}", admission.admits(tool)));
        }
    }
    h.held.0.lock().unwrap().iter_mut().for_each(|b| {
        if b.id == h.b.imap.id {
            b.status = CredentialStatus::Revoked;
        }
    });
    let after = h
        .service
        .contexts_of(&tenant, Some(OWNER), id)
        .await
        .unwrap();
    if after.get("imap") != Some(&json!([id_of(&h.b.gmail)])) {
        complaints.push(format!("a removed mailbox stayed in the run: {after:?}"));
    }
    if h.service
        .contexts_of(&tenant_of(OTHER), Some(OTHER), id)
        .await
        != Err(ProfileError::NotFound)
    {
        complaints.push("another person's run was given the profile".to_string());
    }
    h.service
        .delete(&owner, &tenant, &made.profile.id)
        .await
        .unwrap();
    if h.service.contexts_of(&tenant, Some(OWNER), id).await != Err(ProfileError::NotFound) {
        complaints.push("a deleted profile was still given".to_string());
    }
    if h.service.admission_of(&tenant, Some(OWNER), id).await != Err(ProfileError::NotFound) {
        complaints.push("a deleted profile still admitted".to_string());
    }
    assert!(complaints.is_empty(), "{}", complaints.join("\n"));
}

/// AEGIS ADR-140 D9: deleting a profile revokes the standing choices made
/// in it, and only those.
#[tokio::test]
async fn deleting_a_profile_revokes_its_standing_choices() {
    use crate::application::tool_approval_service::ToolApprovalService;
    use crate::domain::tool_approval::{
        ToolApprovalPolicy, ToolApprovalPolicyEffect, ToolApprovalPolicyId, ToolApprovalRepository,
    };
    use crate::infrastructure::event_bus::EventBus;
    use crate::infrastructure::repositories::postgres_tool_approval::InMemoryToolApprovalRepository;
    let h = harness().await;
    let (owner, tenant) = (person(OWNER), tenant_of(OWNER));
    let repo = Arc::new(InMemoryToolApprovalRepository::new());
    h.service
        .set_standing_choices(Arc::new(ToolApprovalService::new(
            repo.clone(),
            Arc::new(EventBus::new(16)),
        )));
    let made = h
        .service
        .create(
            &owner,
            &tenant,
            draft(json!({
                "name": "Fundraising",
                "bindings": [id_of(&h.b.gmail)],
                "tools": [],
                "confirm_none": true,
            })),
        )
        .await
        .unwrap();
    let policy = |profile_id: Option<uuid::Uuid>| ToolApprovalPolicy {
        id: ToolApprovalPolicyId::new(),
        tenant_id: tenant.clone(),
        user_sub: OWNER.to_string(),
        tool_name: "mail.reply".to_string(),
        binding_id: Some(id_of(&h.b.gmail)),
        profile_id,
        effect: ToolApprovalPolicyEffect::Allow,
        created_at: Utc::now(),
        created_by: OWNER.to_string(),
        revoked_at: None,
    };
    repo.insert_policy(&policy(Some(made.profile.id.0)))
        .await
        .unwrap();
    repo.insert_policy(&policy(None)).await.unwrap();
    h.service
        .delete(&owner, &tenant, &made.profile.id)
        .await
        .unwrap();
    let left = repo.list_active_policies(&tenant, OWNER).await.unwrap();
    assert_eq!(
        left.iter().map(|p| p.profile_id).collect::<Vec<_>>(),
        vec![None],
        "the profile's choice was not revoked, or the raw-binding choice went with it"
    );
}

/// Zaru ADR-0085 S5: a profile made in a team names and runs what its owner
/// added in that team, for themselves alone. One of their own workspace is
/// refused there as not theirs, and so is another person's.
#[tokio::test]
async fn a_team_profile_names_and_runs_only_what_its_owner_added_in_the_team() {
    use super::RunProfiles;

    let mut h = harness().await;
    let owner = person(OWNER);
    let team = TenantId::from_realm_slug("t-4a5b6c7d-1e2f-4a3b-8c4d-5e6f7a8b9c0d").unwrap();
    let from_own_workspace = h.b.github.clone();
    h.b.github.id = CredentialBindingId::new();
    h.b.github.tenant_id = team.clone();
    h.held.0.lock().unwrap().push(h.b.github.clone());
    let made = h
        .service
        .create(
            &owner,
            &team,
            draft(json!({
                "name": "Team work",
                "bindings": [id_of(&h.b.github)],
                "tools": ["github.*"],
            })),
        )
        .await
        .expect("a team profile naming the GitHub its owner added there is made");
    let contexts = h
        .service
        .contexts_of(&team, Some(OWNER), made.profile.id.0)
        .await
        .expect("the owner's team profile is read");
    assert_eq!(
        Value::Object(contexts),
        json!({ "github": [id_of(&h.b.github)] }),
        "the binding the team profile names was not run"
    );
    let admission = h
        .service
        .admission_of(&team, Some(OWNER), made.profile.id.0)
        .await
        .expect("admission read");
    assert!(
        admission.governs("github.create_issue"),
        "the profile does not govern GitHub"
    );
    for (whose, unusable) in [
        ("the owner's own workspace's", &from_own_workspace),
        ("another person's", &h.b.others),
    ] {
        let named = h
            .service
            .create(
                &owner,
                &team,
                draft(json!({
                    "name": "Not of this team",
                    "bindings": [id_of(unusable)],
                    "tools": [],
                })),
            )
            .await;
        assert_eq!(
            refused(named),
            format!(
                "'{}' is not an active connection of yours.",
                id_of(unusable)
            ),
            "{whose} binding was named in a team's profile"
        );
    }
}

/// The team the profiles below are made in.
fn a_team() -> TenantId {
    TenantId::from_realm_slug("t-4a5b6c7d-1e2f-4a3b-8c4d-5e6f7a8b9c0d").unwrap()
}

/// A profile of the owner's in [`a_team`] naming a mailbox and a GitHub
/// connection, its list `github.create_issue` alone.
async fn a_team_profile(h: &Harness) -> uuid::Uuid {
    h.held.0.lock().unwrap().iter_mut().for_each(|b| {
        if b.id == h.b.github.id || b.id == h.b.imap.id {
            b.tenant_id = a_team();
        }
    });
    h.service
        .create(
            &person(OWNER),
            &a_team(),
            draft(json!({
                "name": "Team work",
                "bindings": [id_of(&h.b.github), id_of(&h.b.imap)],
                "tools": ["github.create_issue"],
            })),
        )
        .await
        .expect("the team profile is made")
        .profile
        .id
        .0
}

/// AEGIS ADR-140 D2: a profile governs the family of every connection it
/// names, one that is not usable in its workspace, revoked or deleted
/// included. A new connection of the same family in the workspace does not
/// open the tools the profile leaves out.
#[tokio::test]
async fn a_profile_governs_the_families_of_connections_it_can_no_longer_use() {
    use super::RunProfiles;
    let mut wrong = Vec::new();
    for state in ["in another workspace", "revoked", "deleted"] {
        let h = harness().await;
        let id = a_team_profile(&h).await;
        {
            let mut held = h.held.0.lock().unwrap();
            match state {
                "deleted" => held.retain(|b| b.id != h.b.github.id),
                "revoked" => held.iter_mut().for_each(|b| {
                    if b.tenant_id == a_team() {
                        b.revoke();
                    }
                }),
                _ => held
                    .iter_mut()
                    .filter(|b| b.owner_user_id == OWNER)
                    .for_each(|b| b.tenant_id = tenant_of(OWNER)),
            }
            let mut added = binding(OWNER, "GitHub, only me", CredentialType::OAuth2, "github");
            added.tenant_id = a_team();
            held.push(added);
        }
        let admission = h
            .service
            .admission_of(&a_team(), Some(OWNER), id)
            .await
            .expect("admission read");
        for (tool, admitted) in [
            ("github.create_issue", true),
            ("github.delete_repository", false),
            ("mail.send", false),
            ("web.search", true),
        ] {
            if admission.admits(tool) != admitted {
                wrong.push(format!(
                    "{state}: {tool} admitted: {}",
                    admission.admits(tool)
                ));
            }
        }
    }
    assert!(wrong.is_empty(), "{}", wrong.join("\n"));
}

/// AEGIS ADR-140 D2, D4: a profile that names a deleted connection governs
/// every family of connections, since the deleted one's is not known: of
/// those, only what its list names is admitted. A tool that acts through no
/// connection is the security context's alone, as before.
#[tokio::test]
async fn a_profile_naming_a_deleted_connection_governs_every_family_of_connections() {
    use super::RunProfiles;
    let h = harness().await;
    h.service.set_own_servers(Arc::new(OwnServers));
    h.held.0.lock().unwrap().iter_mut().for_each(|b| {
        if b.id == h.b.github.id || b.id == h.b.imap.id {
            b.tenant_id = a_team();
        }
    });
    let id = h
        .service
        .create(
            &person(OWNER),
            &a_team(),
            draft(json!({
                "name": "Mail work",
                "bindings": [id_of(&h.b.imap), id_of(&h.b.github)],
                "tools": ["mail.*"],
            })),
        )
        .await
        .expect("the profile is made")
        .profile
        .id
        .0;
    {
        let mut held = h.held.0.lock().unwrap();
        held.retain(|b| b.id != h.b.github.id);
        let mut added = binding(
            OWNER,
            "GitHub, added later",
            CredentialType::OAuth2,
            "github",
        );
        added.tenant_id = a_team();
        held.push(added);
    }
    let admission = h
        .service
        .admission_of(&a_team(), Some(OWNER), id)
        .await
        .expect("admission read");
    let wrong: Vec<&str> = [
        ("mail.send", true),
        ("github.create_issue", false),
        ("github.delete_repository", false),
        ("calendar.list", false),
        ("web.search", true),
        ("cmd.run", true),
    ]
    .into_iter()
    .filter(|(tool, admitted)| admission.admits(tool) != *admitted)
    .map(|(tool, _)| tool)
    .collect();
    assert!(wrong.is_empty(), "admitted or refused wrongly: {wrong:?}");
}

/// Zaru ADR-0085 S7: a run on a profile that names a connection of another
/// workspace is refused at its start, naming the profile and the connection;
/// it does not run without it. A removed connection is left out, as before
/// (AEGIS ADR-140 D4).
#[tokio::test]
async fn a_start_on_a_profile_naming_a_connection_of_another_workspace_is_refused() {
    use crate::application::profile_chain::{resolve_start, ChainRefusal};
    use crate::domain::execution::PROFILE_INPUT_KEY;
    let h = harness().await;
    let id = a_team_profile(&h).await;
    let team = a_team();
    let start = || async {
        let mut input = json!({ PROFILE_INPUT_KEY: id.to_string() });
        resolve_start(Some(&h.service), &team, Some(OWNER), None, &mut input).await
    };
    assert_eq!(start().await, Ok(Vec::new()), "usable in the team");

    let set = |change: fn(&mut UserCredentialBinding)| {
        let mut held = h.held.0.lock().unwrap();
        let github = held.iter_mut().find(|b| b.id == h.b.github.id);
        change(github.expect("the GitHub connection is held"));
    };
    set(|b| b.tenant_id = tenant_of(OWNER));
    match start().await {
        Err(ChainRefusal::Refused(sentence)) => assert!(
            sentence.contains("'Team work'") && sentence.contains("'GitHub'"),
            "the profile and the connection are not named: {sentence}"
        ),
        other => panic!("the run started without its connection: {other:?}"),
    }

    set(|b| b.revoke());
    let left_out = start().await.expect("a removed connection refuses nothing");
    assert_eq!(left_out.len(), 1, "a removed connection: {left_out:?}");
}

/// AEGIS ADR-140 D4, Zaru ADR-0085 S10: a run on a profile that names a
/// deleted connection starts without it, and its start says that the
/// connection no longer exists: once, and under its server where the input
/// names it too.
#[tokio::test]
async fn a_start_on_a_profile_says_which_of_its_connections_no_longer_exist() {
    use crate::application::profile_chain::resolve_start;
    use crate::domain::execution::{
        DroppedConnection, CONNECTION_GONE, CONTEXTS_INPUT_KEY, PROFILE_INPUT_KEY,
    };
    let h = harness().await;
    let id = a_team_profile(&h).await;
    let deleted = h.b.github.id;
    h.held.0.lock().unwrap().retain(|b| b.id != deleted);

    for (case, mut input, server) in [
        (
            "the profile alone",
            json!({ PROFILE_INPUT_KEY: id.to_string() }),
            "",
        ),
        (
            "the profile and a stored choice",
            json!({
                PROFILE_INPUT_KEY: id.to_string(),
                CONTEXTS_INPUT_KEY: { "github": deleted.0.to_string() },
            }),
            "github",
        ),
    ] {
        let left_out = resolve_start(Some(&h.service), &a_team(), Some(OWNER), None, &mut input)
            .await
            .unwrap_or_else(|e| panic!("{case}: the start was refused: {e}"));
        assert_eq!(
            left_out,
            vec![DroppedConnection {
                server: server.to_string(),
                binding_id: deleted.0.to_string(),
                reason: CONNECTION_GONE.to_string(),
            }],
            "{case}"
        );
        assert!(
            input[CONTEXTS_INPUT_KEY].get("github").is_none(),
            "{case}: the run carries the deleted connection: {input}"
        );
    }
}

/// The owner's own servers as the tool invocation service reads them: a
/// secret with an address is an own server, admitted in `zaru-free`;
/// `acme-a1` lists two tools, `down-a1` cannot be listed.
struct OwnServers;

#[async_trait]
impl super::ProfileOwnServers for OwnServers {
    fn admitted_own_family(
        &self,
        context: &str,
        binding: &UserCredentialBinding,
    ) -> Option<String> {
        (context == "zaru-free"
            && binding.credential_type == CredentialType::Secret
            && binding.metadata.service_url.is_some())
        .then(|| binding.provider.as_str().to_string())
    }

    fn connection_families(&self) -> Vec<String> {
        ["mail", "calendar", "github"].map(str::to_string).to_vec()
    }

    async fn own_server_tools(
        &self,
        _: &TenantId,
        user_sub: &str,
        _: &SecurityContext,
        binding: &UserCredentialBinding,
    ) -> Result<Vec<(String, String)>, String> {
        assert_eq!(user_sub, OWNER, "only the owner's servers are listed");
        match binding.provider.as_str() {
            "acme-a1" => Ok(vec![
                ("acme-a1.read".into(), "Reads.".into()),
                ("acme-a1.write".into(), "Writes.".into()),
            ]),
            _ => Err("The server did not answer.".into()),
        }
    }
}

fn own_server(provider: &str, label: &str) -> UserCredentialBinding {
    let mut b = binding(OWNER, label, CredentialType::Secret, provider);
    b.metadata.service_url = Some("https://mcp.example.com/mcp".into());
    b
}

async fn own_harness() -> (Harness, UserCredentialBinding, UserCredentialBinding) {
    let h = harness().await;
    let acme = own_server("acme-a1", "Acme");
    let down = own_server("down-a1", "Down");
    h.held
        .0
        .lock()
        .unwrap()
        .extend([acme.clone(), down.clone()]);
    h.service.set_own_servers(Arc::new(OwnServers));
    (h, acme, down)
}

/// ADR-158 Update of 2026-12-11: an own server the owner's context admits
/// offers each tool it lists, then `<family>.*` (which admits the tools it
/// lists later); one that cannot be listed offers only `<family>.*`, with
/// the reason.
#[tokio::test]
async fn available_tools_offers_an_own_servers_tools_one_by_one() {
    let (h, acme, down) = own_harness().await;
    let tools = h
        .service
        .available_tools(
            &person(OWNER),
            &tenant_of(OWNER),
            &json!([id_of(&acme), id_of(&down)]),
        )
        .await
        .expect("answered");
    let answered: Vec<(String, String, Option<String>)> = tools
        .iter()
        .map(|t| (t.name.clone(), t.family.clone(), t.unlisted.clone()))
        .collect();
    assert_eq!(
        answered,
        vec![
            ("acme-a1.read".into(), "acme-a1".into(), None),
            ("acme-a1.write".into(), "acme-a1".into(), None),
            ("acme-a1.*".into(), "acme-a1".into(), None),
            (
                "down-a1.*".into(),
                "down-a1".into(),
                Some("The server did not answer.".into())
            ),
        ]
    );
}

/// ADR-158 Update of 2026-12-11: a profile keeps an own server's tools by
/// name, a tool the server no longer lists included (servers change), or
/// every tool by `<family>.*`; a pattern of an own server the profile does
/// not name is still refused with the narrowing sentence.
#[tokio::test]
async fn a_profile_keeps_an_own_servers_tools_by_name_or_family() {
    let (h, acme, _) = own_harness().await;
    let (owner, tenant) = (person(OWNER), tenant_of(OWNER));
    let made = h
        .service
        .create(
            &owner,
            &tenant,
            draft(json!({
                "name": "Own",
                "bindings": [id_of(&acme)],
                "tools": ["acme-a1.read", "acme-a1.gone"],
            })),
        )
        .await
        .expect("exact own tools are kept");
    assert_eq!(
        made.profile.tools.as_strings(),
        vec!["acme-a1.read", "acme-a1.gone"]
    );
    h.service
        .update(
            &owner,
            &tenant,
            &made.profile.id,
            patch(json!({ "tools": ["acme-a1.*"] })),
        )
        .await
        .expect("every tool of the server is kept");
    assert_eq!(
        refused(
            h.service
                .create(
                    &owner,
                    &tenant,
                    draft(json!({
                        "name": "Other",
                        "bindings": [id_of(&h.b.github)],
                        "tools": ["acme-a1.read"],
                    })),
                )
                .await
        ),
        narrow_refusal("acme-a1.read")
    );
}

// ── The aegis family, governed by every profile (P1, least permissions) ──

/// The admission a run reads of a profile whose list is `tools`, over a
/// mailbox.
fn admission(tools: &[&str]) -> super::ProfileAdmission {
    super::ProfileAdmission {
        tools: crate::domain::profile::ToolAllowList(
            tools
                .iter()
                .map(|t| crate::domain::profile::ToolPattern::parse(t).unwrap())
                .collect(),
        ),
        families: vec!["mail".to_string()],
    }
}

/// An `aegis.` tool is admitted only by its exact name: None with no
/// `aegis` name (the empty list included), Selected for exact names; there
/// is no All.
#[test]
fn every_profile_governs_the_aegis_family() {
    let mut wrong = Vec::new();
    for (tools, tool, admitted) in [
        (&[][..], "aegis.host_state.apply", false),
        (&["mail.*"][..], "aegis.host_state.apply", false),
        (
            &["aegis.host_state.plan"][..],
            "aegis.host_state.plan",
            true,
        ),
        (
            &["aegis.host_state.plan"][..],
            "aegis.host_state.apply",
            false,
        ),
        // The aegis family is granted by name only: a stored `aegis.*`
        // (which validation refuses) admits nothing.
        (&["aegis.*"][..], "aegis.host_state.plan", false),
        (&["aegis.*"][..], "aegis.host_state.apply", false),
    ] {
        let a = admission(tools);
        if a.admits(tool) != admitted || !a.governs(tool) {
            wrong.push(format!(
                "{tools:?} {tool}: governs {}, admits {}",
                a.governs(tool),
                a.admits(tool)
            ));
        }
    }
    assert!(
        wrong.is_empty(),
        "the aegis family was answered wrongly: {wrong:?}"
    );
}

/// There is no All: the empty list admits nothing the profile governs, a
/// bound family absent from the list included; `<family>.*` admits its
/// family. A family the profile binds nothing of is the security context's
/// alone.
#[test]
fn an_empty_list_admits_nothing() {
    let empty = admission(&[]);
    assert!(
        !empty.admits("mail.send") && !empty.admits("aegis.task.list"),
        "the empty list admitted a governed tool"
    );
    let mail = admission(&["mail.*"]);
    assert!(mail.admits("mail.send"), "mail.* refused mail.send");
    assert!(!mail.governs("github.create_issue") && mail.admits("github.create_issue"));
    let narrowed = admission(&["aegis.task.list"]);
    assert!(
        !narrowed.admits("mail.send"),
        "a list naming only aegis.task.list admitted mail.send"
    );
}

/// A profile service over the real tool router's catalogue and a plan
/// that admits `aegis.*` and the mail tools.
async fn aegis_harness() -> Harness {
    aegis_harness_on(Arc::new(InMemoryProfileRepository::new())).await
}

/// [`aegis_harness`] over `repo`.
async fn aegis_harness_on(repo: Arc<InMemoryProfileRepository>) -> Harness {
    let b = bindings();
    let held = Arc::new(HeldBindings(Mutex::new(vec![b.imap.clone()])));
    let contexts = InMemorySecurityContextRepository::new();
    contexts
        .save(SecurityContext {
            name: "zaru-free".into(),
            description: "test".into(),
            capabilities: ["mail.*", "aegis.*"].into_iter().map(capability).collect(),
            deny_list: Vec::new(),
            metadata: SecurityContextMetadata {
                created_at: Utc::now(),
                updated_at: Utc::now(),
                version: 1,
            },
        })
        .await
        .unwrap();
    let router = Arc::new(crate::infrastructure::tool_router::ToolRouter::new(
        crate::infrastructure::tool_router::ToolRouter::builtin_dispatchers(),
    ));
    let service = ProfileService::new(
        repo,
        held.clone(),
        Arc::new(contexts),
        Arc::new(super::RouterToolCatalogue::new(router, &[])),
        None,
    );
    Harness { service, held, b }
}

/// `available-tools` always offers the `aegis` family the plan admits,
/// with no binding needed: each built-in tool with `family: "aegis"` and
/// `gated` as the router marks it, and never `aegis.*`: there is no All.
#[tokio::test]
async fn available_tools_offers_the_aegis_family_with_its_gate() {
    let h = aegis_harness().await;
    let (owner, tenant) = (person(OWNER), tenant_of(OWNER));
    let tools = h
        .service
        .available_tools(&owner, &tenant, &json!([]))
        .await
        .expect("answered");
    let entry = |name: &str| {
        tools
            .iter()
            .find(|t| t.name == name)
            .map(|t| (t.family.clone(), t.gated))
    };
    assert_eq!(
        (
            entry("aegis.secret.write"),
            entry("aegis.secret.list"),
            entry("aegis.host_state.apply").map(|(f, _)| f),
            entry("aegis.*").map(|(f, _)| f),
        ),
        (
            Some(("aegis".to_string(), true)),
            Some(("aegis".to_string(), false)),
            Some("aegis".to_string()),
            None,
        ),
        "the aegis family was not offered with its gate: {tools:?}"
    );
}

/// A person grants `aegis` tools by naming them: an `aegis` pattern the
/// plan admits is accepted on create and on patch; one the plan does not
/// admit is refused with D2's sentence.
#[tokio::test]
async fn an_aegis_pattern_the_plan_admits_is_accepted() {
    let h = aegis_harness().await;
    let (owner, tenant) = (person(OWNER), tenant_of(OWNER));
    let made = h
        .service
        .create(
            &owner,
            &tenant,
            draft(json!({"name": "Ops", "tools": ["aegis.host_state.plan"]})),
        )
        .await
        .expect("an aegis tool the plan admits is accepted");
    h.service
        .update(
            &owner,
            &tenant,
            &made.profile.id,
            patch(json!({"tools": ["aegis.task.list", "aegis.secret.list"]})),
        )
        .await
        .expect("aegis tools by name are accepted on patch");
    let plain = harness().await;
    assert_eq!(
        refused(
            plain
                .service
                .create(
                    &owner,
                    &tenant,
                    draft(json!({"name": "Ops", "tools": ["aegis.host_state.plan"]})),
                )
                .await
        ),
        narrow_refusal("aegis.host_state.plan")
    );
}

/// The grant for profile 07993000 ("100monkeys"), as its PATCH body sends
/// it: each family of its bindings as `<family>.*`, and aegis tools by name.
const GRANT_07993000: &[&str] = &[
    "mail.*",
    "calendar.*",
    "carbon-forge.*",
    "github.*",
    "hugging-face-d1e2f3a4.*",
    "context7-d1e2f3a4.*",
    "@aegis:plumbing",
    "aegis.agent.create",
    "aegis.agent.update",
    "aegis.agent.generate",
    "aegis.workflow.create",
    "aegis.workflow.update",
    "aegis.workflow.generate",
    "aegis.task.execute",
    "aegis.task.cancel",
    "aegis.execute.intent",
    "aegis.workflow.run",
    "aegis.workflow.cancel",
    "aegis.workflow.signal",
    "aegis.goal.create",
    "aegis.goal.cancel",
    "aegis.goal.evaluate",
    "aegis.schedule.create",
    "aegis.schedule.update",
    "aegis.schedule.delete",
    "aegis.schedule.pause",
    "aegis.schedule.resume",
    "aegis.image.generate",
    "aegis.document.render",
    "aegis.edge.daemon.release",
    "aegis.edge.spoke.list",
    "aegis.edge.spoke.get",
    "aegis.edge.spoke.register",
    "aegis.edge.spoke.delete",
    "aegis.edge.spoke.bootstrap",
    "aegis.edge.fleet.invoke",
    "aegis.edge.fleet.cancel",
    "aegis.edge.fleet.list",
    "aegis.edge.facts",
    "aegis.edge.ring.list",
    "aegis.edge.ring.get",
    "aegis.edge.ring.declare",
    "aegis.edge.host.update",
    "aegis.edge.host.revoke",
    "aegis.edge.group.create",
    "aegis.edge.group.update",
    "aegis.edge.group.delete",
    "aegis.edge.enrollment.issue",
    "aegis.host_state.list",
    "aegis.host_state.get",
    "aegis.host_state.validate",
    "aegis.host_state.plan",
    "aegis.host_state.create",
    "aegis.host_state.update",
    "aegis.host_state.apply",
    "aegis.host_state.archive",
    "aegis.provider_state.list",
    "aegis.provider_state.get",
    "aegis.provider_state.validate",
    "aegis.provider_state.plan",
    "aegis.provider_state.create",
    "aegis.provider_state.update",
    "aegis.provider_state.apply",
    "aegis.provider_state.archive",
    "aegis.provider_state.provider.list",
    "aegis.provider_state.provider.get",
    "aegis.provider_state.provider.put",
    "aegis.provider_state.provider.delete",
    "aegis.secret.list",
    "aegis.git.commit",
    "aegis.git.push",
];

/// The grant admits a tool of each of its bindings' families and every
/// aegis tool it names, and no aegis tool it leaves out.
#[test]
fn the_07993000_grant_admits_its_families_and_named_aegis_tools_only() {
    let grant = admission(GRANT_07993000);
    let grant = super::ProfileAdmission {
        families: [
            "mail",
            "calendar",
            "google",
            "google-calendar",
            "carbon-forge",
            "github",
            "hugging-face-d1e2f3a4",
            "context7-d1e2f3a4",
        ]
        .into_iter()
        .map(str::to_string)
        .collect(),
        ..grant
    };
    let mut wrong: Vec<String> = [
        "mail.send",
        "calendar.create",
        "carbon-forge.pages_read",
        "github.create_issue",
        "hugging-face-d1e2f3a4.hub_repo_details",
        "context7-d1e2f3a4.query-docs",
    ]
    .into_iter()
    .chain(
        GRANT_07993000
            .iter()
            .copied()
            .filter(|t| t.starts_with("aegis.")),
    )
    .chain(
        crate::domain::aegis_presets::PRESETS
            .iter()
            .filter(|p| p.key == "platform")
            .flat_map(|p| p.tools.iter().copied()),
    )
    .filter(|tool| !grant.admits(tool))
    .map(|tool| format!("{tool} refused"))
    .collect();
    for tool in ["aegis.secret.write", "aegis.workflow.promote"] {
        if grant.admits(tool) {
            wrong.push(format!("{tool} admitted"));
        }
    }
    assert!(
        wrong.is_empty(),
        "the 07993000 grant answered wrongly: {wrong:?}"
    );
}

/// `available-tools` names the preset of each `aegis` tool it offers, and
/// none for a tool no preset holds or of another family.
#[tokio::test]
async fn available_tools_carries_each_aegis_tools_preset() {
    let h = aegis_harness().await;
    let (owner, tenant) = (person(OWNER), tenant_of(OWNER));
    let tools = h
        .service
        .available_tools(&owner, &tenant, &json!([id_of(&h.b.imap)]))
        .await
        .expect("answered");
    let preset = |name: &str| tools.iter().find(|t| t.name == name).map(|t| t.preset);
    assert_eq!(
        [
            preset("aegis.task.list"),
            preset("aegis.workflow.create"),
            preset("aegis.task.execute"),
            preset("aegis.host_state.apply"),
            preset("aegis.secret.write"),
            preset("aegis.workflow.promote"),
            preset("mail.send"),
        ],
        [
            Some(Some("platform")),
            Some(Some("authoring")),
            Some(Some("run")),
            Some(Some("infrastructure")),
            Some(Some("secrets")),
            Some(None),
            Some(None),
        ],
        "available-tools did not carry each tool's preset"
    );
}

/// Every change of a profile's tools is audited: who, when, the list
/// before and after, and the `source` its PATCH gave; a PATCH that leaves
/// the tools as they were records nothing.
#[tokio::test]
async fn a_change_of_tools_is_audited_with_its_source() {
    let repo = Arc::new(InMemoryProfileRepository::new());
    let h = aegis_harness_on(repo.clone()).await;
    let (owner, tenant) = (person(OWNER), tenant_of(OWNER));
    let made = h
        .service
        .create(
            &owner,
            &tenant,
            draft(json!({"name": "Ops", "tools": ["aegis.task.list"]})),
        )
        .await
        .expect("made");
    let id = made.profile.id;
    h.service
        .update(
            &owner,
            &tenant,
            &id,
            patch(json!({
                "tools": ["aegis.task.list", "aegis.task.execute"],
                "source": {"conversation_id": "c-1", "refusal_tool": "aegis.task.execute"},
            })),
        )
        .await
        .expect("granted");
    h.service
        .update(&owner, &tenant, &id, patch(json!({"name": "Ops 2"})))
        .await
        .expect("renamed");
    let changes: Vec<_> = repo
        .tools_changes()
        .await
        .into_iter()
        .map(|c| (c.profile_id, c.actor_sub, c.before, c.after, c.source))
        .collect();
    assert_eq!(
        changes,
        vec![
            (
                id,
                OWNER.to_string(),
                Vec::<String>::new(),
                vec!["aegis.task.list".to_string()],
                None
            ),
            (
                id,
                OWNER.to_string(),
                vec!["aegis.task.list".to_string()],
                vec![
                    "aegis.task.list".to_string(),
                    "aegis.task.execute".to_string()
                ],
                Some(crate::domain::profile::ProfileChangeSource {
                    conversation_id: Some("c-1".into()),
                    refusal_tool: Some("aegis.task.execute".into()),
                })
            ),
        ],
        "the tools changes were not audited as made"
    );
}

/// A Business owner whose tier admits mail and `aegis.task.list`, and
/// whose runs' context (`aegis-system-agent-runtime`) also admits
/// `aegis.attachment.read`.
async fn runs_harness() -> (Harness, UserIdentity) {
    let b = bindings();
    let held = Arc::new(HeldBindings(Mutex::new(vec![b.imap.clone()])));
    let contexts = InMemorySecurityContextRepository::new();
    for (name, patterns) in [
        ("zaru-business", &["mail.*", "aegis.task.list"][..]),
        (
            crate::domain::schedule::SCHEDULED_RUN_SECURITY_CONTEXT,
            &["aegis.attachment.read", "aegis.task.list"][..],
        ),
    ] {
        contexts
            .save(SecurityContext {
                name: name.into(),
                description: "test".into(),
                capabilities: patterns.iter().copied().map(capability).collect(),
                deny_list: Vec::new(),
                metadata: SecurityContextMetadata {
                    created_at: Utc::now(),
                    updated_at: Utc::now(),
                    version: 1,
                },
            })
            .await
            .unwrap();
    }
    let router = Arc::new(crate::infrastructure::tool_router::ToolRouter::new(
        crate::infrastructure::tool_router::ToolRouter::builtin_dispatchers(),
    ));
    let service = ProfileService::new(
        Arc::new(InMemoryProfileRepository::new()),
        held.clone(),
        Arc::new(contexts),
        Arc::new(super::RouterToolCatalogue::new(router, &[])),
        None,
    );
    let mut owner = person(OWNER);
    owner.identity_kind = IdentityKind::ConsumerUser {
        zaru_tier: ZaruTier::Business,
        tenant_id: tenant_of(OWNER),
    };
    (Harness { service, held, b }, owner)
}

/// A profile listing an `aegis` tool only its owner's runs' context admits
/// saves; one neither context admits is refused with D2's sentence.
#[tokio::test]
async fn a_profile_may_hold_a_tool_only_its_owners_runs_admit() {
    let (h, owner) = runs_harness().await;
    let tenant = tenant_of(OWNER);
    h.service
        .create(
            &owner,
            &tenant,
            draft(json!({"name": "Runs", "tools": ["aegis.attachment.read"]})),
        )
        .await
        .expect("a tool the owner's runs admit is accepted");
    assert_eq!(
        refused(
            h.service
                .create(
                    &owner,
                    &tenant,
                    draft(json!({"name": "Neither", "tools": ["aegis.secret.write"]})),
                )
                .await
        ),
        narrow_refusal("aegis.secret.write")
    );
}

/// `available-tools` offers a tool only the owner's runs admit with
/// `runs_only`; one the tier admits without it.
#[tokio::test]
async fn available_tools_marks_a_tool_only_runs_admit() {
    let (h, owner) = runs_harness().await;
    let tools = h
        .service
        .available_tools(&owner, &tenant_of(OWNER), &json!([]))
        .await
        .expect("answered");
    let runs_only = |name: &str| tools.iter().find(|t| t.name == name).map(|t| t.runs_only);
    assert_eq!(
        (
            runs_only("aegis.attachment.read"),
            runs_only("aegis.task.list"),
            runs_only("aegis.secret.write"),
        ),
        (Some(true), Some(false), None),
        "{tools:?}"
    );
}

// ── No All: the server refuses an empty list, `*` and aegis families ──

/// A top-level `*` and any `aegis` family pattern are refused, each with
/// its sentence; a connection's `<family>.*` stays allowed.
#[tokio::test]
async fn every_tool_and_aegis_families_are_refused() {
    let h = aegis_harness().await;
    let (owner, tenant) = (person(OWNER), tenant_of(OWNER));
    let mailbox = json!([id_of(&h.b.imap)]);
    let mut wrong = Vec::new();
    for (pattern, sentence) in [
        ("*", crate::domain::profile::EVERY_TOOL_REFUSAL.to_string()),
        (
            "aegis.*",
            crate::domain::profile::aegis_family_refusal("aegis.*"),
        ),
        (
            "aegis.edge.*",
            crate::domain::profile::aegis_family_refusal("aegis.edge.*"),
        ),
    ] {
        let answer = h
            .service
            .create(
                &owner,
                &tenant,
                draft(json!({"name": pattern, "bindings": mailbox, "tools": ["mail.*", pattern]})),
            )
            .await;
        match answer {
            Err(ProfileError::Refused(said)) if said == sentence => {}
            other => wrong.push(format!("{pattern}: {other:?}")),
        }
    }
    assert!(
        wrong.is_empty(),
        "not refused with their sentences: {wrong:?}"
    );
    h.service
        .create(
            &owner,
            &tenant,
            draft(json!({"name": "Mail", "bindings": mailbox, "tools": ["mail.*"]})),
        )
        .await
        .expect("a connection's family pattern is allowed");
}

/// A create or a change that leaves `tools` empty is refused unless it
/// carries `confirm_none: true`.
#[tokio::test]
async fn an_empty_list_is_saved_only_when_confirmed() {
    let h = aegis_harness().await;
    let (owner, tenant) = (person(OWNER), tenant_of(OWNER));
    let unconfirmed = |value: Value| -> ProfileDraft { serde_json::from_value(value).unwrap() };
    assert_eq!(
        refused(
            h.service
                .create(&owner, &tenant, unconfirmed(json!({"name": "None"})))
                .await
        ),
        crate::domain::profile::EMPTY_TOOLS_REFUSAL
    );
    h.service
        .create(
            &owner,
            &tenant,
            unconfirmed(json!({"name": "None", "confirm_none": true})),
        )
        .await
        .expect("an empty list confirmed is saved");
    let made = h
        .service
        .create(
            &owner,
            &tenant,
            draft(json!({"name": "Some", "tools": ["aegis.task.list"]})),
        )
        .await
        .expect("made");
    assert_eq!(
        refused(
            h.service
                .update(
                    &owner,
                    &tenant,
                    &made.profile.id,
                    serde_json::from_value(json!({"tools": []})).unwrap(),
                )
                .await
        ),
        crate::domain::profile::EMPTY_TOOLS_REFUSAL
    );
    let emptied = h
        .service
        .update(
            &owner,
            &tenant,
            &made.profile.id,
            serde_json::from_value(json!({"tools": [], "confirm_none": true})).unwrap(),
        )
        .await
        .expect("an empty list confirmed is kept");
    assert!(emptied.profile.tools.0.is_empty());
}

// ── The live preset `@aegis:plumbing` ──

/// `@aegis:plumbing` saves when every `platform` member is admitted by the
/// owner's tier or their runs' context; otherwise D2's sentence names it.
#[tokio::test]
async fn the_live_plumbing_preset_saves_only_when_every_member_is_admitted() {
    let h = aegis_harness().await;
    h.service
        .create(
            &person(OWNER),
            &tenant_of(OWNER),
            draft(json!({"name": "Plumbing", "tools": ["@aegis:plumbing"]})),
        )
        .await
        .expect("plumbing saves when every member is admitted");
    let (narrow, owner) = runs_harness().await;
    assert_eq!(
        refused(
            narrow
                .service
                .create(
                    &owner,
                    &tenant_of(OWNER),
                    draft(json!({"name": "Plumbing", "tools": ["@aegis:plumbing"]})),
                )
                .await
        ),
        narrow_refusal("@aegis:plumbing")
    );
    assert_eq!(
        refused(
            h.service
                .create(
                    &person(OWNER),
                    &tenant_of(OWNER),
                    draft(json!({"name": "Run", "tools": ["@aegis:run"]})),
                )
                .await
        ),
        crate::domain::profile::live_preset_refusal("@aegis:run")
    );
}

/// `available-tools` offers the live preset as one entry: `family:
/// "aegis"`, its members now.
#[tokio::test]
async fn available_tools_offers_the_live_plumbing_preset() {
    let h = aegis_harness().await;
    let tools = h
        .service
        .available_tools(&person(OWNER), &tenant_of(OWNER), &json!([]))
        .await
        .expect("answered");
    let live = tools
        .iter()
        .find(|t| t.name == "@aegis:plumbing")
        .map(|t| (t.family.clone(), t.preset, t.members.clone()));
    let platform: Vec<String> = crate::domain::aegis_presets::PRESETS
        .iter()
        .find(|p| p.key == "platform")
        .map(|p| p.tools.iter().map(|t| t.to_string()).collect())
        .unwrap_or_default();
    assert_eq!(
        live,
        Some(("aegis".to_string(), Some("platform"), Some(platform))),
        "{tools:?}"
    );
}

// ── "Use for Carbon pipelines": `@aegis:carbon-pipelines` (ITEM-1268) ──

/// `available-tools` offers `@aegis:carbon-pipelines` with no binding chosen,
/// its members the pipeline tools. A profile enabled for Carbon pipelines and
/// holding nothing else saves without `confirm_none`, and at a call admits
/// exactly `aegis.workflow.cancel`, `aegis.workflow.logs`,
/// `aegis.workflow.run` and `aegis.workflow.status` of the `aegis` family; a
/// profile not enabled admits none.
#[tokio::test]
async fn a_profile_enabled_for_carbon_pipelines_admits_exactly_the_pipeline_tools() {
    use super::RunProfiles;
    let h = aegis_harness().await;
    let (owner, tenant) = (person(OWNER), tenant_of(OWNER));
    let pipeline = [
        "aegis.workflow.cancel",
        "aegis.workflow.logs",
        "aegis.workflow.run",
        "aegis.workflow.status",
    ];
    let tools = h
        .service
        .available_tools(&owner, &tenant, &json!([]))
        .await
        .expect("answered");
    let offered = tools
        .iter()
        .find(|t| t.name == "@aegis:carbon-pipelines")
        .map(|t| (t.family.clone(), t.members.clone()));
    assert_eq!(
        offered,
        Some((
            "aegis".to_string(),
            Some(pipeline.iter().map(|t| t.to_string()).collect())
        )),
        "{tools:?}"
    );
    let enabled = h
        .service
        .create(
            &owner,
            &tenant,
            serde_json::from_value(
                json!({"name": "carbon-pipelines", "tools": ["@aegis:carbon-pipelines"]}),
            )
            .unwrap(),
        )
        .await
        .expect("a profile enabled for Carbon pipelines saves");
    let disabled = h
        .service
        .create(
            &owner,
            &tenant,
            draft(json!({"name": "Mail", "bindings": [id_of(&h.b.imap)], "tools": ["mail.*"]})),
        )
        .await
        .expect("made");
    let aegis_tools: Vec<String> =
        crate::infrastructure::tool_router::ToolRouter::builtin_dispatchers()
            .into_iter()
            .map(|d| d.name)
            .filter(|name| crate::domain::aegis_presets::is_aegis_tool(name))
            .collect();
    for (view, expected) in [(&enabled, pipeline.to_vec()), (&disabled, Vec::new())] {
        let admission = h
            .service
            .admission_of(&tenant, Some(OWNER), view.profile.id.0)
            .await
            .expect("read");
        let mut admitted: Vec<&str> = aegis_tools
            .iter()
            .map(String::as_str)
            .filter(|tool| admission.admits(tool))
            .collect();
        admitted.sort_unstable();
        assert_eq!(admitted, expected, "{}", view.profile.name);
    }
}

/// [`HeldBindings`], counting the listings of an owner's bindings.
struct CountedBindings {
    held: Arc<HeldBindings>,
    listings: std::sync::atomic::AtomicUsize,
}

#[async_trait]
impl ProfileBindingSource for CountedBindings {
    async fn owner_bindings(
        &self,
        tenant_id: &TenantId,
        user_sub: &str,
    ) -> anyhow::Result<Vec<UserCredentialBinding>> {
        self.listings
            .fetch_add(1, std::sync::atomic::Ordering::SeqCst);
        self.held.owner_bindings(tenant_id, user_sub).await
    }
}

/// A profile's connections and admission, read together for one call, list
/// its owner's bindings once and answer what each read alone answers.
#[tokio::test]
async fn a_profile_read_for_a_call_lists_its_owners_bindings_once() {
    use super::RunProfiles;
    let h = harness().await;
    let counted = Arc::new(CountedBindings {
        held: h.held.clone(),
        listings: Default::default(),
    });
    let service = ProfileService::new(
        Arc::new(InMemoryProfileRepository::new()),
        counted.clone(),
        contexts().await,
        Arc::new(Catalogue),
        None,
    );
    let tenant = tenant_of(OWNER);
    let made = service
        .create(
            &person(OWNER),
            &tenant,
            draft(json!({
                "name": "Fundraising",
                "bindings": [id_of(&h.b.gmail), id_of(&h.b.github)],
                "tools": ["mail.reply"],
            })),
        )
        .await
        .expect("made");
    let id = made.profile.id.0;
    let contexts = service.contexts_of(&tenant, Some(OWNER), id).await.unwrap();
    let admission = service
        .admission_of(&tenant, Some(OWNER), id)
        .await
        .unwrap();
    counted
        .listings
        .store(0, std::sync::atomic::Ordering::SeqCst);

    let read = service
        .resolution_of(&tenant, Some(OWNER), id)
        .await
        .expect("the owner's profile is read");
    assert_eq!((read.contexts, read.admission), (contexts, admission));
    assert_eq!(
        counted.listings.load(std::sync::atomic::Ordering::SeqCst),
        1,
        "listings of the owner's bindings for one read"
    );
}
