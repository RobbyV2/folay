pub mod command;
mod folder;
mod history;
mod inplace;
mod maintenance;
mod tree;

use std::collections::{BTreeMap, BTreeSet};
use std::path::{Path, PathBuf};
use std::sync::Arc;
use std::time::SystemTime;

use anyhow::{Context, Result, bail, ensure};

use crate::access::Access;
use crate::config::{self, Conflict, Flow, Layer, LayerName, Loaded, Place, RemoteKey};
use crate::files::{Content, Files, Hash};
use crate::git::{Git, Repo};
use crate::path::RelPath;
use crate::plan::Link;
use crate::project::Project;
use crate::state::{Edited, Holder};
use crate::sync::Chosen;
use crate::template::Engine;
use folder::Folder;
pub use history::{
    Answered, ConflictRules, History, HistoryLock, Kind, PullMode, Pushed, Remote, Step, UpstreamFork, Waits, Way,
};
use history::{AsideTarget, Origin};
use inplace::Inplace;
pub use maintenance::Maintenance;
use tree::Tree;

/// Edited paths of a layer.
pub type Edits = [(RelPath, Edited)];
/// The edits that a source did not take, and why.
pub type Failed = BTreeMap<RelPath, anyhow::Error>;

/// Where the files of a layer are kept.
pub trait Source: Send + Sync {
    /// Gets the source ready. For a clone, `to` is its final location or a temporary one during the first download.
    fn prepare(&self, to: Option<&Path>) -> Result<()>;

    /// Whether the layer's folder exists. One that never did is an empty layer.
    fn is_there(&self) -> bool {
        true
    }

    fn files(&self) -> Result<BTreeSet<RelPath>>;

    fn read(&self, path: &RelPath) -> Result<Option<Content>>;

    /// Whether [`Source::read`] can find a link where git wrote a text file.
    fn has_stand_in(&self, _: &RelPath) -> Result<bool> {
        Ok(false)
    }

    /// The folder with the layer's files. `None` if it has none outside the project.
    fn root(&self) -> Option<&Path> {
        None
    }

    /// Says which paths the source supplies to the project now.
    fn supply(&self, _: &BTreeSet<RelPath>) -> Result<()> {
        Ok(())
    }

    /// Whether git merged this path in the project working tree.
    fn supplied(&self, _: &RelPath) -> bool {
        false
    }

    /// Writes edits into the source, if it has files of its own, in the place of what was `seen` there. It has them from
    /// then on.
    fn take(&self, _: &Edits, _seen: &[Option<Hash>]) -> Result<Failed> {
        Ok(Failed::new())
    }

    /// Commits what was taken, and `edits`. `chosen` is what the user picked for it.
    fn push(
        &self,
        _: &Edits,
        _message: Option<&str>,
        _trailers: &[String],
        _chosen: &mut Option<BTreeSet<RelPath>>,
    ) -> Result<Pushed> {
        Ok(Pushed::Nothing)
    }

    /// Puts what the user had picked back into git's index.
    fn stage(&self, _: &Edits, _chosen: Option<&BTreeSet<RelPath>>) -> Result<()> {
        Ok(())
    }

    fn history(&self) -> Option<&History> {
        None
    }
}

/// Stands in for a source that cannot be used at the moment. It has the paths it is known to have had and no content.
struct Absent;

impl Source for Absent {
    fn prepare(&self, _: Option<&Path>) -> Result<()> {
        Ok(())
    }

    fn files(&self) -> Result<BTreeSet<RelPath>> {
        Ok(BTreeSet::new())
    }

    fn read(&self, _: &RelPath) -> Result<Option<Content>> {
        Ok(None)
    }
}

/// A layer of the stack.
pub struct Opened {
    pub holder: Holder,
    pub source: Arc<dyn Source>,
    pub files: BTreeSet<RelPath>,
    /// The folder of [`Source::root`], once it is there.
    disk: Option<Files>,
    pub place: Place,
    pub access: Access,
    pub has_upstream: bool,
    pub write: bool,
    pub conflict: Conflict,
    /// Why the source cannot be used. What it placed stays, and edits are kept for it.
    pub problem: Option<String>,
}

impl Opened {
    fn new(holder: Holder, layer: &Layer, source: Arc<dyn Source>, place: Place) -> Self {
        let default = if source.history().is_some() { Conflict::Merge } else { Conflict::Theirs };
        Self {
            holder,
            source,
            files: BTreeSet::new(),
            disk: None,
            place,
            access: layer.access.clone().unwrap_or_default(),
            has_upstream: layer.upstream.is_some(),
            write: layer.write,
            conflict: layer.conflict.unwrap_or(default),
            problem: None,
        }
    }

    /// Losing the source must never change where the layer's edits go.
    pub fn without_source(holder: Holder, layer: Option<&Layer>, files: BTreeSet<RelPath>, problem: String) -> Self {
        let place = layer.and_then(|l| l.place).unwrap_or(Place::Copy);
        Self {
            files,
            problem: Some(problem),
            ..Self::new(holder, layer.unwrap_or(&Layer::default()), Arc::new(Absent), place)
        }
    }

    /// Lists the files, after the source is prepared.
    pub fn list(&mut self) -> Result<()> {
        self.files = self.source.files()?;
        let root = self.source.root().filter(|root| root.is_dir());
        self.disk = root.map(|root| Files::open_below(root, root, false)).transpose()?;
        Ok(())
    }

    /// The hash of what [`Source::read`] finds. A file that has not changed since `known` is not read.
    pub fn hash_of(&self, path: &RelPath, known: Option<&Hash>) -> Result<Option<Hash>> {
        if let Some(disk) = &self.disk
            && !self.source.has_stand_in(path)?
            && let Some(hash) = disk.hash_of(path, known)?
            && !hash.is_link()
        {
            return Ok(Some(hash));
        }
        // The source refuses links that lead out of it.
        Ok(self.source.read(path)?.as_ref().map(Content::hash))
    }

    /// The file that a link in the project shows.
    pub fn on_disk(&self, path: &RelPath) -> Option<PathBuf> {
        self.source.root().map(|root| path.join_to(root))
    }

    /// Paths that a push would send, apart from edits that were not taken.
    pub fn waiting(&self) -> Result<BTreeSet<RelPath>> {
        self.source.history().map_or(Ok(BTreeSet::new()), History::waiting)
    }

    /// Paths that changed on both sides and wait for the user.
    pub fn clashes(&self) -> Result<BTreeSet<RelPath>> {
        self.source.history().map_or(Ok(BTreeSet::new()), History::clashes)
    }

    /// Paths of which others have a version.
    pub fn published(&self) -> Result<BTreeSet<RelPath>> {
        self.source.history().map_or_else(|| Ok(self.files.clone()), History::published)
    }

    /// Whether folay's own data of the layer holds work that is nowhere else.
    pub fn has_unsent(&self) -> Result<bool> {
        self.source.history().map_or(Ok(false), History::has_unsent)
    }

    /// The repository, and the folder in it that is the layer. That is `None` if the layer is in place.
    pub fn repository(&self) -> Option<(&Repo, Option<PathBuf>)> {
        self.source.history().map(|history| (&history.repo, history.folder()))
    }
}

/// Watching and opening a layer must agree on the same project-specific subdirectory.
pub fn location(engine: &Engine, layer: &Layer) -> Result<(String, Option<RelPath>)> {
    let from = layer.from.as_deref().context("no config says where it is from")?;
    let dir = field(engine, layer.dir.as_deref())?.map(|dir| RelPath::parse(dir.trim_end_matches('/'))).transpose()?;
    let from = engine.render(from, None, None)?;
    ensure!(!from.is_empty(), "the layer source resolved to an empty path");
    Ok((from, dir))
}

fn field(engine: &Engine, value: Option<&str>) -> Result<Option<String>> {
    Ok(value.map(|text| engine.render(text, None, None)).transpose()?.filter(|s| !s.is_empty()))
}

pub fn open(
    git: &Arc<Git>,
    project: &Project,
    engine: &Engine,
    all_layers: &BTreeMap<LayerName, Layer>,
    name: &LayerName,
    layer: &Layer,
    can_link: bool,
) -> Result<Opened> {
    let (from, dir) = location(engine, layer)?;
    let at = field(engine, layer.r#ref.as_deref())?;
    let mut location = format!("{from}\n{at:?}\n{:?}", dir.as_ref().map(RelPath::as_str));
    let upstream_fork = resolve_upstream(project, engine, all_layers, layer.upstream.as_deref())?;
    let repo = |work_tree, git_dir| -> Result<Repo> {
        let render = |value: &str| engine.render(value, None, None);
        let mut options = Vec::new();
        for (key, values) in &layer.git {
            for value in values.as_slice() {
                options.push((key.clone(), render(value)?));
            }
        }
        let env = layer.env.iter().map(|(key, value)| Ok((key.clone(), render(value)?)));
        Ok(Repo { work_tree, git_dir, options, env: env.collect::<Result<_>>()?, ..Repo::default() })
    };
    let remotes = remotes(project, engine, layer)?;
    let data = project.layer(name);
    let aside = AsideTarget { own: project.own.clone(), root: project.root.clone(), layer: name.as_str().to_owned() };

    let path = if is_url(&from) { None } else { Some(crate::files::expand_tilde(&project.root, &from)?) };
    // Only git layers have remotes, and one that has a clone of this path can go on with the others.
    let is_away = |path: &Path| !layer.remotes.is_empty() && !path.exists();
    if let Some(path) = path.as_deref().filter(|path| is_away(path)) {
        let config = [".git/config", "config"].map(|name| data.join(name)).into_iter().find(|file| file.is_file());
        let config = config.map(|file| file.display().to_string());
        let ask = |file: &String| git.ask(&project.repo(), &["config", "--file", file, "--get", "folay.address"]);
        let address = config.as_ref().map(ask).transpose()?.flatten();
        ensure!(address.is_some_and(|address| Path::new(&address) == path), "{} is not there", path.display());
    }
    let source: Arc<dyn Source> = match path {
        Some(path) if path.join(".git").try_exists()? => {
            ensure!(at.is_none(), "it is a checkout you have, and `ref` cannot choose its branch");
            let repo = repo(path, None)?;
            let tree = Tree::new(git.clone(), repo, dir, None, upstream_fork, remotes, aside);
            location.push('\n');
            location.push_str(&tree.branch()?);
            Arc::new(tree)
        }
        Some(path) if !is_away(&path) && (!path.join("objects").is_dir() || !path.join("HEAD").is_file()) => {
            ensure!(upstream_fork.is_none(), "`upstream` applies only to git layers");
            ensure!(layer.remotes.is_empty(), "`remotes` applies only to git layers");
            Arc::new(Folder::new(path, dir.as_ref()))
        }
        path => {
            let address = path.map_or(from, |path| path.display().to_string());
            let origin = Origin { address, at };
            if dir.is_none() && matches!(layer.place, None | Some(Place::Inplace)) {
                Arc::new(Inplace::new(
                    git.clone(),
                    repo(project.root.clone(), Some(data))?,
                    origin,
                    upstream_fork,
                    remotes,
                    aside,
                ))
            } else {
                Arc::new(Tree::new(git.clone(), repo(data, None)?, dir, Some(origin), upstream_fork, remotes, aside))
            }
        }
    };
    let in_place = source.history().is_some_and(|history| history.folder().is_none());
    let inherit = layer.access.as_ref().is_none_or(Access::is_inherit);
    if !inherit && matches!(layer.place, Some(Place::Symlink | Place::Hardlink)) {
        bail!("`access` does not apply to links");
    }
    let place = match layer.place {
        _ if in_place => Place::Inplace,
        None if !inherit || !can_link => Place::Copy,
        None => Place::Symlink,
        Some(Place::Inplace) => bail!("it cannot be inplace: that takes a git address and no `dir`"),
        Some(place) => place,
    };
    Ok(Opened::new(Holder::new(name, &location), layer, source, place))
}

/// How it went to ask a remote of a layer, and to send it what others have.
pub type Answers = BTreeMap<(LayerName, Remote), [Result<(), String>; 2]>;

/// Asks the remotes of these layers, all at the same time, before a session needs the answers. A layer without a
/// repository yet, or with a place that only a session can work out, is left to the session.
pub fn ask(
    git: &Arc<Git>,
    project: &Project,
    config: &Loaded,
    pull: &Chosen,
    push: &Chosen,
    since: SystemTime,
) -> Result<Answers> {
    let engine = Engine::new(&project.names(git)?, &config.config.env);
    let layers = &config.config.layer;
    let names: BTreeSet<_> = pull.keys().chain(push.keys()).collect();
    let opened: Vec<_> = names
        .into_iter()
        .filter_map(|name| Some((name, open(git, project, &engine, layers, name, layers.get(name)?, true).ok()?)))
        .filter(|(_, layer)| {
            layer.source.history().is_some_and(|history| history.data("HEAD").is_ok_and(|p| p.exists()))
        })
        .collect();
    std::thread::scope(|scope| {
        let mut asked = Vec::new();
        for (name, layer) in &opened {
            let Some(history) = layer.source.history() else { continue };
            let beside = push.get(*name).map(|remotes| &remotes.beside);
            let [pull, push] = [pull, push].map(|chosen| chosen.get(*name).map(|remotes| &remotes.first));
            for key in pull.into_iter().chain(push).flatten().collect::<BTreeSet<_>>() {
                let forward = push.is_some_and(|push| push.contains(key));
                let fork = (key.is_none() && history.upstream_fork.is_some()).then_some(Remote::Upstream);
                for from in std::iter::once(Remote::Own(key.clone())).chain(fork) {
                    let ask = {
                        let from = from.clone();
                        move || {
                            let answer = history.ask_since(since, &from, forward)?;
                            beside.map_or(Ok(()), |beside| history.wait_for(beside))?;
                            Ok(answer)
                        }
                    };
                    asked.push((((*name).clone(), from), scope.spawn(ask)));
                }
            }
        }
        let text = |error: anyhow::Error| format!("{error:#}");
        let answer = |thread: std::thread::ScopedJoinHandle<'_, Result<[Result<()>; 2]>>| match thread
            .join()
            .unwrap_or_else(|_| bail!("asking failed"))
            .map_err(text)
        {
            Ok(each) => each.map(|answer| answer.map_err(text)),
            Err(error) => [Err(error.clone()), Err(error)],
        };
        Ok(asked.into_iter().map(|(whom, thread)| (whom, answer(thread))).collect())
    })
}

/// The remotes of a layer with their templates filled in, and with what they have from the layer.
fn remotes(project: &Project, engine: &Engine, layer: &Layer) -> Result<BTreeMap<RemoteKey, config::Remote>> {
    let fill = |key: RemoteKey| {
        let own = key.as_ref().and_then(|name| layer.remotes.get(name));
        let from = own.map(|own| field(engine, own.from.as_deref())).transpose()?.flatten();
        let when = |flow| Some(layer.when(&key, flow).clone());
        let remote = config::Remote {
            from: from.map(|from| address(project, from)).transpose()?,
            r#ref: own.map(|own| field(engine, own.r#ref.as_deref())).transpose()?.flatten(),
            pull: when(Flow::Pull),
            push: when(Flow::Push),
            fallback: layer.is_fallback(&key),
        };
        Ok((key, remote))
    };
    layer.remote_keys().map(fill).collect()
}

/// What git gets as an address. A path is one from the project.
fn address(project: &Project, from: String) -> Result<String> {
    Ok(if is_url(&from) { from } else { crate::files::expand_tilde(&project.root, &from)?.display().to_string() })
}

fn resolve_upstream(
    project: &Project,
    engine: &Engine,
    all_layers: &BTreeMap<LayerName, Layer>,
    raw: Option<&str>,
) -> Result<Option<UpstreamFork>> {
    let Some(raw) = raw else { return Ok(None) };
    let rendered = engine.render(raw, None, None)?;
    let (from, at, dir) = if let Ok(target_name) = LayerName::parse(&rendered)
        && let Some(target_layer) = all_layers.get(&target_name)
        && target_layer.from.is_some()
    {
        let (from, dir) = location(engine, target_layer)?;
        (from, field(engine, target_layer.r#ref.as_deref())?, dir)
    } else {
        (rendered, None, None)
    };
    Ok(Some(UpstreamFork { address: address(project, from)?, at, dir }))
}

/// Whether git reads `from` as an address. `C:\folder` is a path.
pub fn is_url(from: &str) -> bool {
    let host = from.split_once(':').map(|(host, _)| host);
    from.contains("://") || host.is_some_and(|host| host.len() > 1 && !host.contains(['/', '\\']))
}

/// Windows permits symlinks only to some users, and some filesystems have none.
pub fn can_link(project: &Project) -> Result<bool> {
    let probe = tempfile::tempdir_in(&project.own)?;
    let files = Files::open(probe.path())?;
    Ok(files.link(&RelPath::parse("link")?, Link::Symlink, Path::new("target")).is_ok())
}
