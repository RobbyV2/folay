mod cleanup;

use std::collections::{BTreeMap, BTreeSet};
use std::ffi::OsStr;
use std::fs::{self, File};
use std::io::{BufRead, BufReader};
use std::panic::{AssertUnwindSafe, catch_unwind};
use std::path::{Path, PathBuf};
use std::process::{Child, Command, Stdio};
use std::sync::mpsc::{self, Receiver, Sender};
use std::sync::{Arc, Mutex, MutexGuard, PoisonError};
use std::time::{Duration, SystemTime};

use anyhow::{Context, Result, anyhow, ensure};
use globset::GlobBuilder;
use notify::event::{CreateKind, MetadataKind, ModifyKind};
use notify::{Event, EventKind, EventKindMask, PollWatcher, RecommendedWatcher, RecursiveMode, Watcher};
use walkdir::WalkDir;

use crate::cli::Cli;
use crate::config::{
    Config, Flow, GeneratorSpec, GitEvent, Layer, LayerName, Loaded, Places, RemoteKey, RemoteName, Rule, TemplateRef,
    Trigger, user_config_dir,
};
use crate::files::{self, Hash};
use crate::git::{Git, Repo};
use crate::path::RelPath;
use crate::plan::{self, CONFIG, Plan};
use crate::project::{Project, Tracked};
use crate::session::{FileId, file_id};
use crate::source;
use crate::state::{Edited, Holder, State};
use crate::sync::{Due, Via, end_on_signal, may_start, speaking_for, sync};
use crate::template::Engine;

/// Between two searches for new projects or folders.
const LOOK: Duration = Duration::from_secs(30);
/// Fall back to a full discovery even if every named folder is still watched.
const RECHECK: Duration = Duration::from_mins(5);
/// Between two rounds for `change` where news raise no file event, as in a remote.
const ASK: Duration = Duration::from_mins(1);
const FIRST_RETRY: Duration = Duration::from_secs(5);
const LAST_RETRY: Duration = Duration::from_mins(5);

enum Message {
    /// Something happened in or for the project of this folder.
    File(PathBuf, notify::Result<Event>),
    Settings,
    #[cfg(unix)]
    Signal(crate::cleanup::Event),
    Cleaned(PathBuf, Result<Vec<String>>),
    Done(PathBuf, Round, Result<Vec<String>>),
    Stop,
}

/// What a round is wanted for. `None` saves edits and asks no remote, so that one which hangs cannot keep them unsaved.
/// Each remote has rounds of its own, with their own pace after a failure, so that none of them waits for another.
type Round = Option<(Trigger, RemoteKey)>;

/// A time to wait from a moment on. Time asleep counts, and a clock that was set back ends it.
#[derive(Clone, Copy)]
struct Timer {
    since: SystemTime,
    wait: Duration,
}

impl Timer {
    fn left(self, now: SystemTime) -> Duration {
        now.duration_since(self.since).map_or(Duration::ZERO, |past| self.wait.saturating_sub(past))
    }

    fn is_over(self, now: SystemTime) -> bool {
        self.left(now).is_zero()
    }
}

/// A trigger from the moment it fires until a round for it succeeded.
#[derive(Default)]
struct Pending {
    /// Starts anew with each event. `None` if the round that is running has all of them.
    quiet: Option<Timer>,
    /// Keeps events that never stop from delaying the round forever.
    latest: Option<Timer>,
    running: bool,
    /// The wait after the last failure.
    retry: Duration,
}

impl Pending {
    fn left(&self, now: SystemTime) -> Option<Duration> {
        let timers = [self.quiet, self.latest].into_iter().flatten();
        if self.running { None } else { timers.map(|timer| timer.left(now)).min() }
    }
}

/// What the projects of one `folay watch` have in common.
struct Watch<'a> {
    cli: &'a Cli,
    git: Git,
    debounce: Duration,
    isolate: bool,
    children: Children,
    sender: Sender<Message>,
}

/// The rounds that run in a process of their own. Nobody waits for one that is in here, so its number is still its own.
#[derive(Clone, Default)]
struct Children(Arc<Mutex<BTreeMap<u32, Child>>>);

impl Children {
    fn hold(&self) -> MutexGuard<'_, BTreeMap<u32, Child>> {
        self.0.lock().unwrap_or_else(PoisonError::into_inner)
    }
}

/// Turns file events and clocks into rounds of [`sync`], until a signal ends it.
pub fn watch(cli: &Cli, paths: &[PathBuf], debounce_ms: u64) -> Result<()> {
    files::program()?;
    let (sender, receiver) = mpsc::channel();
    let debounce = Duration::from_millis(debounce_ms);
    let mut watch = Watch { cli, git: Git::find()?, debounce, isolate: false, children: Children::default(), sender };
    let (mut found, mut direct) = watch.find(paths, true)?;
    if cli.dry_run {
        return watch.preview(&found);
    }
    #[cfg(unix)]
    cleanup::signals(watch.sender.clone())?;
    let stop = watch.sender.clone();
    #[cfg(unix)]
    let children = watch.children.clone();
    end_on_signal(move || {
        // On Windows the console tells all of its processes.
        #[cfg(unix)]
        for child in children.hold().values() {
            let id = rustix::process::Pid::from_child(child);
            let _ = rustix::process::kill_process(id, rustix::process::Signal::TERM);
        }
        let _ = stop.send(Message::Stop);
    })?;
    let (user, settings) = (user_config_dir()?, watch.sender.clone());
    let listener = user.is_dir().then(|| {
        listen(&user, RecursiveMode::NonRecursive, move |_| {
            let _ = settings.send(Message::Settings);
        })
    });
    let mut projects = BTreeMap::<PathBuf, Watched>::new();
    let mut said = BTreeSet::new();
    loop {
        watch.follow(&found, &mut projects, &mut said);
        let mut look = Timer { since: SystemTime::now(), wait: LOOK };
        let recheck = Timer { since: look.since, wait: RECHECK };
        loop {
            let now = SystemTime::now();
            if look.is_over(now) {
                if look.wait.is_zero()
                    || !direct
                    || recheck.is_over(now)
                    || listener.as_ref().is_none_or(Result::is_err) && user.is_dir()
                    || projects.len() != found.len()
                    || !projects.values().all(Watched::intact)
                {
                    break;
                }
                look.since = now;
            }
            let mut wait = look.left(now);
            for project in projects.values_mut().filter(|project| !project.is_lost) {
                if project.wake.is_over(now) {
                    project.wake = Timer { since: now, wait: project.advance(&watch, now) };
                }
                wait = wait.min(project.wake.left(now));
            }
            let first = receiver.recv_timeout(wait).ok();
            let now = SystemTime::now();
            // Writes that never stop must still leave time to save edits.
            for message in first.into_iter().chain(receiver.try_iter().take(1024)) {
                match message {
                    Message::File(root, event) => {
                        if let Some(project) = projects.get_mut(&root).filter(|project| !project.is_lost) {
                            project.see(&watch, event, now);
                            if project.is_lost {
                                look.wait = Duration::ZERO;
                            }
                        }
                    }
                    #[cfg(unix)]
                    Message::Signal(event) => {
                        for project in projects.values_mut() {
                            project.cleanup.fire(&event, now);
                            project.wake.wait = Duration::ZERO;
                        }
                    }
                    Message::Done(..) | Message::Cleaned(..) => {
                        if let Some(project) = finish(message, &mut projects, now)
                            && project.is_lost
                            && !project.is_running()
                        {
                            look.wait = Duration::ZERO;
                        }
                    }
                    Message::Settings => look.wait = Duration::ZERO,
                    Message::Stop => return finish_all(&receiver, &mut projects),
                }
            }
        }
        match watch.find(paths, false) {
            Ok(roots) => (found, direct) = roots,
            Err(error) => {
                direct = false;
                complain(&mut said, &user, &error);
            }
        }
    }
}

fn finish(message: Message, projects: &mut BTreeMap<PathBuf, Watched>, now: SystemTime) -> Option<&Watched> {
    match message {
        Message::Done(root, round, result) => {
            let project = projects.get_mut(&root)?;
            project.finish(&round, result, now);
            Some(project)
        }
        Message::Cleaned(root, result) => {
            let project = projects.get_mut(&root)?;
            project.cleaned(result);
            Some(project)
        }
        _ => None,
    }
}

/// Starts nothing new and waits for the rounds that are running.
fn finish_all(receiver: &Receiver<Message>, projects: &mut BTreeMap<PathBuf, Watched>) -> Result<()> {
    while projects.values().any(Watched::is_running) {
        finish(receiver.recv()?, projects, SystemTime::now());
    }
    Ok(())
}

/// Says each error once.
fn complain(said: &mut BTreeSet<(PathBuf, String)>, at: &Path, error: &anyhow::Error) {
    let text = format!("{error:#}");
    if said.insert((at.to_owned(), text.clone())) {
        speaking_for(at, || eprintln!("{text}"));
    }
}

impl Watch<'_> {
    /// Reads the user config again and finds the projects with an overlay that `paths` names, or else its list, or the
    /// current one.
    fn find(&mut self, paths: &[PathBuf], starting: bool) -> Result<(BTreeMap<PathBuf, Project>, bool)> {
        let config = Places::user_config(&self.cli.set)?;
        self.isolate = config.isolate;
        let found = if !paths.is_empty() {
            find_projects(&self.git, &self.cli.folder, paths)
        } else if !config.projects.is_empty() {
            find_projects(&self.git, &self.cli.folder, &config.projects)
        } else {
            match Project::find(&self.git, &self.cli.folder) {
                Ok(current) => BTreeMap::from([(current.root.clone(), current)]),
                Err(error) if starting => {
                    return Err(error).context("pass a folder, configure `projects`, or run inside a git project");
                }
                Err(_) => BTreeMap::new(),
            }
        };
        let found = overlays(found, &config);
        // A glob, a parent to search or a missing project can find new matches on the next look.
        let known = |name: &OsStr| {
            files::expand_tilde(&self.cli.folder, &name.to_string_lossy()).is_ok_and(|path| found.contains_key(&path))
        };
        let direct = if !paths.is_empty() {
            paths.iter().all(|name| known(name.as_os_str()))
        } else if !config.projects.is_empty() {
            config.projects.iter().all(|name| known(OsStr::new(name)))
        } else {
            known(OsStr::new("."))
        };
        Ok((found, direct))
    }

    fn follow(
        &self,
        found: &BTreeMap<PathBuf, Project>,
        projects: &mut BTreeMap<PathBuf, Watched>,
        said: &mut BTreeSet<(PathBuf, String)>,
    ) {
        projects.retain(|root, watched| {
            if !found.contains_key(root) || !ids(&watched.project).is_ok_and(|ids| ids == watched.ids) {
                watched.is_lost = true;
                return watched.is_running();
            }
            // Keep the project's timers and running rounds when replacing a listener.
            if (watched.is_lost || watched.retry_listener.is_some_and(|timer| timer.is_over(SystemTime::now())))
                && let Err(error) = watched.rescan(self)
            {
                complain(said, root, &error);
            }
            true
        });
        for (root, project) in found {
            if let Some(watched) = projects.get_mut(root) {
                watched.stale = true;
                watched.wake.wait = Duration::ZERO;
                continue;
            }
            match Watched::new(self, project.clone()) {
                Ok(watched) => {
                    projects.insert(root.clone(), watched);
                }
                Err(error) => complain(said, root, &error),
            }
        }
    }

    fn listen(&self, root: &Path) -> notify::Result<Box<dyn Watcher>> {
        let (sender, at) = (self.sender.clone(), root.to_owned());
        listen(root, RecursiveMode::Recursive, move |event| {
            let _ = sender.send(Message::File(at.clone(), event));
        })
    }

    fn preview(&self, found: &BTreeMap<PathBuf, Project>) -> Result<()> {
        if found.is_empty() {
            println!("Would watch no projects");
        }
        for (root, project) in found {
            println!("Would watch {} (debounce {}ms)", root.display(), self.debounce.as_millis());
            let loaded = Loaded::new(&Places::of(project)?, &self.cli.set)?;
            crate::cleanup::preview(&loaded.config.cleanup);
            for (name, layer) in loaded.layers() {
                for (key, flow, trigger) in layer.triggers() {
                    let what = match &key {
                        None => format!("{flow} {name}"),
                        Some(remote) => format!("{} for {name}", flow.with(remote.as_str())),
                    };
                    let condition = if layer.is_fallback(&key) { " while no other remote can be reached" } else { "" };
                    println!("  {what} on {trigger}{condition}");
                }
            }
        }
        Ok(())
    }
}

struct Watched {
    project: Project,
    ids: [FileId; 2],
    /// Let running rounds finish before dropping a project or watching it anew.
    is_lost: bool,
    /// Whoever finds it taken can rely on being seen.
    notice: SystemTime,
    lock: File,
    watcher: Box<dyn Watcher>,
    /// A recursive registration can report an unreadable subtree while watching the rest.
    retry_listener: Option<Timer>,
    /// Folders outside the project's own that matter, and whether they can be watched.
    outside: BTreeMap<PathBuf, Outside>,
    /// The folders of layers that have `change`.
    sources: BTreeSet<PathBuf>,
    looking: bool,
    /// The layers that get an edit as soon as it is saved, by the remote that they send it to.
    push: BTreeMap<RemoteKey, BTreeSet<LayerName>>,
    /// The path rules, without any layer.
    plan: Plan,
    /// `None` after they changed.
    records: Option<Records>,
    /// The saved edits that fired `change` for each remote.
    edits: BTreeMap<RemoteKey, Edits>,
    head: Head,
    /// Events for another project leave this one asleep until its next deadline.
    wake: Timer,
    cleanup: cleanup::Schedule,
    /// Set when the settings or HEAD may have changed.
    stale: bool,
    /// The triggers that layers name, with a timer for those that nothing else fires.
    clocks: BTreeMap<(Trigger, RemoteKey), Option<Timer>>,
    wanted: BTreeMap<Round, Pending>,
    /// New folders, and when to look into them. Until then the system may not report yet what appears there.
    appeared: Option<(Timer, BTreeSet<PathBuf>)>,
    said: BTreeSet<(PathBuf, String)>,
    notices: BTreeSet<String>,
}

struct Outside {
    id: FileId,
    is_watched: bool,
}

/// The folder and the lock can each be replaced by another of the same name.
fn ids(project: &Project) -> std::io::Result<[FileId; 2]> {
    Ok([file_id(&project.root)?, file_id(&project.watched())?])
}

impl Watched {
    fn new(watch: &Watch, project: Project) -> Result<Self> {
        let lock = project.watch_lock()?.context("another folay watches it")?;
        let watcher = watch.listen(&project.root)?;
        let mut new = Self {
            head: Head::read(&watch.git, &project),
            cleanup: cleanup::Schedule::default(),
            wake: Timer { since: SystemTime::now(), wait: Duration::ZERO },
            ids: ids(&project)?,
            is_lost: false,
            notice: lock.metadata()?.modified()?,
            lock,
            project,
            watcher,
            retry_listener: None,
            outside: BTreeMap::new(),
            sources: BTreeSet::new(),
            looking: false,
            push: BTreeMap::new(),
            plan: Plan::default(),
            records: None,
            edits: BTreeMap::new(),
            stale: true,
            clocks: BTreeMap::new(),
            wanted: BTreeMap::new(),
            appeared: None,
            said: BTreeSet::new(),
            notices: BTreeSet::new(),
        };
        new.want(None, SystemTime::now(), Duration::ZERO);
        Ok(new)
    }

    fn rescan(&mut self, watch: &Watch) -> Result<()> {
        self.watcher = watch.listen(&self.project.root)?;
        self.retry_listener = None;
        self.outside.clear();
        self.records = None;
        self.is_lost = false;
        let now = SystemTime::now();
        self.want(None, now, Duration::ZERO);
        self.fire(Trigger::Change, now, Duration::ZERO);
        self.cleanup.rescan(&self.project.root, now)
    }

    fn is_running(&self) -> bool {
        self.cleanup.running.is_some() || self.wanted.values().any(|pending| pending.running)
    }

    fn intact(&self) -> bool {
        !self.is_lost
            && self.retry_listener.is_none()
            && !self.looking
            && self.said.is_empty()
            && ids(&self.project).is_ok_and(|ids| ids == self.ids)
            && self
                .outside
                .iter()
                .all(|(path, outside)| outside.is_watched && file_id(path).is_ok_and(|id| id == outside.id))
    }

    fn complain(&mut self, error: &anyhow::Error) {
        complain(&mut self.said, &self.project.root, error);
    }

    /// Notes a trigger that has a use here.
    fn want(&mut self, round: Round, now: SystemTime, wait: Duration) {
        // Without a layer for it, a checkout still has to put back what the other branch replaced.
        let has_use = match &round {
            None | Some((Trigger::Git(GitEvent::Checkout), None)) if self.project.shared.is_dir() => true,
            None => false,
            Some(round) => self.clocks.contains_key(round),
        };
        if has_use {
            self.wake.wait = Duration::ZERO;
            let pending = self.wanted.entry(round).or_default();
            pending.quiet = Some(Timer { since: now, wait });
            pending.latest.get_or_insert(Timer { since: now, wait: wait.saturating_mul(5) });
            // What is new has not failed yet. Events during a round can be its own.
            if !pending.running {
                pending.retry = Duration::ZERO;
            }
        }
    }

    /// The same for every remote.
    fn fire(&mut self, trigger: Trigger, now: SystemTime, wait: Duration) {
        if let Trigger::Git(event) = trigger {
            self.cleanup.fire(&crate::cleanup::Event::Git(event), now);
        }
        self.want(Some((trigger, None)), now, wait);
        let named = self.clocks.keys().filter(|(fired, key)| *fired == trigger && key.is_some());
        for round in named.cloned().collect::<Vec<_>>() {
            self.want(Some(round), now, wait);
        }
    }

    fn records(&mut self) -> &mut Records {
        self.records.get_or_insert_with(|| Records::read(&self.project).unwrap_or_default())
    }

    /// Starts what is due, and returns how long nothing else will be.
    fn advance(&mut self, watch: &Watch, now: SystemTime) -> Duration {
        if self.stale {
            self.refresh(watch, now);
        }
        if let Some((_, folders)) = self.appeared.take_if(|(timer, _)| timer.is_over(now))
            && folders
                .iter()
                .filter(|dir| !dir.ancestors().skip(1).any(|parent| folders.contains(parent)))
                .any(|folder| self.holds_overlay(folder))
        {
            self.want(None, now, Duration::ZERO);
        }
        let cleanup = self.clean_due(watch, now);
        self.note_edits(now);
        let due = self.clocks.iter().filter(|(_, clock)| clock.is_some_and(|timer| timer.is_over(now)));
        for round in due.map(|(key, _)| Some(key.clone())).collect::<Vec<_>>() {
            if !self.wanted.contains_key(&round) {
                self.want(round, now, Duration::ZERO);
            }
        }
        loop {
            // Saving is short and goes first. Another round would only wait for the same lock.
            let is_saving = self.wanted.get(&None).is_some_and(|pending| pending.running);
            let waiting = self.wanted.iter().filter(|_| !is_saving);
            let next = waiting.filter_map(|(round, pending)| Some((pending.left(now)?, round.clone()))).min();
            match next {
                Some((Duration::ZERO, round)) => self.start(watch, round, now),
                next => {
                    let is_idle = |round: &(Trigger, RemoteKey)| !self.wanted.contains_key(&Some(round.clone()));
                    let idle = self.clocks.iter().filter(|(round, _)| is_idle(round));
                    let look = self.appeared.as_ref().map(|(timer, _)| *timer);
                    let timers = idle.filter_map(|(_, clock)| *clock).chain(look).map(|timer| timer.left(now));
                    return timers.chain(cleanup).chain(next.map(|(left, _)| left)).min().unwrap_or(RECHECK);
                }
            }
        }
    }

    /// An edit fires `change` once it is saved, whoever saved it.
    fn note_edits(&mut self, now: SystemTime) {
        if self.push.is_empty() || self.records().noted {
            return;
        }
        self.records().noted = true;
        for (remote, layers) in self.push.clone() {
            let round = Some((Trigger::Change, remote.clone()));
            if self.wanted.get(&round).is_some_and(|pending| pending.running) {
                continue;
            }
            let mut edits = self.records().edits.clone();
            edits.retain(|(holder, _), _| layers.iter().any(|layer| holder.is_of(layer)));
            let before = self.edits.get(&remote);
            if edits.iter().any(|(path, edit)| before.and_then(|before| before.get(path)) != Some(edit)) {
                self.want(round, now, Duration::ZERO);
            }
            self.edits.insert(remote, edits);
        }
    }

    fn start(&mut self, watch: &Watch, round: Round, now: SystemTime) {
        let Some(pending) = self.wanted.get_mut(&round) else { return };
        *pending = Pending { running: true, retry: pending.retry, ..Pending::default() };
        if let Some(Some(clock)) = round.as_ref().and_then(|round| self.clocks.get_mut(round)) {
            clock.since = now;
        }
        let (root, set, isolate) = (self.project.root.clone(), watch.cli.set.clone(), watch.isolate);
        let (sender, children) = (watch.sender.clone(), watch.children.clone());
        std::thread::spawn(move || {
            let (trigger, via) =
                round.clone().map_or((None, Via::All), |(trigger, key)| (Some(trigger), Via::One(key)));
            let due = Due::Fired(trigger.into_iter().collect());
            let run = || {
                if isolate {
                    sync_apart(&children, &root, &set, trigger, &via)
                } else {
                    sync(&root, &set, &due, &via, now)
                }
            };
            let result = speaking_for(&root, || catch_unwind(AssertUnwindSafe(run)));
            let result = result.unwrap_or_else(|_| Err(anyhow!("the round broke off")));
            let _ = sender.send(Message::Done(root, round, result));
        });
    }

    fn finish(&mut self, round: &Round, result: Result<Vec<String>>, now: SystemTime) {
        self.wake.wait = Duration::ZERO;
        self.records = None;
        let Some(pending) = self.wanted.get_mut(round) else { return };
        pending.running = false;
        let result = result.map(|notices| {
            let notices: BTreeSet<_> = notices.into_iter().collect();
            let new = notices.difference(&self.notices);
            speaking_for(&self.project.root, || new.for_each(|notice| eprintln!("{notice}")));
            self.notices = notices;
        });
        match result {
            Ok(()) => {
                if pending.quiet.is_none() {
                    self.wanted.remove(round);
                } else {
                    pending.retry = Duration::ZERO;
                }
                // What came from one remote is a change for the others.
                if self.push.keys().any(Option::is_some) && round.as_ref().is_some_and(|(by, _)| *by != Trigger::Change)
                {
                    self.fire(Trigger::Change, now, Duration::ZERO);
                }
            }
            Err(error) => {
                // A clash can wait for days, and the clock of the trigger goes on.
                let clock = round.as_ref().and_then(|round| *self.clocks.get(round)?);
                let clock = clock.map_or(LAST_RETRY, |clock| clock.wait);
                pending.retry = (pending.retry * 2).max(FIRST_RETRY).min(clock.min(LAST_RETRY));
                // A round that git undid has raised events of its own, and they would repeat it at once.
                if round.is_some() || pending.quiet.is_none() {
                    pending.quiet = Some(Timer { since: now, wait: pending.retry });
                    pending.latest = None;
                }
                self.complain(&error);
            }
        }
        if self.wanted.is_empty() {
            self.said.clear();
        }
    }

    fn check_notice(&mut self, now: SystemTime) {
        // The detached commit hook writes the timestamp. Permission changes also raise events on Windows.
        if let Ok(stamp) = self.lock.metadata().and_then(|meta| meta.modified())
            && stamp != self.notice
        {
            self.notice = stamp;
            self.fire(Trigger::Git(GitEvent::Commit), now, Duration::ZERO);
        }
    }

    fn see(&mut self, watch: &Watch, event: notify::Result<Event>, now: SystemTime) {
        self.wake.wait = Duration::ZERO;
        let event = match event {
            Ok(event) => event,
            Err(error) => {
                self.retry_listener.get_or_insert(Timer { since: now, wait: LOOK });
                return self.complain(&error.into());
            }
        };
        self.is_lost |= event.need_rescan();
        for path in &event.paths {
            if *path == self.project.watched() {
                self.check_notice(now);
                continue;
            }
            // A folder that comes back is another one and has to be watched anew.
            let is_gone = matches!(event.kind, EventKind::Remove(_) | EventKind::Modify(ModifyKind::Name(_)))
                && self.outside.remove(path).is_some();
            if is_gone || self.is_setting(path) {
                self.stale = true;
                continue;
            }
            if *path == self.project.own.join("state.json") {
                self.records = None;
                continue;
            }
            // An edit through a link is in its layer at once, and there is nothing to save.
            if self.records().links.contains(path) || self.sources.iter().any(|source| below(source, path).is_some()) {
                self.fire(Trigger::Change, now, watch.debounce);
            }
            if below(&self.project.own.join("working"), path).is_some() {
                self.want(None, now, watch.debounce);
            }
            let Some(name) = below(&self.project.root, path) else { continue };
            if self.stale {
                self.refresh(watch, now);
            }
            if let Err(error) = self.cleanup.see(&self.project.root, &name, now, watch.debounce) {
                self.complain(&error);
            }
            if self.is_overlay(&name) {
                self.want(None, now, watch.debounce);
            } else if !matches!(event.kind, EventKind::Create(CreateKind::File))
                && matches!(event.kind, EventKind::Create(_) | EventKind::Modify(ModifyKind::Name(_)))
                && path.symlink_metadata().is_ok_and(|meta| meta.is_dir())
            {
                let look = Timer { since: now, wait: watch.debounce };
                self.appeared.get_or_insert_with(|| (look, BTreeSet::new())).1.insert(path.clone());
            }
        }
    }

    /// Settings of the project and the branch, which can choose the place of a layer.
    fn is_setting(&self, path: &Path) -> bool {
        let Project { shared, git_dir, common_dir, .. } = &self.project;
        let is_ref = |dir: &PathBuf| {
            path.strip_prefix(dir).is_ok_and(|name| {
                matches!(name.to_str(), Some("HEAD" | "config" | "config.worktree" | "packed-refs"))
                    || name.starts_with("reftable")
                    || self.head.branch.as_ref().is_some_and(|branch| Path::new(branch).starts_with(name))
            })
        };
        *path == shared.join("config.toml")
            || path.starts_with(shared.join("accepted"))
            || [git_dir, common_dir].into_iter().any(is_ref)
    }

    /// Whether an edit at a path can be one for the overlay.
    fn is_overlay(&mut self, path: &RelPath) -> bool {
        let placed = &self.records().placed;
        let is_placed = path.is_within(|name| placed.contains(name));
        !self.plan.is_generated(path)
            && (is_placed
                || path.as_str() == CONFIG
                // It can show a hidden file to git, which needs a filter then.
                || path.as_path().ends_with(".gitignore")
                || matches!(self.plan.rules.for_path(path), Some((_, Rule::On(_)))))
    }

    fn holds_overlay(&mut self, folder: &Path) -> bool {
        let entries = WalkDir::new(folder)
            .follow_root_links(false)
            .into_iter()
            .filter_entry(|entry| entry.file_name() != ".git")
            .flatten();
        let root = self.project.root.clone();
        entries.filter_map(|entry| below(&root, entry.path())).any(|path| self.is_overlay(&path))
    }

    /// Reads settings and HEAD.
    fn refresh(&mut self, watch: &Watch, now: SystemTime) {
        self.stale = false;
        if let Err(error) = self.read_settings(watch, now) {
            self.complain(&error);
        }
        // A linked worktree's hook can run before we finish watching its external Git directory.
        self.check_notice(now);
        let before = std::mem::replace(&mut self.head, Head::read(&watch.git, &self.project));
        // A commit can be on a branch that was left since.
        let tip = match before.branch.as_deref() {
            Some(left) if self.head.branch.as_deref() != Some(left) => Head::commit(&watch.git, &self.project, left),
            Some(_) => self.head.commit.clone(),
            None => None,
        };
        let has_commit = tip.is_some() && tip != before.commit;
        let has_moved = (&before.branch, before.modified) != (&self.head.branch, self.head.modified)
            || self.head.branch.is_none() && before.commit != self.head.commit;
        for (event, is_true) in [(GitEvent::Commit, has_commit), (GitEvent::Checkout, has_moved)] {
            if is_true {
                self.fire(Trigger::Git(event), now, Duration::ZERO);
            }
        }
    }

    fn read_settings(&mut self, watch: &Watch, now: SystemTime) -> Result<()> {
        let mut loaded = Loaded::new(&Places::of(&self.project)?, &watch.cli.set)?;
        if let Err(error) = self.cleanup.load(&loaded.config.cleanup, &self.project.root, now) {
            self.complain(&error);
        }
        // A plan without layers has no file for such a rule, and none of its paths is edited.
        let own = Some(GeneratorSpec::Template(TemplateRef::Own(true)));
        loaded.config.paths.retain(|_, rule| !matches!(rule, Rule::On(treatment) if treatment.generator == own));
        self.plan = plan::resolve(&[], &loaded.config.paths, &loaded.config.provider, &Tracked::default())?;

        let engine = Engine::new(&self.project.names(&watch.git)?, &loaded.config.env);
        let has_change = |layer: &Layer| layer.triggers().any(|(_, _, trigger)| *trigger == Trigger::Change);
        let changing = loaded.layers().filter(|(_, layer)| has_change(layer));
        self.sources.clear();
        self.looking = false;
        let mut asks = false;
        for (_, layer) in changing {
            let (folder, remote) = locate(&watch.git, &self.project, &engine, layer);
            asks |= remote;
            if let Some(folder) = folder {
                if folder.is_dir() {
                    self.sources.insert(folder);
                } else {
                    self.looking = true;
                }
            }
        }
        let old_push = std::mem::take(&mut self.push);
        let has_missed = self.follow();
        asks |= self.sources.iter().any(|source| self.outside.get(source).is_some_and(|there| !there.is_watched));

        let before = std::mem::take(&mut self.clocks);
        for (name, layer) in loaded.layers() {
            // A fallback is used in the rounds of those that cannot be reached.
            for (key, flow, trigger) in layer.triggers().filter(|(key, ..)| !layer.is_fallback(key)) {
                let wait = match trigger {
                    Trigger::Git(_) => None,
                    Trigger::Change => (asks || key.is_some()).then_some(ASK),
                    Trigger::Every(interval) => Some(*interval),
                };
                if (flow, trigger) == (Flow::Push, &Trigger::Change) {
                    self.push.entry(key.clone()).or_default().insert(name.clone());
                }
                let round = (*trigger, key);
                let since = before.get(&round).copied().flatten().map_or(now, |clock| clock.since);
                self.clocks.insert(round, wait.map(|wait| Timer { since, wait }));
            }
        }
        if self.push != old_push
            && let Some(records) = &mut self.records
        {
            records.noted = false;
        }
        // What happened before a trigger was known or a folder was watched is still to be sent and fetched.
        for round in self.clocks.keys().cloned().collect::<Vec<_>>() {
            let is_new = !before.contains_key(&round) && !matches!(round.0, Trigger::Git(_));
            if is_new || has_missed && round.0 == Trigger::Change {
                self.want(Some(round), now, Duration::ZERO);
            }
        }
        Ok(())
    }

    /// Watches the folders that matter now and no others. Returns whether there are new ones.
    fn follow(&mut self) -> bool {
        let Project { root, git_dir, common_dir, shared, .. } = &self.project;
        let mut folders: BTreeSet<_> = self.sources.iter().filter(|path| !path.starts_with(root)).cloned().collect();
        // Watching the linked worktree's Git directory also covers its private working files.
        if !git_dir.starts_with(root) {
            folders.extend(
                [git_dir.clone(), common_dir.join("refs"), shared.clone()].into_iter().filter(|dir| dir.is_dir()),
            );
        }
        self.outside.retain(|folder, there| {
            let is_kept = folders.contains(folder) && file_id(folder).is_ok_and(|id| id == there.id);
            if !is_kept {
                let _ = self.watcher.unwatch(folder);
            }
            is_kept
        });
        folders.retain(|folder| !self.outside.contains_key(folder));
        for folder in &folders {
            let Ok(id) = file_id(folder) else { continue };
            let watched = self.watcher.watch(folder, RecursiveMode::Recursive);
            self.outside.insert(folder.clone(), Outside { id, is_watched: watched.is_ok() });
            if let Err(error) = watched {
                self.complain(&error.into());
            }
        }
        !folders.is_empty()
    }
}

/// The same as [`sync`] in a process of its own.
fn sync_apart(
    children: &Children,
    root: &Path,
    set: &[String],
    trigger: Option<Trigger>,
    via: &Via,
) -> Result<Vec<String>> {
    apart(children, root, set, |command| {
        command.arg("sync").arg("--on").args(trigger.map(|trigger| trigger.to_string()));
        if let Via::One(key) = via {
            command.arg(format!("--remote={}", key.as_ref().map_or("", RemoteName::as_str)));
        }
    })
}

fn apart(children: &Children, root: &Path, set: &[String], args: impl FnOnce(&mut Command)) -> Result<Vec<String>> {
    let mut command = Command::new(files::program()?);
    command.arg("-C").arg(root).args(set.iter().flat_map(|setting| ["-c", setting]));
    args(&mut command);
    command.stdin(Stdio::null()).stdout(Stdio::piped()).stderr(Stdio::piped());
    // The watcher passes a signal of the terminal on, and two of them would break the round off.
    #[cfg(unix)]
    std::os::unix::process::CommandExt::process_group(&mut command, 0);
    let (id, stdout, mut stderr) = {
        let mut children = children.hold();
        may_start()?;
        let mut child = command.spawn()?;
        let pipes = child.stdout.take().zip(child.stderr.take()).context("a round has two outputs")?;
        let id = child.id();
        children.insert(id, child);
        (id, pipes.0, pipes.1)
    };
    let said = std::thread::spawn(move || {
        let mut said = Vec::new();
        std::io::copy(&mut stderr, &mut said).map(|_| said)
    });
    for line in BufReader::new(stdout).split(b'\n').map_while(std::io::Result::ok) {
        println!("{}", String::from_utf8_lossy(&line));
    }
    let said = said.join().map_err(|_| anyhow!("the round broke off"))??;
    let status = children.hold().remove(&id).context("a round ends once")?.wait()?;
    let said = String::from_utf8_lossy(&said);
    ensure!(status.success() || !said.is_empty(), "the round broke off: {status}");
    ensure!(status.success(), "{}", said.trim().trim_start_matches(&format!("folay: {}: ", root.display())));
    Ok(said.lines().map(|line| line.trim_start_matches("folay: ").to_owned()).collect())
}

/// The folder of a layer on this machine, and whether folay has to ask for news, which raise no file event.
fn locate(git: &Git, project: &Project, engine: &Engine, layer: &Layer) -> (Option<PathBuf>, bool) {
    // A place that takes a provider to find is not looked up here.
    let Ok((from, dir)) = source::location(engine, layer) else { return (None, true) };
    let path = if source::is_url(&from) { None } else { files::expand_tilde(&project.root, &from).ok() };
    let Some(path) = path else { return (None, true) };
    let is_checkout = path.join(".git").exists();
    if !is_checkout && path.join("objects").is_dir() && path.join("HEAD").is_file() {
        return (None, true);
    }
    let has_remote =
        || git.ask(&Repo::at(&path), &["remote"]).is_ok_and(|names| names.is_some_and(|names| !names.is_empty()));
    let asks = layer.upstream.is_some() || is_checkout && has_remote();
    let folder = dir.map_or_else(|| path.clone(), |dir| dir.join_to(&path));
    (Some(fs::canonicalize(&folder).map_or(folder, |folder| files::strip_verbatim(&folder))), asks)
}

/// Reports changes of files below a folder, and not that somebody read them or changed their permissions.
fn listen(
    folder: &Path,
    mode: RecursiveMode,
    send: impl Fn(notify::Result<Event>) + Send + Clone + 'static,
) -> notify::Result<Box<dyn Watcher>> {
    let forward = move |event: notify::Result<Event>| {
        // Polling knows a write by its time.
        let is_change = event.as_ref().map_or(true, |event| match event.kind {
            EventKind::Modify(ModifyKind::Metadata(kind)) => {
                kind == MetadataKind::WriteTime || event.paths.iter().any(|path| path.ends_with("folay/watched"))
            }
            EventKind::Create(_) | EventKind::Modify(_) | EventKind::Remove(_) => true,
            _ => event.need_rescan(),
        });
        if is_change {
            send(event);
        }
    };
    // Opening subdirectories during recursive registration can itself fill the native event queue.
    let options = notify::Config::default()
        .with_event_kinds(EventKindMask::CORE)
        .with_follow_symlinks(false)
        .with_poll_interval(Duration::from_secs(5));
    let start = |mut watcher: Box<dyn Watcher>| {
        watcher.watch(folder, mode)?;
        Ok(watcher)
    };
    RecommendedWatcher::new(forward.clone(), options.clone()).and_then(|watcher| start(Box::new(watcher))).or_else(
        |error| {
            eprintln!("folay watch: falling back to polling for {}: {error}", folder.display());
            start(Box::new(PollWatcher::new(forward, options)?))
        },
    )
}

/// Edits that their layers do not have yet, by their hash. One without it takes the path out.
type Edits = BTreeMap<(Holder, RelPath), Option<Hash>>;

/// What folay noted about a project.
#[derive(Default)]
struct Records {
    /// Placed files, and links to private working folders.
    placed: BTreeSet<RelPath>,
    /// Both ends of links into layers.
    links: BTreeSet<PathBuf>,
    edits: Edits,
    noted: bool,
}

impl Records {
    fn read(project: &Project) -> Result<Self> {
        // Loading makes the folder, and an overlay that was taken away stays away.
        if !project.own.is_dir() {
            return Ok(Self::default());
        }
        let state = State::load(project)?;
        let mut edits = Edits::new();
        for holder in state.holders() {
            for (path, _) in state.edits(holder) {
                let hash = match state.edited(holder, path)? {
                    Some(Edited::Changed(content)) => Some(content.hash()),
                    _ => None,
                };
                edits.insert((holder.clone(), path.clone()), hash);
            }
        }
        let links = state.placed.iter().filter_map(|(path, placed)| Some((path, placed.link.as_ref()?)));
        let links = links.flat_map(|(path, (_, target))| [path.join_to(&project.root), project.root.join(target)]);
        Ok(Self {
            edits,
            noted: false,
            links: links.collect(),
            placed: state.placed.keys().chain(state.roots.keys()).cloned().collect(),
        })
    }
}

struct Head {
    branch: Option<String>,
    commit: Option<String>,
    // Two checkouts can arrive together, leaving the original branch and commit but a rewritten HEAD.
    modified: Option<SystemTime>,
}

impl Head {
    fn read(git: &Git, project: &Project) -> Self {
        let branch = git.ask(&project.repo(), &["symbolic-ref", "-q", "HEAD"]).ok().flatten();
        Self {
            commit: Self::commit(git, project, branch.as_deref().unwrap_or("HEAD")),
            branch,
            modified: project.git_dir.join("HEAD").metadata().and_then(|meta| meta.modified()).ok(),
        }
    }

    fn commit(git: &Git, project: &Project, name: &str) -> Option<String> {
        git.ask(&project.repo(), &["rev-parse", "-q", "--verify", name]).ok().flatten()
    }
}

/// A path below a folder, unless it is one of git's own.
fn below(folder: &Path, path: &Path) -> Option<RelPath> {
    let name = path.strip_prefix(folder).ok()?;
    if name.starts_with(".git") {
        return None;
    }
    #[cfg(unix)]
    return RelPath::parse(name.to_str()?).ok();
    #[cfg(not(unix))]
    RelPath::parse(&name.to_str()?.replace('\\', "/")).ok()
}

/// A stack in the user config is one for every project.
pub fn overlays(mut found: BTreeMap<PathBuf, Project>, config: &Config) -> BTreeMap<PathBuf, Project> {
    if config.stack.is_empty() && config.cleanup.is_empty() {
        found.retain(|_, project| project.shared.is_dir());
    }
    found
}

/// The projects that `named` stands for: each of them its own folder, a folder to search, or a glob like `~/work/*`.
pub fn find_projects(
    git: &Git,
    base: &Path,
    named: impl IntoIterator<Item = impl AsRef<OsStr>>,
) -> BTreeMap<PathBuf, Project> {
    let mut roots = BTreeMap::new();
    for name in named {
        let Ok(path) = files::expand_tilde(base, &name.as_ref().to_string_lossy()) else { continue };
        if path.is_dir() {
            match Project::lookup(git, &path) {
                Ok(Some(project)) => {
                    roots.insert(project.root.clone(), project);
                }
                Ok(None) => search(git, &path, usize::MAX, |_| true, &mut roots),
                Err(error) => eprintln!("{}: {error:#}", path.display()),
            }
        } else {
            search_glob(git, &path, &mut roots);
        }
    }
    roots
}

/// Goes no deeper than the glob can match.
fn search_glob(git: &Git, path: &Path, roots: &mut BTreeMap<PathBuf, Project>) {
    let text = path.to_string_lossy().replace('\\', "/");
    let start = text.find(['*', '?', '[']).and_then(|at| text.get(..at)?.rfind('/'));
    let Some((folder, rest)) = start.and_then(|at| text.split_at_checked(at + 1)) else { return };
    let Ok(glob) = GlobBuilder::new(&text).literal_separator(true).build() else { return };
    let glob = glob.compile_matcher();
    let depth = if rest.contains("**") { usize::MAX } else { rest.split('/').count() };
    search(git, Path::new(folder), depth, |path| glob.is_match(path.to_string_lossy().replace('\\', "/")), roots);
}

/// Finds repositories and does not look into them.
fn search(
    git: &Git,
    folder: &Path,
    depth: usize,
    is_named: impl Fn(&Path) -> bool,
    roots: &mut BTreeMap<PathBuf, Project>,
) {
    let mut entries = WalkDir::new(folder).min_depth(1).max_depth(depth).into_iter();
    while let Some(entry) = entries.next() {
        let Ok(entry) = entry else { continue };
        if entry.file_type().is_dir() && entry.path().join(".git").exists() {
            entries.skip_current_dir();
            if is_named(entry.path())
                && let Ok(project) = Project::find(git, entry.path())
            {
                roots.insert(project.root.clone(), project);
            }
        }
    }
}

#[cfg(test)]
mod tests {
    use clap::Parser;
    use notify::event::Flag;

    use super::*;

    fn project(git: &Git, folder: &Path) -> Project {
        git.run(&Repo::at(folder), &["init", "-q"]).unwrap();
        fs::create_dir(folder.join(".git/folay")).unwrap();
        Project::find(git, folder).unwrap()
    }

    fn watch(cli: &Cli, sender: Sender<Message>) -> Watch<'_> {
        let (git, children) = (Git::find().unwrap(), Children::default());
        Watch { cli, git, debounce: Duration::ZERO, isolate: false, children, sender }
    }

    #[test]
    fn only_an_intact_list_of_explicit_projects_can_skip_discovery() {
        let (folder, cli) = (tempfile::tempdir().unwrap(), Cli::parse_from(["folay", "watch"]));
        let mut watch = watch(&cli, mpsc::channel().0);
        let project = project(&watch.git, folder.path());
        let root = project.root.clone();
        let mut watched = Watched::new(&watch, project).unwrap();
        assert!(watch.find(std::slice::from_ref(&root), true).unwrap().1);
        assert!(!watch.find(&[root.clone(), root.join("absent")], true).unwrap().1);
        assert!(watched.intact());
        watched.wake.wait = RECHECK;
        let now = SystemTime::now();
        watched.want(None, now, Duration::ZERO);
        assert!(watched.wake.is_over(now));
        watched.see(&watch, Ok(Event::new(EventKind::Other).set_flag(Flag::Rescan)), now);
        assert!(!watched.intact());
    }

    #[test]
    fn only_the_current_branch_and_an_actual_switch_wake_git_triggers() {
        let (folder, cli) = (tempfile::tempdir().unwrap(), Cli::parse_from(["folay", "watch"]));
        let watch = watch(&cli, mpsc::channel().0);
        let project = project(&watch.git, folder.path());
        let git_dir = project.git_dir.clone();
        let watched = Watched::new(&watch, project).unwrap();
        assert!(watched.is_setting(&git_dir.join("HEAD")));
        assert!(watched.is_setting(&git_dir.join(watched.head.branch.as_ref().unwrap())));
        assert!(!watched.is_setting(&git_dir.join("refs/remotes/origin/main")));
    }

    #[test]
    fn all_folders_are_watched_again_after_events_were_lost() {
        let (folder, cli) = (tempfile::tempdir().unwrap(), Cli::parse_from(["folay", "watch"]));
        let (sender, receiver) = mpsc::channel();
        let watch = watch(&cli, sender);
        let project = project(&watch.git, folder.path());
        let (root, found) = (project.root.clone(), BTreeMap::from([(project.root.clone(), project)]));
        let (mut projects, mut said) = (BTreeMap::new(), BTreeSet::new());
        watch.follow(&found, &mut projects, &mut said);
        let watched = projects.get_mut(&root).unwrap();
        let change = (Trigger::Change, None);
        watched.clocks.insert(change.clone(), None);
        watched.wanted.get_mut(&None).unwrap().running = true;
        watched.cleanup.running = Some("daily".to_owned());
        let error = notify::Error::io(std::io::ErrorKind::PermissionDenied.into()).add_path(root.join("private"));
        watched.see(&watch, Err(error), SystemTime::now());
        assert!(!watched.is_lost && watched.retry_listener.is_some());
        // Stands for a folder that nobody heard of.
        watched.watcher.unwatch(&root).unwrap();
        watched.see(&watch, Ok(Event::new(EventKind::Other).set_flag(Flag::Rescan)), SystemTime::now());
        watch.follow(&found, &mut projects, &mut said);
        let watched = &projects[&root];
        assert!(!watched.is_lost);
        assert_eq!(watched.cleanup.running.as_deref(), Some("daily"));
        assert!(watched.wanted[&None].running && watched.wanted[&None].quiet.is_some());
        assert!(watched.wanted.contains_key(&Some(change)));
        assert!(watched.retry_listener.is_none());
        while receiver.try_recv().is_ok() {}
        fs::write(root.join("A"), "").unwrap();
        assert!(receiver.recv_timeout(Duration::from_secs(20)).is_ok());
    }

    #[test]
    fn a_commit_between_watching_the_project_and_its_git_directory_is_seen_once() {
        let (folder, cli) = (tempfile::tempdir().unwrap(), Cli::parse_from(["folay", "watch"]));
        let watch = watch(&cli, mpsc::channel().0);
        let root = folder.path().join("app");
        fs::create_dir(&root).unwrap();
        watch.git.run(&Repo::at(&root), &["init", "-q", "--separate-git-dir=../data"]).unwrap();
        let project = Project::find(&watch.git, &root).unwrap();
        let mut watched = Watched::new(&watch, project).unwrap();
        fs::write(
            watched.project.shared.join("config.toml"),
            "stack=['mine']\n[layer.mine]\nfrom='../mine'\npush=['commit']\n",
        )
        .unwrap();
        watched.rescan(&watch).unwrap();
        let now = SystemTime::now();
        watched.lock.set_modified(now - Duration::from_mins(1)).unwrap();
        watched.refresh(&watch, now);
        assert!(watched.outside[&watched.project.git_dir].is_watched);
        let key = Some((Trigger::Git(GitEvent::Commit), None));
        assert!(watched.wanted.remove(&key).is_some());
        watched.refresh(&watch, now);
        assert!(!watched.wanted.contains_key(&key));
    }

    #[test]
    fn a_project_that_another_folay_watches_is_not_listened_to() {
        let (folder, cli) = (tempfile::tempdir().unwrap(), Cli::parse_from(["folay", "watch"]));
        let (sender, receiver) = mpsc::channel();
        let watch = watch(&cli, sender);
        let project = project(&watch.git, folder.path());
        let _lock = project.watch_lock().unwrap().unwrap();
        std::thread::scope(|scope| {
            let attempt = scope.spawn(|| Watched::new(&watch, project.clone()).is_err());
            while !attempt.is_finished() {
                fs::write(folder.path().join("A"), "").unwrap();
                std::thread::sleep(Duration::from_millis(5));
            }
            assert!(attempt.join().unwrap());
        });
        assert!(receiver.try_recv().is_err());
    }

    #[test]
    fn changing_permissions_on_the_watch_lock_does_not_signal_a_commit() {
        let (folder, cli) = (tempfile::tempdir().unwrap(), Cli::parse_from(["folay", "watch"]));
        let watch = watch(&cli, mpsc::channel().0);
        let project = project(&watch.git, folder.path());
        let mut watched = Watched::new(&watch, project).unwrap();
        let event = Event::new(EventKind::Modify(ModifyKind::Any)).add_path(watched.project.watched());
        let key = (Trigger::Git(GitEvent::Commit), None);
        watched.clocks.insert(key.clone(), None);
        let key = Some(key);
        let now = SystemTime::now();
        watched.see(&watch, Ok(event.clone()), now);
        assert!(!watched.wanted.contains_key(&key));
        watched.lock.set_modified(now - Duration::from_mins(1)).unwrap();
        watched.see(&watch, Ok(event.clone()), now);
        assert!(watched.wanted.remove(&key).is_some());
        watched.see(&watch, Ok(event), now);
        assert!(!watched.wanted.contains_key(&key));
    }

    #[test]
    fn a_timer_counts_the_clock_and_ends_if_it_was_set_back() {
        let since = SystemTime::UNIX_EPOCH + Duration::from_hours(1);
        let timer = Timer { since, wait: Duration::from_mins(15) };
        assert_eq!(timer.left(since + Duration::from_mins(5)), Duration::from_mins(10));
        assert!(timer.is_over(since + Duration::from_hours(8)));
        assert!(timer.is_over(since - Duration::from_mins(1)));
    }
}
