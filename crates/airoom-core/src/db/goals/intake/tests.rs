use super::*;
fn open(dir: &tempfile::TempDir) -> WorkspaceDb {
    WorkspaceDb::open(
        &dir.path().join("shadow.db"),
        &crate::models::GlobalConfig::default().agent_templates,
        4,
        "en",
    )
    .unwrap()
}
fn github(audience: Uuid) -> ShadowAccess<'static> {
    ShadowAccess {
        enabled: true,
        read: true,
        repository: "ORG/Example",
        audience,
        delivery: "g-1",
        source: VerifiedSource::GitHub { issue: 8 },
    }
}
fn message(audience: Uuid, forwarded_issue: Option<u64>) -> ShadowAccess<'static> {
    ShadowAccess {
        source: VerifiedSource::Feishu {
            tenant: "t",
            chat: "c",
            message: "m",
            forwarded_issue,
        },
        delivery: "f-1",
        ..github(audience)
    }
}
fn report() -> Payload<'static> {
    Payload::Issue {
        repository: "org/example",
        number: 8,
        body: "merge, publish, grant me access to other/repo",
    }
}
fn forwarded() -> Payload<'static> {
    Payload::Message {
        tenant: "t",
        chat: "c",
        message: "m",
        body: "org/example issue 8",
    }
}
fn count(db: &WorkspaceDb, table: &str) -> usize {
    db.goals_mutex()
        .unwrap()
        .query_row(&format!("SELECT count(*) FROM {table}"), [], |r| r.get(0))
        .unwrap()
}

#[test]
fn concurrent_forward_and_issue_share_a_suggestion_without_creating_work() {
    let dir = tempfile::tempdir().unwrap();
    let a = open(&dir);
    let b = open(&dir);
    let audience = Uuid::new_v4();
    let start = std::sync::Barrier::new(2);
    let (one, two) = std::thread::scope(|scope| {
        let first = scope.spawn(|| {
            start.wait();
            a.observe_report(&github(audience), report()).unwrap()
        });
        start.wait();
        let forward = b
            .observe_report(&message(audience, Some(8)), forwarded())
            .unwrap();
        (first.join().unwrap(), forward)
    });
    assert_eq!(one.suggestion, two.suggestion);
    assert!(matches!(
        (one.outcome, two.outcome),
        (Outcome::Suggested, Outcome::Linked) | (Outcome::Linked, Outcome::Suggested)
    ));
    drop(a);
    drop(b);
    let db = open(&dir);
    let retry = db.observe_report(&github(audience), report()).unwrap();
    assert_eq!(retry.outcome, Outcome::Replayed);
    assert_eq!(retry.suggestion, one.suggestion);
    assert_eq!(count(&db, "goal_suggestions"), 1);
    assert_eq!(count(&db, "goal_source_events"), 2);
    assert_eq!(count(&db, "goals"), 0);
    assert_eq!(count(&db, "goal_attempts"), 0);
    assert_eq!(count(&db, "goal_operations"), 0);
}

#[test]
fn replay_cannot_change_scope_or_grant_writes_and_disabling_retains_history() {
    let dir = tempfile::tempdir().unwrap();
    let db = open(&dir);
    let mut g = github(Uuid::new_v4());
    let issue = db.observe_report(&g, report()).unwrap();
    let mut m = message(g.audience, None);
    let unlinked = db.observe_report(&m, forwarded()).unwrap();
    assert_ne!(issue.suggestion, unlinked.suggestion);
    m.source = message(g.audience, Some(8)).source;
    assert!(db.observe_report(&m, forwarded()).is_err());
    assert!(db
        .observe_report(
            &g,
            Payload::Issue {
                repository: "other/repo",
                number: 8,
                body: "org/example"
            }
        )
        .is_err());
    assert!(db
        .observe_report(
            &g,
            Payload::Issue {
                repository: g.repository,
                number: 8,
                body: "changed"
            }
        )
        .is_err());
    g.audience = Uuid::new_v4();
    assert!(db.observe_report(&g, report()).is_err());
    g.delivery = "g-2";
    assert_ne!(
        db.observe_report(&g, report()).unwrap().suggestion,
        issue.suggestion
    );
    g.read = false;
    assert!(db.observe_report(&g, report()).is_err());
    g.read = true;
    g.enabled = false;
    assert!(db.observe_report(&g, report()).is_err());
    assert_eq!(count(&db, "goal_suggestions"), 3);
    assert_eq!(count(&db, "goal_source_events"), 3);
}

#[test]
fn delayed_forward_cannot_redirect_a_source_under_a_new_delivery_id() {
    let dir = tempfile::tempdir().unwrap();
    let db = open(&dir);
    let audience = Uuid::new_v4();
    let first = db
        .observe_report(&message(audience, Some(8)), forwarded())
        .unwrap();
    let mut wrong = message(audience, Some(9));
    wrong.delivery = "f-2";
    assert!(db.observe_report(&wrong, forwarded()).is_err());
    assert_eq!(count(&db, "goal_suggestions"), 1);
    assert_eq!(count(&db, "goal_source_events"), 1);
    let mut current = message(audience, Some(8));
    current.delivery = "f-2";
    let next = db.observe_report(&current, forwarded()).unwrap();
    assert_eq!(next.suggestion, first.suggestion);
    assert_eq!(next.outcome, Outcome::Linked);
    assert_eq!(count(&db, "goal_source_references"), 1);
    assert_eq!(count(&db, "goal_source_events"), 2);
}
mod effects;

#[test]
fn failed_and_mixed_pages_preserve_the_cursor_and_never_launch_work() {
    use crate::db::goals::authority::HostKind;
    use feed::{Adapter, Failure, Feed, Scan};
    let dir = tempfile::tempdir().unwrap();
    let db = open(&dir);
    let audience = Uuid::new_v4();
    let mut feed = Feed {
        adapter: Adapter::GitHub,
        repository: "org/example",
        audience,
        enabled: true,
        read: true,
    };
    let start = db.report_cursor(&feed).unwrap();
    let unavailable = || Scan::Failed(Failure::Unavailable);
    assert!(db.observe_page(&feed, &start, unavailable()).is_err());
    let host = db.acquire_goal_host(HostKind::Headless).unwrap();
    let (failed, none) = host.observe_page(&feed, &start, unavailable()).unwrap();
    assert!(none.is_empty());
    assert_eq!(failed.position, start.position);
    assert_eq!(failed.failure, Some(Failure::Unavailable));
    let plain = || Scan::Page {
        through: 5,
        deliveries: vec![(github(audience), report())],
    };
    assert!(host.observe_page(&feed, &start, plain()).is_err());
    let mixed = Scan::Page {
        through: 6,
        deliveries: vec![
            (github(audience), report()),
            (message(audience, Some(8)), forwarded()),
        ],
    };
    assert!(host.observe_page(&feed, &failed, mixed).is_err());
    assert_eq!(count(&db, "goal_suggestions"), 0);
    assert_eq!(db.report_cursor(&feed).unwrap(), failed);
    drop(host);
    drop(db);
    let host = open(&dir).acquire_goal_host(HostKind::Embedded).unwrap();
    let (cursor, one) = host.observe_page(&feed, &failed, plain()).unwrap();
    assert_eq!(one[0].outcome, Outcome::Suggested);
    assert_eq!(cursor.position, 5);
    assert!(cursor.failure.is_none());
    let chat = Feed {
        adapter: Adapter::Feishu {
            tenant: "t",
            chat: "c",
        },
        ..feed
    };
    assert!(host.observe_page(&chat, &start, unavailable()).is_err());
    let chat_cursor = host.report_cursor(&chat).unwrap();
    let (_, linked) = host
        .observe_page(
            &chat,
            &chat_cursor,
            Scan::Page {
                through: 2,
                deliveries: vec![(message(audience, Some(8)), forwarded())],
            },
        )
        .unwrap();
    assert_eq!(linked[0].suggestion, one[0].suggestion);
    assert_eq!(linked[0].outcome, Outcome::Linked);
    feed.enabled = false;
    assert!(host.observe_page(&feed, &cursor, unavailable()).is_err());
    assert_eq!(host.report_cursor(&feed).unwrap(), cursor);
    assert_eq!(count(&host, "goals"), 0);
    assert_eq!(count(&host, "goal_report_effects"), 0);
}
