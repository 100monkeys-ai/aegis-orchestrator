// Copyright (c) 2026 100monkeys.ai
// SPDX-License-Identifier: AGPL-3.0
//! A provider kind mapped to the operations of a REST API that is stored at
//! the SEAL gateway (AEGIS ADR-157, Update of 2026-12-30): what the gateway
//! says of such an API, what a registration may name of it, and how an
//! operation is called and its answer read.

use serde_json::{json, Map, Value};
use uuid::Uuid;

use crate::domain::app_connection::AppRights;
use crate::domain::provider_lists::{list_operations, unseen};
use crate::domain::provider_registration::{
    placed_field, KindMapping, KindVia, ProviderRegistration, ProviderRegistrationSpec,
    RegistrationPin, ToolConverge,
};
use crate::domain::shared_kernel::TenantId;

/// The provider of a connection that holds an App's key. A plan or an apply
/// names one itself; no choice of a run or a conversation counts for it.
pub const APP_CONNECTION: &str = "github-app";

/// How much of a provider's own words a report holds, in characters.
const MAX_WORDS: usize = 300;

/// Whose registration names an API, as its stored row says, never its text.
#[derive(Debug, Clone, Copy, Default, PartialEq, Eq)]
pub enum ApiOwner {
    #[default]
    Workspace,
    Platform,
}

/// One operation of a stored API.
#[derive(Debug, Clone, PartialEq)]
pub struct ApiOperation {
    /// Its `operationId`.
    pub id: String,
    pub method: String,
    pub path_parameters: Vec<String>,
}

impl ApiOperation {
    pub fn only_reads(&self) -> bool {
        matches!(self.method.as_str(), "GET" | "HEAD")
    }
}

/// A stored API, as the gateway describes it to a registration that may
/// name it.
#[derive(Debug, Clone, PartialEq)]
pub struct ApiDescription {
    pub operations: Vec<ApiOperation>,
    /// The provider whose connection a call carries; `None` for an API of a
    /// workspace, which uses the credential stored with it.
    pub provider: Option<String>,
}

impl ApiDescription {
    pub fn operation(&self, id: &str) -> Option<&ApiOperation> {
        self.operations.iter().find(|operation| operation.id == id)
    }
}

/// Where the stored APIs are looked up.
#[async_trait::async_trait]
pub trait ApiCatalogue: Send + Sync {
    /// `api`, where a registration of `owner` in `tenant` may name it; else
    /// why not. One it may not name reads as one that does not exist.
    async fn describe(
        &self,
        tenant: &TenantId,
        api: Uuid,
        owner: ApiOwner,
    ) -> Result<ApiDescription, String>;
}

/// The API a resource's operations belong to, and what its calls rest on.
#[derive(Debug, Clone, PartialEq)]
pub struct ApiKind {
    pub id: Uuid,
    pub owner: ApiOwner,
    /// The registration's name, and the kind's in it.
    pub registration: String,
    pub kind: String,
    /// The version of the registration these calls are made out through.
    pub pin: Option<RegistrationPin>,
    /// The provider whose connection each call carries.
    pub connection: Option<String>,
    /// The rights of an App's tokens, where the connection holds its key.
    pub rights: Option<AppRights>,
    /// The fields whose value may hold a slash in the path.
    pub slash: Vec<String>,
    /// The identity fields that name the owner and the name of the one
    /// repository an object stands in, which an App's token is for alone.
    pub repository: Option<(String, String)>,
    /// The kind as it was registered, whole, with the connection and its
    /// rights: a call is made only while it still is, and an approval covers
    /// all of it.
    pub rules: Value,
}

impl ApiKind {
    pub fn of(registration: &ProviderRegistrationSpec, kind: &KindMapping) -> Option<Self> {
        let KindVia::Tools {
            api: Some(id),
            slash,
            repository,
            repository_owner,
            ..
        } = &kind.via
        else {
            return None;
        };
        Some(Self {
            id: *id,
            owner: ApiOwner::default(),
            registration: registration.name.clone(),
            kind: kind.kind.clone(),
            pin: None,
            connection: registration.connection.clone(),
            rights: registration.rights.clone(),
            slash: slash.clone(),
            repository: repository_owner.clone().zip(repository.clone()),
            rules: json!([kind, registration.connection, registration.rights]),
        })
    }

    /// This kind in `now`, where the registration is still the one these
    /// calls were made out from.
    pub fn still_in<'a>(&self, now: &'a ProviderRegistration) -> Option<&'a KindMapping> {
        let kind = now.spec.kind(&self.kind)?;
        let same = Self::of(&now.spec, kind)?.rules == self.rules && now.api_owner() == self.owner;
        same.then_some(kind)
    }

    /// Whether its calls carry a token for every repository the App is
    /// installed on, because its objects stand in none.
    pub fn for_every_repository(&self) -> bool {
        self.connection.as_deref() == Some(APP_CONNECTION) && self.repository.is_none()
    }

    /// What the digest of an approved apply holds of it.
    pub fn covered(&self) -> Value {
        json!([self.owner == ApiOwner::Platform, self.rules])
    }
}

impl ProviderRegistration {
    pub fn api_owner(&self) -> ApiOwner {
        match self.tenant_id {
            None => ApiOwner::Platform,
            Some(_) => ApiOwner::Workspace,
        }
    }
}

impl ProviderRegistrationSpec {
    /// Whether any kind is reached through `server`.
    pub fn uses_server(&self) -> bool {
        self.kinds.iter().any(|kind| kind.api().is_none())
    }

    /// What is wrong with the rights it names, or with its naming none: they
    /// go with an App's connection and with no other.
    pub fn rights_problems(&self) -> Vec<String> {
        let app = self.connection.as_deref() == Some(APP_CONNECTION);
        match (&self.rights, app) {
            (Some(rights), true) => rights.problems(),
            (None, true) => vec![format!(
                "connection {APP_CONNECTION:?} needs rights: what its tokens may do in a plan (read) and in an apply (write)"
            )],
            (Some(_), false) => vec![format!(
                "rights are only for the connection {APP_CONNECTION:?}"
            )],
            (None, false) => Vec::new(),
        }
    }

    /// Every kind that does not say which repository the tokens of an App's
    /// connection are for, or that says it without such a connection.
    pub fn repository_problems(&self) -> Vec<String> {
        let app = self.connection.as_deref() == Some(APP_CONNECTION);
        self.kinds
            .iter()
            .enumerate()
            .filter_map(|(i, kind)| {
                let problem = kind.repository_problem(app)?;
                Some(format!("kinds[{i}]: {problem}"))
            })
            .collect()
    }

    /// What a registration of `owner` may not leave as it is.
    pub fn owner_problems(&self, owner: ApiOwner) -> Vec<String> {
        let has_api = self.kinds.iter().any(|kind| kind.api().is_some());
        match (owner, &self.connection) {
            (ApiOwner::Workspace, Some(_)) => vec![
                "connection is named by a registration of the platform alone; an API of a workspace uses the credential stored with it".into(),
            ],
            (ApiOwner::Platform, None) if has_api => vec![
                "a registration of the platform with an api must name connection, the provider whose connection its calls carry".into(),
            ],
            _ => Vec::new(),
        }
    }
}

impl KindMapping {
    /// The stored API its operations belong to.
    pub fn api(&self) -> Option<Uuid> {
        match &self.via {
            KindVia::Tools { api, .. } => *api,
            KindVia::Code { .. } => None,
        }
    }

    /// What is wrong with what it says of the repository its objects stand in;
    /// `app`, the calls of its api carry an App's connection.
    fn repository_problem(&self, app: bool) -> Option<String> {
        let KindVia::Tools {
            api,
            identity,
            repository,
            repository_owner,
            no_repository,
            ..
        } = &self.via
        else {
            return None;
        };
        if !app || api.is_none() {
            let said = repository.is_some() || repository_owner.is_some() || *no_repository;
            return said.then(|| {
                format!("repository, repository_owner and no_repository are only for a kind with an api and the connection {APP_CONNECTION:?}")
            });
        }
        match (repository, repository_owner, no_repository) {
            (None, None, true) => None,
            (Some(name), Some(owner), false) if name != owner => {
                [("repository", name), ("repository_owner", owner)]
                    .into_iter()
                    .find(|(_, field)| !identity.contains(field))
                    .map(|(role, field)| format!("{role} {field:?} is no identity field"))
            }
            _ => Some(
                "it says either repository and repository_owner, the two identity fields that name the one repository its object stands in and that one's owner, or no_repository where it stands in none".into(),
            ),
        }
    }

    /// Every problem of its operations with what `api` lists.
    pub fn operation_problems(&self, api: &ApiDescription) -> Vec<String> {
        let KindVia::Tools {
            identity,
            repository,
            repository_owner,
            find,
            sets,
            read,
            create,
            update,
            delete,
            shape,
            ..
        } = &self.via
        else {
            return Vec::new();
        };
        let placed = shape.as_ref().and_then(|shape| shape.placed());
        let given = |name: &String| {
            identity.contains(name)
                || shape
                    .as_ref()
                    .is_some_and(|shape| shape.args.contains_key(name))
        };
        let find = find.as_deref();
        // The id that was found: there is none yet when an object is created.
        let found = |name: &String| find.is_some_and(|find| &find.parameter == name);
        // A call to another repository than the one its token is for would be
        // refused, or read as if the object were absent. `args` are those the
        // kind gives itself, by which a field may stand under another name.
        let elsewhere = |role: &str,
                         operation: &ApiOperation,
                         args: Option<&Map<String, Value>>| {
            let takes = |field: &String| {
                operation.path_parameters.iter().any(|name| match args {
                    Some(args) => args.get(name).and_then(placed_field) == Some(field.as_str()),
                    None => name == field,
                })
            };
            [repository_owner, repository]
                .into_iter()
                .flatten()
                .filter(|field| !takes(field))
                .map(|field| {
                    format!(
                        "the path of {role} {:?} does not take {field}, which names the repository its token is for",
                        operation.id
                    )
                })
                .collect::<Vec<_>>()
        };
        let mut p = Vec::new();
        for list in list_operations(find, sets) {
            let (role, id) = (list.role, list.id);
            let Some(operation) = api.operation(id) else {
                p.push(format!("{role} {id:?} is no operation of its api"));
                continue;
            };
            if operation.only_reads() == list.writes {
                p.push(format!(
                    "{role} {id:?} is a {}, and it has to {}",
                    operation.method,
                    if list.writes { "write" } else { "only read" }
                ));
            }
            let has = |name: &String| match list.args {
                Some(args) => args.contains_key(name),
                None => given(name) || (role != "find.list" && found(name)),
            };
            for name in operation.path_parameters.iter().filter(|name| !has(name)) {
                p.push(format!(
                    "the path of {role} {id:?} needs {name}, which nothing gives"
                ));
            }
            p.extend(elsewhere(role, operation, list.args));
        }
        for (role, id) in [
            ("read", Some(read)),
            ("create", create.as_ref()),
            ("update", update.as_ref()),
            ("delete", delete.as_ref()),
        ] {
            let Some(id) = id else { continue };
            let Some(operation) = api.operation(id) else {
                p.push(format!("{role} {id:?} is no operation of its api"));
                continue;
            };
            match (role, operation.only_reads()) {
                ("read", false) => p.push(format!(
                    "read {id:?} is a {}, and a plan only reads",
                    operation.method
                )),
                ("read", true) | (_, false) => {}
                (_, true) => p.push(format!(
                    "{role} {id:?} is a {}, which writes nothing",
                    operation.method
                )),
            }
            p.extend(elsewhere(role, operation, None));
            let by_id = role != "create";
            for name in operation
                .path_parameters
                .iter()
                .filter(|name| !given(name) && !(by_id && found(name)))
            {
                p.push(format!(
                    "the path of {role} {id:?} needs {name}, which is no identity field and no fixed argument"
                ));
            }
            if let Some(find) =
                find.filter(|find| by_id && !operation.path_parameters.contains(&find.parameter))
            {
                p.push(format!(
                    "the path of {role} {id:?} does not take {}, the id that find gives",
                    find.parameter
                ));
            }
            let Some(placed) = placed
                .as_ref()
                .filter(|_| ["create", "update"].contains(&role))
            else {
                continue;
            };
            // An object written without what names it would not be the one read.
            for field in identity.iter().filter(|field| {
                !placed.contains(&field.as_str())
                    && !operation.path_parameters.contains(field)
                    && !(by_id && find.is_some_and(|find| &find.by == *field))
            }) {
                p.push(format!(
                    "shape.object does not place {field}, an identity field, and the path of {role} {id:?} does not take it"
                ));
            }
        }
        p
    }
}

/// What an operation answered.
#[derive(Debug, Clone, PartialEq)]
pub struct ApiAnswer {
    pub status: u32,
    pub body: Option<Value>,
    /// The provider's own words on a refusal; empty when it gave none.
    pub message: String,
}

impl ApiAnswer {
    /// Whether a write succeeded, with a body or without.
    pub fn wrote(&self) -> bool {
        (200..300).contains(&self.status)
    }

    pub fn refusal(&self) -> String {
        let words: String = self
            .message
            .chars()
            .filter(|c| !unseen(*c))
            // They stand in double quotes below.
            .map(|c| if c == '"' { '\'' } else { c })
            .take(MAX_WORDS)
            .collect();
        if words.is_empty() {
            format!("the provider answered {}", self.status)
        } else {
            format!(
                "the provider answered {} and says: \"{words}\"",
                self.status
            )
        }
    }
}

impl ToolConverge {
    /// `args` for `operation`, with the values its path takes from what names
    /// the object.
    pub fn operation_args(&self, operation: &ApiOperation, args: Value) -> Result<Value, String> {
        let Value::Object(mut args) = args else {
            return Err(format!("{} takes an object", operation.id));
        };
        for name in &operation.path_parameters {
            let Some(value) = self.identity.get(name) else {
                continue;
            };
            if args.get(name).is_some_and(|other| other != value) {
                return Err(format!(
                    "{name} stands in the path of {}, and the object holds another value under that name; nothing was sent",
                    operation.id
                ));
            }
            args.insert(name.clone(), value.clone());
        }
        Ok(Value::Object(args))
    }

    /// The object is read by `operation`: what its path names is where the
    /// object stands and no field to compare.
    pub fn found_by(&mut self, operation: &ApiOperation) {
        self.addressed = operation.path_parameters.clone();
    }

    /// The object a read answered, or none where the kind declares that a 404
    /// says so. Every other answer is a failure, so that it never leads to a
    /// create.
    pub fn read_api_answer(&self, answer: &ApiAnswer) -> Result<Option<Value>, String> {
        let absent_is_declared = self
            .absent
            .as_ref()
            .is_some_and(|absent| absent.get("status").and_then(Value::as_u64) == Some(404));
        match (answer.status, &answer.body) {
            (200, Some(Value::Object(object))) if !object.is_empty() => {
                Ok(Some(Value::Object(object.clone())))
            }
            (200, _) => Err("the provider answered 200 without an object".into()),
            (404, _) if absent_is_declared => Ok(None),
            _ => Err(answer.refusal()),
        }
    }
}
