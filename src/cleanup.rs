use std::collections::BTreeMap;
use std::process::{Command, Stdio};
use std::sync::Arc;
use std::time::Duration;

use anyhow::{Context, Result, bail, ensure};
use serde::Deserialize;

use crate::cli::Cli;
use crate::config::{GitEvent, Loaded, Places, Trigger, parse_duration};
use crate::git::Git;
use crate::path::RelPath;
use crate::project::{GitIsWriting, Project};
use crate::session::file_id;
use crate::source::Maintenance;
use crate::{remove, sync};

/// Sources of events common to every action. External tools can publish named events through the CLI.
#[derive(Clone, Debug, PartialEq, Eq, Deserialize)]
#[serde(try_from = "String")]
pub enum Event {
    Startup,
    Interval(Duration),
    Git(GitEvent),
    Idle,
    Change(RelPath),
    Present(RelPath),
    Absent(RelPath),
    Signal(String),
    Named(String),
}

impl TryFrom<String> for Event {
    type Error = anyhow::Error;

    fn try_from(text: String) -> Result<Self> {
        Ok(match text.as_str() {
            "startup" => Self::Startup,
            "idle" => Self::Idle,
            "signal:usr1" | "signal:usr2" => Self::Signal(text),
            other => match other.split_once(':') {
                Some(("change", path)) => Self::Change(RelPath::parse(path)?),
                Some(("present", path)) => Self::Present(RelPath::parse(path)?),
                Some(("absent", path)) => Self::Absent(RelPath::parse(path)?),
                Some(("event", name)) if !name.is_empty() => Self::Named(text),
                _ => match Trigger::parse(other)? {
                    Trigger::Git(event) => Self::Git(event),
                    Trigger::Every(wait) => Self::Interval(wait),
                    Trigger::Change => bail!("use change:PATH to watch a file or directory"),
                },
            },
        })
    }
}

impl std::fmt::Display for Event {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        match self {
            Self::Startup => f.write_str("startup"),
            Self::Interval(wait) => Trigger::Every(*wait).fmt(f),
            Self::Git(event) => event.fmt(f),
            Self::Idle => f.write_str("idle"),
            Self::Change(path) => write!(f, "change:{path}"),
            Self::Present(path) => write!(f, "present:{path}"),
            Self::Absent(path) => write!(f, "absent:{path}"),
            Self::Signal(name) | Self::Named(name) => f.write_str(name),
        }
    }
}

#[derive(Debug, Default, Deserialize)]
#[serde(default, deny_unknown_fields)]
struct Settings {
    on: Vec<Event>,
    remove: Option<RelPath>,
    idle: Option<String>,
    watch: Option<RelPath>,
    history: Option<Maintenance>,
    run: Option<Vec<String>>,
    check: Option<Vec<String>>,
    present: Option<RelPath>,
    absent: Option<RelPath>,
}

#[derive(Clone, Debug, PartialEq, Eq)]
enum Action {
    Remove(RelPath),
    History(Maintenance),
    Run(Vec<String>),
}

#[derive(Clone, Debug, PartialEq, Eq, Deserialize)]
#[serde(try_from = "Settings")]
pub struct Job {
    pub on: Vec<Event>,
    action: Action,
    idle: Option<(RelPath, Duration)>,
    check: Option<Vec<String>>,
    present: Option<RelPath>,
    absent: Option<RelPath>,
}

impl TryFrom<Settings> for Job {
    type Error = anyhow::Error;
    fn try_from(settings: Settings) -> Result<Self> {
        let Settings { on, remove, idle, watch, history, run, check, present, absent } = settings;
        let idle = match (idle, watch) {
            (Some(wait), path) => Some((
                path.or_else(|| remove.clone()).context("idle needs a watch or remove path")?,
                parse_duration(&wait)?,
            )),
            (None, None) => None,
            _ => bail!("watch needs an idle duration"),
        };
        ensure!(!on.contains(&Event::Idle) || idle.is_some(), "the idle trigger needs an idle duration");
        for args in check.iter().chain(&run) {
            ensure!(args.first().is_some_and(|arg| !arg.is_empty()), "a command needs a program name");
        }
        let action = match (remove, history, run) {
            (Some(path), None, None) => Action::Remove(path),
            (None, Some(policy), None) => {
                policy.validate()?;
                Action::History(policy)
            }
            (None, None, Some(command)) => Action::Run(command),
            _ => bail!("a cleanup job needs exactly one of remove, history or run"),
        };
        Ok(Self { on, action, idle, check, present, absent })
    }
}

impl Job {
    pub fn idle(&self) -> Option<(&RelPath, Duration)> {
        self.idle.as_ref().map(|(path, wait)| (path, *wait))
    }

    pub fn preview(&self, name: &str) {
        let events = self.on.iter().map(ToString::to_string).collect::<Vec<_>>().join(", ");
        let when = if events.is_empty() { "manual" } else { &events };
        let action = match &self.action {
            Action::Remove(path) => format!("remove {path}"),
            Action::History(policy) => policy.to_string(),
            Action::Run(_) => "run command".to_owned(),
        };
        println!("  clean {name} on {when} ({action})");
    }

    fn eligible(&self, project: &Project, event: Option<&Event>) -> Result<bool> {
        let exists = |path: &RelPath| path.join_to(&project.root).try_exists();
        match event {
            Some(Event::Present(path)) if !exists(path)? => return Ok(false),
            Some(Event::Absent(path)) if exists(path)? => return Ok(false),
            _ => {}
        }
        if self.present.as_ref().map(exists).transpose()? == Some(false)
            || self.absent.as_ref().map(exists).transpose()? == Some(true)
        {
            println!("Skipped because a path condition was not met");
            return Ok(false);
        }
        Ok(true)
    }

    fn execute(
        &self,
        git: &Arc<Git>,
        project: &Project,
        loaded: &Loaded,
        cli: &Cli,
        event: Option<&Event>,
    ) -> Result<()> {
        let dry = cli.dry_run;
        if !self.eligible(project, event)? {
            return Ok(());
        }
        let ids = || Ok::<_, std::io::Error>([file_id(&project.root)?, file_id(&project.git_dir)?]);
        let original = ids()?;
        let recheck = || -> Result<bool> {
            ensure!(original == ids()?, "the project was replaced during cleanup");
            let current = Loaded::new(&Places::of(project)?, &cli.set)?;
            ensure!(current.json()? == loaded.json()?, "settings changed during cleanup. Try again");
            if !self.eligible(project, event)? {
                return Ok(false);
            }
            if let Some((path, wait)) = self.idle()
                && !matches!(&self.action, Action::Remove(target) if target == path)
                && !remove::modified(&project.root, path)?
                    .is_some_and(|time| time.elapsed().is_ok_and(|elapsed| elapsed >= wait))
            {
                return Ok(false);
            }
            Ok(true)
        };
        let command = |args: &[String]| -> Result<_> {
            let (program, rest) = args.split_first().context("missing program")?;
            Command::new(program)
                .args(rest)
                .current_dir(&project.root)
                .stdin(Stdio::null())
                .status()
                .with_context(|| format!("cannot run {program}"))
        };
        if let Some(args) = &self.check {
            if dry {
                println!("Would check the command condition first");
            } else {
                let status = command(args)?;
                if status.code() == Some(1) {
                    println!("Skipped by check");
                    return Ok(());
                }
                ensure!(status.success(), "check failed with {status}");
            }
        }
        sync::may_start()?;
        match &self.action {
            Action::Run(args) => {
                if !recheck()? {
                    return Ok(());
                }
                if dry {
                    println!("Would run {}", args.first().context("missing program")?);
                } else {
                    let status = command(args)?;
                    ensure!(status.success(), "cleanup command failed with {status}");
                }
                Ok(())
            }
            Action::Remove(path) => {
                let idle = self.idle().and_then(|(target, wait)| (target == path).then_some(wait));
                let attempt = || {
                    let _lock = if dry { project.read_lock()? } else { project.lock()? };
                    if !recheck()? {
                        return Ok(());
                    }
                    remove::remove(git, project, loaded, path, idle, dry)
                };
                // A commit notification can arrive before Git releases the index.
                let start = std::time::Instant::now();
                loop {
                    match attempt() {
                        Err(error)
                            if error.is::<GitIsWriting>()
                                && event.is_some()
                                && start.elapsed() < Duration::from_secs(3) =>
                        {
                            std::thread::sleep(Duration::from_millis(100));
                        }
                        result => break result,
                    }
                }
            }
            Action::History(policy) => policy.apply(git, project, loaded, dry, recheck),
        }
    }
}

pub fn preview(jobs: &BTreeMap<String, Job>) {
    for (name, job) in jobs {
        job.preview(name);
    }
}

pub fn clean(cli: &Cli, names: &[String], on: Option<&str>, all: bool) -> Result<()> {
    let event = on.map(|text| Event::try_from(text.to_owned())).transpose()?;
    let git = Arc::new(if event.is_some() { Git::unattended()? } else { Git::find()? });
    let project = Project::find(&git, &cli.folder)?;
    let loaded = Loaded::new(&Places::of(&project)?, &cli.set)?;
    let jobs = &loaded.config.cleanup;
    if names.is_empty() && !all && event.is_none() {
        preview(jobs);
        return Ok(());
    }
    for name in names {
        ensure!(jobs.contains_key(name), "unknown cleanup job {name:?}");
    }
    let mut failed = Vec::new();
    for (name, job) in jobs {
        if !names.is_empty() && !names.contains(name) || event.as_ref().is_some_and(|e| !job.on.contains(e)) {
            continue;
        }
        println!("Clean {name}");
        if let Err(error) = job.execute(&git, &project, &loaded, cli, event.as_ref()) {
            failed.push(format!("{name}: {error:#}"));
        }
    }
    ensure!(failed.is_empty(), "{}", failed.join("\n"));
    Ok(())
}
