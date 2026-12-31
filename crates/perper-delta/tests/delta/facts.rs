//! Named values that change together with the rows (spec §6.1, §6.2).

use std::collections::BTreeMap;
use std::sync::Arc;
use std::time::{Duration, SystemTime};

use perper_core::identity::{Digest, PartId};
use perper_delta::Error;
use perper_delta::clock::Deadline;
use perper_delta::maintenance::{MaintenanceConfig, VacuumOptions};
use perper_delta::publisher::{PartOutcome, Publisher};
use perper_delta::revision::Revision;
use perper_delta::service::Facts;
use perper_delta::terms::Terms;
use perper_delta::writer::{Reason, Submission};

use tokio::sync::Notify;

use crate::common::*;

fn facts<const N: usize>(values: [(&str, Option<&str>); N]) -> Facts {
    let values = values.into_iter();
    values
        .map(|(name, value)| (name.to_owned(), value.map(str::to_owned)))
        .collect()
}

/// Changes facts that have other values now.
fn change(facts: Facts, expected: Facts) -> Terms {
    Terms {
        facts,
        expected,
        ..Terms::default()
    }
}

/// Sets facts that are absent.
fn set<const N: usize>(values: [(&str, &str); N]) -> Terms {
    let values = values.map(|(name, value)| (name, Some(value)));
    change(facts(values), Facts::new())
}

fn known(publisher: &Publisher<i64>) -> Vec<(&str, &str)> {
    let facts = publisher.snapshot().facts().iter();
    facts
        .map(|(name, value)| (name.as_str(), value.as_str()))
        .collect()
}

#[tokio::test]
async fn facts_land_with_the_rows_or_not_at_all() {
    let world = World::new();
    let definition = definition("A");
    let mut publisher = world.publisher(&definition).await;
    let first = submit(
        &world.storage,
        &definition,
        attempt(&publisher, 1),
        "p",
        (0, 9),
        &keyed(0..=9),
    )
    .await;
    let gap = set([("gap", "[3, 4]"), ("cursor", "9")]);
    let version = publisher.snapshot().version();
    let mut report = publisher
        .publish_with(std::slice::from_ref(&first), &gap)
        .await
        .unwrap();
    assert_eq!(report.version, version + 1);
    let outcome = report.submissions.remove(0).unwrap().remove(0);
    assert!(matches!(outcome, PartOutcome::Published { .. }));
    assert_eq!(known(&publisher), [("cursor", "9"), ("gap", "[3, 4]")]);

    // The same call again, as after a lost answer, changes nothing.
    let report = publisher.publish_with(&[first], &gap).await.unwrap();
    assert_eq!(report.version, version + 1);

    // A refused submission takes the facts down with it.
    let other = submit(
        &world.storage,
        &definition,
        attempt(&publisher, 2),
        "p",
        (0, 9),
        &keyed(0..=8),
    )
    .await;
    let moved = change(
        facts([("cursor", Some("10"))]),
        facts([("cursor", Some("9"))]),
    );
    let refused = publisher.publish_with(&[other], &moved).await;
    assert!(matches!(refused, Err(Error::ConflictingContent { .. })));
    assert_eq!(publisher.snapshot().version(), version + 1);
    assert_eq!(known(&publisher), [("cursor", "9"), ("gap", "[3, 4]")]);
}

#[tokio::test]
async fn a_revision_ends_the_gap_it_fills() {
    let world = World::new();
    let definition = definition("A");
    let mut publisher = world.publisher(&definition).await;
    let gap = set([("gap", "[3, 4]"), ("other", "1")]);
    let id = attempt(&publisher, 1);
    let first = submit(&world.storage, &definition, id, "p", (0, 9), &keyed(0..=2)).await;
    let _ = publisher.publish_with(&[first], &gap).await.unwrap();
    let before = publisher.snapshot().version();
    let late = Revision {
        partition: partition("p"),
        physical: None,
        rows: keyed(3..=4),
        source_positions: vec!["3".into(), "4".into()],
        inputs: BTreeMap::new(),
        id: PartId(Digest::from_bytes([1; 32])),
        attempt: attempt(&publisher, 2),
    };
    let filled = change(facts([("gap", None)]), facts([("gap", Some("[3, 4]"))]));
    for already_published in [false, true] {
        let revised = publisher.publish_revision(&late, &filled).await.unwrap();
        assert_eq!(revised.already_published, already_published);
        assert_eq!(revised.record.affected, [interval(3, 4)]);
        assert_eq!(publisher.snapshot().version(), before + 1);
        assert_eq!(known(&publisher), [("other", "1")]);
    }

    // Neither a merge of the service files nor a successor loses a fact.
    let config = MaintenanceConfig {
        min_small_files: 2,
        ..MaintenanceConfig::default()
    };
    let publish = options(MIB, 60.0).publish;
    let report = publisher
        .maintain(&publish, &config, 3, &VacuumOptions::default())
        .await
        .unwrap();
    assert!(report.optimize.version.is_some());
    let successor = world.publisher(&definition).await;
    assert_eq!(known(&successor), [("other", "1")]);
    let refused = publisher.publish_with(&[], &set([("new", "2")])).await;
    assert!(matches!(refused, Err(Error::Fenced { .. })));
}

/// A value that was computed from another one than the table has now would
/// undo what somebody else has published.
#[tokio::test]
async fn a_fact_is_replaced_only_when_its_earlier_value_is_known() {
    let world = World::new();
    let definition = definition("A");
    let mut publisher = world.publisher(&definition).await;
    let id = attempt(&publisher, 1);
    let first = submit(&world.storage, &definition, id, "p", (0, 9), &keyed(0..=9)).await;
    let old = set([("a", "1"), ("b", "1")]);
    let version = publisher.publish_with(&[], &old).await.unwrap().version;
    let refused = [
        // The new values, what they were computed from, and the difference.
        (facts([("a", Some("2"))]), facts([]), ("a", None, Some("1"))),
        (facts([("a", None)]), facts([]), ("a", None, Some("1"))),
        (
            facts([("a", Some("2"))]),
            facts([("a", Some("0"))]),
            ("a", Some("0"), Some("1")),
        ),
        (
            facts([("a", Some("2"))]),
            facts([("a", None)]),
            ("a", None, Some("1")),
        ),
        (
            facts([("c", Some("2"))]),
            facts([("c", Some("1"))]),
            ("c", Some("1"), None),
        ),
        // Facts that only have to stay, the first by name.
        (
            facts([("c", Some("1"))]),
            facts([("b", None), ("d", Some("1"))]),
            ("b", None, Some("1")),
        ),
        (
            facts([("a", Some("2")), ("c", Some("1"))]),
            facts([("a", Some("1")), ("b", Some("2"))]),
            ("b", Some("2"), Some("1")),
        ),
    ];
    let submission = std::slice::from_ref(&first);
    for (new, computed_from, difference) in refused {
        let terms = change(new, computed_from);
        let result = publisher.publish_with(submission, &terms).await;
        let Err(Error::FactChanged {
            name,
            expected,
            found,
        }) = &result
        else {
            panic!("{terms:?}: {result:?}");
        };
        let found = (name.as_str(), expected.as_deref(), found.as_deref());
        assert_eq!(found, difference);
    }
    assert_eq!(publisher.refresh().await.unwrap().version(), version);

    // An absent fact needs no word, and neither does the value it has.
    let new = facts([("a", Some("2")), ("b", Some("1")), ("c", Some("1"))]);
    let terms = change(new, facts([("a", Some("1")), ("d", None)]));
    for _ in 0..2 {
        let report = publisher.publish_with(submission, &terms).await.unwrap();
        // The second time the earlier value is gone, by this very transaction.
        assert_eq!(report.version, version + 1);
        assert_eq!(known(&publisher), [("a", "2"), ("b", "1"), ("c", "1")]);
    }
}

#[tokio::test]
async fn a_flush_submits_only_what_is_proven() {
    let world = World::new();
    let definition = definition("A");
    let mut publisher = world.publisher(&definition).await;
    let id = attempt(&publisher, 1);
    let mut writer = writer(&world.storage, &definition, id, options(MIB, 3600.0));
    writer.assign(assignment("p", 0, None)).unwrap();
    writer.push(&partition("p"), None, &keyed(0..=9)).unwrap();
    assert!(writer.flush().await.unwrap().is_none());
    writer.prove(&partition("p"), through(4)).unwrap();
    let submission = writer.flush().await.unwrap().unwrap();
    assert_eq!(Vec::from_iter(&submission.reasons), [&Reason::Request]);
    assert_eq!(submission.parts[0].interval, interval(0, 4));
    publish_one(&mut publisher, submission).await;
    writer.prove(&partition("p"), through(9)).unwrap();
    let mut rest = writer.stop().await.unwrap();
    publish_one(&mut publisher, rest.submissions.remove(0)).await;
    let stats = publisher.stats();
    assert_eq!((stats.commits, stats.lost_races), (2, 0));
    assert!(stats.bytes_written > 0);
    let last = stats.last.unwrap();
    assert_eq!(last.version, publisher.snapshot().version());
    // Each has a data file and a service file.
    assert_eq!((stats.files_written, last.files), (4, 2));
    assert!(last.bytes < stats.bytes_written);
    assert!(last.nanos <= stats.commit_nanos);
    let found = read(&world.storage, &definition, "p", (0, 9), None).await;
    assert_eq!(found, keyed(0..=9));
}

/// A publication with a deadline, while the upload of a path waits.
struct Overtaken {
    publisher: Publisher<i64>,
    submissions: Vec<Submission<i64>>,
    deadline: Deadline,
}

impl Overtaken {
    async fn new(world: &World, path: &str, go_on: &Arc<Notify>, limit: Duration) -> Self {
        let definition = definition("A");
        let publisher = world.publisher(&definition).await;
        let origin = attempt(&publisher, 1);
        let rows = keyed(0..=9);
        let submission = submit(&world.storage, &definition, origin, "p", (0, 9), &rows).await;
        let pause = Fault::Pause {
            reached: Arc::default(),
            go_on: Arc::clone(go_on),
        };
        world.fault(path, pause);
        world.take_requests();
        Self {
            publisher,
            submissions: vec![submission],
            deadline: Deadline::at(SystemTime::now() + limit),
        }
    }

    async fn publish(&mut self) -> perper_delta::Result<u64> {
        let state = Terms {
            deadline: Some(self.deadline),
            ..set([("capture", "incoming")])
        };
        let publishing = self.publisher.publish_with(&self.submissions, &state);
        publishing.await.map(|report| report.version)
    }
}

#[tokio::test]
async fn a_transaction_is_given_up_at_its_deadline() {
    // The upload of the service file, or of the registration of the files,
    // never ends. The log is the only thing after that.
    let limit = Duration::from_secs(1);
    for path in ["service/", "/commits/"] {
        let (world, never) = (World::new(), Arc::default());
        let mut overtaken = Overtaken::new(&world, path, &never, limit).await;
        let publishing = tokio::time::timeout(2 * limit, overtaken.publish());
        let result = publishing.await.expect("it ends at the deadline");
        assert!(matches!(result, Err(Error::DeadlinePassed)), "{path}");
        let requests = world.take_requests();
        let is_log =
            |request: &&String| request.starts_with("PUT") && request.contains("_delta_log/");
        assert_eq!(requests.iter().find(is_log), None, "{path}");
        assert!(requests.iter().any(|request| request.contains(path)));

        // Nothing is left in doubt, and other facts can be published at once.
        let Overtaken {
            mut publisher,
            submissions,
            ..
        } = overtaken;
        let version = publisher.refresh().await.unwrap().version();
        assert!(known(&publisher).is_empty());
        let later = Deadline::at(SystemTime::now() + Duration::from_secs(60));
        let kept = Terms {
            deadline: Some(later),
            ..set([("capture", "outgoing")])
        };
        let report = publisher.publish_with(&submissions, &kept).await.unwrap();
        assert_eq!(report.version, version + 1);
        assert_eq!(known(&publisher), [("capture", "outgoing")]);
    }
}

#[tokio::test]
async fn a_transaction_that_was_sent_in_time_is_brought_to_its_end() {
    let (world, go_on, limit) = (World::new(), Arc::default(), Duration::from_secs(1));
    let mut overtaken = Overtaken::new(&world, "_delta_log/", &go_on, limit).await;
    let answer = async {
        tokio::time::sleep(limit + limit / 2).await;
        go_on.notify_one();
    };
    let (result, ()) = tokio::join!(overtaken.publish(), answer);
    let publisher = &overtaken.publisher;
    assert_eq!(result.unwrap(), publisher.snapshot().version());
    assert_eq!(known(publisher), [("capture", "incoming")]);
}
