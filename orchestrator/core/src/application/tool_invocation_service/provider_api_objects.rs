// Copyright (c) 2026 100monkeys.ai
// SPDX-License-Identifier: AGPL-3.0
//! One resource of a stored API, looked up, compared and written (AEGIS
//! ADR-157, Update of 2026-12-30, R5 to R8). Everything is looked up before
//! the first write, and whatever cannot be looked up writes nothing.

use super::gateway::GatewayActing;
use super::*;
use crate::domain::app_connection::AppRepository;
use crate::domain::provider_api::{ApiAnswer, ApiDescription, ApiKind, ApiOperation};
use crate::domain::provider_lists::{
    entries, entry_name, found_id, left_out_digest, path_shown, shown, told, value_at, Compared,
    DeclaredSet, KeptList, SetCalls, SetChange, MAX_PAGES,
};
use crate::domain::provider_registration::ToolConverge;
use serde_json::{json, Map};

/// What a declared 404 says: a provider also answers it for an object the
/// connection may not see.
const UNSEEN: &str = "absent, or not visible to this connection";

/// How long the fields a write leaves out may be said, in characters: they
/// stand first in a report that is cut at its end, and are never cut.
const MAX_LEFT_OUT: usize = 1_600;

/// What a report tells of one resource.
pub(super) struct ApiOutcome {
    pub(super) status: &'static str,
    /// Begins with `leaves_out`, where there is any.
    pub(super) diff: String,
    /// What a planned write would leave out of what the provider holds.
    pub(super) leaves_out: Option<String>,
    /// What was looked up: the object and the entries of its sets by their
    /// ids, the digests of what differs and of what a write leaves out, and
    /// the fields that could not be checked. An apply keeps to what its card's
    /// plan found.
    pub(super) found: Value,
}

/// The fields the plan that found `approved` could not see.
fn not_checked_in(approved: Option<&Value>) -> Vec<Vec<String>> {
    approved
        .and_then(|plan| plan.get("not_checked"))
        .and_then(|paths| serde_json::from_value(paths.clone()).ok())
        .unwrap_or_default()
}

/// The calls of one resource, on the API as it was described for them.
pub(super) struct ApiCalls<'a> {
    pub(super) service: &'a ToolInvocationService,
    pub(super) run: uuid::Uuid,
    pub(super) tenant: &'a TenantId,
    pub(super) acting: &'a GatewayActing,
    pub(super) api: &'a ApiKind,
    /// Whether they are a plan's, which only reads, or an apply's.
    pub(super) plan: bool,
    /// The repository the resource stands in, which an App's token is for.
    pub(super) repository: Option<AppRepository>,
    pub(super) description: &'a ApiDescription,
}

/// A set with calls of its own: its declared entries and those it has, each a
/// name and an id.
struct SeenSet {
    declared: DeclaredSet,
    wanted: Vec<(String, Value)>,
    held: Vec<(String, Value)>,
}

impl SeenSet {
    fn change(&self) -> SetChange {
        SetChange::of_ids(&self.held, &self.wanted)
    }

    fn field(&self) -> &str {
        &self.declared.rule.field
    }

    fn calls(&self) -> Result<SetCalls<'_>, String> {
        calls_of(&self.declared)
    }

    fn ids(&self) -> Value {
        self.wanted.iter().map(|(_, id)| id.clone()).collect()
    }
}

fn calls_of(set: &DeclaredSet) -> Result<SetCalls<'_>, String> {
    set.rule
        .calls()
        .ok_or_else(|| format!("{} has no calls of its own", set.rule.field))
}

/// A resource as it was looked up.
struct Seen {
    /// The id it was found by, where its kind finds it.
    id: Option<Value>,
    have: Option<Value>,
    sets: Vec<SeenSet>,
    /// What it holds and the write that is due does not carry, by its path.
    left_out: Vec<(Vec<String>, Value)>,
}

impl Seen {
    /// `said`, after how the object was found.
    fn say(&self, converge: &ToolConverge, said: Vec<String>) -> String {
        let found = match (&self.id, &self.have) {
            (Some(id), _) => Some(format!("found as id {}", shown(id))),
            (None, Some(_)) => None,
            (None, None) if converge.lists.find.is_some() => {
                Some("absent from the whole list".to_string())
            }
            (None, None) => Some(UNSEEN.to_string()),
        };
        found.into_iter().chain(said).collect::<Vec<_>>().join("; ")
    }

    /// What was found, but for the values of the fields that `approved`'s plan
    /// could not see: its card said so.
    fn found(&self, converge: &ToolConverge, approved: Option<&Value>) -> Value {
        let sets: Map<String, Value> = self
            .sets
            .iter()
            .map(|set| {
                let wanted: Map<String, Value> = set.wanted.iter().cloned().collect();
                let held: Map<String, Value> = set
                    .held
                    .iter()
                    .map(|(name, id)| (shown(id), json!(name)))
                    .collect();
                let ids = json!({ "wanted": wanted, "held": held });
                (set.field().to_string(), ids)
            })
            .collect();
        let compared = match &self.have {
            Some(have) if converge.present => converge.compare(have),
            _ => Compared::default(),
        };
        let not_seen = not_checked_in(approved);
        let not_checked: Vec<&Vec<String>> = compared.unseen.iter().map(|(path, _)| path).collect();
        json!({
            "there": self.have.is_some(),
            "id": self.id,
            "sets": sets,
            "differs": compared.digest(&not_seen),
            "left_out": left_out_digest(&self.left_out, &not_seen),
            "not_checked": not_checked,
        })
    }

    /// The values of the fields `approved`'s plan could not see and this look
    /// did.
    fn seen_since(&self, approved: Option<&Value>) -> Vec<String> {
        not_checked_in(approved)
            .iter()
            .filter_map(|path| {
                let value = value_at(self.have.as_ref()?, path)?;
                Some(format!("{} was {}", path.join("."), told(value)))
            })
            .collect()
    }

    /// What a plan says of the fields a write leaves out: the provider may
    /// drop them, a protection among them. More than a card can show is a
    /// failure, so that none goes unsaid.
    fn leaves_out(&self) -> Result<Option<String>, String> {
        let Some((first, _)) = self.left_out.first() else {
            return Ok(None);
        };
        let count = match self.left_out.len() {
            1 => "1 field".to_string(),
            n => format!("{n} fields"),
        };
        let fields: Vec<String> = self
            .left_out
            .iter()
            .map(|(path, value)| format!("{} (now {})", path_shown(path), told(value)))
            .collect();
        let said = format!(
            "leaves out {count} that the provider holds and the state does not declare: {}",
            fields.join(", ")
        );
        if said.chars().count() > MAX_LEFT_OUT {
            return Err(format!(
                "its write would leave out {count} that the provider holds, more than a card can show, so it is not written; declare them, the first is {}",
                path_shown(first)
            ));
        }
        Ok(Some(said))
    }

    /// What a plan says of the sets, those that differ alone.
    fn sets_would(&self) -> Vec<String> {
        self.sets
            .iter()
            .map(|set| (set.field(), set.change()))
            .filter(|(_, change)| !change.is_empty())
            .map(|(field, change)| format!("would change {field}: {}", change.said()))
            .collect()
    }
}

/// Whether an apply that found `found` may write. `approved` is what its
/// card's plan found: nothing for an apply without a card, null where the
/// card said that the object was not checked, and no object where its plan
/// failed.
fn as_approved(found: &Value, approved: Option<&Value>) -> Result<(), String> {
    let why = match approved {
        None | Some(Value::Null) => return Ok(()),
        Some(Value::Object(plan)) => {
            let same = ["there", "id", "sets", "differs"]
                .iter()
                .all(|part| plan.get(*part) == found.get(*part));
            // Nothing goes where only the plan had to write the object.
            let goes = &found["left_out"];
            if same && (goes.is_null() || plan.get("left_out") == Some(goes)) {
                return Ok(());
            }
            "what was found is not what the approved plan showed"
        }
        Some(_) => "the approved plan could not look at it",
    };
    Err(format!("{why}, so nothing was changed; ask for it again"))
}

impl<'a> ApiCalls<'a> {
    fn operation(&self, id: &str) -> Result<&'a ApiOperation, String> {
        self.description
            .operation(id)
            .ok_or_else(|| format!("{id:?} is no operation of its api"))
    }

    async fn call(
        &self,
        operation: &ApiOperation,
        args: Value,
        only_reads: bool,
    ) -> Result<ApiAnswer, String> {
        self.service
            .call_api_operation(
                self.run,
                self.tenant,
                self.acting,
                self.api,
                self.plan,
                self.repository.as_ref(),
                &operation.id,
                args,
                only_reads,
            )
            .await
            .map_err(|e| e.to_string())
    }

    async fn write(&self, operation: &ApiOperation, args: Value) -> Result<ApiAnswer, String> {
        let answer = self.call(operation, args, false).await?;
        if answer.wrote() {
            Ok(answer)
        } else {
            Err(format!("{} failed: {}", operation.id, answer.refusal()))
        }
    }

    /// The whole list `operation` answers, of each entry its two `fields`, the
    /// name and the id. One that cannot be read to its end, that is not as long
    /// as the provider says, or whose count is not the same on each page, is a
    /// failure, so that it never says that something is absent. `fixed` are
    /// arguments beside those of its path.
    async fn list(
        &self,
        converge: &ToolConverge,
        operation: &str,
        fixed: &Map<String, Value>,
        items: &str,
        fields: [&str; 2],
    ) -> Result<Vec<Value>, String> {
        let operation = self.operation(operation)?;
        let mut args = fixed.clone();
        args.extend(converge.path_values(operation));
        let not_whole = |why: String| format!("{}: {why}", operation.id);
        let mut all = KeptList::of(fields);
        let Some(pages) = &converge.lists.pages else {
            let (page, _) = self.page(operation, args, items, None).await?;
            all.add(page).map_err(not_whole)?;
            return Ok(all.all());
        };
        let total = pages.total.as_deref();
        let mut first = None;
        for number in 1..=MAX_PAGES {
            let mut args = args.clone();
            pages.ask(&mut args, number);
            let (page, count) = self.page(operation, args, items, total).await?;
            // An entry can move to a page that was read already.
            if *first.get_or_insert(count) != count {
                return Err(not_whole("the list changed while it was read".into()));
            }
            if page.is_empty() {
                if total.is_some() {
                    all.has(count).map_err(not_whole)?;
                }
                return Ok(all.all());
            }
            all.add(page).map_err(not_whole)?;
        }
        Err(format!(
            "{} has more than the {MAX_PAGES} pages that are read of a list",
            operation.id
        ))
    }

    /// The entries of one page, and the count of the whole list that its field
    /// `total` holds, where the kind names one.
    async fn page(
        &self,
        operation: &ApiOperation,
        args: Map<String, Value>,
        items: &str,
        total: Option<&str>,
    ) -> Result<(Vec<Value>, Option<u64>), String> {
        let answer = self.call(operation, Value::Object(args), true).await?;
        if answer.status != 200 {
            return Err(format!("{} failed: {}", operation.id, answer.refusal()));
        }
        let count = total
            .and_then(|total| answer.body.as_ref()?.get(total))
            .and_then(Value::as_u64);
        let page =
            entries(answer.body, items).map_err(|why| format!("{}: {why}", operation.id))?;
        Ok((page, count))
    }

    /// The object by its address. One found by an id is there and still has
    /// the name it was found by, or this fails.
    async fn read(&self, converge: &ToolConverge) -> Result<Option<Value>, String> {
        let operation = self.operation(&converge.read)?;
        let args = converge.operation_args(operation, converge.address(operation))?;
        let answer = self.call(operation, args, true).await?;
        let have = converge.read_api_answer(&answer)?;
        if let Some(find) = &converge.lists.find {
            let name = converge.identity.get(&find.by);
            let has = have.as_ref().and_then(|have| have.get(&find.by));
            if has.is_none() || has != name {
                return Err(format!(
                    "the object read by its id is not the one named {}",
                    name.map(shown).unwrap_or_default()
                ));
            }
        }
        Ok(have)
    }

    async fn find(&self, converge: &ToolConverge) -> Result<Option<Value>, String> {
        let Some(find) = &converge.lists.find else {
            return Ok(None);
        };
        let fields = [find.by.as_str(), find.id.as_str()];
        let all = self
            .list(converge, &find.list, &find.args, &find.items, fields)
            .await?;
        let name = converge.identity.get(&find.by).unwrap_or(&Value::Null);
        find.in_list(&all, name)
    }

    /// The id of the entry `name` of a set.
    async fn resolve(
        &self,
        converge: &ToolConverge,
        calls: &SetCalls<'_>,
        name: &str,
    ) -> Result<Value, String> {
        let operation = self.operation(&calls.resolve.operation)?;
        let args = calls.resolve.args_for(&converge.identity, name);
        let answer = self.call(operation, args, true).await?;
        let entry = answer.body.as_ref().filter(|_| answer.status == 200);
        let Some(entry) = entry else {
            return Err(format!(
                "{name} could not be looked up: {}",
                answer.refusal()
            ));
        };
        if entry.get(calls.by).and_then(Value::as_str) != Some(name) {
            return Err(format!(
                "{name} could not be looked up: the provider answered another one"
            ));
        }
        found_id(entry.get(calls.id)).map_err(|why| format!("{name}: {why}"))
    }

    async fn held(
        &self,
        converge: &ToolConverge,
        calls: &SetCalls<'_>,
    ) -> Result<Vec<(String, Value)>, String> {
        let mut held: Vec<(String, Value)> = Vec::new();
        let fields = [calls.by, calls.id];
        let all = self
            .list(converge, calls.read, &Map::new(), calls.items, fields)
            .await?;
        for entry in all {
            let id = found_id(entry.get(calls.id))?;
            if !held.iter().any(|(_, other)| *other == id) {
                held.push((entry_name(&entry, Some(calls.by)), id));
            }
        }
        Ok(held)
    }

    /// Look everything up that `converge` compares and names.
    async fn look(&self, converge: &mut ToolConverge) -> Result<Seen, String> {
        let id = self.find(converge).await?;
        converge.found_by(self.operation(&converge.read)?);
        if let Some(id) = &id {
            converge.found_as(id);
        }
        let have = if id.is_none() && converge.lists.find.is_some() {
            None
        } else {
            self.read(converge).await?
        };
        let mut sets = Vec::new();
        // One that is to be removed is only named.
        for declared in converge.lists.sets.iter().filter(|_| converge.present) {
            let calls = calls_of(declared)?;
            let mut wanted: Vec<(String, Value)> = Vec::new();
            for name in &declared.names {
                let id = self.resolve(converge, &calls, name).await?;
                wanted.push((name.clone(), id));
            }
            let held = match have {
                Some(_) => self.held(converge, &calls).await?,
                None => Vec::new(),
            };
            sets.push(SeenSet {
                declared: declared.clone(),
                wanted,
                held,
            });
        }
        let left_out = match &have {
            Some(have) => self.left_out(converge, have)?,
            None => Vec::new(),
        };
        Ok(Seen {
            id,
            have,
            sets,
            left_out,
        })
    }

    /// What the update of `have` would leave out; nothing where none is due. A
    /// PATCH keeps the fields it does not name, and what is inside of those it
    /// names it may replace.
    fn left_out(
        &self,
        converge: &ToolConverge,
        have: &Value,
    ) -> Result<Vec<(Vec<String>, Value)>, String> {
        let update = converge.update.as_deref().filter(|_| converge.present);
        let Some(update) = update.filter(|_| !converge.compare(have).is_empty()) else {
            return Ok(Vec::new());
        };
        let whole = self.operation(update)?.method != "PATCH";
        Ok(converge.left_out(have, whole))
    }

    /// Read the resource, and write its difference when this is no plan and
    /// what was found is what `approved` says.
    pub(super) async fn converge(
        &self,
        mut converge: ToolConverge,
        check: bool,
        approved: Option<&Value>,
    ) -> Result<ApiOutcome, String> {
        let seen = self.look(&mut converge).await?;
        let found = seen.found(&converge, approved);
        // Before anything is written, whether a card was made for it or not.
        let leaves_out = seen.leaves_out()?;
        let (status, diff) = self
            .take_there(converge, &seen, &found, check, approved)
            .await?;
        let leaves_out = leaves_out.filter(|_| check);
        let diff = match &leaves_out {
            Some(said) => format!("{said}; {diff}"),
            None => diff,
        };
        Ok(ApiOutcome {
            status,
            diff,
            leaves_out,
            found,
        })
    }

    async fn take_there(
        &self,
        mut converge: ToolConverge,
        seen: &Seen,
        found: &Value,
        check: bool,
        approved: Option<&Value>,
    ) -> Result<(&'static str, String), String> {
        let mut done = seen.seen_since(approved);
        let told = done.len();
        let written = match (&seen.have, converge.present) {
            (None, false) => return Ok(("ok", seen.say(&converge, vec![]))),
            (Some(_), false) => {
                let delete = converge
                    .delete
                    .as_deref()
                    .ok_or("its kind has no delete operation")?;
                if check {
                    return Ok(("changed", seen.say(&converge, vec!["would delete".into()])));
                }
                as_approved(found, approved)?;
                let operation = self.operation(delete)?;
                let args = converge.operation_args(operation, converge.address(operation))?;
                self.write(operation, args).await?;
                done.push("deleted".to_string());
                Ok(())
            }
            (None, true) => {
                let create = converge
                    .create
                    .clone()
                    .ok_or("it is not there, and its kind has no create operation")?;
                if check {
                    let mut would = vec!["would create".to_string()];
                    would.extend(seen.sets_would());
                    return Ok(("changed", seen.say(&converge, would)));
                }
                as_approved(found, approved)?;
                self.create(&mut converge, seen, &create, &mut done).await
            }
            (Some(have), true) => {
                let compared = converge.compare(have);
                let sets = seen.sets_would();
                if compared.is_empty() && sets.is_empty() {
                    done.insert(0, "in place".to_string());
                    return Ok(("ok", done.join("; ")));
                }
                if !compared.is_empty() && converge.update.is_none() {
                    return Err(format!(
                        "{} would have to be written, and its kind has no update operation",
                        compared.fields().join(", ")
                    ));
                }
                if check {
                    let mut would = sets;
                    would.extend(compared.would());
                    return Ok(("changed", seen.say(&converge, would)));
                }
                as_approved(found, approved)?;
                self.update(&converge, seen, compared.fields(), &mut done)
                    .await
            }
        };
        match written {
            Ok(()) => Ok(("changed", done.join("; "))),
            Err(why) if done.len() == told => Err(why),
            // The next apply finishes it.
            Err(why) => Err(format!("written: {}; then {why}", done[told..].join("; "))),
        }
    }

    async fn write_set(
        &self,
        converge: &ToolConverge,
        set: &SeenSet,
        done: &mut Vec<String>,
    ) -> Result<(), String> {
        let calls = set.calls()?;
        let operation = self.operation(calls.write)?;
        let mut args = converge.path_values(operation);
        args.insert(calls.argument.to_string(), set.ids());
        self.write(operation, Value::Object(args)).await?;
        done.push(format!("changed {}: {}", set.field(), set.change().said()));
        Ok(())
    }

    async fn create(
        &self,
        converge: &mut ToolConverge,
        seen: &Seen,
        create: &str,
        done: &mut Vec<String>,
    ) -> Result<(), String> {
        let operation = self.operation(create)?;
        let mut args = converge.declared.clone();
        let (with_it, after): (Vec<&SeenSet>, Vec<&SeenSet>) = seen
            .sets
            .iter()
            .partition(|set| set.declared.rule.in_create);
        for set in with_it {
            args[set.calls()?.argument] = set.ids();
        }
        let args = converge.operation_args(operation, args)?;
        let answer = self.write(operation, args).await?;
        done.push("created".to_string());
        if let Some(find) = &converge.lists.find {
            let answered = answer.body.as_ref().and_then(|body| body.get(&find.id));
            let id = match found_id(answered) {
                Ok(id) => id,
                Err(_) => self
                    .find(converge)
                    .await?
                    .ok_or("the created object is not in the provider's list")?,
            };
            converge.found_as(&id);
            done.push(format!("it has id {}", shown(&id)));
        }
        for set in after.into_iter().filter(|set| !set.change().is_empty()) {
            self.write_set(converge, set, done).await?;
        }
        self.read_again(converge, seen, done).await
    }

    /// The sets first, so that a run that ends between the two leaves the
    /// object's own fields as they were.
    async fn update(
        &self,
        converge: &ToolConverge,
        seen: &Seen,
        fields: Vec<String>,
        done: &mut Vec<String>,
    ) -> Result<(), String> {
        for set in seen.sets.iter().filter(|set| !set.change().is_empty()) {
            self.write_set(converge, set, done).await?;
        }
        if let Some(update) = converge.update.as_deref().filter(|_| !fields.is_empty()) {
            let operation = self.operation(update)?;
            let args = converge.operation_args(operation, converge.declared.clone())?;
            self.write(operation, args).await?;
            done.push(format!("set {}", fields.join(", ")));
        }
        self.read_again(converge, seen, done).await
    }

    /// What was written by an id, or in more than one call, is read once more.
    /// Another name under that id is a failure, and so is a declared value that
    /// the provider still does not show; a field it never shows is told.
    async fn read_again(
        &self,
        converge: &ToolConverge,
        seen: &Seen,
        done: &mut Vec<String>,
    ) -> Result<(), String> {
        if converge.lists.find.is_none() && seen.sets.is_empty() {
            return Ok(());
        }
        let have = self
            .read(converge)
            .await?
            .ok_or("the object is not there when it is read again")?;
        let compared = converge.compare(&have);
        let unseen = compared.not_shown();
        if !unseen.is_empty() {
            done.push(format!("not checked again: {}", unseen.join(", ")));
        }
        let mut left = compared.other_than_declared();
        for set in &seen.sets {
            let held = self.held(converge, &set.calls()?).await?;
            if !SetChange::of_ids(&held, &set.wanted).is_empty() {
                left.push(set.field().to_string());
            }
        }
        if left.is_empty() {
            Ok(())
        } else {
            Err(format!(
                "read again, the provider does not show {} as declared",
                left.join(", ")
            ))
        }
    }
}
