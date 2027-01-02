use std::collections::{BTreeMap, BTreeSet};
use std::ffi::OsString;
use std::io::{Read, Write};
use std::path::{Path, PathBuf};
use std::process::{Child, Command, ExitStatus, Output, Stdio};
use std::sync::atomic::{AtomicBool, Ordering};
use std::sync::mpsc::{self, RecvTimeoutError};
use std::sync::{Arc, OnceLock};
use std::time::{Duration, Instant};

use anyhow::{Context, Result, anyhow, bail, ensure};

use crate::files::Content;
use crate::path::RelPath;

/// How the marks of a clash call the version of this device.
pub const OURS: &str = "edited here";

const OLDEST: (u32, u32) = (2, 27);
const CONFIG_HOOKS: (u32, u32) = (2, 54);
const CONFIG_ENV: (u32, u32) = (2, 31);
const NO_LAZY_FETCH: (u32, u32) = (2, 45);
const PROMISOR_PACKS: (u32, u32) = (2, 29);
/// Git reports progress every second. A connection that says nothing for this long is dead.
const SILENCE: Duration = Duration::from_mins(1);

/// A remote that stopped answering. It would keep whoever asks again waiting for just as long.
#[derive(Debug)]
pub struct Silence(String);

impl std::fmt::Display for Silence {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        f.write_str(&self.0)
    }
}

impl std::error::Error for Silence {}

/// Set when folay is to end.
pub static IS_ENDING: AtomicBool = AtomicBool::new(false);

/// The installed git. Nothing else starts it.
pub struct Git {
    pub version: (u32, u32),
    /// Variables that point git at one repository. A hook passes them on, and they would redirect every call here.
    local_env: Vec<String>,
    pub unattended: bool,
}

/// Where a git command works, and the settings it gets.
#[derive(Clone, Default)]
pub struct Repo {
    pub work_tree: PathBuf,
    /// Set if git's data is not in the working folder.
    pub git_dir: Option<PathBuf>,
    /// A layer's ordered options, followed by folay's overrides.
    pub options: Vec<(String, String)>,
    pub config: BTreeMap<String, String>,
    pub env: BTreeMap<String, String>,
}

impl Repo {
    pub fn at(work_tree: &Path) -> Self {
        Self { work_tree: work_tree.to_owned(), ..Self::default() }
    }
}

impl Git {
    /// The answers hold for as long as the program runs, also in a watcher.
    pub fn find() -> Result<Self> {
        static FOUND: OnceLock<((u32, u32), Vec<String>)> = OnceLock::new();
        let (version, local_env) = match FOUND.get() {
            Some(found) => found,
            None => {
                let version =
                    text(&Command::new("git").arg("--version").output().context("git is not installed")?.stdout)?;
                let found = parse_version(&version).with_context(|| format!("unknown git version {version:?}"))?;
                ensure!(
                    found >= OLDEST,
                    "git {}.{} is too old, folay requires {}.{}",
                    found.0,
                    found.1,
                    OLDEST.0,
                    OLDEST.1
                );
                let variables = Command::new("git").args(["rev-parse", "--local-env-vars"]).output()?;
                FOUND.get_or_init(|| {
                    (found, text(&variables.stdout).unwrap_or_default().lines().map(str::to_owned).collect())
                })
            }
        };
        Ok(Self { version: *version, local_env: local_env.clone(), unattended: false })
    }

    /// For work that nobody watches: git asks no questions, and a remote that stops answering is an error.
    pub fn unattended() -> Result<Self> {
        Ok(Self { unattended: true, ..Self::find()? })
    }

    /// The same git for work beside others, where nobody can tell whom a question comes from.
    pub fn without_questions(&self) -> Arc<Self> {
        Arc::new(Self { version: self.version, local_env: self.local_env.clone(), unattended: true })
    }

    /// The variable that keeps a partial clone from fetching what it lacks whenever something reads it.
    pub fn offline(&self) -> (&'static str, &'static str) {
        if self.version >= NO_LAZY_FETCH { ("GIT_NO_LAZY_FETCH", "1") } else { ("GIT_ALLOW_PROTOCOL", "none") }
    }

    /// Whether two fetches can bring the same pack into a partial clone. An older git ends with a crash.
    pub fn can_fetch_at_once(&self) -> bool {
        self.version >= PROMISOR_PACKS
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
        let output = self.command(repo).args(args).output().with_context(context)?;
        ensure!(output.status.code().is_some(), "git {} was ended by a signal", args.join(" "));
        Ok(output)
    }

    /// Runs a command that waits for another machine. Unattended, no other can reach one. It takes `--progress` where git
    /// has it. One that only asks is given up when folay ends.
    pub fn network(&self, repo: &Repo, args: &[&str], only_asks: bool) -> Result<Output> {
        if !self.unattended {
            let output = self.try_run(repo, args)?;
            return Ok(Output { stderr: without_progress(&output.stderr), ..output });
        }
        let mut command = self.connected(repo);
        // Git is silent about a pack while it takes it apart.
        if only_asks {
            command.args(["-c", "fetch.unpackLimit=1"]);
        }
        command.args(args);
        command.stdin(Stdio::null()).stdout(Stdio::piped()).stderr(Stdio::piped());
        // At a terminal ssh would ask there, and be stopped for it.
        command.envs([("SSH_ASKPASS_REQUIRE", "force"), ("SSH_ASKPASS", "false")]);
        command.envs(self.quiet_ssh(repo)?.map(|ssh| ("GIT_SSH_COMMAND", ssh)));
        command.envs([("GIT_TERMINAL_PROMPT", "0"), ("GIT_ASKPASS", ""), ("GCM_INTERACTIVE", "never")]);
        // The programs git starts for a connection have to end with it.
        #[cfg(unix)]
        std::os::unix::process::CommandExt::process_group(&mut command, 0);
        let mut child = command.spawn()?;
        let (sender, heard) = mpsc::channel();
        let pipes: [Option<Box<dyn Read + Send>>; 2] =
            [child.stdout.take().map(|pipe| Box::new(pipe) as _), child.stderr.take().map(|pipe| Box::new(pipe) as _)];
        for (index, mut pipe) in pipes.into_iter().flatten().enumerate() {
            let sender = sender.clone();
            std::thread::spawn(move || {
                let mut buffer = [0; 8192];
                while let Ok(length @ 1..) = pipe.read(&mut buffer) {
                    if sender.send((index, buffer.get(..length).unwrap_or_default().to_vec())).is_err() {
                        break;
                    }
                }
            });
        }
        drop(sender);
        let mut printed = [Vec::new(), Vec::new()];
        let mut last = Instant::now();
        loop {
            match heard.recv_timeout(Duration::from_millis(200)) {
                Ok((index, bytes)) => {
                    printed.get_mut(index).context("git has two outputs")?.extend(bytes);
                    last = Instant::now();
                }
                Err(RecvTimeoutError::Disconnected) => break,
                Err(RecvTimeoutError::Timeout)
                    if last.elapsed() < SILENCE && !(only_asks && IS_ENDING.load(Ordering::Relaxed)) => {}
                Err(RecvTimeoutError::Timeout) => {
                    stop(&mut child)?;
                    let silence = format!("git {}: no answer for {} s", args.join(" "), last.elapsed().as_secs());
                    return Err(Silence(silence).into());
                }
            }
        }
        let [stdout, stderr] = printed;
        Ok(Output { status: child.wait()?, stdout, stderr: without_progress(&stderr) })
    }

    /// The user's ssh, told to ask nobody. It then makes no failed login either. Another program may not know the option.
    fn quiet_ssh(&self, repo: &Repo) -> Result<Option<String>> {
        let variable = |name: &str| repo.env.get(name).cloned().or_else(|| std::env::var(name).ok());
        let own = match variable("GIT_SSH_COMMAND") {
            Some(own) => Some(own),
            None => self.ask(repo, &["config", "--get", "core.sshCommand"])?,
        };
        if own.is_none() && variable("GIT_SSH").is_some() {
            return Ok(None);
        }
        let own = own.unwrap_or_else(|| "ssh".to_owned());
        let program = own.split_whitespace().next().and_then(|word| Path::new(word).file_name()?.to_str());
        Ok(matches!(program, Some("ssh" | "ssh.exe")).then(|| format!("{own} -o BatchMode=yes")))
    }

    /// `ours` with the changes from `base` to `theirs`, in the text and in the executable bit. `side` decides about lines
    /// that both changed. Without it they are marked.
    pub fn merge_file(
        &self,
        ours: &Content,
        base: Option<&Content>,
        theirs: &Content,
        name: &str,
        side: Option<&str>,
    ) -> Result<Content> {
        let Content::File { executable: mine, private, .. } = *ours else { bail!("a link cannot be merged") };
        let executable = match (base, theirs) {
            (Some(Content::File { executable: before, .. }), Content::File { executable, .. }) if *before == mine => {
                *executable
            }
            _ => mine,
        };
        let folder = tempfile::tempdir()?;
        for (part, content) in [("ours", Some(ours)), ("base", base), ("theirs", Some(theirs))] {
            let bytes = match content {
                Some(Content::File { bytes, .. }) => bytes.as_slice(),
                None => &[],
                Some(Content::Link(_)) => bail!("a link cannot be merged"),
            };
            std::fs::write(folder.path().join(part), bytes)?;
        }
        let labels = ["-L", OURS, "-L", "before", "-L", name, "ours", "base", "theirs"];
        let args = [&["merge-file", "-p"], side.as_slice(), &labels].concat();
        let output = self.try_run(&Repo::at(folder.path()), &args)?;
        // The exit code is the number of clashes, and above that an error, for example for files that are not text.
        ensure!(output.status.code().is_some_and(|code| code <= 127), "{}", String::from_utf8_lossy(&output.stderr));
        Ok(Content::File { bytes: output.stdout, executable, private })
    }

    /// Runs a command of the user, in their terminal.
    pub fn show(&self, repo: &Repo, folder: &Path, args: &[OsString]) -> Result<ExitStatus> {
        Ok(self.command(repo).current_dir(folder).args(args).status()?)
    }

    fn command(&self, repo: &Repo) -> Command {
        let mut command = self.connected(repo);
        if self.unattended {
            command.envs([self.offline()]);
        }
        command
    }

    fn connected(&self, repo: &Repo) -> Command {
        let mut command = Command::new("git");
        for name in &self.local_env {
            command.env_remove(name);
        }
        // Reading must not take the index away from somebody else for a moment.
        command.env("GIT_OPTIONAL_LOCKS", "0").envs(&repo.env).current_dir(&repo.work_tree);
        if let Some(git_dir) = &repo.git_dir {
            command.arg("--git-dir").arg(git_dir).arg("--work-tree").arg(&repo.work_tree);
        }
        // Private layer clones can put a Git recovery ref beyond MAX_PATH.
        #[cfg(windows)]
        command.args(["-c", "core.longpaths=true"]);
        for (index, (key, value)) in repo.options.iter().enumerate() {
            if repo.config.contains_key(key) {
                continue;
            }
            // Keep rendered layer values out of process arguments where Git allows it.
            if self.version >= CONFIG_ENV {
                let variable = format!("GIT_FOLAY_CONFIG_{index}");
                command.arg(format!("--config-env={key}={variable}")).env(variable, value);
            } else {
                command.arg("-c").arg(format!("{key}={value}"));
            }
        }
        for (key, value) in &repo.config {
            command.arg("-c").arg(format!("{key}={value}"));
        }
        command
    }
}

fn stop(child: &mut Child) -> Result<()> {
    #[cfg(unix)]
    rustix::process::kill_process_group(rustix::process::Pid::from_child(child), rustix::process::Signal::KILL)?;
    #[cfg(windows)]
    Command::new("taskkill").args(["/T", "/F", "/PID", &child.id().to_string()]).output()?;
    child.wait()?;
    Ok(())
}

/// What is left of git's messages for a reader.
fn without_progress(stderr: &[u8]) -> Vec<u8> {
    let is_progress = |line: &[u8]| {
        let text = line.strip_prefix(b"remote: ").unwrap_or(line);
        line.contains(&b'\r')
            || text.trim_ascii_end().ends_with(b", done.")
            || text.starts_with(b"Delta compression")
            || text.starts_with(b"Total ")
    };
    stderr.split_inclusive(|byte| *byte == b'\n').filter(|line| !is_progress(line)).flatten().copied().collect()
}

pub fn printed(args: &[&str], output: Output) -> Result<Vec<u8>> {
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

#[test]
fn rendered_values_stay_off_modern_git_command_lines() {
    let mut repo = Repo::default();
    repo.options.push(("http.extraHeader".to_owned(), "test-value".to_owned()));
    let mut git = Git { version: CONFIG_ENV, local_env: Vec::new(), unattended: false };
    let command = git.connected(&repo);
    assert!(!command.get_args().any(|arg| arg.to_string_lossy().contains("test-value")));
    assert!(command.get_envs().any(|(_, value)| value == Some("test-value".as_ref())));
    git.version = OLDEST;
    assert!(git.connected(&repo).get_args().any(|arg| arg == "http.extraHeader=test-value"));
}
