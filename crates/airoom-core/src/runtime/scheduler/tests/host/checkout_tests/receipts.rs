use super::*;

fn fixture(test: impl FnOnce(&Project, &mut Scheduler<'_>, &Permit, &Fake<'_>)) {
    let (dir, rt) = setup();
    let a = Project::open(&rt, dir.path(), "a");
    let db = rt
        .goal_connection(&a.workspace, OpenFlags::SQLITE_OPEN_READ_WRITE)
        .unwrap();
    let f = fake(&db, dir.path());
    let mut s = rt.goal_scheduler(limits()).unwrap();
    let p = reserve_tree(&mut s, &a);
    test(&a, &mut s, &p, &f);
}

#[test]
fn missing_intent_never_allocates_a_checkout() {
    fixture(|a, s, p, f| {
        s.db.execute_batch(
            "CREATE TEMP TRIGGER skip BEFORE INSERT ON admission_checkouts
            BEGIN SELECT RAISE(IGNORE); END;",
        )
        .unwrap();
        assert!(s.acquire_checkout(&a.host, p, f).is_err());
        assert!(!f.root.join(p.id.to_string()).exists());
        assert_eq!(s.checkout_status(p.id).unwrap(), None);
        assert_eq!(
            leases::checkout_record(f.conn, &format!("admission/{}", p.id)).unwrap(),
            None
        );
        s.db.execute_batch("DROP TRIGGER skip").unwrap();
        let lease = s.acquire_checkout(&a.host, p, f).unwrap();
        assert_eq!(lease.generation, 1);
    });
}

#[test]
fn skipped_release_intent_keeps_the_workspace_and_lease() {
    fixture(|a, s, p, f| {
        let lease = s.acquire_checkout(&a.host, p, f).unwrap();
        s.db.execute_batch(
            "CREATE TEMP TRIGGER skip BEFORE UPDATE ON admission_checkouts
            BEGIN SELECT RAISE(IGNORE); END;",
        )
        .unwrap();
        assert!(s
            .release_checkout(&a.host, p, f, clean().release, true)
            .is_err());
        assert!(f.validate(&lease).unwrap().is_dir());
        assert_eq!(
            s.checkout_status(p.id).unwrap(),
            Some(Checkout::Bound(lease))
        );
        s.db.execute_batch("DROP TRIGGER skip").unwrap();
        s.release_checkout(&a.host, p, f, clean().release, true)
            .unwrap();
        s.settle(&a.host, p, clean(), Outcome::Aborted).unwrap();
    });
}

#[test]
fn export_requires_a_recorded_intent_and_receipt() {
    fixture(|a, s, p, f| {
        s.acquire_checkout(&a.host, p, f).unwrap();
        let lease = s.start_checkout(&a.host, p, f).unwrap();
        let digest = "c".repeat(64);
        let skip = "CREATE TEMP TRIGGER skip BEFORE UPDATE ON admission_checkouts
            BEGIN SELECT RAISE(IGNORE); END;";
        s.db.execute_batch(skip).unwrap();
        assert!(s.begin_export(&a.host, p, &digest).is_err());
        assert_eq!(
            s.checkout_status(p.id).unwrap(),
            Some(Checkout::Bound(lease.clone()))
        );
        s.db.execute_batch("DROP TRIGGER skip").unwrap();
        let (op, _) = s.begin_export(&a.host, p, &digest).unwrap();
        let pending = s.checkout_status(p.id).unwrap();
        s.db.execute_batch(skip).unwrap();
        assert!(s.confirm_export(&a.host, p, op, &digest).is_err());
        assert_eq!(s.checkout_status(p.id).unwrap(), pending);
        s.db.execute_batch("DROP TRIGGER skip").unwrap();
        assert!(s
            .release_checkout(&a.host, p, f, clean().release, true)
            .is_err());
        s.confirm_export(&a.host, p, op, &digest).unwrap();
        assert_eq!(
            s.checkout_status(p.id).unwrap(),
            Some(Checkout::Bound(lease))
        );
    });
}

#[test]
fn lost_mount_or_revised_goal_cannot_begin_an_export() {
    fixture(|a, s, p, f| {
        s.acquire_checkout(&a.host, p, f).unwrap();
        let lease = s.start_checkout(&a.host, p, f).unwrap();
        let digest = "d".repeat(64);
        let moved = f.root.join("moved");
        std::fs::rename(&lease.identity.path, &moved).unwrap();
        assert!(s.begin_export(&a.host, p, &digest).is_err());
        std::fs::rename(moved, &lease.identity.path).unwrap();
        let mut spec = a.goal.spec.clone();
        spec.criteria.push("new requirement".into());
        a.host
            .revise_goal(&a.goal.id, a.goal.version, spec)
            .unwrap();
        assert!(s.begin_export(&a.host, p, &digest).is_err());
        assert_eq!(
            s.checkout_status(p.id).unwrap(),
            Some(Checkout::Bound(lease))
        );
    });
}

#[test]
fn late_export_reply_cannot_advance_a_replaced_lease() {
    fixture(|a, s, p, f| {
        s.acquire_checkout(&a.host, p, f).unwrap();
        let old = s.start_checkout(&a.host, p, f).unwrap();
        let digest = "e".repeat(64);
        let (op, _) = s.begin_export(&a.host, p, &digest).unwrap();
        let pending = s.checkout_status(p.id).unwrap();
        leases::release(f.conn, &observed(&old), clean().release).unwrap();
        let next = leases::acquire(f.conn, &old.output, &old.identity, &old.owner).unwrap();
        assert_eq!(next.generation, old.generation + 1);
        assert!(s.confirm_export(&a.host, p, op, &digest).is_err());
        assert_eq!(s.checkout_status(p.id).unwrap(), pending);
        assert!(s.settle(&a.host, p, clean(), complete()).is_err());
        assert!(s.reserve(&[a.route()]).unwrap().is_none());
        assert!(f.validate(&next).unwrap().is_dir());
    });
}

#[test]
fn skipped_binding_recovers_the_original_allocation_without_retrying() {
    fixture(|a, s, p, f| {
        s.db.execute_batch(
            "CREATE TEMP TRIGGER skip BEFORE UPDATE ON admission_checkouts
             WHEN NEW.record LIKE '%Bound%' BEGIN SELECT RAISE(IGNORE); END;",
        )
        .unwrap();
        assert!(s.acquire_checkout(&a.host, p, f).is_err());
        assert!(matches!(
            s.checkout_status(p.id).unwrap(),
            Some(Checkout::Acquiring { .. })
        ));
        let (original, active) = leases::checkout_record(f.conn, &format!("admission/{}", p.id))
            .unwrap()
            .unwrap();
        assert!(active);
        assert!(s.start_checkout(&a.host, p, f).is_err());
        assert!(s.acquire_checkout(&a.host, p, f).is_err());
        s.observe(&a.host, p, Phase::Unconfirmed).unwrap();
        assert!(s.reconcile_checkout(&a.host, p, f, None).is_err());
        s.db.execute_batch("DROP TRIGGER skip").unwrap();
        assert_eq!(
            s.reconcile_checkout(&a.host, p, f, None).unwrap(),
            Checkout::Bound(original)
        );
        s.release_checkout(&a.host, p, f, clean().release, true)
            .unwrap();
        s.settle(&a.host, p, clean(), Outcome::Aborted).unwrap();
    });
}

#[test]
fn revised_goal_can_reconcile_an_old_export_but_not_start_another() {
    fixture(|a, s, p, f| {
        s.acquire_checkout(&a.host, p, f).unwrap();
        let lease = s.start_checkout(&a.host, p, f).unwrap();
        let digest = "f".repeat(64);
        let (op, _) = s.begin_export(&a.host, p, &digest).unwrap();
        let mut spec = a.goal.spec.clone();
        spec.criteria.push("another requirement".into());
        let revised = a
            .host
            .revise_goal(&a.goal.id, a.goal.version, spec)
            .unwrap();
        s.confirm_export(&a.host, p, op, &digest).unwrap();
        assert_eq!(
            s.checkout_status(p.id).unwrap(),
            Some(Checkout::Bound(lease))
        );
        assert!(s.begin_export(&a.host, p, &digest).is_err());
        assert_eq!(a.host.goal_snapshot(&a.goal.id, None).unwrap(), revised);
        s.release_checkout(&a.host, p, f, clean().release, true)
            .unwrap();
    });
}

#[test]
fn lease_replacement_waits_for_the_export_record() {
    fixture(|a, s, p, f| {
        let lease = s.acquire_checkout(&a.host, p, f).unwrap();
        f.conn.busy_timeout(std::time::Duration::ZERO).unwrap();
        let replace = || {
            f.conn.execute(
                "UPDATE goal_leases SET generation=generation+1 WHERE output=?1",
                [&lease.output],
            )
        };
        a.host
            .with_export_lease(&lease, Some((&p.job.goal, p.job.revision)), || {
                assert_eq!(
                    replace().unwrap_err().sqlite_error_code(),
                    Some(rusqlite::ErrorCode::DatabaseBusy)
                );
                Ok(())
            })
            .unwrap();
        assert_eq!(replace().unwrap(), 1);
        assert!(f.validate(&lease).is_err());
    });
}
