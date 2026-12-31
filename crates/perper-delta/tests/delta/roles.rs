//! Roles that one writer has at a time, and the conditions of a transaction
//! (spec §5.2, §6.1).

use std::collections::BTreeMap;
use std::sync::Arc;
use std::time::{Duration, SystemTime};

use perper_core::identity::{Digest, PartId};
use perper_delta::Error;
use perper_delta::clock::Deadline;
use perper_delta::lease::WriterId;
use perper_delta::publisher::{PartOutcome, Publisher};
use perper_delta::revision::{Correction, Revision};
use perper_delta::terms::{RoleClaim, Terms};
use perper_delta::writer::Submission;
use uuid::Uuid;

use crate::common::*;

fn roles<const N: usize>(roles: [(&str, Option<u64>); N]) -> BTreeMap<String, Option<u64>> {
    let roles = roles.into_iter();
    roles.map(|(role, after)| (role.into(), after)).collect()
}

fn epochs(claims: &[RoleClaim]) -> Vec<(&str, u64)> {
    let claims = claims.iter();
    claims
        .map(|claim| (claim.role.as_str(), claim.epoch))
        .collect()
}

fn with(claims: &[RoleClaim]) -> Terms {
    Terms {
        claims: claims.to_vec(),
        ..Terms::default()
    }
}

/// Records what another writer would. The table has only one owner, so that
/// writer cannot do it beside this publisher.
async fn hand_over(publisher: &mut Publisher<i64>, role: &str, epoch: u64) -> WriterId {
    let holder: WriterId = Uuid::new_v4().simple().to_string().parse().unwrap();
    let name = format!("role/{}", role.replace('/', "%2F"));
    let found = publisher.snapshot().facts().get(&name).cloned();
    let value = format!(r#"{{"epoch":{epoch},"holder":"{holder}"}}"#);
    let terms = Terms {
        facts: [(name.clone(), Some(value))].into(),
        expected: [(name, found)].into(),
        ..Terms::default()
    };
    let _ = publisher.publish_with(&[], &terms).await.unwrap();
    holder
}

#[track_caller]
fn assert_fenced<T: std::fmt::Debug>(
    result: perper_delta::Result<T>,
    lost: (&str, u64, u64, Option<WriterId>),
) {
    match result {
        Err(Error::Fenced {
            role,
            epoch,
            current,
            holder,
        }) => {
            assert_eq!(
                (role.as_deref(), epoch, current),
                (Some(lost.0), lost.1, lost.2)
            );
            assert_eq!(holder, lost.3.map(|holder| holder.to_string()));
        }
        other => panic!("not fenced: {other:?}"),
    }
}

#[tokio::test]
async fn several_roles_are_claimed_together_or_not_at_all() {
    let world = World::new();
    let mut publisher = world.publisher(&definition("A")).await;
    let version = publisher.snapshot().version();
    let own = publisher.writer();

    let claims = publisher
        .claim(&roles([("live/a", Some(0)), ("live/b", None)]))
        .await
        .unwrap();
    assert_eq!(epochs(&claims), [("live/a", 1), ("live/b", 1)]);
    assert!(claims.iter().all(|claim| claim.holder == own));
    assert_eq!(publisher.snapshot().version(), version + 1);
    let names: Vec<_> = publisher.snapshot().facts().keys().collect();
    assert_eq!(names, ["role/live%2Fa", "role/live%2Fb"]);

    // Another one takes the second role in the meantime.
    let other = hand_over(&mut publisher, "live/b", 2).await;
    let before = publisher.snapshot().version();
    let several = roles([("live/a", None), ("live/b", Some(1)), ("live/c", None)]);
    let refused = publisher.claim(&several).await;
    assert_fenced(refused, ("live/b", 1, 2, Some(other)));
    // The first of two by name is reported. Nobody has had the other one.
    let two = roles([("live/b", Some(0)), ("live/d", Some(4))]);
    assert_fenced(publisher.claim(&two).await, ("live/b", 0, 2, Some(other)));
    let unknown = roles([("live/c", None), ("live/d", Some(4))]);
    assert_fenced(publisher.claim(&unknown).await, ("live/d", 4, 0, None));
    let snapshot = publisher.refresh().await.unwrap();
    assert_eq!(snapshot.version(), before);
    assert_eq!(snapshot.facts().len(), 2);

    // The own role keeps its epoch, whatever comes with it.
    let several = roles([("live/a", Some(9)), ("live/b", Some(2)), ("live/c", None)]);
    let claims = publisher.claim(&several).await.unwrap();
    let expected = [("live/a", 1), ("live/b", 3), ("live/c", 1)];
    assert_eq!(epochs(&claims), expected);
    assert_eq!(publisher.snapshot().version(), before + 1);
    assert_eq!(publisher.claim(&several).await.unwrap(), claims);
    assert_eq!(publisher.snapshot().version(), before + 1);
    assert_eq!(publisher.claim(&roles([])).await.unwrap(), []);
    assert_eq!(publisher.snapshot().version(), before + 1);
}

#[tokio::test]
async fn a_claim_with_an_unknown_outcome_can_be_repeated() {
    for has_landed in [true, false] {
        let world = World::new();
        let mut publisher = world.publisher(&definition("A")).await;
        let version = publisher.snapshot().version() + 1;
        let entry = format!("{version:020}.json");
        let first = if has_landed {
            Fault::LoseAnswer
        } else {
            Fault::Refuse
        };
        world.fault(&entry, first);
        for _ in 0..3 {
            world.fault(&entry, Fault::Refuse);
        }
        if has_landed {
            // Or the log would tell.
            let faults = &mut world.script.lock().unwrap().read_faults;
            faults.extend((0..4).map(|_| (entry.clone(), Fault::Refuse)));
        }
        let wanted = roles([("live/a", Some(0)), ("live/b", Some(0))]);
        let unknown = publisher.claim(&wanted).await;
        assert!(matches!(unknown, Err(Error::UnknownOutcome(_))));

        // The condition does not hold any more when it did land.
        let claims = publisher.claim(&wanted).await.unwrap();
        assert_eq!(epochs(&claims), [("live/a", 1), ("live/b", 1)]);
        assert_eq!(publisher.snapshot().version(), version);
    }
}

#[tokio::test]
async fn a_successor_goes_on_with_the_next_epoch() {
    let world = World::new();
    let definition = definition("A");
    let mut old = world.publisher(&definition).await;
    let claims = old.claim(&roles([("live/a", None)])).await.unwrap();
    let mut new = world.publisher(&definition).await;
    // Claims are of one writer only.
    let id = attempt(&new, 1);
    let rows = keyed(0..=9);
    let submission = submit(&world.storage, &definition, id, "a", (0, 9), &rows).await;
    let submission = std::slice::from_ref(&submission);
    let foreign = new.publish_with(submission, &with(&claims)).await;
    assert!(
        matches!(foreign, Err(Error::InvalidInput(_))),
        "{foreign:?}"
    );
    let claims = new.claim(&roles([("live/a", Some(1))])).await.unwrap();
    assert_eq!(epochs(&claims), [("live/a", 2)]);
    let report = new.publish_with(submission, &with(&claims)).await.unwrap();
    assert!(report.submissions[0].is_ok());
}

/// Two published partitions, each with a role.
struct Shared {
    world: World,
    publisher: Publisher<i64>,
    /// The roles `live/a` and `live/b`.
    claims: [RoleClaim; 2],
    submissions: [Submission<i64>; 2],
}

impl Shared {
    async fn new() -> Self {
        let world = World::new();
        let mut publisher = world.publisher(&definition("A")).await;
        let claims = publisher
            .claim(&roles([("live/a", None), ("live/b", None)]))
            .await
            .unwrap();
        let mut submissions = Vec::new();
        for (number, name) in ["a", "b"].into_iter().enumerate() {
            let one = part(&world, &publisher, number as u64, name, (0, 9)).await;
            let terms = with(&claims[number..=number]);
            let _ = publisher
                .publish_with(std::slice::from_ref(&one), &terms)
                .await
                .unwrap();
            submissions.push(one);
        }
        Self {
            world,
            publisher,
            claims: claims.try_into().unwrap(),
            submissions: submissions.try_into().unwrap(),
        }
    }

    fn revision(&self, name: &str) -> Revision<i64> {
        Revision {
            partition: partition(name),
            physical: None,
            rows: keyed(3..=3),
            source_positions: vec!["late".into()],
            inputs: BTreeMap::new(),
            id: PartId(Digest::from_bytes([1; 32])),
            attempt: attempt(&self.publisher, 50),
        }
    }

    async fn correction(&self, name: &str) -> Correction<i64> {
        Correction {
            id: PartId(Digest::from_bytes([2; 32])),
            based_on: self.publisher.snapshot().version(),
            submission: part(&self.world, &self.publisher, 60, name, (0, 9)).await,
        }
    }
}

async fn part(
    world: &World,
    publisher: &Publisher<i64>,
    number: u64,
    name: &str,
    keys: (i64, i64),
) -> Submission<i64> {
    let (id, rows) = (attempt(publisher, number), keyed(keys.0..=keys.1));
    submit(&world.storage, &definition("A"), id, name, keys, &rows).await
}

#[tokio::test]
async fn a_lost_role_stops_only_the_transactions_that_name_it() {
    let mut shared = Shared::new().await;
    let next = [
        part(&shared.world, &shared.publisher, 2, "a", (10, 19)).await,
        part(&shared.world, &shared.publisher, 3, "b", (10, 19)).await,
    ];
    let (revision, correction) = (shared.revision("b"), shared.correction("b").await);
    let other = hand_over(&mut shared.publisher, "live/b", 2).await;
    let version = shared.publisher.snapshot().version();
    let lost = ("live/b", 1, 2, Some(other));

    let (publisher, both) = (&mut shared.publisher, with(&shared.claims));
    let only_b = with(&shared.claims[1..]);
    assert_fenced(publisher.publish_with(&next, &both).await, lost);
    assert_fenced(publisher.publish_with(&next[1..], &only_b).await, lost);
    assert_fenced(publisher.publish_revision(&revision, &only_b).await, lost);
    assert_fenced(publisher.replace_interval(&correction, &only_b).await, lost);
    let state = Terms {
        facts: [("state".to_owned(), Some("b".to_owned()))].into(),
        ..only_b.clone()
    };
    assert_fenced(publisher.publish_with(&[], &state).await, lost);
    assert_eq!(publisher.refresh().await.unwrap().version(), version);

    // What was published before the role was lost is recognized without it.
    let again = publisher.publish_with(&shared.submissions, &both).await;
    for outcomes in again.unwrap().submissions {
        assert_eq!(outcomes.unwrap(), [PartOutcome::AlreadyPublished]);
    }
    assert_eq!(publisher.snapshot().version(), version);

    // The other partition goes on.
    let only_a = with(&shared.claims[..1]);
    let report = publisher.publish_with(&next[..1], &only_a).await.unwrap();
    assert_eq!(report.version, version + 1);
}

/// Who has lost the role is told so, and not that somebody else has published
/// other rows or facts in the meantime.
#[tokio::test]
async fn a_lost_role_comes_before_every_other_difference() {
    let mut shared = Shared::new().await;
    let id = attempt(&shared.publisher, 9);
    let (storage, rows) = (&shared.world.storage, keyed(0..=8));
    let conflicting = submit(storage, &definition("A"), id, "b", (0, 9), &rows).await;
    let mut uncovered = shared.revision("b");
    uncovered.rows = keyed(99..=99);
    let mut correction = shared.correction("b").await;
    correction.based_on = 0;

    let publisher = &mut shared.publisher;
    let mut terms = with(&shared.claims[1..]);
    let conflict = publisher
        .publish_with(std::slice::from_ref(&conflicting), &terms)
        .await;
    assert!(matches!(conflict, Err(Error::ConflictingContent { .. })));
    let refused = publisher.publish_revision(&uncovered, &terms).await;
    assert!(matches!(refused, Err(Error::InvalidInput(_))));
    let refused = publisher.replace_interval(&correction, &terms).await;
    assert!(
        matches!(refused, Err(Error::ConflictingContent { .. })),
        "{refused:?}"
    );

    let other = hand_over(publisher, "live/b", 2).await;
    let lost = ("live/b", 1, 2, Some(other));
    assert_fenced(publisher.publish_with(&[conflicting], &terms).await, lost);
    assert_fenced(publisher.publish_revision(&uncovered, &terms).await, lost);
    assert_fenced(publisher.replace_interval(&correction, &terms).await, lost);
    terms.expected = [("absent".to_owned(), Some("1".to_owned()))].into();
    terms.facts = [("absent".to_owned(), Some("2".to_owned()))].into();
    assert_fenced(publisher.publish_with(&[], &terms).await, lost);
}

#[tokio::test]
async fn a_role_with_a_damaged_value_is_not_taken_for_a_free_one() {
    let world = World::new();
    let mut publisher = world.publisher(&definition("A")).await;
    let terms = Terms {
        facts: [("role/live%2Fa".to_owned(), Some("{}".to_owned()))].into(),
        ..Terms::default()
    };
    let _ = publisher.publish_with(&[], &terms).await.unwrap();
    let refused = publisher.claim(&roles([("live/a", None)])).await;
    assert!(matches!(refused, Err(Error::Corrupt { .. })), "{refused:?}");
}

#[tokio::test]
async fn a_change_of_published_keys_brings_its_facts_and_has_a_deadline() {
    let mut shared = Shared::new().await;
    let (revision, correction) = (shared.revision("a"), shared.correction("b").await);
    let fact = |name: &str| [(name.to_owned(), Some("1".to_owned()))].into();
    let limit = Duration::from_millis(300);
    let version = shared.publisher.snapshot().version();
    let publisher = &mut shared.publisher;
    for (is_late, name) in [(true, "late"), (false, "corrected")] {
        let mut terms = Terms {
            facts: fact(name),
            ..Terms::default()
        };
        let pause = Fault::Pause {
            reached: Arc::default(),
            go_on: Arc::default(),
        };
        shared.world.fault("service/", pause);
        terms.deadline = Some(Deadline::at(SystemTime::now() + limit));
        let overdue = if is_late {
            publisher.publish_revision(&revision, &terms).await
        } else {
            publisher.replace_interval(&correction, &terms).await
        };
        assert!(matches!(overdue, Err(Error::DeadlinePassed)), "{overdue:?}");
        terms.deadline = None;
        for already_published in [false, true] {
            let revised = if is_late {
                publisher.publish_revision(&revision, &terms).await
            } else {
                publisher.replace_interval(&correction, &terms).await
            };
            assert_eq!(revised.unwrap().already_published, already_published);
            assert_eq!(publisher.snapshot().facts()[name], "1");
        }
    }
    assert_eq!(publisher.snapshot().version(), version + 2);
}
