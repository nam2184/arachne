use std::fs;
use std::io::Write;
use std::path::{Path, PathBuf};
use std::process::{Command, Stdio};
use std::sync::Arc;

use crate::sandbox::path::strip_verbatim_prefix;
use crate::{is_subagent_id, AgentSession};

#[derive(Debug, Clone, PartialEq, Eq)]
pub struct ProvisionedWorktree {
    pub source_directory: PathBuf,
    pub directory: PathBuf,
}

pub struct WorktreeService {
    base_dir: PathBuf,
}

/// A subagent's work, about to go into its parent's folder.
#[derive(Debug)]
pub enum Merge {
    /// The parent's folder has all of it.
    Nothing,
    /// Both changed these files in ways that do not go together.
    Conflicts(Vec<String>),
    Ready(ReadyMerge),
}

/// Nothing is written before [`WorktreeService::finish_merge`].
#[derive(Debug)]
pub struct ReadyMerge {
    /// The files that will change, as paths in the repository.
    pub files: Vec<String>,
    repo_root: PathBuf,
    /// A copy of the parent's index, so that what they staged stays as it is.
    index: tempfile::TempDir,
    ours: String,
    merged: String,
    tip: String,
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
            return Err(discard(&repo_root, &worktree_root, &branch, error));
        }

        Ok(Some(ProvisionedWorktree {
            source_directory,
            directory: strip_verbatim_prefix(worktree_root.join(relative_directory)),
        }))
    }

    /// Like `provision`, and remembers what the subagent starts from: a commit
    /// on its branch with everything its parent has not committed.
    pub fn provision_subagent(
        &self,
        project_id: &str,
        session_id: &str,
        parent_directory: &Path,
    ) -> Result<Option<ProvisionedWorktree>, String> {
        let Some(worktree) = self.provision(project_id, session_id, parent_directory)? else {
            return Ok(None);
        };
        let root = self.base_dir.join(project_id).join(session_id);
        let started = save(&root, session_id, "Where the subagent started")
            .and_then(|start| run_git(&root, ["update-ref", &base_ref(session_id), &start]));
        match started {
            Ok(_) => Ok(Some(worktree)),
            Err(error) => Err(discard(&root, &root, &session_branch(session_id), error)),
        }
    }

    /// Commits what the subagent did on its branch, and lists the files that
    /// its parent does not have yet, as `git diff --name-status` does.
    pub fn save_subagent(&self, session: &AgentSession) -> Result<Vec<String>, String> {
        let root = self.root_of(session);
        let tip = save(&root, &session.id, "Work of the subagent")?;
        let base = base_ref(&session.id);
        let changes = run_git(&root, ["diff", "--name-status", "--no-renames", &base, &tip])?;
        Ok(changes.lines().map(str::to_string).collect())
    }

    /// Works out what the parent's folder looks like with the subagent's work.
    pub fn prepare_merge(&self, session: &AgentSession) -> Result<Merge, String> {
        let root = self.root_of(session);
        let tip = save(&root, &session.id, "Work of the subagent")?;
        let base = base_ref(&session.id);
        if tree_of(&root, &base)? == tree_of(&root, &tip)? {
            return Ok(Merge::Nothing);
        }
        let parent = canonicalize(Path::new(&session.source_directory));
        let repo_root = git_root(&parent)?.ok_or("the folder is not a git repository any more")?;

        let index = tempfile::tempdir().map_err(|error| error.to_string())?;
        let real = run_git(&repo_root, ["rev-parse", "--path-format=absolute", "--git-path", "index"])?;
        if Path::new(&real).exists() {
            fs::copy(&real, index.path().join("index")).map_err(|error| error.to_string())?;
        }
        with_index(&repo_root, &index, &["add", "-A"])?;
        let ours = with_index(&repo_root, &index, &["write-tree"])?;
        let commit = commit_tree(&repo_root, &ours, "HEAD", "The parent's folder")?;

        let output = Command::new("git")
            .arg("-C")
            .arg(&repo_root)
            .args(["merge-tree", "--write-tree", "--name-only", "--no-messages", "-z"])
            .arg(format!("--merge-base={base}"))
            .args([&commit, &tip])
            .output()
            .map_err(|error| format!("running git: {error}"))?;
        let mut lines = output.stdout.split(|byte| *byte == 0).filter(|line| !line.is_empty());
        let mut line = || lines.next().map(|line| String::from_utf8_lossy(line).into_owned());
        let merged = match (output.status.code(), line()) {
            (Some(0), Some(tree)) => tree,
            (Some(1), Some(_)) => return Ok(Merge::Conflicts(std::iter::from_fn(line).collect())),
            _ => {
                let error = String::from_utf8_lossy(&output.stderr).trim().to_string();
                return Err(format!("git merge-tree (git 2.40 or later is needed): {error}"));
            }
        };

        let names = ["diff", "--name-only", "--no-renames", "-z", &ours, &merged];
        let files: Vec<String> = git_output_bytes(&repo_root, names)?
            .split(|byte| *byte == 0)
            .filter(|path| !path.is_empty())
            .map(|path| String::from_utf8_lossy(path).into_owned())
            .collect();
        if files.is_empty() {
            run_git(&root, ["update-ref", &base, &tip])?;
            return Ok(Merge::Nothing);
        }
        let outside = files.iter().find(|file| !repo_root.join(file).starts_with(&parent));
        if let Some(outside) = outside {
            return Err(format!(
                "the subagent changed {outside}, which is outside {}",
                parent.display()
            ));
        }
        Ok(Merge::Ready(ReadyMerge { files, repo_root, index, ours, merged, tip }))
    }

    /// Writes the merged files into the parent's folder. Git refuses, and
    /// writes nothing, when one of them changed since `prepare_merge`.
    pub fn finish_merge(&self, session: &AgentSession, merge: ReadyMerge) -> Result<(), String> {
        let ReadyMerge { repo_root, index, ours, merged, tip, .. } = merge;
        with_index(&repo_root, &index, &["read-tree", "-m", "-u", &ours, &merged])?;
        run_git(&repo_root, ["update-ref", &base_ref(&session.id), &tip])?;
        Ok(())
    }

    fn root_of(&self, session: &AgentSession) -> PathBuf {
        self.base_dir.join(&session.project_id).join(&session.id)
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

        // A subagent's branch stays when its parent does not have all of its work.
        let mut keep_branch = false;
        if is_subagent_id(&session.id) && worktree_root.exists() {
            keep_branch = match self.save_subagent(session) {
                Ok(changes) => !changes.is_empty(),
                Err(error) => {
                    tracing::warn!(session_id = %session.id, %error, "kept the branch of a subagent");
                    true
                }
            };
            let _ = run_git(&worktree_root, ["update-ref", "-d", &base_ref(&session.id)]);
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
        if !keep_branch && branch_exists(&repo_root, &branch)? {
            run_git(&repo_root, ["branch", "-D", &branch])?;
        }
        Ok(())
    }
}

/// Undoes `provision` after `error`, and adds what could not be undone.
fn discard(repo_root: &Path, worktree_root: &Path, branch: &str, error: String) -> String {
    // The branch goes last, and by then the worktree may be the folder we are in.
    let common = run_git(repo_root, ["rev-parse", "--path-format=absolute", "--git-common-dir"]);
    let cleanup = common.and_then(|common| {
        let common = PathBuf::from(common);
        run_git(&common, ["worktree", "remove", "--force", path_arg(worktree_root)?.as_str()])?;
        run_git(&common, ["branch", "-D", branch])
    });
    match cleanup {
        Ok(_) => error,
        Err(cleanup) => {
            format!("{error}; additionally failed to roll back worktree: {cleanup}")
        }
    }
}

/// Commits everything in a worktree on its session's branch. Returns the commit.
fn save(worktree_root: &Path, session_id: &str, message: &str) -> Result<String, String> {
    run_git(worktree_root, ["add", "-A"])?;
    let tree = run_git(worktree_root, ["write-tree"])?;
    let head = run_git(worktree_root, ["rev-parse", "HEAD"])?;
    let tip = if tree == tree_of(worktree_root, "HEAD")? {
        head
    } else {
        let commit = commit_tree(worktree_root, &tree, &head, message)?;
        run_git(worktree_root, ["update-ref", "HEAD", &commit])?;
        commit
    };
    // The agent may have switched to a branch of its own.
    let branch = format!("refs/heads/{}", session_branch(session_id));
    run_git(worktree_root, ["update-ref", &branch, &tip])?;
    Ok(tip)
}

fn tree_of(directory: &Path, commit: &str) -> Result<String, String> {
    run_git(directory, ["rev-parse", &format!("{commit}^{{tree}}")])
}

/// Makes a commit without hooks, and without a name set up in git.
fn commit_tree(
    directory: &Path,
    tree: &str,
    parent: &str,
    message: &str,
) -> Result<String, String> {
    let mut command = Command::new("git");
    command.arg("-C").arg(directory).args(["commit-tree", tree, "-p", parent, "-m", message]);
    for role in ["AUTHOR", "COMMITTER"] {
        command
            .env(format!("GIT_{role}_NAME"), "Arachne")
            .env(format!("GIT_{role}_EMAIL"), "arachne@localhost");
    }
    text_of(&mut command)
}

fn with_index(
    repo_root: &Path,
    index: &tempfile::TempDir,
    args: &[&str],
) -> Result<String, String> {
    let mut command = Command::new("git");
    command.arg("-C").arg(repo_root).args(args);
    text_of(command.env("GIT_INDEX_FILE", index.path().join("index")))
}

fn text_of(command: &mut Command) -> Result<String, String> {
    let output = command.output().map_err(|error| format!("running git: {error}"))?;
    if output.status.success() {
        return Ok(String::from_utf8_lossy(&output.stdout).trim().to_string());
    }
    Err(String::from_utf8_lossy(&output.stderr).trim().to_string())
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
    text_of(Command::new("git").arg("-C").arg(directory).args(args))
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

/// Where `save` puts the work of a session.
pub fn session_branch(session_id: &str) -> String {
    format!("arachne/session/{session_id}")
}

/// What the parent of a subagent has of its work.
fn base_ref(session_id: &str) -> String {
    format!("refs/arachne/base/{session_id}")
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

    fn subagent(service: &WorktreeService, id: &str, parent: &Path) -> AgentSession {
        let worktree = service.provision_subagent("project", id, parent).unwrap().unwrap();
        let mut session = AgentSession::new(
            "project".to_string(),
            worktree.directory.to_string_lossy().to_string(),
            "test".to_string(),
            "test".to_string(),
        );
        session.id = id.to_string();
        session.source_directory = worktree.source_directory.to_string_lossy().to_string();
        session
    }

    fn merge(service: &WorktreeService, session: &AgentSession) -> Vec<String> {
        match service.prepare_merge(session).unwrap() {
            Merge::Ready(ready) => {
                let files = ready.files.clone();
                service.finish_merge(session, ready).unwrap();
                files
            }
            other => panic!("{other:?}"),
        }
    }

    #[test]
    fn subagents_work_apart_and_their_work_comes_back_on_request() {
        let repo = repository();
        let parent = repo.path().join("nested");
        let lines = "one\ntwo\nthree\nfour\nfive\n";
        fs::write(parent.join("tracked.txt"), lines).unwrap();
        fs::write(repo.path().join("staged.txt"), "staged\n").unwrap();
        run_git(repo.path(), ["add", "staged.txt"]).unwrap();
        let storage = tempfile::tempdir().unwrap();
        let service = WorktreeService::new(storage.path().join("worktrees"));
        let first = subagent(&service, "task-1", &parent);
        let second = subagent(&service, "task-2", &parent);
        assert!(service.save_subagent(&first).unwrap().is_empty());

        // All three change the same file, the parent without committing.
        let read = |folder: &Path| {
            fs::read_to_string(folder.join("tracked.txt")).unwrap().replace("\r\n", "\n")
        };
        fs::write(parent.join("tracked.txt"), lines.replace("three", "THREE")).unwrap();
        let (a, b) = (Path::new(&first.directory), Path::new(&second.directory));
        fs::write(a.join("tracked.txt"), lines.replace("one", "ONE")).unwrap();
        fs::write(a.join("new file.txt"), "new\n").unwrap();
        fs::write(b.join("tracked.txt"), lines.replace("one", "1").replace("five", "FIVE")).unwrap();
        let changes = service.save_subagent(&first).unwrap();
        assert_eq!(changes, ["A\tnested/new file.txt", "M\tnested/tracked.txt"]);
        assert_eq!(read(&parent), lines.replace("three", "THREE"));
        assert_eq!(read(b), lines.replace("one", "1").replace("five", "FIVE"));

        assert_eq!(merge(&service, &first), ["nested/new file.txt", "nested/tracked.txt"]);
        let both = lines.replace("three", "THREE").replace("one", "ONE");
        assert_eq!(read(&parent), both);
        assert!(parent.join("new file.txt").exists());
        // What was staged is what the parent staged.
        let staged = run_git(repo.path(), ["diff", "--cached", "--name-only"]).unwrap();
        assert_eq!(staged, "staged.txt");
        assert!(matches!(service.prepare_merge(&first).unwrap(), Merge::Nothing));

        // The second one changed the same line as the first.
        let Merge::Conflicts(files) = service.prepare_merge(&second).unwrap() else {
            panic!("expected a conflict");
        };
        assert_eq!(files, ["nested/tracked.txt"]);
        assert_eq!(read(&parent), both);

        // More work after a merge brings only what is new.
        fs::remove_file(a.join("new file.txt")).unwrap();
        assert_eq!(merge(&service, &first), ["nested/new file.txt"]);
        assert!(!parent.join("new file.txt").exists());

        // Only the work that nobody took over leaves a branch behind.
        service.remove(&first).unwrap();
        service.remove(&second).unwrap();
        assert!(!a.exists() && !b.exists());
        assert!(!branch_exists(repo.path(), &session_branch("task-1")).unwrap());
        assert!(branch_exists(repo.path(), &session_branch("task-2")).unwrap());
        assert_eq!(run_git(repo.path(), ["for-each-ref", "refs/arachne"]).unwrap(), "");
    }

    #[test]
    fn a_merge_does_not_overwrite_what_changed_meanwhile() {
        let repo = repository();
        let storage = tempfile::tempdir().unwrap();
        let service = WorktreeService::new(storage.path().join("worktrees"));
        let child = subagent(&service, "task-1", repo.path());
        let file = "nested/tracked.txt";
        fs::write(Path::new(&child.directory).join(file), "theirs\n").unwrap();
        let Merge::Ready(ready) = service.prepare_merge(&child).unwrap() else {
            panic!("expected a merge");
        };
        fs::write(repo.path().join(file), "written just now\n").unwrap();
        assert!(service.finish_merge(&child, ready).is_err());
        assert_eq!(fs::read_to_string(repo.path().join(file)).unwrap(), "written just now\n");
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
