use std::fs;
use std::io::Write;
use std::path::{Path, PathBuf};
use std::process::{Command, Stdio};
use std::sync::Arc;

use crate::sandbox::path::strip_verbatim_prefix;
use crate::AgentSession;

#[derive(Debug, Clone, PartialEq, Eq)]
pub struct ProvisionedWorktree {
    pub source_directory: PathBuf,
    pub directory: PathBuf,
}

pub struct WorktreeService {
    base_dir: PathBuf,
}

impl WorktreeService {
    pub fn new(base_dir: PathBuf) -> Arc<Self> {
        Arc::new(Self { base_dir })
    }

    pub fn provision(
        &self,
        project_id: &str,
        session_id: &str,
        source_directory: &Path,
    ) -> Result<Option<ProvisionedWorktree>, String> {
        validate_id("project", project_id)?;
        validate_id("session", session_id)?;
        let source_directory = canonicalize(source_directory);
        let Some(repo_root) = git_root(&source_directory)? else {
            return Ok(None);
        };
        if !has_head(&repo_root)? {
            return Ok(None);
        }
        let relative_directory = source_directory
            .strip_prefix(&repo_root)
            .map_err(|_| "session directory is outside its git repository".to_string())?
            .to_path_buf();
        let worktree_root = self.base_dir.join(project_id).join(session_id);
        let branch = session_branch(session_id);

        if worktree_root.exists() {
            return Err(format!(
                "session worktree already exists: {}",
                worktree_root.display()
            ));
        }
        if let Some(parent) = worktree_root.parent() {
            fs::create_dir_all(parent).map_err(|error| error.to_string())?;
        }

        run_git(
            &repo_root,
            [
                "worktree",
                "add",
                "-b",
                &branch,
                path_arg(&worktree_root)?.as_str(),
                "HEAD",
            ],
        )?;

        if let Err(error) = copy_working_state(&repo_root, &worktree_root) {
            let worktree_cleanup = run_git(
                &repo_root,
                [
                    "worktree",
                    "remove",
                    "--force",
                    path_arg(&worktree_root)?.as_str(),
                ],
            )
            .err();
            let branch_cleanup = run_git(&repo_root, ["branch", "-D", &branch]).err();
            let cleanup = [worktree_cleanup, branch_cleanup]
                .into_iter()
                .flatten()
                .collect::<Vec<_>>();
            return if cleanup.is_empty() {
                Err(error)
            } else {
                Err(format!(
                    "{error}; additionally failed to roll back worktree: {}",
                    cleanup.join("; ")
                ))
            };
        }

        Ok(Some(ProvisionedWorktree {
            source_directory,
            directory: strip_verbatim_prefix(worktree_root.join(relative_directory)),
        }))
    }

    pub fn remove(&self, session: &AgentSession) -> Result<(), String> {
        if session.directory == session.source_directory {
            return Ok(());
        }
        validate_id("project", &session.project_id)?;
        validate_id("session", &session.id)?;

        let directory = PathBuf::from(&session.directory);
        let worktree_root = self.base_dir.join(&session.project_id).join(&session.id);
        if !directory.starts_with(&worktree_root) {
            return Err(format!(
                "refusing to remove unmanaged session directory: {}",
                directory.display()
            ));
        }

        let source = PathBuf::from(&session.source_directory);
        let Some(repo_root) = git_root(&source)? else {
            if worktree_root.exists() {
                fs::remove_dir_all(&worktree_root).map_err(|error| error.to_string())?;
            }
            return Ok(());
        };
        if worktree_root.exists() {
            if let Err(error) = run_git(
                &repo_root,
                [
                    "worktree",
                    "remove",
                    "--force",
                    path_arg(&worktree_root)?.as_str(),
                ],
            ) {
                fs::remove_dir_all(&worktree_root).map_err(|fallback| {
                    format!("git worktree removal failed ({error}); fallback failed: {fallback}")
                })?;
            }
        }
        let branch = session_branch(&session.id);
        if branch_exists(&repo_root, &branch)? {
            run_git(&repo_root, ["branch", "-D", &branch])?;
        }
        Ok(())
    }
}

fn copy_working_state(repo_root: &Path, worktree_root: &Path) -> Result<(), String> {
    let staged = git_output_bytes(repo_root, ["diff", "--cached", "--binary", "HEAD"])?;
    if !staged.is_empty() {
        git_with_stdin(
            worktree_root,
            ["apply", "--index", "--binary", "--whitespace=nowarn", "-"],
            &staged,
        )?;
    }

    let unstaged = git_output_bytes(repo_root, ["diff", "--binary"])?;
    if !unstaged.is_empty() {
        git_with_stdin(
            worktree_root,
            ["apply", "--binary", "--whitespace=nowarn", "-"],
            &unstaged,
        )?;
    }

    if !staged.is_empty() || !unstaged.is_empty() {
        let changed = git_output_bytes(repo_root, ["diff", "--name-only", "-z", "HEAD"])?;
        copy_paths(repo_root, worktree_root, &changed)?;
    }

    let untracked = git_output_bytes(
        repo_root,
        ["ls-files", "--others", "--exclude-standard", "-z"],
    )?;
    copy_paths(repo_root, worktree_root, &untracked)
}

fn copy_paths(repo_root: &Path, worktree_root: &Path, paths: &[u8]) -> Result<(), String> {
    for raw in paths
        .split(|byte| *byte == 0)
        .filter(|path| !path.is_empty())
    {
        let relative = PathBuf::from(String::from_utf8_lossy(raw).into_owned());
        if relative.is_absolute()
            || relative
                .components()
                .any(|part| matches!(part, std::path::Component::ParentDir))
        {
            return Err(format!(
                "git returned an unsafe untracked path: {}",
                relative.display()
            ));
        }
        let from = repo_root.join(&relative);
        let to = worktree_root.join(&relative);
        if !from.exists() {
            if to.exists() {
                fs::remove_file(&to).map_err(|error| error.to_string())?;
            }
            continue;
        }
        if fs::symlink_metadata(&from)
            .map_err(|error| error.to_string())?
            .file_type()
            .is_symlink()
        {
            return Err(format!(
                "session worktrees do not import changed symlinks: {}",
                relative.display()
            ));
        }
        if let Some(parent) = to.parent() {
            fs::create_dir_all(parent).map_err(|error| error.to_string())?;
        }
        fs::copy(&from, &to).map_err(|error| {
            format!(
                "copying untracked file {} into session worktree: {error}",
                relative.display()
            )
        })?;
    }
    Ok(())
}

fn git_root(directory: &Path) -> Result<Option<PathBuf>, String> {
    let output = Command::new("git")
        .arg("-C")
        .arg(directory)
        .args(["rev-parse", "--show-toplevel"])
        .output()
        .map_err(|error| format!("running git: {error}"))?;
    if !output.status.success() {
        return Ok(None);
    }
    let root = String::from_utf8_lossy(&output.stdout).trim().to_string();
    if root.is_empty() {
        return Ok(None);
    }
    Ok(Some(canonicalize(Path::new(&root))))
}

fn has_head(repo_root: &Path) -> Result<bool, String> {
    let output = Command::new("git")
        .arg("-C")
        .arg(repo_root)
        .args(["rev-parse", "--verify", "HEAD"])
        .output()
        .map_err(|error| format!("running git: {error}"))?;
    Ok(output.status.success())
}

fn branch_exists(repo_root: &Path, branch: &str) -> Result<bool, String> {
    let output = Command::new("git")
        .arg("-C")
        .arg(repo_root)
        .args([
            "show-ref",
            "--verify",
            "--quiet",
            &format!("refs/heads/{branch}"),
        ])
        .output()
        .map_err(|error| format!("running git: {error}"))?;
    Ok(output.status.success())
}

fn run_git<'a>(
    directory: &Path,
    args: impl IntoIterator<Item = &'a str>,
) -> Result<String, String> {
    let output = Command::new("git")
        .arg("-C")
        .arg(directory)
        .args(args)
        .output()
        .map_err(|error| format!("running git: {error}"))?;
    if output.status.success() {
        return Ok(String::from_utf8_lossy(&output.stdout).trim().to_string());
    }
    Err(String::from_utf8_lossy(&output.stderr).trim().to_string())
}

fn git_output_bytes<'a>(
    directory: &Path,
    args: impl IntoIterator<Item = &'a str>,
) -> Result<Vec<u8>, String> {
    let output = Command::new("git")
        .arg("-C")
        .arg(directory)
        .args(args)
        .output()
        .map_err(|error| format!("running git: {error}"))?;
    if output.status.success() {
        Ok(output.stdout)
    } else {
        Err(String::from_utf8_lossy(&output.stderr).trim().to_string())
    }
}

fn git_with_stdin<'a>(
    directory: &Path,
    args: impl IntoIterator<Item = &'a str>,
    input: &[u8],
) -> Result<(), String> {
    let mut child = Command::new("git")
        .arg("-C")
        .arg(directory)
        .args(args)
        .stdin(Stdio::piped())
        .stdout(Stdio::piped())
        .stderr(Stdio::piped())
        .spawn()
        .map_err(|error| format!("running git: {error}"))?;
    child
        .stdin
        .take()
        .ok_or_else(|| "git stdin unavailable".to_string())?
        .write_all(input)
        .map_err(|error| error.to_string())?;
    let output = child
        .wait_with_output()
        .map_err(|error| error.to_string())?;
    if output.status.success() {
        Ok(())
    } else {
        Err(String::from_utf8_lossy(&output.stderr).trim().to_string())
    }
}

fn canonicalize(path: &Path) -> PathBuf {
    strip_verbatim_prefix(path.canonicalize().unwrap_or_else(|_| path.to_path_buf()))
}

fn session_branch(session_id: &str) -> String {
    format!("arachne/session/{session_id}")
}

fn validate_id(label: &str, value: &str) -> Result<(), String> {
    if value.is_empty()
        || !value
            .bytes()
            .all(|byte| byte.is_ascii_alphanumeric() || matches!(byte, b'-' | b'_' | b'.'))
    {
        return Err(format!("invalid {label} id for worktree path: {value}"));
    }
    Ok(())
}

fn path_arg(path: &Path) -> Result<String, String> {
    path.to_str()
        .map(ToString::to_string)
        .ok_or_else(|| format!("path is not valid UTF-8: {}", path.display()))
}

#[cfg(test)]
mod tests {
    use super::*;

    fn repository() -> tempfile::TempDir {
        let repo = tempfile::tempdir().unwrap();
        run_git(repo.path(), ["init"]).unwrap();
        run_git(repo.path(), ["config", "user.email", "test@example.com"]).unwrap();
        run_git(repo.path(), ["config", "user.name", "Arachne Test"]).unwrap();
        fs::create_dir_all(repo.path().join("nested")).unwrap();
        fs::write(repo.path().join("nested/tracked.txt"), "committed\n").unwrap();
        run_git(repo.path(), ["add", "."]).unwrap();
        run_git(repo.path(), ["commit", "-m", "initial"]).unwrap();
        repo
    }

    #[test]
    fn provisions_isolated_worktrees_from_current_state() {
        let repo = repository();
        fs::write(repo.path().join("staged.txt"), "staged\n").unwrap();
        run_git(repo.path(), ["add", "staged.txt"]).unwrap();
        fs::write(repo.path().join("nested/tracked.txt"), "dirty\n").unwrap();
        fs::write(repo.path().join("nested/untracked.txt"), "new\n").unwrap();
        let storage = tempfile::tempdir().unwrap();
        let service = WorktreeService::new(storage.path().join("worktrees"));

        let first = service
            .provision("project", "session-a", &repo.path().join("nested"))
            .unwrap()
            .unwrap();
        let second = service
            .provision("project", "session-b", &repo.path().join("nested"))
            .unwrap()
            .unwrap();

        assert_ne!(first.directory, second.directory);
        assert_eq!(
            fs::read_to_string(first.directory.join("tracked.txt")).unwrap(),
            "dirty\n"
        );
        assert_eq!(
            fs::read_to_string(first.directory.join("untracked.txt")).unwrap(),
            "new\n"
        );
        assert_eq!(
            run_git(&first.directory, ["diff", "--cached", "--name-only"]).unwrap(),
            "staged.txt"
        );
        assert_eq!(
            run_git(&first.directory, ["diff", "--name-only"]).unwrap(),
            "nested/tracked.txt"
        );

        fs::write(first.directory.join("tracked.txt"), "session a\n").unwrap();
        assert_eq!(
            fs::read_to_string(second.directory.join("tracked.txt")).unwrap(),
            "dirty\n"
        );
        assert_eq!(
            fs::read_to_string(repo.path().join("nested/tracked.txt")).unwrap(),
            "dirty\n"
        );

        let session = AgentSession {
            id: "session-a".to_string(),
            project_id: "project".to_string(),
            source_directory: first.source_directory.to_string_lossy().to_string(),
            directory: first.directory.to_string_lossy().to_string(),
            provider: "test".to_string(),
            model: "test".to_string(),
            title: None,
            group_id: None,
            summary_json: None,
            parent_session_id: None,
            created_at: chrono::Utc::now(),
            last_edited_at: Some(chrono::Utc::now()),
        };
        service.remove(&session).unwrap();
        assert!(!storage.path().join("worktrees/project/session-a").exists());
    }

    #[test]
    fn leaves_non_git_directories_unmanaged() {
        let source = tempfile::tempdir().unwrap();
        let storage = tempfile::tempdir().unwrap();
        let service = WorktreeService::new(storage.path().join("worktrees"));
        assert!(service
            .provision("project", "session", source.path())
            .unwrap()
            .is_none());
    }

    #[test]
    fn leaves_repositories_without_commits_unmanaged() {
        let source = tempfile::tempdir().unwrap();
        run_git(source.path(), ["init"]).unwrap();
        let storage = tempfile::tempdir().unwrap();
        let service = WorktreeService::new(storage.path().join("worktrees"));
        assert!(service
            .provision("project", "session", source.path())
            .unwrap()
            .is_none());
    }
}
