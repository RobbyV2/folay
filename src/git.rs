use std::collections::{BTreeMap, BTreeSet};
use std::ffi::OsString;
use std::io::Write;
use std::path::{Path, PathBuf};
use std::process::{Command, ExitStatus, Output, Stdio};

use anyhow::{Context, Result, anyhow, ensure};

use crate::path::RelPath;

const OLDEST: (u32, u32) = (2, 27);
const CONFIG_HOOKS: (u32, u32) = (2, 54);

/// The installed git. Nothing else starts it.
pub struct Git {
    pub version: (u32, u32),
    /// Variables that point git at one repository. A hook passes them on, and they would redirect every call here.
    local_env: Vec<String>,
}

/// Where a git command works, and the settings it gets.
#[derive(Clone, Default)]
pub struct Repo {
    pub work_tree: PathBuf,
    /// Set if git's data is not in the working folder.
    pub git_dir: Option<PathBuf>,
    pub config: BTreeMap<String, String>,
    pub env: BTreeMap<String, String>,
}

impl Repo {
    pub fn at(work_tree: &Path) -> Self {
        Self { work_tree: work_tree.to_owned(), ..Self::default() }
    }
}

impl Git {
    pub fn find() -> Result<Self> {
        let version = text(&Command::new("git").arg("--version").output().context("git is not installed")?.stdout)?;
        let found = parse_version(&version).with_context(|| format!("unknown git version {version:?}"))?;
        ensure!(found >= OLDEST, "git {}.{} is too old, folay requires {}.{}", found.0, found.1, OLDEST.0, OLDEST.1);
        let variables = Command::new("git").args(["rev-parse", "--local-env-vars"]).output()?;
        Ok(Self { version: found, local_env: text(&variables.stdout)?.lines().map(str::to_owned).collect() })
    }

    /// Whether this git supports `[hook.<name>]` in config (git 2.54+).
    pub fn has_config_hooks(&self) -> bool {
        self.version >= CONFIG_HOOKS
    }

    /// Standard output of a command that succeeds. What git wrote to stderr becomes the error.
    pub fn run(&self, repo: &Repo, args: &[&str]) -> Result<Vec<u8>> {
        printed(args, self.try_run(repo, args)?)
    }

    /// The same for a command that reads `input`.
    pub fn run_with(&self, repo: &Repo, args: &[&str], input: &[u8]) -> Result<Vec<u8>> {
        printed(args, self.try_with(repo, args, input)?)
    }

    /// What a command prints, or `None` if it fails.
    pub fn ask(&self, repo: &Repo, args: &[&str]) -> Result<Option<String>> {
        let output = self.try_run(repo, args)?;
        Ok(if output.status.success() { Some(text(&output.stdout)?) } else { None })
    }

    /// The paths a command prints with `-z`. Paths folay could never place, such as nested repositories, are left out.
    pub fn paths(&self, repo: &Repo, args: &[&str]) -> Result<BTreeSet<RelPath>> {
        let printed = self.run(repo, args)?;
        let names = printed.split(|byte| *byte == 0).filter_map(|name| std::str::from_utf8(name).ok());
        Ok(names.filter_map(|name| RelPath::parse(name).ok()).collect())
    }

    /// For a command that reads `input`, and a caller that reads the exit code.
    pub fn try_with(&self, repo: &Repo, args: &[&str], input: &[u8]) -> Result<Output> {
        let mut command = self.command(repo);
        command.args(args).stdin(Stdio::piped()).stdout(Stdio::piped()).stderr(Stdio::piped());
        let mut child = command.spawn()?;
        let mut stdin = child.stdin.take().context("git takes no input")?;
        std::thread::scope(|scope| {
            // Git answers while it reads, and a full pipe on either side would stop both.
            let writer = scope.spawn(move || stdin.write_all(input));
            let output = child.wait_with_output()?;
            let written = writer.join().map_err(|_| anyhow!("writing to git failed"))?;
            if output.status.success() {
                written?;
            }
            Ok(output)
        })
    }

    /// Runs a command on paths, and not at all if there are none. One command line cannot hold any number of them.
    pub fn run_on<'a>(&self, repo: &Repo, args: &[&str], paths: impl IntoIterator<Item = &'a RelPath>) -> Result<()> {
        let paths: Vec<_> = paths.into_iter().map(RelPath::pathspec).collect();
        let chunk_size = if cfg!(windows) { 100 } else { 500 };
        for some in paths.chunks(chunk_size) {
            let some: Vec<_> = some.iter().map(String::as_str).collect();
            self.run(repo, &[args, &["--"], &some].concat())?;
        }
        Ok(())
    }

    /// For callers that read the exit code.
    pub fn try_run(&self, repo: &Repo, args: &[&str]) -> Result<Output> {
        let context = || format!("cannot run git in {}", repo.work_tree.display());
        self.command(repo).args(args).output().with_context(context)
    }

    /// Runs a command of the user, in their terminal.
    pub fn show(&self, repo: &Repo, folder: &Path, args: &[OsString]) -> Result<ExitStatus> {
        Ok(self.command(repo).current_dir(folder).args(args).status()?)
    }

    fn command(&self, repo: &Repo) -> Command {
        let mut command = Command::new("git");
        for name in &self.local_env {
            command.env_remove(name);
        }
        command.envs(&repo.env).current_dir(&repo.work_tree);
        if let Some(git_dir) = &repo.git_dir {
            command.arg("--git-dir").arg(git_dir).arg("--work-tree").arg(&repo.work_tree);
        }
        for (key, value) in &repo.config {
            command.arg("-c").arg(format!("{key}={value}"));
        }
        command
    }
}

fn printed(args: &[&str], output: Output) -> Result<Vec<u8>> {
    let error = String::from_utf8_lossy(&output.stderr);
    ensure!(output.status.success(), "git {}: {}", args.join(" "), error.trim());
    Ok(output.stdout)
}

/// Git's output as text, without the line break at its end.
pub fn text(output: &[u8]) -> Result<String> {
    Ok(std::str::from_utf8(output).context("git printed text that is not UTF-8")?.trim_end().to_owned())
}

/// `git version 2.39.5 (Apple Git-154)` is 2.39.
fn parse_version(line: &str) -> Option<(u32, u32)> {
    let mut numbers = line.strip_prefix("git version ")?.split('.').map(str::parse);
    Some((numbers.next()?.ok()?, numbers.next()?.ok()?))
}
