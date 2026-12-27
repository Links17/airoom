use super::super::{
    leases::{self, Lease},
    provider::{
        text_patch::{Grant, PatchError, Preview},
        GitProvider, WorkspaceProvider,
    },
};
use super::{init, run};
use crate::execution::{
    self, Attempt, Failure, Observation, Operation, Policy, Probe, Reply, Route, Routes,
    TextTransport,
};
use rusqlite::Connection;
use std::fs;
use std::path::PathBuf;
use tokio_util::sync::CancellationToken;

struct Fixture {
    _temp: tempfile::TempDir,
    repo: PathBuf,
    pool: PathBuf,
    db: Connection,
    lease: Lease,
    file: PathBuf,
}

impl Fixture {
    fn new() -> Self {
        let temp = tempfile::tempdir().unwrap();
        let repo = temp.path().join("project");
        let (base, _) = init(&repo);
        let pool = temp.path().join("pool");
        fs::create_dir(&pool).unwrap();
        let db = Connection::open_in_memory().unwrap();
        leases::migrate(&db).unwrap();
        let git = GitProvider::new(&db, &repo, &pool);
        let lease = git.acquire(&base, "output", "worker").unwrap();
        let file = git.validate(&lease).unwrap().join("a.txt");
        Self {
            _temp: temp,
            repo,
            pool,
            db,
            lease,
            file,
        }
    }
    fn git(&self) -> GitProvider<'_> {
        GitProvider::new(&self.db, &self.repo, &self.pool)
    }
    fn grant(&self, a: &Attempt) -> Grant {
        Grant::bind(&self.git(), &self.lease, a, "project", "a.txt").unwrap()
    }
    async fn proposal(&self) -> Preview {
        let a = attempt(Operation::Implement);
        let grant = self.grant(&a);
        let receipt = execution::run(
            &Synthetic(&self.lease.identity.baseline),
            a,
            "approved",
            &CancellationToken::new(),
        )
        .await;
        grant.preview(&receipt).unwrap()
    }
}

fn attempt(op: Operation) -> Attempt {
    let route = |model: &str| Route {
        provider: "fixture".into(),
        model: model.into(),
        profile: "test".into(),
    };
    Policy::new(
        "project".into(),
        1,
        Routes {
            plan: route("plan"),
            architecture: route("architecture"),
            implement: route("implementation"),
            critique: route("critique"),
            review: route("review"),
        },
    )
    .unwrap()
    .pin("project", op, op)
    .unwrap()
}
fn observation(route: &Route) -> Observation {
    Observation {
        route: Some(route.clone()),
        tools: vec![],
        mcp: false,
        simulated: false,
    }
}
struct Synthetic<'a>(&'a str);
#[async_trait::async_trait]
impl TextTransport for Synthetic<'_> {
    async fn probe(&self, p: Probe<'_>, _: &CancellationToken) -> Result<Observation, Failure> {
        Ok(observation(p.route))
    }
    async fn generate(
        &self,
        a: &Attempt,
        _: &str,
        _: &CancellationToken,
    ) -> Result<Reply, Failure> {
        Ok(Reply{observed:observation(a.requested()),usage:Default::default(),
        text:serde_json::json!({"version":1,"baseline":self.0,"path":"a.txt","find":"one","replace":"$(echo literal)"}).to_string()})
    }
}

#[tokio::test]
async fn only_a_reviewed_implementation_changes_the_leased_file() {
    let f = Fixture::new();
    let git = f.git();
    let cancel = CancellationToken::new();
    let preview = f.proposal().await;
    assert_eq!(
        (preview.path(), preview.before(), preview.after()),
        ("a.txt", "one", "$(echo literal)")
    );
    assert_eq!(fs::read_to_string(&f.file).unwrap(), "one");
    let digest = preview.digest().to_owned();
    assert_eq!(
        f.proposal().await.apply(&git, &digest, &cancel),
        Err(PatchError::Review)
    );
    let cancelled = CancellationToken::new();
    cancelled.cancel();
    let other = f.proposal().await;
    let id = other.digest().to_owned();
    assert_eq!(
        other.apply(&git, &id, &cancelled),
        Err(PatchError::Cancelled)
    );
    preview.apply(&git, &digest, &cancel).unwrap();
    assert_eq!(fs::read_to_string(&f.file).unwrap(), "$(echo literal)");
    assert_eq!(fs::read_to_string(f.repo.join("a.txt")).unwrap(), "two");
    assert_eq!(run(f.file.parent().unwrap(), &["diff", "--cached"]), "");
}

#[tokio::test]
async fn grant_checks_project_role_path_and_attempt() {
    let f = Fixture::new();
    let git = f.git();
    let a = attempt(Operation::Implement);
    assert!(Grant::bind(&git, &f.lease, &a, "other", "a.txt").is_err());
    assert!(Grant::bind(
        &git,
        &f.lease,
        &attempt(Operation::Plan),
        "project",
        "a.txt"
    )
    .is_err());
    assert!(Grant::bind(&git, &f.lease, &a, "project", ".git").is_err());
    let grant = f.grant(&a);
    let wrong = execution::run(
        &Synthetic(&f.lease.identity.baseline),
        attempt(Operation::Implement),
        "approved",
        &CancellationToken::new(),
    )
    .await;
    assert!(matches!(
        grant.preview(&wrong),
        Err(PatchError::Unauthorized)
    ));
    assert_eq!(fs::read_to_string(&f.file).unwrap(), "one");
}

#[tokio::test]
async fn stale_file_or_revoked_generation_blocks_reviewed_edits() {
    let f = Fixture::new();
    let one = f.proposal().await;
    let two = f.proposal().await;
    let id = one.digest().to_owned();
    fs::write(&f.file, "local edit").unwrap();
    assert!(one.apply(&f.git(), &id, &CancellationToken::new()).is_err());
    assert_eq!(fs::read_to_string(&f.file).unwrap(), "local edit");
    fs::write(&f.file, "one").unwrap();
    f.db.execute("UPDATE goal_leases SET generation=generation+1", [])
        .unwrap();
    let id = two.digest().to_owned();
    assert!(two.apply(&f.git(), &id, &CancellationToken::new()).is_err());
    assert_eq!(fs::read_to_string(&f.file).unwrap(), "one");
}

#[cfg(unix)]
#[tokio::test]
async fn replaced_symlink_does_not_redirect_the_reviewed_write() {
    let f = Fixture::new();
    let p = f.proposal().await;
    let id = p.digest().to_owned();
    let outside = f.repo.join("a.txt");
    fs::remove_file(&f.file).unwrap();
    std::os::unix::fs::symlink(&outside, &f.file).unwrap();
    assert!(p.apply(&f.git(), &id, &CancellationToken::new()).is_err());
    assert!(Grant::bind(
        &f.git(),
        &f.lease,
        &attempt(Operation::Implement),
        "project",
        "a.txt"
    )
    .is_err());
    assert_eq!(fs::read_to_string(&outside).unwrap(), "two");
}

#[tokio::test]
async fn staged_change_hidden_by_working_files_invalidates_review() {
    let f = Fixture::new();
    let p = f.proposal().await;
    let id = p.digest().to_owned();
    fs::write(&f.file, "staged version").unwrap();
    let root = f.file.parent().unwrap();
    run(root, &["add", "a.txt"]);
    fs::write(&f.file, "one").unwrap();
    assert!(p.apply(&f.git(), &id, &CancellationToken::new()).is_err());
    assert_eq!(fs::read_to_string(&f.file).unwrap(), "one");
    assert_eq!(run(root, &["show", ":a.txt"]), "staged version");
}

#[cfg(unix)]
#[tokio::test]
async fn extra_link_to_the_target_stops_application() {
    let f = Fixture::new();
    let preview = f.proposal().await;
    let id = preview.digest().to_owned();
    let linked = f.pool.join("retained");
    fs::hard_link(&f.file, &linked).unwrap();
    assert_eq!(
        preview.apply(&f.git(), &id, &CancellationToken::new()),
        Err(PatchError::Scope)
    );
    assert_eq!(fs::read_to_string(linked).unwrap(), "one");
}
