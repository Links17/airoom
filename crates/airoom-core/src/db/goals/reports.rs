use serde::Deserialize;
use sha2::{Digest, Sha256};

use super::{Evidence, Outcome};
use crate::error::{AiRoomError, Result};

pub struct Expected<'a> {
    pub criterion: usize,
    pub candidate_sha: &'a str,
    pub environment: &'a str,
    pub verifier_version: &'a str,
    pub digest: &'a str,
    pub artifact_ref: &'a str,
}

#[derive(Deserialize)]
#[serde(deny_unknown_fields)]
struct Report {
    schema_version: u32,
    criterion: usize,
    candidate_sha: String,
    environment: String,
    verifier_version: String,
    executed: u64,
    passed: u64,
    failed: u64,
    reason: Option<String>,
}

fn invalid(msg: &str) -> AiRoomError {
    AiRoomError::InvalidInput(msg.to_string())
}

fn nonblank(s: &str) -> bool {
    !s.trim().is_empty()
}

fn is_git_sha(s: &str) -> bool {
    (s.len() == 40 || s.len() == 64) && s.bytes().all(|b| b.is_ascii_hexdigit())
}

/// The verifier provides the expected identity and digest independently
/// of report bytes. This check does not authenticate an untrusted runner.
pub fn import_report(expected: &Expected<'_>, bytes: &[u8]) -> Result<Evidence> {
    if !is_git_sha(expected.candidate_sha) {
        return Err(invalid("candidate_sha must be a full 40 or 64 hex git SHA"));
    }
    if !nonblank(expected.environment) {
        return Err(invalid("environment must not be blank"));
    }
    if !nonblank(expected.verifier_version) {
        return Err(invalid("verifier_version must not be blank"));
    }
    if !nonblank(expected.artifact_ref) {
        return Err(invalid("artifact_ref must not be blank"));
    }

    let computed = format!("{:x}", Sha256::digest(bytes));
    if expected.digest != computed {
        return Err(invalid(
            "digest does not match the exact SHA256 of report bytes",
        ));
    }

    let report: Report = serde_json::from_slice(bytes)?;

    if report.schema_version != 1 {
        return Err(invalid("unsupported schema_version"));
    }
    if report.criterion != expected.criterion {
        return Err(invalid("criterion mismatch"));
    }
    if report.candidate_sha != expected.candidate_sha {
        return Err(invalid("candidate_sha mismatch"));
    }
    if report.environment != expected.environment {
        return Err(invalid("environment mismatch"));
    }
    if report.verifier_version != expected.verifier_version {
        return Err(invalid("verifier_version mismatch"));
    }

    let total = report
        .passed
        .checked_add(report.failed)
        .ok_or_else(|| invalid("test totals overflow"))?;
    if total != report.executed {
        return Err(invalid("executed must equal passed plus failed"));
    }

    let outcome = if report.executed == 0 {
        if report.reason.as_deref().is_none_or(|s| s.trim().is_empty()) {
            return Err(invalid("reason is required for zero tests"));
        }
        Outcome::NotRun
    } else if report.failed > 0 {
        Outcome::Failed
    } else {
        Outcome::Passed
    };

    Ok(Evidence {
        criterion: report.criterion,
        candidate_sha: report.candidate_sha,
        environment: report.environment,
        verifier_version: report.verifier_version,
        digest: expected.digest.to_string(),
        artifact_ref: expected.artifact_ref.to_string(),
        outcome,
        reason: report.reason,
    })
}
#[cfg(test)]
mod tests {
    use super::*;
    use serde_json::{json, Value};
    use sha2::{Digest, Sha256};

    const SHA: &str = "0123456789abcdef0123456789abcdef01234567";

    fn digest(b: &[u8]) -> String {
        format!("{:x}", Sha256::digest(b))
    }

    fn bytes(v: &Value) -> Vec<u8> {
        serde_json::to_vec(v).unwrap()
    }

    fn base() -> Value {
        json!({
            "schema_version": 1,
            "criterion": 0,
            "candidate_sha": SHA,
            "environment": "linux",
            "verifier_version": "v1",
            "executed": 2,
            "passed": 2,
            "failed": 0,
            "reason": null
        })
    }

    fn run_env(v: &Value, env: &str) -> Result<Evidence> {
        let b = bytes(v);
        let d = digest(&b);
        import_report(
            &Expected {
                criterion: 0,
                candidate_sha: SHA,
                environment: env,
                verifier_version: "v1",
                digest: &d,
                artifact_ref: "art",
            },
            &b,
        )
    }

    fn run(v: &Value) -> Result<Evidence> {
        run_env(v, "linux")
    }

    #[test]
    fn valid_success_failure_and_zero() {
        let e = run(&base()).unwrap();
        assert!(matches!(e.outcome, Outcome::Passed));
        assert_eq!(e.digest, digest(&bytes(&base())));

        let mut v = base();
        v["passed"] = json!(1);
        v["failed"] = json!(1);
        v["reason"] = json!("boom");
        let e = run(&v).unwrap();
        assert!(matches!(e.outcome, Outcome::Failed));

        let mut v = base();
        v["executed"] = json!(0);
        v["passed"] = json!(0);
        v["failed"] = json!(0);
        v["reason"] = json!("no tests");
        let e = run(&v).unwrap();
        assert!(matches!(e.outcome, Outcome::NotRun));
    }

    #[test]
    fn rejects_overflow() {
        let mut v = base();
        v["executed"] = json!(u64::MAX);
        v["passed"] = json!(u64::MAX);
        v["failed"] = json!(1);
        assert!(run(&v).is_err());
    }

    #[test]
    fn rejects_zero_without_reason() {
        let mut v = base();
        v["executed"] = json!(0);
        v["passed"] = json!(0);
        v["failed"] = json!(0);
        v.as_object_mut().unwrap().remove("reason");
        assert!(run(&v).is_err());
    }

    #[test]
    fn rejects_invalid_totals() {
        let mut v = base();
        v["executed"] = json!(3);
        v["passed"] = json!(1);
        v["failed"] = json!(1);
        assert!(run(&v).is_err());
    }

    #[test]
    fn rejects_absent_required_field() {
        let mut v = base();
        v.as_object_mut().unwrap().remove("executed");
        assert!(run(&v).is_err());
    }

    #[test]
    fn rejects_stale_identity_with_valid_digest() {
        assert!(run_env(&base(), "prod").is_err());
        for (key, value) in [
            ("candidate_sha", json!("a".repeat(40))),
            ("criterion", json!(1)),
            ("verifier_version", json!("v2")),
            ("schema_version", json!(2)),
        ] {
            let mut changed = base();
            changed[key] = value;
            assert!(run(&changed).is_err());
        }
    }

    #[test]
    fn rejects_unknown_field() {
        let mut v = base();
        v["extra"] = json!(true);
        assert!(run(&v).is_err());
    }

    #[test]
    fn rejects_wrong_digest() {
        let v = base();
        let b = bytes(&v);
        let wrong = digest(b"different report bytes");
        let e = Expected {
            criterion: 0,
            candidate_sha: SHA,
            environment: "linux",
            verifier_version: "v1",
            digest: &wrong,
            artifact_ref: "art",
        };
        assert!(import_report(&e, &b).is_err());
    }
}
