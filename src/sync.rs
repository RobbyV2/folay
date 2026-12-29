use std::cell::RefCell;
use std::collections::{BTreeMap, BTreeSet};
use std::path::{Path, PathBuf};
use std::sync::Arc;
use std::sync::atomic::Ordering;
use std::time::SystemTime;

use anyhow::{Result, ensure};

use crate::cli::Cli;
use crate::config::{Layer, LayerName, Loaded, Places, Trigger};
use crate::git::{Git, IS_ENDING};
use crate::project::Project;
use crate::session::{Offer, Session};
use crate::source::{self, Answers, PullMode};
use crate::watch;

/// What a round is for.
pub enum Due {
    Everything,
    /// No layer. Edits are saved and files placed, as after a switch of the branch.
    Files,
    /// The layers that name one of these triggers. Without any, a round saves edits and does nothing else.
    Fired(BTreeSet<Trigger>),
}

/// The layers of a round, lowest first.
#[derive(Default, PartialEq, Eq)]
pub struct Layers {
    pub pull: Vec<LayerName>,
    pub push: Vec<LayerName>,
}

pub fn concerned(loaded: &Loaded, fired: &BTreeSet<Trigger>) -> Layers {
    let naming = |triggers: fn(&Layer) -> &Vec<Trigger>| {
        let is_named = |layer| triggers(layer).iter().any(|trigger| fired.contains(trigger));
        loaded.layers().filter(|(_, layer)| is_named(layer)).map(|(name, _)| name.clone()).collect()
    };
    Layers { pull: naming(|layer| &layer.pull), push: naming(|layer| &layer.push) }
}

thread_local! {
    static SPEAKER: RefCell<Option<PathBuf>> = const { RefCell::new(None) };
}

/// Does `work` for one of several projects or folders, whose name every line of it gets.
pub fn speaking_for<T>(name: &Path, work: impl FnOnce() -> T) -> T {
    let before = SPEAKER.replace(Some(name.to_owned()));
    let result = work();
    SPEAKER.set(before);
    result
}

pub fn with_name(text: &str) -> String {
    SPEAKER.with_borrow(|name| match name {
        Some(name) => text.lines().map(|line| format!("{}: {line}", name.display())).collect::<Vec<_>>().join("\n"),
        None => text.to_owned(),
    })
}

/// The first signal lets the rounds that are running end, and the second one does not. `pass_on` runs after the first.
pub fn end_on_signal(pass_on: impl Fn() + Send + 'static) -> Result<()> {
    ctrlc::set_handler(move || {
        if IS_ENDING.swap(true, Ordering::Relaxed) {
            std::process::exit(1);
        }
        pass_on();
    })?;
    Ok(())
}

/// Nothing starts after the first signal.
pub fn may_start() -> Result<()> {
    ensure!(!IS_ENDING.load(Ordering::Relaxed), "folay was told to end");
    Ok(())
}

/// One round that asks nobody anything: it saves edits, pulls and pushes what is due, and places files. Only the
/// remotes are asked, and that comes before the project is locked.
pub fn sync(folder: &Path, set: &[String], due: &Due, since: SystemTime) -> Result<Vec<String>> {
    may_start()?;
    let git = Arc::new(Git::unattended()?);
    // Broken settings are reported by the session, which can still save edits.
    let asked = ask(&git, folder, set, due, since).unwrap_or_default();
    let mut session = Session::open_at(git, folder, set, false)?;
    session.asked = asked;
    round(session, due)
}

fn ask(git: &Arc<Git>, folder: &Path, set: &[String], due: &Due, since: SystemTime) -> Result<Answers> {
    let fired = match due {
        Due::Everything => None,
        Due::Fired(fired) if !fired.is_empty() => Some(fired),
        _ => return Ok(Answers::new()),
    };
    let project = Project::find(git, folder)?;
    let config = Loaded::new(&Places::of(&project)?, set)?;
    let layers = match fired {
        None => config.order.iter().cloned().collect(),
        Some(fired) => {
            let layers = concerned(&config, fired);
            layers.pull.into_iter().chain(layers.push).collect()
        }
    };
    source::ask(git, &project, &config, &layers, since)
}

/// Returns what the user should know although nothing failed.
fn round(mut session: Session, due: &Due) -> Result<Vec<String>> {
    match due {
        Due::Everything => {
            session.pull(&[], PullMode::Auto)?;
            session.push(&[], None, PullMode::Auto)?;
            session.settle()?;
        }
        Due::Files => session.settle_layers_only()?,
        Due::Fired(fired) => {
            let layers = concerned(&session.config, fired);
            if !layers.pull.is_empty() {
                session.pull(&layers.pull, PullMode::Auto)?;
            }
            if !layers.push.is_empty() {
                session.push(&layers.push, None, PullMode::Auto)?;
            }
            if fired.iter().all(|trigger| *trigger == Trigger::Change) && layers != Layers::default() {
                session.settle_changes()?;
            } else if layers != Layers::default() {
                session.settle()?;
            } else if fired.iter().any(|trigger| matches!(trigger, Trigger::Git(_))) {
                // A branch that gave up a tracked path left a gap. Files that the user deleted stay away otherwise.
                session.settle_layers_only()?;
            }
        }
    }
    let troubles = session.troubles();
    ensure!(troubles.is_empty(), "{}", troubles.join("\n"));
    Ok(session.offers.iter().map(Offer::notice).collect())
}

/// A round, or what it would do.
pub fn run(cli: &Cli, folder: &Path, due: &Due, since: SystemTime) -> Result<()> {
    let notices = if cli.dry_run {
        round(Session::open_at(Arc::new(Git::find()?), folder, &cli.set, true)?, due)
    } else {
        sync(folder, &cli.set, due, since)
    };
    notices?.iter().for_each(|notice| eprintln!("folay: {notice}"));
    Ok(())
}

/// `folay sync`. A project that fails does not stop the others.
pub fn sync_all(cli: &Cli, paths: &[PathBuf], due: &Due) -> Result<()> {
    let since = SystemTime::now();
    end_on_signal(|| ())?;
    let git = Git::find()?;
    let found = |roots: BTreeMap<_, _>| -> Result<_> {
        ensure!(!roots.is_empty(), "no project found. Name one, or list `projects` in the user config");
        Ok(roots)
    };
    let roots = match Project::find(&git, &cli.folder) {
        Ok(project) if paths.is_empty() => BTreeMap::from([(project.root.clone(), project)]),
        _ if paths.is_empty() => {
            let config = Places::user_config(&cli.set)?;
            let named = found(watch::find_projects(&git, &cli.folder, &config.projects))?;
            watch::overlays(named, &config)
        }
        _ => found(watch::find_projects(&git, &cli.folder, paths))?,
    };
    let sync = |root: &Path| {
        let work = || run(cli, root, due, since);
        if roots.len() > 1 { speaking_for(root, work) } else { work() }
    };
    let failed = roots.keys().filter_map(|root| Some((root, sync(root).err()?)));
    let failed: Vec<_> = failed.map(|(root, error)| format!("{}: {error:#}", root.display())).collect();
    ensure!(failed.is_empty(), "{}", failed.join("\n"));
    Ok(())
}
