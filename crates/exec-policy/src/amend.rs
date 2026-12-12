use std::fs::{self, OpenOptions};
use std::io::{self, Write};
use std::path::{Path, PathBuf};

use tempfile::NamedTempFile;
use thiserror::Error;

use crate::Decision;

#[derive(Debug, Error)]
pub enum AmendError {
    #[error("prefix rule requires at least one token")]
    EmptyPrefix,
    #[error("policy path has no parent: {path}")]
    MissingParent { path: PathBuf },
    #[error("failed to create policy directory {dir}: {source}")]
    CreatePolicyDir {
        dir: PathBuf,
        source: std::io::Error,
    },
    #[error("failed to format prefix tokens: {source}")]
    SerializePrefix { source: serde_json::Error },
    #[error("failed to update policy {path}: {source}")]
    Update { path: PathBuf, source: io::Error },
    #[error("invalid candidate policy {path}: {source}")]
    Invalid { path: PathBuf, source: crate::Error },
}

/// Note this session uses advisory file locking and performs blocking I/O, so it should be used
/// with [`tokio::task::spawn_blocking`] when called from an async context.
pub fn blocking_append_allow_prefix_rule(
    policy_path: &Path,
    prefix: &[String],
) -> Result<(), AmendError> {
    blocking_append_prefix_rule(policy_path, prefix, Decision::Allow)
}

/// Appends one canonical prefix rule using the same locked, de-duplicating
/// writer used for approval amendments.
///
/// Callers that migrate or manage rules should use this function instead of
/// formatting the policy DSL independently.
pub fn blocking_append_prefix_rule(
    policy_path: &Path,
    prefix: &[String],
    decision: Decision,
) -> Result<(), AmendError> {
    let rule = format_prefix_rule(prefix, decision)?;
    edit_policy(policy_path, |contents| {
        if contents.lines().any(|line| line == rule) {
            return false;
        }
        if !contents.is_empty() && !contents.ends_with('\n') {
            contents.push('\n');
        }
        contents.push_str(&rule);
        contents.push('\n');
        true
    })?;
    Ok(())
}

/// Remove one exact canonical prefix rule. Returns `true` when a rule changed.
pub fn blocking_remove_prefix_rule(
    policy_path: &Path,
    prefix: &[String],
    decision: Decision,
) -> Result<bool, AmendError> {
    let rule = format_prefix_rule(prefix, decision)?;
    edit_policy(policy_path, |contents| {
        let retained: String = contents
            .split_inclusive('\n')
            .filter(|line| line.trim_end_matches(['\r', '\n']) != rule)
            .collect();
        if retained.len() == contents.len() {
            return false;
        }
        *contents = retained;
        true
    })
}

// Never lock the policy inode: replacing it would let a second writer lock
// a different file. The sibling lock remains in place across all generations.
fn edit_policy(path: &Path, edit: impl FnOnce(&mut String) -> bool) -> Result<bool, AmendError> {
    let dir = path
        .parent()
        .ok_or_else(|| AmendError::MissingParent { path: path.into() })?;
    let dir = if dir.as_os_str().is_empty() {
        Path::new(".")
    } else {
        dir
    };
    fs::create_dir_all(dir).map_err(|source| AmendError::CreatePolicyDir {
        dir: dir.into(),
        source,
    })?;
    let fail = |source| AmendError::Update {
        path: path.into(),
        source,
    };
    let lock = OpenOptions::new()
        .create(true)
        .truncate(false)
        .read(true)
        .write(true)
        .open(path.with_added_extension("lock"))
        .map_err(fail)?;
    lock.lock().map_err(fail)?;
    let (mut contents, permissions) = match fs::symlink_metadata(path) {
        Ok(meta) if meta.is_file() => (
            fs::read_to_string(path).map_err(fail)?,
            Some(meta.permissions()),
        ),
        Ok(_) => return Err(fail(io::Error::other("policy must be a regular file"))),
        Err(e) if e.kind() == io::ErrorKind::NotFound => (String::new(), None),
        Err(e) => return Err(fail(e)),
    };
    if !edit(&mut contents) {
        return Ok(false);
    }
    crate::PolicyParser::new()
        .parse(&path.to_string_lossy(), &contents)
        .map_err(|source| AmendError::Invalid {
            path: path.into(),
            source,
        })?;
    let mut temp = NamedTempFile::new_in(dir).map_err(fail)?;
    temp.write_all(contents.as_bytes()).map_err(fail)?;
    if let Some(permissions) = permissions {
        temp.as_file().set_permissions(permissions).map_err(fail)?;
    }
    temp.as_file().sync_all().map_err(fail)?;
    temp.into_temp_path()
        .persist(path)
        .map_err(|e| fail(e.error))?;
    Ok(true)
}

fn format_prefix_rule(prefix: &[String], decision: Decision) -> Result<String, AmendError> {
    if prefix.is_empty() {
        return Err(AmendError::EmptyPrefix);
    }
    let tokens = prefix
        .iter()
        .map(serde_json::to_string)
        .collect::<Result<Vec<_>, _>>()
        .map_err(|source| AmendError::SerializePrefix { source })?;
    let pattern = format!("[{}]", tokens.join(", "));
    let decision = match decision {
        Decision::Allow => "allow",
        Decision::Prompt => "prompt",
        Decision::Forbidden => "forbidden",
    };
    Ok(format!(
        r#"prefix_rule(pattern={pattern}, decision="{decision}")"#
    ))
}

#[cfg(test)]
mod tests {
    use pretty_assertions::assert_eq;
    use tempfile::tempdir;

    use super::*;

    #[test]
    fn appends_rule_and_creates_directories() {
        let tmp = tempdir().expect("create temp dir");
        let policy_path = tmp.path().join("rules").join("default.rules");

        blocking_append_allow_prefix_rule(
            &policy_path,
            &[String::from("echo"), String::from("Hello, world!")],
        )
        .expect("append rule");

        let contents = std::fs::read_to_string(&policy_path).expect("default.rules should exist");
        assert_eq!(
            contents,
            r#"prefix_rule(pattern=["echo", "Hello, world!"], decision="allow")
"#
        );
    }

    #[test]
    fn appends_rule_without_duplicate_newline() {
        let tmp = tempdir().expect("create temp dir");
        let policy_path = tmp.path().join("rules").join("default.rules");
        std::fs::create_dir_all(policy_path.parent().unwrap()).expect("create policy dir");
        std::fs::write(
            &policy_path,
            r#"prefix_rule(pattern=["ls"], decision="allow")
"#,
        )
        .expect("write seed rule");

        blocking_append_allow_prefix_rule(
            &policy_path,
            &[String::from("echo"), String::from("Hello, world!")],
        )
        .expect("append rule");

        let contents = std::fs::read_to_string(&policy_path).expect("read policy");
        assert_eq!(
            contents,
            r#"prefix_rule(pattern=["ls"], decision="allow")
prefix_rule(pattern=["echo", "Hello, world!"], decision="allow")
"#
        );
    }

    #[test]
    fn removes_only_the_exact_canonical_rule() {
        let tmp = tempdir().expect("create temp dir");
        let policy_path = tmp.path().join("rules").join("default.rules");
        let git = vec!["git".to_owned(), "status".to_owned()];
        let cargo = vec!["cargo".to_owned(), "test".to_owned()];
        blocking_append_prefix_rule(&policy_path, &git, Decision::Allow).expect("append git");
        blocking_append_prefix_rule(&policy_path, &cargo, Decision::Prompt).expect("append cargo");

        assert!(
            blocking_remove_prefix_rule(&policy_path, &git, Decision::Allow)
                .expect("remove exact rule")
        );
        assert!(
            !blocking_remove_prefix_rule(&policy_path, &git, Decision::Allow)
                .expect("second removal is idempotent")
        );
        let contents = std::fs::read_to_string(policy_path).expect("read policy");
        assert!(!contents.contains(r#"pattern=["git", "status"]"#));
        assert!(contents.contains(r#"pattern=["cargo", "test"], decision="prompt""#));
    }

    #[test]
    fn inserts_newline_when_missing_before_append() {
        let tmp = tempdir().expect("create temp dir");
        let policy_path = tmp.path().join("rules").join("default.rules");
        std::fs::create_dir_all(policy_path.parent().unwrap()).expect("create policy dir");
        std::fs::write(
            &policy_path,
            r#"prefix_rule(pattern=["ls"], decision="allow")"#,
        )
        .expect("write seed rule without newline");

        blocking_append_allow_prefix_rule(
            &policy_path,
            &[String::from("echo"), String::from("Hello, world!")],
        )
        .expect("append rule");

        let contents = std::fs::read_to_string(&policy_path).expect("read policy");
        assert_eq!(
            contents,
            r#"prefix_rule(pattern=["ls"], decision="allow")
prefix_rule(pattern=["echo", "Hello, world!"], decision="allow")
"#
        );
    }

    #[test]
    fn rejects_invalid_candidate_without_touching_the_policy() {
        let dir = tempdir().unwrap();
        let path = dir.path().join("default.rules");
        fs::write(&path, "# keep\r\n").unwrap();
        let result = edit_policy(&path, |content| {
            content.push_str("prefix_rule(");
            true
        });
        assert!(matches!(result, Err(AmendError::Invalid { .. })));
        assert_eq!(fs::read(&path).unwrap(), b"# keep\r\n");
    }

    #[cfg(windows)]
    #[test]
    fn failed_replace_preserves_original_policy() {
        use std::os::windows::fs::OpenOptionsExt;
        let dir = tempdir().unwrap();
        let path = dir.path().join("default.rules");
        let prefix = ["old".to_owned()];
        blocking_append_allow_prefix_rule(&path, &prefix).unwrap();
        let original = fs::read(&path).unwrap();
        // Permit readers but deny replacement for the duration of the edit.
        let reader = OpenOptions::new()
            .read(true)
            .share_mode(1)
            .open(&path)
            .unwrap();
        assert!(matches!(
            blocking_remove_prefix_rule(&path, &prefix, Decision::Allow),
            Err(AmendError::Update { .. })
        ));
        assert_eq!(fs::read(&path).unwrap(), original);
        drop(reader);
        assert!(blocking_remove_prefix_rule(&path, &prefix, Decision::Allow).unwrap());
    }

    #[test]
    fn concurrent_amendments_preserve_unrelated_lines_and_each_other() {
        let dir = tempdir().unwrap();
        let path = dir.path().join("default.rules");
        fs::write(&path, "# keep\r\n").unwrap();
        let old = ["old".to_owned()];
        blocking_append_allow_prefix_rule(&path, &old).unwrap();
        let barrier = std::sync::Barrier::new(9);
        std::thread::scope(|scope| {
            for i in 0..8 {
                let (path, barrier) = (&path, &barrier);
                scope.spawn(move || {
                    barrier.wait();
                    let prefix = [format!("cmd{}", i % 4)];
                    blocking_append_allow_prefix_rule(path, &prefix).unwrap();
                });
            }
            barrier.wait();
            assert!(blocking_remove_prefix_rule(&path, &old, Decision::Allow).unwrap());
        });
        let text = fs::read_to_string(path).unwrap();
        assert!(text.starts_with("# keep\r\n"));
        assert_eq!(text.lines().count(), 5);
        for i in 0..4 {
            let rule = format_prefix_rule(&[format!("cmd{i}")], Decision::Allow).unwrap();
            assert!(text.lines().any(|line| line == rule));
        }
    }
}
