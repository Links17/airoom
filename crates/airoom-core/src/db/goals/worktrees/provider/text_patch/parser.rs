use super::{PatchError, MAX_PATCH, MAX_TEXT};
use serde::Deserialize;

#[derive(Deserialize)]
#[serde(deny_unknown_fields)]
struct Patch {
    version: u8,
    baseline: String,
    path: String,
    find: String,
    replace: String,
}

pub(super) fn parse(
    text: &str,
    baseline: &str,
    allowed_path: &str,
    before: &str,
) -> Result<String, PatchError> {
    if text.len() > MAX_PATCH || before.len() > MAX_TEXT {
        return Err(PatchError::TooLarge);
    }
    let patch: Patch = serde_json::from_str(text).map_err(|_| PatchError::Malformed)?;
    if patch.version != 1
        || patch.find.is_empty()
        || patch.find.contains('\0')
        || patch.replace.contains('\0')
        || patch.baseline.contains('\0')
        || before.contains('\0')
    {
        return Err(PatchError::Malformed);
    }
    if patch.path != allowed_path || !valid_path(allowed_path) {
        return Err(PatchError::Scope);
    }
    if patch.baseline != baseline {
        return Err(PatchError::Baseline);
    }
    if patch.find == patch.replace {
        return Err(PatchError::Content);
    }
    let at = before.find(&patch.find).ok_or(PatchError::Content)?;
    // A second occurrence can overlap the first, including in UTF-8 input.
    if before.rfind(&patch.find) != Some(at) {
        return Err(PatchError::Content);
    }
    let new_len = before.len() - patch.find.len() + patch.replace.len();
    if new_len > MAX_TEXT {
        return Err(PatchError::TooLarge);
    }
    let mut out = String::with_capacity(new_len);
    out.push_str(&before[..at]);
    out.push_str(&patch.replace);
    out.push_str(&before[at + patch.find.len()..]);
    Ok(out)
}

pub(super) fn valid_path(path: &str) -> bool {
    if path.is_empty() || path.len() > 512 || path.contains('\\') {
        return false;
    }
    for part in path.split('/') {
        if part.is_empty()
            || part == "."
            || part == ".."
            || part.ends_with('.')
            || part.eq_ignore_ascii_case(".git")
        {
            return false;
        }
        if !part
            .bytes()
            .all(|b| b.is_ascii_alphanumeric() || b == b'.' || b == b'_' || b == b'-')
        {
            return false;
        }
    }
    true
}

#[cfg(test)]
mod tests {
    use super::*;

    fn j(baseline: &str, path: &str, find: &str, replace: &str) -> String {
        serde_json::json!({
            "version": 1,
            "baseline": baseline,
            "path": path,
            "find": find,
            "replace": replace
        })
        .to_string()
    }

    #[test]
    fn unicode_and_nulls() {
        let path = "src/label.txt";
        assert_eq!(
            parse(&j("b", path, "准备", "完成"), "b", path, "已准备").unwrap(),
            "已完成"
        );
        for replacement in ["a\0b", "a\0"] {
            assert!(parse(&j("b", path, "准备", replacement), "b", path, "已准备").is_err());
        }
    }

    #[test]
    fn happy_edit() {
        let before = "hello world";
        let json = j(before, "src/main.rs", "world", "Rust");
        assert_eq!(
            parse(&json, before, "src/main.rs", before).unwrap(),
            "hello Rust"
        );
    }

    #[test]
    fn plain_commands_and_prose_are_rejected() {
        let before = "hello world";
        assert!(parse("replace world with Rust", before, "src/main.rs", before).is_err());
        assert!(parse("Here is a patch", before, "src/main.rs", before).is_err());
        let json = j(before, "src/main.rs", "world", "Rust");
        assert!(parse(
            &format!("{json} trailing prose"),
            before,
            "src/main.rs",
            before
        )
        .is_err());
    }

    #[test]
    fn unknown_and_duplicate_keys_are_rejected() {
        let base = "a";
        let path = "f.txt";
        let unknown =
            r#"{"version":1,"baseline":"a","path":"f.txt","find":"a","replace":"b","extra":1}"#;
        assert!(parse(unknown, base, path, base).is_err());
        let duplicate =
            r#"{"version":1,"version":1,"baseline":"a","path":"f.txt","find":"a","replace":"b"}"#;
        assert!(parse(duplicate, base, path, base).is_err());
    }

    #[test]
    fn malformed_paths_are_rejected() {
        let before = "abc";
        for path in [
            "",
            "../x",
            ".git/config",
            ".Git/config",
            "a//b",
            "a/.",
            "a/b.",
            "C:/x",
            "a\\b",
            "a/./b",
            "a /b",
            "a/b ",
        ] {
            let json = j(before, path, "a", "b");
            assert!(parse(&json, before, path, before).is_err(), "path={path:?}");
        }
        let long = "a".repeat(513);
        let json = j(before, &long, "a", "b");
        assert!(parse(&json, before, &long, before).is_err());
    }

    #[test]
    fn baseline_and_path_must_match_exactly() {
        let before = "abc";
        let json = j(before, "f.txt", "a", "b");
        assert!(parse(&json, "abd", "f.txt", before).is_err());
        assert!(parse(&json, before, "g.txt", before).is_err());
    }

    #[test]
    fn oversized_inputs_outputs_and_patches_are_rejected() {
        let before = "x".repeat(MAX_TEXT + 1);
        let json = j("b", "f.txt", "x", "y");
        assert!(parse(&json, "b", "f.txt", &before).is_err());

        let before = format!("y{}", "x".repeat(MAX_TEXT - 1));
        let json = j("b", "f.txt", "y", "yy");
        assert!(parse(&json, "b", "f.txt", &before).is_err());

        let big = "x".repeat(MAX_PATCH + 1);
        let json = j("b", "f.txt", "x", &big);
        assert!(parse(&json, "b", "f.txt", "x").is_err());
    }

    #[test]
    fn no_op_empty_and_overlapping_find_are_rejected() {
        let before = "aaa";
        assert!(parse(&j(before, "f.txt", "aa", "aa"), before, "f.txt", before).is_err());
        assert!(parse(&j(before, "f.txt", "", "x"), before, "f.txt", before).is_err());
        assert!(parse(&j(before, "f.txt", "aa", "b"), before, "f.txt", before).is_err());
    }
}
