//! Commits transcripts to the user's git repo and pushes them, by running their
//! own `git` so that existing SSH keys and credential helpers work.
//!
//! It must never disturb other work in the repo: only the transcript is
//! committed, nothing is forced, and a rebase that can't finish is undone.

use anyhow::{Context, Result as AnyhowResult, bail};
use std::env;
use std::io::Read;
use std::path::Path;
use std::process::{Command, Stdio};
use std::thread::sleep;
use std::time::{Duration, Instant};
use tracing::info;

/// Longest any one command may take.
const TIMEOUT: Duration = Duration::from_secs(120);

/// Runs git in `repo` and returns its output, or an error with what it said.
/// Anything that would ask for a password fails instead of waiting.
fn git(repo: &Path, args: &[&str]) -> AnyhowResult<String> {
    // an app opened from Finder has a bare PATH, without e.g. Homebrew's `gh`
    let path = env::var("PATH").unwrap_or_default();
    let mut child = Command::new("git")
        .arg("-C")
        .arg(repo)
        // signing can need a passphrase
        .args(["-c", "commit.gpgsign=false"])
        .args(args)
        .env("PATH", format!("{path}:/usr/bin:/bin:/opt/homebrew/bin:/usr/local/bin"))
        .env("GIT_TERMINAL_PROMPT", "0")
        .env("GIT_ASKPASS", "/usr/bin/false")
        .env("SSH_ASKPASS", "/usr/bin/false")
        .env("SSH_ASKPASS_REQUIRE", "force")
        .env("GIT_EDITOR", "/usr/bin/true")
        .stdin(Stdio::null())
        .stdout(Stdio::piped())
        .stderr(Stdio::piped())
        .spawn()
        .context("running git")?;
    let started = Instant::now();
    // the output is a few lines, which fit in the pipe while we wait
    let status = loop {
        if let Some(status) = child.try_wait()? {
            break status;
        }
        if started.elapsed() > TIMEOUT {
            let _ = child.kill();
            let _ = child.wait();
            bail!("git {} took too long", args[0]);
        }
        sleep(Duration::from_millis(20));
    };
    let read = |pipe: Option<&mut dyn Read>| {
        let mut bytes = Vec::new();
        if let Some(pipe) = pipe {
            let _ = pipe.read_to_end(&mut bytes);
        }
        String::from_utf8_lossy(&bytes).trim().to_owned()
    };
    let out = read(child.stdout.as_mut().map(|p| p as _));
    let err = read(child.stderr.as_mut().map(|p| p as _));
    if !status.success() {
        bail!("git {} failed: {}", args[0], if err.is_empty() { out } else { err });
    }
    Ok(out)
}

/// Commits `file`, a path within the repo, and nothing else, whatever is
/// staged or modified. Does nothing if the file is already committed as it is.
pub fn commit(repo: &Path, file: &Path, message: &str) -> AnyhowResult<()> {
    let file = file.to_str().context("the file name isn't UTF-8")?;
    git(repo, &["add", "--", file])?;
    if git(repo, &["status", "--porcelain", "--", file])?.is_empty() {
        return Ok(());
    }
    git(repo, &["commit", "--quiet", "--message", message, "--only", "--", file])?;
    info!("committed {file}");
    Ok(())
}

/// Pushes the current branch if it has commits the remote lacks. If the remote
/// has moved on, rebases onto it and tries once more. A repo without a remote is
/// left alone. Safe to call often.
pub fn push(repo: &Path) -> AnyhowResult<()> {
    let remotes = git(repo, &["remote"])?;
    let Some(remote) = remotes.lines().find(|r| *r == "origin").or(remotes.lines().next()) else {
        return Ok(());
    };
    let Ok(ahead) = git(repo, &["rev-list", "--count", "@{upstream}..HEAD"]) else {
        // the branch has never been pushed
        git(repo, &["push", "--quiet", "--set-upstream", remote, "HEAD"])?;
        return Ok(());
    };
    if ahead == "0" {
        return Ok(());
    }
    if git(repo, &["push", "--quiet"]).is_err() {
        // with uncommitted changes this refuses to start, and we try again later
        if let Err(err) = git(repo, &["pull", "--quiet", "--rebase"]) {
            if is_rebasing(repo) {
                git(repo, &["rebase", "--abort"])?;
            }
            return Err(err);
        }
        git(repo, &["push", "--quiet"])?;
    }
    info!("pushed transcripts");
    Ok(())
}

/// Whether a rebase stopped half way. Only checked after our own failed.
fn is_rebasing(repo: &Path) -> bool {
    ["rebase-merge", "rebase-apply"]
        .iter()
        .any(|dir| git(repo, &["rev-parse", "--git-path", dir]).is_ok_and(|path| repo.join(path).exists()))
}

/// Whether the user is in the middle of a merge or rebase, when committing
/// would interfere.
pub fn is_busy(repo: &Path) -> bool {
    let merging = git(repo, &["rev-parse", "--git-path", "MERGE_HEAD"]);
    is_rebasing(repo) || merging.is_ok_and(|path| repo.join(path).exists())
}

#[cfg(test)]
mod tests {
    use super::*;
    use std::fs;
    use std::path::PathBuf;
    use std::process;

    /// A bare remote and two clones in a temporary folder, removed when dropped.
    struct Repos {
        dir: PathBuf,
        ours: PathBuf,
        other: PathBuf,
    }

    impl Repos {
        fn new(name: &str) -> Self {
            let dir = env::temp_dir().join(format!("nextcall-git-{name}-{}", process::id()));
            let _ = fs::remove_dir_all(&dir);
            fs::create_dir_all(&dir).unwrap();
            git(&dir, &["init", "--quiet", "--bare", "--initial-branch=main", "remote"]).unwrap();
            let repos = Self {
                ours: dir.join("ours"),
                other: dir.join("other"),
                dir,
            };
            for clone in [&repos.ours, &repos.other] {
                git(&repos.dir, &["clone", "--quiet", "remote", clone.to_str().unwrap()]).unwrap();
                git(clone, &["config", "user.name", "Test"]).unwrap();
                git(clone, &["config", "user.email", "test@example.com"]).unwrap();
                git(clone, &["checkout", "--quiet", "-B", "main"]).unwrap();
            }
            repos
        }

        #[expect(clippy::unused_self, reason = "reads as an action on the test repos")]
        fn add(&self, repo: &Path, file: &str, text: &str) {
            fs::write(repo.join(file), text).unwrap();
            commit(repo, Path::new(file), &format!("Add {file}")).unwrap();
        }

        /// Files on the remote's main branch.
        fn pushed(&self) -> Vec<String> {
            let files = git(&self.dir.join("remote"), &["ls-tree", "-r", "--name-only", "main"]).unwrap();
            files.lines().map(str::to_owned).collect()
        }
    }

    impl Drop for Repos {
        fn drop(&mut self) {
            let _ = fs::remove_dir_all(&self.dir);
        }
    }

    /// Only the transcript is committed; staged and modified files stay so.
    #[test]
    fn leaves_other_work_alone() {
        let repos = Repos::new("alone");
        repos.add(&repos.ours, "notes.md", "1");
        fs::write(repos.ours.join("notes.md"), "2").unwrap();
        fs::write(repos.ours.join("staged.md"), "x").unwrap();
        git(&repos.ours, &["add", "staged.md"]).unwrap();
        repos.add(&repos.ours, "call.md", "hello");
        push(&repos.ours).unwrap();
        assert_eq!(repos.pushed(), ["call.md", "notes.md"]);
        let status = git(&repos.ours, &["status", "--porcelain"]).unwrap();
        assert!(
            status.contains("M notes.md") && status.contains("A  staged.md"),
            "{status}"
        );
        // nothing changed: no empty commit, no push
        commit(&repos.ours, Path::new("call.md"), "again").unwrap();
        push(&repos.ours).unwrap();
    }

    /// The remote gained a commit: rebase onto it and push.
    #[test]
    fn rejected_push_is_rebased() {
        let repos = Repos::new("rejected");
        repos.add(&repos.ours, "a.md", "a");
        push(&repos.ours).unwrap();
        git(&repos.other, &["pull", "--quiet", "origin", "main"]).unwrap();
        repos.add(&repos.other, "b.md", "b");
        push(&repos.other).unwrap();
        repos.add(&repos.ours, "c.md", "c");
        push(&repos.ours).unwrap();
        assert_eq!(repos.pushed(), ["a.md", "b.md", "c.md"]);
    }

    /// A conflicting change fails, without leaving a rebase half done, and an
    /// unreachable remote keeps the commit for later.
    #[test]
    fn failures_are_undone() {
        let repos = Repos::new("undone");
        repos.add(&repos.ours, "a.md", "a");
        push(&repos.ours).unwrap();
        git(&repos.other, &["pull", "--quiet", "origin", "main"]).unwrap();
        repos.add(&repos.other, "a.md", "theirs");
        push(&repos.other).unwrap();
        repos.add(&repos.ours, "a.md", "ours");
        assert!(push(&repos.ours).is_err());
        assert!(!is_busy(&repos.ours));
        assert_eq!(fs::read_to_string(repos.ours.join("a.md")).unwrap(), "ours");

        git(&repos.other, &["remote", "set-url", "origin", "/nowhere"]).unwrap();
        repos.add(&repos.other, "later.md", "x");
        assert!(push(&repos.other).is_err());
        git(
            &repos.other,
            &[
                "remote",
                "set-url",
                "origin",
                repos.dir.join("remote").to_str().unwrap(),
            ],
        )
        .unwrap();
        push(&repos.other).unwrap();
        assert_eq!(repos.pushed(), ["a.md", "later.md"]);
    }
}
