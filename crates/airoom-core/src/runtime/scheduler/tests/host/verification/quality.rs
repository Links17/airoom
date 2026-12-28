use super::*;
use crate::db::goals::residents::{
    quality::{Checklist, Rule, Surface, Track, ALL},
    Completion, Editor, Escalation, Handoff, Mission, Role as ResidentRole,
};

const HOUR: i64 = 3_600_000;
fn enroll(a: &Project, repo: &Path) -> Track {
    let editor = Editor {
        actor: Uuid::new_v4(),
        can_edit: true,
    };
    let binding = a
        .host
        .bind_resident(
            &editor,
            Mission {
                role: ResidentRole::ReleaseQuality,
                handoff: Handoff::Verification,
                completion: Completion::ReleaseReport,
                escalation: Escalation::RiskOrBlocked,
            },
            0,
        )
        .unwrap();
    let engineering = a
        .host
        .bind_resident(
            &editor,
            Mission {
                role: ResidentRole::Engineering,
                handoff: Handoff::Engineering,
                completion: Completion::IndependentChecks,
                escalation: Escalation::RiskOrBlocked,
            },
            0,
        )
        .unwrap();
    let rules = ALL
        .into_iter()
        .enumerate()
        .map(|(i, surface)| {
            let mut check = checks()[0].clone();
            check.name = format!("release-{i}");
            check.criterion = i;
            (
                surface,
                Rule {
                    check,
                    command: format!("offline-fixture {surface:?}"),
                },
            )
        })
        .collect();
    let branch = git(repo, &["branch", "--show-current"]);
    let track = a
        .host
        .enroll_quality(
            &editor,
            binding.id,
            repo,
            &branch,
            Checklist {
                version: 1,
                owner: engineering.id,
                rules,
            },
            10,
        )
        .unwrap();
    assert!(!track.enabled);
    assert_eq!(a.host.tick_quality(track.id, HOUR).unwrap(), track);
    a.host.enable_quality(&editor, &track, true, 11).unwrap()
}
fn commit(repo: &Path, path: &str, value: &str) -> String {
    let file = repo.join(path);
    std::fs::create_dir_all(file.parent().unwrap()).unwrap();
    std::fs::write(file, value).unwrap();
    git(repo, &["add", path]);
    git(repo, &["commit", "-qm", "integration"]);
    git(repo, &["rev-parse", "HEAD"])
}

#[test]
fn quality_delayed_merge_and_rewrite_never_lose_the_previous_cursor() {
    let (dir, rt) = setup();
    let (a, repo, _) = fixture(dir.path(), &rt);
    let mut s = enroll(&a, &repo);
    for time in [HOUR, 2 * HOUR] {
        s = a.host.tick_quality(s.id, time).unwrap();
        assert!(s.checks().is_empty());
        assert!(s.queue.is_empty());
    }
    git(&repo, &["checkout", "-qb", "side"]);
    let side = commit(&repo, "ui/src/mobile/layout.ts", "small screen");
    git(&repo, &["checkout", "-q", &s.branch]);
    let first = commit(&repo, "src-tauri/menu.rs", "menu");
    git(&repo, &["merge", "--no-ff", "-qm", "integrate", "side"]);
    let last = git(&repo, &["rev-parse", "HEAD"]);
    s = a.host.tick_quality(s.id, 9 * HOUR + 1).unwrap();
    assert_eq!(s.due_ms, 10 * HOUR);
    assert_eq!(s.queue.len(), 2);
    assert_eq!(s.queue[0].sha, first);
    assert_eq!(s.queue[0].surfaces, BTreeSet::from([Surface::Desktop]));
    assert_eq!(s.queue[1].commits, vec![side, last]);
    assert_eq!(s.queue[1].surfaces, BTreeSet::from([Surface::Mobile]));
    git(&repo, &["checkout", "-q", "side"]);
    git(&repo, &["branch", "-f", &s.branch, "side"]);
    assert!(a.host.tick_quality(s.id, 10 * HOUR).is_err());
    assert_eq!(s, a.host.quality_track(s.id).unwrap());
    let editor = Editor {
        actor: Uuid::new_v4(),
        can_edit: true,
    };
    let paused = a
        .host
        .enable_quality(&editor, &s, false, 10 * HOUR)
        .unwrap();
    assert!(a
        .host
        .reconcile_quality(&editor, &paused, &first, "force push", 10 * HOUR)
        .is_err());
    let reset = a
        .host
        .reconcile_quality(&editor, &paused, &s.inspected, "force push", 10 * HOUR)
        .unwrap();
    assert_eq!(reset.rewrites[0].abandoned, s.queue);
    assert!(reset.passing.is_none());
    a.host
        .enable_quality(&editor, &reset, true, 10 * HOUR)
        .unwrap();
    let resumed = a.host.tick_quality(s.id, 10 * HOUR).unwrap();
    assert_eq!(resumed.queue.len(), 1);
    assert_eq!(resumed.queue[0].sha, s.queue[1].commits[0]);
}

// Synthetic wire fixtures reflecting the two CLI event shapes. No live adapter.
fn probe(root: &Path, s: Surface) -> bool {
    if s == Surface::Desktop && !root.join("wire").exists() {
        return true;
    }
    let raw = std::fs::read(root.join("wire")).unwrap();
    let v: serde_json::Value = serde_json::from_slice(&raw).unwrap();
    match s {
        Surface::Desktop => !root.join("layout").exists() || v["desktop"] == 42,
        Surface::Mobile => v["mobile"] == 42,
        Surface::ClaudeCode => {
            v["claude"]["type"] == "assistant"
                && v["claude"]["message"]["content"]
                    .as_array()
                    .is_some_and(|blocks| {
                        crate::cli_protocols::claude_stream::assistant_text(blocks) == "ok"
                    })
        }
        Surface::Codex => {
            v["codex"]["method"] == "item/agentMessage/delta"
                && crate::cli_protocols::codex_app_server::agent_message_delta(
                    &v["codex"]["params"],
                ) == Some("ok")
        }
    }
}

#[test]
fn quality_credits_only_settled_evidence_reopens_and_tracks_incidents() {
    let (dir, rt) = setup();
    let (mut a, repo, pool) = fixture(dir.path(), &rt);
    // Each side passes the desktop fixture independently. The integration
    // enables a layout that cannot display the incoming legacy value.
    let main = git(&repo, &["branch", "--show-current"]);
    git(&repo, &["checkout", "-qb", "incoming"]);
    commit(&repo, "wire", r#"{"desktop":41}"#);
    assert!(probe(&repo, Surface::Desktop));
    git(&repo, &["checkout", "-q", &main]);
    commit(&repo, "layout", "enabled");
    assert_eq!(
        std::fs::read_to_string(repo.join("layout")).unwrap(),
        "enabled"
    );
    assert!(probe(&repo, Surface::Desktop));
    let mut track = enroll(&a, &repo);
    let mut spec = a.goal.spec.clone();
    spec.criteria = ALL.map(|s| format!("{s:?}")).to_vec();
    a.goal = a
        .host
        .revise_goal(&a.goal.id, a.goal.version, spec)
        .unwrap();
    let db = rt
        .goal_connection(&a.workspace, OpenFlags::SQLITE_OPEN_READ_WRITE)
        .unwrap();
    let provider = GitProvider::new(&db, &repo, &pool);
    let mut prev = None;
    let mut revisions = vec![];
    for round in 0..3 {
        let wire = serde_json::json!({"round":round,"desktop":if round<2{41}else{42},"mobile":42,
            "claude":{"type":"assistant","message":{"content":[{"type":"text","text":"ok"}]}},
            "codex":{"method":"item/agentMessage/delta","params":if round==0{serde_json::json!({"wrong":"ok"})}else{serde_json::json!({"delta":"ok"})}}});
        let sha = if round == 0 {
            git(&repo, &["checkout", "-q", "incoming"]);
            commit(&repo, "wire", &wire.to_string());
            assert!(probe(&repo, Surface::Desktop));
            git(&repo, &["checkout", "-q", &main]);
            git(&repo, &["merge", "--no-ff", "-qm", "combined", "incoming"]);
            assert!(!probe(&repo, Surface::Desktop));
            git(&repo, &["rev-parse", "HEAD"])
        } else {
            commit(&repo, "wire", &wire.to_string())
        };
        revisions.push(sha.clone());
        let now = (round + 1) * HOUR;
        track = a.host.tick_quality(track.id, now).unwrap();
        assert_eq!(track.checks().len(), 4);
        let mut s = rt.goal_scheduler(budget()).unwrap();
        let frozen = Plan::freeze(&a.goal, &repo, b"quality-v1", track.checks()).unwrap();
        let b = s
            .begin_verification(&a.workspace, &a.host, &a.goal, frozen, prev, &repo)
            .unwrap();
        prev = Some(b.id());
        for (i, surface) in ALL.into_iter().enumerate() {
            let name = format!("quality{round}-{i}");
            let mut job = unit(&name, &name, Role::Verify);
            job.mounts = 1;
            job.bytes = 1000;
            job.refs = vec![b.reference(i), sha.clone()];
            a.add(&mut s, &[job]);
            let p = s.reserve(&[a.route()]).unwrap().unwrap();
            let (_, record) = s
                .run_verification(
                    &a.host,
                    &p,
                    &provider,
                    &b,
                    i,
                    DEFINITION,
                    |path, _, invocation| {
                        Ok(result(
                            invocation,
                            &b,
                            i,
                            probe(path, surface),
                            Mode::Offline,
                        ))
                    },
                )
                .unwrap();
            assert_eq!(
                track,
                s.record_quality(&a.workspace, &a.host, &track, &b, &repo, now)
                    .unwrap()
            );
            s.release_checkout(&a.host, &p, &provider, clean().release, true)
                .unwrap();
            let outcome = if record.evidence.outcome == crate::db::goals::Outcome::Passed {
                success(record.evidence.digest)
            } else {
                Outcome::Aborted
            };
            s.settle(&a.host, &p, clean(), outcome).unwrap();
            let old = track.clone();
            track = s
                .record_quality(&a.workspace, &a.host, &track, &b, &repo, now)
                .unwrap();
            assert!(s
                .record_quality(&a.workspace, &a.host, &old, &b, &repo, now)
                .is_err());
            s = rt.goal_scheduler(budget()).unwrap();
            assert_eq!(track, a.host.quality_track(track.id).unwrap());
            assert_eq!(track.pending().len(), 3 - i);
        }
        assert_eq!(track.inspected, sha);
        assert_eq!(track.incidents.len(), 2);
        let inbox = a
            .host
            .quality_handoffs(track.id, track.checklist.owner, now)
            .unwrap();
        assert!(a
            .host
            .quality_handoffs(track.id, track.binding, now)
            .is_err());
        assert_eq!(inbox.len(), 2 - round as usize);
        if round < 2 {
            assert_eq!(inbox[0].incident.id, track.incidents[0].id);
            assert_eq!(inbox[0].evidence.result.evidence.candidate_sha, sha);
        }
        assert_eq!(track.passing.is_some(), round == 2);
    }
    assert_eq!(track.reports.len(), 12);
    assert_eq!(track.incidents[0].failed, &revisions[..2]);
    assert_eq!(track.incidents[0].resolved.as_ref(), Some(&revisions[2]));
    assert_eq!(track.incidents[1].resolved.as_ref(), Some(&revisions[1]));
    assert_eq!(track.passing.as_ref(), Some(&revisions[2]));
}

#[test]
fn quality_unavailable_environment_stays_pending_until_a_fresh_run() {
    let (dir, rt) = setup();
    let (mut a, repo, pool) = fixture(dir.path(), &rt);
    let mut track = enroll(&a, &repo);
    let mut spec = a.goal.spec.clone();
    spec.criteria = vec!["mobile".into()];
    a.goal = a
        .host
        .revise_goal(&a.goal.id, a.goal.version, spec)
        .unwrap();
    let baseline = track.inspected.clone();
    let sha = commit(&repo, "ui/src/mobile/task.ts", "layout");
    track = a.host.tick_quality(track.id, HOUR).unwrap();
    let db = rt
        .goal_connection(&a.workspace, OpenFlags::SQLITE_OPEN_READ_WRITE)
        .unwrap();
    let provider = GitProvider::new(&db, &repo, &pool);
    let mut prev = None;
    for (round, mode) in [Mode::Unavailable, Mode::Offline].into_iter().enumerate() {
        let mut s = rt.goal_scheduler(budget()).unwrap();
        let frozen = Plan::freeze(&a.goal, &repo, b"quality-v1", track.checks()).unwrap();
        let b = s
            .begin_verification(&a.workspace, &a.host, &a.goal, frozen, prev, &repo)
            .unwrap();
        prev = Some(b.id());
        a.add(&mut s, &requests(&b, &format!("retry{round}"))[..1]);
        let p = s.reserve(&[a.route()]).unwrap().unwrap();
        let (_, r) = s
            .run_verification(&a.host, &p, &provider, &b, 0, DEFINITION, |_, _, i| {
                Ok(result(i, &b, 0, true, mode))
            })
            .unwrap();
        s.release_checkout(&a.host, &p, &provider, clean().release, true)
            .unwrap();
        let outcome = if round == 0 {
            Outcome::Aborted
        } else {
            success(r.evidence.digest)
        };
        s.settle(&a.host, &p, clean(), outcome).unwrap();
        track = s
            .record_quality(&a.workspace, &a.host, &track, &b, &repo, HOUR)
            .unwrap();
        if round == 0 {
            assert_eq!(track.pending(), BTreeSet::from([Surface::Mobile]));
            assert_eq!(track.inspected, baseline);
            assert!(track.passing.is_none());
            assert_eq!(
                track.reports[0].result.evidence.outcome,
                crate::db::goals::Outcome::NotRun
            );
            assert_eq!(
                s.record_quality(&a.workspace, &a.host, &track, &b, &repo, HOUR)
                    .unwrap(),
                track
            );
            track = a.host.quality_track(track.id).unwrap();
        }
    }
    assert_eq!(track.reports.len(), 2);
    assert_eq!(track.passing, Some(sha));
}

#[test]
fn quality_hardware_without_its_device_lock_never_calls_the_runner() {
    let (dir, rt) = setup();
    let (a, repo, pool) = fixture(dir.path(), &rt);
    let mut s = rt.goal_scheduler(budget()).unwrap();
    let mut required = checks();
    required[0].risk = Risk::Hardware;
    let frozen = Plan::freeze(&a.goal, &repo, b"prepare", required).unwrap();
    let b = s
        .begin_verification(&a.workspace, &a.host, &a.goal, frozen, None, &repo)
        .unwrap();
    let db = rt
        .goal_connection(&a.workspace, OpenFlags::SQLITE_OPEN_READ_WRITE)
        .unwrap();
    let provider = GitProvider::new(&db, &repo, &pool);
    let mut job = requests(&b, "missing").remove(0);
    job.exclusive.push(Resource::Device("other".into()));
    a.add(&mut s, &[job]);
    let p = s.reserve(&[a.route()]).unwrap().unwrap();
    assert!(s
        .run_verification(&a.host, &p, &provider, &b, 0, DEFINITION, |_, _, _| panic!(
            "unlocked device"
        ))
        .is_err());
    assert!(s.checkout_status(p.id).unwrap().is_none());
    s.settle(&a.host, &p, clean(), Outcome::Aborted).unwrap();
}
