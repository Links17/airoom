//! Fault injection runs only in the isolated candidate-cycle fixture.
use super::*;

pub(super) fn check_recording(
    db: &Connection,
    a: &Project,
    b: &Batch,
    report: &VisualReport,
    previous: Option<&Batch>,
    value: &str,
    rejected: impl Fn() -> bool,
) {
    let save = |v: &VisualReport| a.host.record_visual(b, report.review.resident, v);
    if previous.is_none() {
        db.execute_batch(
            "CREATE TRIGGER skip_visual BEFORE INSERT ON goal_visual_reports
             BEGIN SELECT RAISE(IGNORE); END;",
        )
        .unwrap();
        assert!(
            save(report).is_err(),
            "reported success without durable visual evidence"
        );
        assert!(a.host.visual_report(b.id()).unwrap().is_none());
        db.execute_batch("DROP TRIGGER skip_visual").unwrap();
    }
    let desktop = format!("{value}-1440");
    let mobile = format!("{value}-390");
    let record = |large: &[u8], small: &[u8]| {
        a.host
            .record_visual_with_artifacts(b, report.review.resident, report, large, small)
    };
    assert!(record(mobile.as_bytes(), desktop.as_bytes()).is_err());
    assert!(record(desktop.as_bytes(), b"changed").is_err());
    assert!(a.host.visual_report(b.id()).unwrap().is_none());
    record(desktop.as_bytes(), mobile.as_bytes()).unwrap();
    record(desktop.as_bytes(), mobile.as_bytes()).unwrap();
    assert!(record(desktop.as_bytes(), b"changed").is_err());
    if let Some(prior) = previous {
        // A repair has a new writer, even if it carries the original
        // design decision. Model a restore with a crossed trace.
        let original = a.host.visual_report(prior.id()).unwrap().unwrap();
        assert_eq!(original.review, report.review);
        assert_ne!(original.batch, report.batch);
        let trace_for = |id: Uuid| -> String {
            db.query_row(
                "SELECT trace FROM goal_visual_reports WHERE batch=?1",
                [id.to_string()],
                |row| row.get(0),
            )
            .unwrap()
        };
        let relink = |trace: &str| {
            assert_eq!(
                db.execute(
                    "UPDATE goal_visual_reports SET trace=?1 WHERE batch=?2",
                    rusqlite::params![trace, b.id().to_string()]
                )
                .unwrap(),
                1
            );
        };
        let current = trace_for(b.id());
        let old = trace_for(prior.id());
        assert_ne!(old, current);
        relink(&old);
        assert!(
            save(report).is_err(),
            "accepted a retry bound to the previous writer"
        );
        assert!(rejected());
        relink(&current);
        assert_eq!(trace_for(b.id()), current);
        assert_eq!(trace_for(prior.id()), old);
        assert_eq!(a.host.visual_report(b.id()).unwrap().as_ref(), Some(report));
        assert_eq!(a.host.visual_report(prior.id()).unwrap(), Some(original));
    } else {
        // A backup containing valid JSON under the wrong batch must
        // not be credited to the current candidate.
        let overwrite = |v: &VisualReport| {
            db.execute(
                "UPDATE goal_visual_reports SET report=?1 WHERE batch=?2",
                rusqlite::params![serde_json::to_string(v).unwrap(), b.id().to_string()],
            )
            .unwrap()
        };
        let mut stale = report.clone();
        stale.batch = Uuid::new_v4();
        assert_eq!(overwrite(&stale), 1);
        assert!(
            a.host.visual_report(b.id()).is_err(),
            "loaded a different batch as current"
        );
        assert!(rejected());
        let mut malformed = report.clone();
        malformed.desktop.interaction.clear();
        assert_eq!(overwrite(&malformed), 1);
        assert!(a.host.visual_report(b.id()).is_err());
        assert!(rejected());
        assert_eq!(overwrite(report), 1);
    }
}
