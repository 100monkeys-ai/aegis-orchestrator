// Copyright (c) 2026 100monkeys.ai
// SPDX-License-Identifier: AGPL-3.0
//! Who is told that requests wait for them, and what one failure stops.

use std::sync::Mutex;

use super::*;

fn at(time: &str) -> DateTime<Utc> {
    time.parse().unwrap()
}

fn person(sub: &str) -> PersonWaitedOn {
    PersonWaitedOn {
        user_sub: sub.to_string(),
        waiting: 2,
        newest_at: at("2026-12-31T10:09:00Z"),
        newest_due_at: at("2026-12-31T10:00:00Z"),
    }
}

/// The store's answer, and the time it was asked with.
struct Waiting {
    people: Option<Vec<PersonWaitedOn>>,
    asked: Mutex<Vec<DateTime<Utc>>>,
}

#[async_trait]
impl WaitingApprovals for Waiting {
    async fn waited_on(
        &self,
        asked_by: DateTime<Utc>,
    ) -> Result<Vec<PersonWaitedOn>, RepositoryError> {
        self.asked.lock().unwrap().push(asked_by);
        self.people
            .clone()
            .ok_or_else(|| RepositoryError::Database("gone".to_string()))
    }
}

/// Tells everyone but `refuses`.
#[derive(Default)]
struct Told {
    people: Mutex<Vec<String>>,
    refuses: Option<&'static str>,
}

#[async_trait]
impl ApprovalNotifier for Told {
    async fn tell(&self, person: &PersonWaitedOn) -> Result<(), String> {
        self.people.lock().unwrap().push(person.user_sub.clone());
        match self.refuses == Some(person.user_sub.as_str()) {
            true => Err("no answer".to_string()),
            false => Ok(()),
        }
    }
}

fn over(
    people: Option<Vec<PersonWaitedOn>>,
    refuses: Option<&'static str>,
) -> (ApprovalNotices, Arc<Waiting>, Arc<Told>) {
    let waiting = Arc::new(Waiting {
        people,
        asked: Mutex::default(),
    });
    let told = Arc::new(Told {
        refuses,
        ..Told::default()
    });
    (
        ApprovalNotices::new(waiting.clone(), told.clone()),
        waiting,
        told,
    )
}

#[tokio::test]
async fn asks_for_what_has_waited_ten_minutes() {
    let (notices, waiting, told) = over(Some(vec![]), None);
    let done = notices.run(at("2026-12-31T10:10:00Z")).await.unwrap();
    assert_eq!(done, NoticesDone::default());
    assert_eq!(
        *waiting.asked.lock().unwrap(),
        vec![at("2026-12-31T10:00:00Z")]
    );
    assert!(told.people.lock().unwrap().is_empty());
}

#[tokio::test]
async fn one_person_who_cannot_be_told_stops_nobody_else() {
    let names: Vec<String> = (0..AT_ONCE * 2 + 1).map(|n| format!("p{n}")).collect();
    let people = names.iter().map(|name| person(name)).collect();
    let (notices, _, told) = over(Some(people), Some("p0"));
    let done = notices.run(at("2026-12-31T10:10:00Z")).await.unwrap();
    assert_eq!(
        done,
        NoticesDone {
            told: AT_ONCE * 2,
            failed: 1
        }
    );
    let mut told = told.people.lock().unwrap().clone();
    told.sort();
    let mut all = names;
    all.sort();
    assert_eq!(told, all, "each person once");
}

#[tokio::test]
async fn a_store_that_does_not_answer_is_an_error_and_tells_nobody() {
    let (notices, _, told) = over(None, None);
    assert!(notices.run(at("2026-12-31T10:10:00Z")).await.is_err());
    assert!(told.people.lock().unwrap().is_empty());
}
