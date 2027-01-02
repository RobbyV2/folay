use std::cell::OnceCell;
use std::collections::{BTreeMap, BTreeSet, HashSet};
use std::path::Path;
use std::sync::Arc;
use std::time::{Duration, Instant, SystemTime};

use anyhow::{Context, Result, bail, ensure};
use tempfile::TempDir;

use crate::access::{self, Access};
use crate::cli::Cli;
use crate::config::{self, Accept, LayerName, Loaded, Places, ProviderOutput, Refused, Trigger};
use crate::env;
use crate::files::{self, Content, Files, Hash, Newer};
use crate::git::Git;
use crate::hide;
use crate::path::RelPath;
use crate::place::{self, Action, Step};
use crate::plan::{self, CONFIG, Entry, Generator, LayerView, Link, Plan, Root};
use crate::project::{GitIsWriting, IndexMode, Project, ProjectLock, Tracked, joined};
use crate::source::{self, Answers, Opened, Remote, command};
use crate::state::{Edit, Edited, Failure, Holder, Placed, State};
use crate::status::{LayerStatus, Mark, PathStatus, RemoteStatus, Status};
use crate::template::Engine;

// A Unix handle per hardlink would exhaust the process's open-file limit. Windows file IDs require a live handle.
#[cfg(unix)]
pub type FileId = (u64, u64);
#[cfg(not(unix))]
pub type FileId = same_file::Handle;

pub fn file_id(path: &Path) -> std::io::Result<FileId> {
    #[cfg(unix)]
    {
        use std::os::unix::fs::MetadataExt;
        let meta = path.metadata()?;
        Ok((meta.dev(), meta.ino()))
    }
    #[cfg(not(unix))]
    same_file::Handle::from_path(path)
}

#[cfg(unix)]
pub use file_id as link_id;

#[cfg(windows)]
pub fn link_id(path: &Path) -> std::io::Result<(u64, u64)> {
    use cap_fs_ext::MetadataExt;
    let meta = cap_std::fs::File::open_ambient(path, cap_std::ambient_authority())?.metadata()?;
    Ok((meta.dev(), meta.ino()))
}

/// The project with its layers open, every edit found and saved, and the plan that follows from it.
#[expect(clippy::struct_excessive_bools, reason = "different commands set them, in any combination")]
pub struct Session {
    pub git: Arc<Git>,
    pub project: Project,
    pub places: Places,
    pub config: Loaded,
    pub files: Files,
    pub working: Option<Files>,
    pub state: State,
    pub plan: Plan,
    pub offers: Vec<Offer>,
    /// What went wrong with single paths and layers, while the others went on.
    pub problems: BTreeMap<String, String>,
    /// What the scan found where no edit is and the record says something else.
    pub harmless: BTreeMap<RelPath, Hash>,
    /// Paths where something is that cannot be read. They are left alone.
    pub blocked: BTreeSet<RelPath>,
    /// Roots that cannot be joined, placed or read as things are, beside what the plan already rules out.
    pub faults: BTreeMap<RelPath, String>,
    /// What cannot be part of the overlay in its folders, as [`Files::collect`] names it.
    pub skipped: BTreeSet<String>,
    pub names: BTreeMap<&'static str, String>,
    layers: BTreeMap<LayerName, Opened>,
    /// Sources that could not be prepared. One attempt is enough for a run.
    failed: BTreeMap<Holder, String>,
    set: Vec<String>,
    /// The folder with the copies that a dry run works on.
    copies: Option<TempDir>,
    /// Whether generated files should replace local edits on settle (set by `pull`).
    pub regenerate: bool,
    /// Suppresses progress announcements on stdout (used by machine-readable protocols).
    pub quiet: bool,
    /// Set when a pull or push changed what the plan was made from.
    pub is_stale: bool,
    /// Whether commits of others came in.
    pub has_news: bool,
    /// What remotes answered before the session began.
    pub asked: Answers,
    /// When set, `save_edits` does not auto-accept merged `folay.toml` files that arrived from a remote pull.
    pub skip_auto_accept: bool,
    can_link: OnceCell<bool>,
    pub tracked: Tracked,
    lock: Option<ProjectLock>,
}

/// Which generated files are made when files are placed.
#[derive(Clone, Copy)]
enum Render {
    All,
    Changed,
    Nothing,
}

/// Settings from a layer or, without one, from the project itself, that differ from the accepted ones.
pub struct Offer {
    pub from: Option<LayerName>,
    pub accepted: String,
    pub offered: String,
}

impl Offer {
    pub fn name(&self) -> &str {
        self.from.as_ref().map_or("the project", LayerName::as_str)
    }

    pub fn notice(&self) -> String {
        format!("{} offers settings that are not in effect yet. Review them with: folay accept", self.name())
    }
}

impl Session {
    pub fn open(cli: &Cli) -> Result<Self> {
        Self::open_at(Arc::new(Git::find()?), &cli.folder, &cli.set, cli.dry_run)
    }

    pub fn open_at(git: Arc<Git>, folder: &Path, set: &[String], dry_run: bool) -> Result<Self> {
        let mut project = Project::find(&git, folder)?;
        let lock = if dry_run { project.read_lock()? } else { project.lock()? };
        let actual = project.own.join("working");
        let working = actual.try_exists()?.then(|| Files::open_below(&project.own, &actual, false)).transpose()?;
        let mut places = Places::of(&project)?;
        let copies = if dry_run { Some(tempfile::tempdir()?) } else { None };
        if let Some(copies) = &copies {
            project = project.with_copies(copies.path())?;
            places = Places::of(&project)?.with_copies(copies.path())?;
        }
        let mut session = Self {
            config: Loaded::default(),
            files: Files::open(&project.root)?,
            working,
            state: State::load(&project)?,
            plan: Plan::default(),
            offers: Vec::new(),
            problems: BTreeMap::new(),
            harmless: BTreeMap::new(),
            blocked: BTreeSet::new(),
            faults: BTreeMap::new(),
            skipped: BTreeSet::new(),
            names: BTreeMap::new(),
            layers: BTreeMap::new(),
            failed: BTreeMap::new(),
            set: set.to_vec(),
            copies,
            regenerate: false,
            quiet: false,
            is_stale: false,
            has_news: false,
            asked: Answers::new(),
            skip_auto_accept: false,
            can_link: OnceCell::new(),
            tracked: Tracked::default(),
            git,
            project,
            places,
            lock: Some(lock),
        };
        session.apply_config(None, None, !dry_run)?;
        Ok(session)
    }

    /// Does something that can take long while others work in the project, and reads everything again afterwards. Nobody
    /// waits for anything else with a project locked, and whoever holds a layer may wait for a project.
    pub fn apart<T>(&mut self, work: impl FnOnce() -> Result<T>) -> Result<T> {
        let done = self.unlocked(work)?;
        self.is_stale = true;
        self.load_without_auto_accept()?;
        done
    }

    fn unlocked<T>(&mut self, work: impl FnOnce() -> T) -> Result<T> {
        self.state.store()?;
        self.lock = None;
        let done = work();
        self.lock = Some(self.project.lock()?);
        self.state = State::load(&self.project)?;
        Ok(done)
    }

    pub fn is_dry(&self) -> bool {
        self.copies.is_some()
    }

    pub fn load(&mut self) -> Result<()> {
        self.apply_config(None, None, false)
    }

    /// A settings change can bring additional layers through automatic approvals.
    /// Keep the whole change provisional until every new layer is usable, and every root that is not among those
    /// `known` for their faults. What the settings of a new layer ask for can wait for a rule of this machine.
    pub fn load_settings(&mut self, known: &BTreeSet<RelPath>, registering: Option<&LayerName>) -> Result<()> {
        let unavailable =
            self.layers.iter().filter(|(_, layer)| layer.problem.is_some()).map(|(name, _)| name.clone()).collect();
        self.apply_config(Some(&unavailable), registering, false)?;
        let added = registering.and_then(|name| self.config.config.layer.get(name));
        let is_asked = added.is_none_or(|layer| layer.place.is_some());
        let fault = |new: &Self| {
            let mut faults = new.faults().filter(|(root, _)| is_asked && !known.contains(*root));
            faults.next().map(|(root, reason)| format!("{root}: {reason}"))
        };
        // Git can't check ignore rules through a directory link, and what leaves can be in the way of what is new.
        let is_linked = |path: &RelPath| Root::find(&self.state.roots, path).is_some();
        if !self.is_dry() && (fault(self).is_some() || self.plan.protected.iter().any(is_linked)) {
            self.release()?;
        }
        match fault(self) {
            Some(fault) => bail!(fault),
            None => self.places.save_pending(),
        }
    }

    /// What cannot be had here, and why.
    pub fn faults(&self) -> impl Iterator<Item = (&RelPath, &String)> {
        self.plan.faults.iter().chain(&self.faults)
    }

    /// Whether folay leaves a path alone.
    pub fn is_blocked(&self, path: &RelPath) -> bool {
        let is_fault = |name: &str| self.plan.faults.contains_key(name) || self.faults.contains_key(name);
        self.blocked.contains(path) || self.faults().next().is_some() && path.is_within(is_fault)
    }

    /// What was read at a path is kept as the user's only after this. A preview keeps nothing.
    pub fn ensure_own(&self, path: &RelPath, content: &Content) -> Result<()> {
        let is_own = self.is_dry() || self.project.is_still(&self.tracked);
        ensure!(is_own || !self.project.has(&self.git, path, content)?, GitIsWriting);
        Ok(())
    }

    pub fn hide(&mut self) -> Result<()> {
        self.remember_replacements(false)?;
        self.faults.extend(hide::hide(&self.git, &self.project, &self.plan, &mut self.state)?);
        Ok(())
    }

    fn load_plan(&mut self, opening: bool) -> Result<()> {
        let mut ready = BTreeMap::<LayerName, (Opened, Result<TempDir>)>::new();
        'again: loop {
            self.faults.clear();
            self.layers.clear();
            for name in self.config.order.clone() {
                let opened = self.open_layer(&name);
                if opening
                    && let Ok(layer) = &opened
                    && !self.failed.contains_key(&layer.holder)
                    && let Some(history) = layer.source.history()
                    && let Some(target) = history.owned_path()
                    && !target.try_exists()?
                {
                    let Some((made, folder)) = ready.remove(&name) else {
                        let layer = opened?;
                        let folder = self.clone_first(&name, &layer)?;
                        ready.insert(name, (layer, folder));
                        continue 'again;
                    };
                    let install = folder.and_then(|folder| {
                        let old = made.source.history().context("a clone is a git layer")?;
                        ensure!(
                            made.holder == layer.holder
                                && old.kind == history.kind
                                && old.repo.options == history.repo.options
                                && old.repo.env == history.repo.env,
                            "the settings changed during the clone, try again"
                        );
                        Ok(std::fs::rename(folder.path().join("repo"), target)?)
                    });
                    if let Err(error) = install {
                        self.failed.insert(layer.holder.clone(), format!("{error:#}"));
                    }
                }
                self.include(&name, opened);
            }
            return self.resolve();
        }
    }

    fn reload_plan(&mut self) -> Result<()> {
        self.config = Loaded::new(&self.places, &self.set)?;
        self.load_plan(false)
    }

    fn save_and_review(&mut self, strict: bool) -> Result<bool> {
        self.join_roots()?;
        self.rehome_edits()?;
        let mut accepted = self.save_edits()?;
        self.offers = self.find_offers()?;
        for offer in &self.offers {
            let layer = offer.from.as_ref().and_then(|name| self.config.config.layer.get(name));
            if layer.is_some_and(|layer| layer.accept == Accept::Auto) {
                match self.places.accept(offer.from.as_ref(), &offer.offered) {
                    Ok(()) => accepted = true,
                    Err(error) if strict => return Err(error),
                    Err(error) => {
                        self.problems.insert(offer.name().to_owned(), format!("{error:#}"));
                    }
                }
            }
        }
        Ok(accepted)
    }

    /// Starts anew while git changes the project, since a file of another branch could pass for an edit.
    fn apply_config(
        &mut self,
        unavailable: Option<&BTreeSet<LayerName>>,
        registering: Option<&LayerName>,
        opening: bool,
    ) -> Result<()> {
        let start = Instant::now();
        loop {
            match self.try_config(unavailable, registering, opening) {
                Err(error) if error.is::<GitIsWriting>() && start.elapsed() < Duration::from_secs(2) => {
                    std::thread::sleep(Duration::from_millis(20));
                }
                done => return done,
            }
        }
    }

    fn read_project(&mut self) -> Result<()> {
        // A checkout must save private edits even while the user is halfway through editing the config.
        let (tracked, names) = self.project.look(&self.git)?;
        self.tracked = tracked;
        if !self.is_dry() {
            self.park_sparse()?;
            self.finish_checkout()?;
        }
        self.names = names?;
        self.config = Loaded::new(&self.places, &self.set)?;
        Ok(())
    }

    /// Each round of approvals can introduce new layers and offers.
    fn try_config(
        &mut self,
        unavailable: Option<&BTreeSet<LayerName>>,
        registering: Option<&LayerName>,
        opening: bool,
    ) -> Result<()> {
        self.read_project()?;
        if let Some(name) = registering {
            ensure!(
                self.config.order.contains(name),
                "the effective stack excludes {name}, check folay config --origin stack"
            );
        }
        self.load_plan(opening)?;
        if !self.is_dry() {
            let released = self.state.placed.keys().filter(|path| !self.plan.entries.contains_key(*path));
            for path in self.plan.entries.keys().chain(released).cloned().collect::<Vec<_>>() {
                if let Some(old) = self.disk(&path).restore(&path)?
                    && !self.shown(&path).is_ok_and(|shown| shown.as_ref() == Some(&old))
                {
                    self.state.keep_overtaken(&path, &old)?;
                }
            }
        }
        self.resume_giving()?;
        loop {
            if let Some(known) = unavailable {
                for (name, layer) in &self.layers {
                    if let Some(problem) = &layer.problem
                        && !known.contains(name)
                    {
                        bail!("{name}: {problem}");
                    }
                }
            } else {
                self.places.save_pending()?;
            }
            if !self.save_and_review(unavailable.is_some())? {
                break;
            }
            if let Err(error) = self.reload_plan() {
                if unavailable.is_some() {
                    return Err(error);
                }
                // A broken automatic offer stays reviewable under the previous plan.
                self.places.discard_pending();
                self.problems.insert(CONFIG.to_owned(), format!("{error:#}"));
                self.reload_plan()?;
                self.offers = self.find_offers()?;
                break;
            }
        }
        if self.is_dry() {
            self.state.unignored = hide::unignored(&self.git, &self.project, &self.plan, &self.state)?;
            self.check_sparse();
        } else {
            self.hide()?;
            self.check_sparse();
            self.detach_unignored()?;
            self.supply()?;
            self.refresh_replaced()?;
        }
        self.state.store()
    }

    /// Content filters never see symlinks. A newly unignored placement needs a regular file immediately,
    /// including when the user is only inspecting the new configuration.
    fn detach_unignored(&mut self) -> Result<()> {
        let mut steps = Vec::new();
        for path in &self.state.unignored {
            let Some(placed) = self.state.placed.get(path) else { continue };
            if !path.join_to(&self.project.root).is_symlink() || !self.is_ours(path, placed) {
                continue;
            }
            if let Some(entry) = self.plan.entries.get(path)
                && let Some((Link::Symlink, _)) = placed.link
                && let Some(step) = self.step(path, entry, &HashSet::new(), &mut BTreeMap::new())?
            {
                steps.push(step);
            } else {
                self.files.remove(path)?;
                self.problems.insert(path.to_string(), "git cannot filter a symlink".to_owned());
            }
        }
        if !steps.is_empty() {
            for (path, error) in place::apply(&self.files, &mut self.state, steps, true)? {
                self.problems.insert(path.to_string(), format!("{error:#}"));
            }
        }
        Ok(())
    }

    /// Publish filter input before enabling it. Generated files only have a value after placement.
    fn remember_replacements(&mut self, generated: bool) -> Result<()> {
        if self.plan.replaces.is_empty() {
            return Ok(());
        }
        for path in &self.plan.replaces {
            let content = if self.plan.is_generated(path) {
                if !generated {
                    continue;
                }
                self.files.read(path)
            } else {
                self.shown(path)
            };
            match content {
                Ok(Some(Content::File { bytes, .. })) => self.state.replace(path, bytes)?,
                Ok(_) => {}
                Err(error) => {
                    self.problems.insert(path.to_string(), format!("{error:#}"));
                }
            }
        }
        self.state.store()
    }

    /// Opens a layer as it is now. One that cannot be used stays in the stack without its source, so that nothing
    /// that is meant for it goes elsewhere.
    pub fn reopen(&mut self, name: &LayerName) {
        self.include(name, self.open_layer(name));
    }

    fn open_layer(&self, name: &LayerName) -> Result<Opened> {
        let defined = self.config.config.layer.get(name);
        let needs_probe =
            defined.is_some_and(|l| l.place.is_none() && l.access.as_ref().is_none_or(Access::is_inherit));
        let can_link = !needs_probe || self.can_link();
        let layer = defined.with_context(|| format!("no config defines the layer {name}"))?;
        source::open(&self.git, &self.project, &self.full_engine()?, &self.config.config.layer, name, layer, can_link)
    }

    /// Only the initial plan has no provisional changes. A concurrent command sees the layer as unavailable until the
    /// reloaded plan names the same repository and can take the finished clone.
    fn clone_first(&mut self, name: &LayerName, layer: &Opened) -> Result<Result<TempDir>> {
        let dir = self.project.own.join("layers");
        std::fs::create_dir_all(&dir)?;
        let path = dir.join(format!("{name}.lock"));
        let Some(lock) = crate::project::try_lock(&path)? else {
            return Ok(Err(anyhow::anyhow!("another folay is cloning this layer")));
        };
        let temp = tempfile::tempdir_in(&dir)?;
        let prepared = self.unlocked(|| layer.source.prepare(Some(&temp.path().join("repo"))))?;
        drop(lock);
        std::fs::remove_file(path)?;
        self.read_project()?;
        Ok(prepared.map(|()| temp))
    }

    fn include(&mut self, name: &LayerName, opened: Result<Opened>) {
        let defined = self.config.config.layer.get(name);
        let previous = || {
            self.state
                .placed
                .values()
                .flat_map(|p| p.edits.iter().chain(p.version.iter().map(|(from, _)| from)))
                .find(|holder| holder.is_of(name))
                .cloned()
        };
        let layer = match opened {
            Ok(mut layer) => match self.prepare(&mut layer) {
                Ok(()) => layer,
                Err(error) => {
                    let problem = format!("{error:#}");
                    self.failed.insert(layer.holder.clone(), problem.clone());
                    // A missing folder may be a checkout whose branch we can no longer ask for.
                    let holder = if layer.source.history().is_none() && !layer.source.is_there() {
                        previous().unwrap_or(layer.holder)
                    } else {
                        layer.holder
                    };
                    let files = self.placed_from(&holder);
                    Opened::without_source(holder, defined, files, problem)
                }
            },
            Err(error) => {
                let holder = previous().unwrap_or_else(|| Holder::new(name, ""));
                let files = self.placed_from(&holder);
                Opened::without_source(holder, defined, files, format!("{error:#}"))
            }
        };
        self.layers.insert(name.clone(), layer);
    }

    pub fn can_link(&self) -> bool {
        *self.can_link.get_or_init(|| source::can_link(&self.project).unwrap_or(false))
    }

    fn prepare(&self, layer: &mut Opened) -> Result<()> {
        if let Some(problem) = self.failed.get(&layer.holder) {
            anyhow::bail!("{problem}");
        }
        // A dry run leaves the clones alone. Preparing could replace one whose address changed.
        let clone = layer.source.history().and_then(source::History::owned_path);
        if !self.is_dry() || !clone.is_some_and(|clone| clone.starts_with(&self.project.git_dir)) {
            layer.source.prepare(clone)?;
        }
        ensure!(
            layer.source.is_there() || self.placed_from(&layer.holder).is_empty(),
            "the folder it had is gone. If the layer is meant to be empty now, create the folder"
        );
        layer.list()
    }

    fn placed_from(&self, holder: &Holder) -> BTreeSet<RelPath> {
        let from = |placed: &Placed| placed.version.as_ref().is_some_and(|(from, _)| from == holder);
        self.state.placed.iter().filter(|(_, placed)| from(placed)).map(|(path, _)| path.clone()).collect()
    }

    pub fn resolve(&mut self) -> Result<()> {
        let mut stack = Vec::new();
        for name in &self.config.order {
            let layer = self.layer(name)?;
            let mut files = layer.files.clone();
            for (path, edit) in self.state.edits(&layer.holder) {
                match edit {
                    Edit::Changed { .. } => {
                        for hidden in path.misfits(&files).cloned().collect::<Vec<_>>() {
                            files.remove(&hidden);
                        }
                        files.insert(path.clone())
                    }
                    Edit::Gone { .. } => files.remove(path),
                };
            }
            stack.push(LayerView {
                name: name.clone(),
                files,
                write: layer.write,
                place: layer.place,
                access: layer.access.clone(),
            });
        }
        self.plan = plan::resolve(&stack, &self.config.config.paths, &self.config.config.provider, &self.tracked)?;
        let planned = self.plan.entries.keys().chain(self.plan.roots.keys());
        let placed = self.state.placed.keys().chain(self.state.roots.keys());
        self.project.check_paths(planned.chain(placed))?;
        if !self.plan.roots.is_empty() && !self.can_link() {
            let reason = "private working links require symlinks, use copy or protected on this system";
            let roots = self.plan.roots.keys().filter(|root| !self.plan.parked.contains(*root));
            let faults: Vec<_> = roots.map(|root| (root.clone(), reason.to_owned())).collect();
            self.plan.faults.extend(faults);
        }
        // A layer may drop a file while another branch takes ownership of the same name.
        for path in self.state.placed.keys() {
            if !self.plan.entries.contains_key(path)
                && !self.state.replaced().contains(path)
                && self.tracked.claims(path)
            {
                self.plan.left.insert(path.clone());
            }
        }
        for path in self.state.roots.keys() {
            if !self.plan.roots.contains_key(path) && self.tracked.claims(path) {
                self.plan.parked.insert(path.clone());
            }
        }
        Ok(())
    }

    pub fn full_engine(&self) -> Result<Engine> {
        self.build_engine(!self.is_dry())
    }

    /// Provider arguments see the same `env` lookups as the template that invoked them.
    pub fn build_engine(&self, allow_providers: bool) -> Result<Engine> {
        let mut layer_sources = BTreeMap::new();
        let mut saved_edits = BTreeMap::new();
        for (name, opened) in &self.layers {
            layer_sources.insert(name.as_str().to_owned(), (opened.holder.clone(), opened.source.clone()));
            for (path, _) in self.state.edits(&opened.holder) {
                if let Some(edited) = self.state.edited(&opened.holder, path)? {
                    saved_edits.insert((opened.holder.clone(), path.clone()), edited);
                }
            }
        }
        let reader: Arc<crate::template::LayerReader> =
            Arc::new(move |layer_name: &str, file_path: &str| -> Result<String> {
                let rel = RelPath::parse(file_path)?;
                let (holder, source) =
                    layer_sources.get(layer_name).with_context(|| format!("the layer {layer_name} is not in use"))?;
                let content = match saved_edits.get(&(holder.clone(), rel.clone())) {
                    Some(Edited::Changed(content)) => Some(content.clone()),
                    Some(Edited::Gone) => None,
                    None => source.read(&rel)?,
                };
                match content {
                    Some(Content::File { bytes, .. }) => {
                        String::from_utf8(bytes).with_context(|| format!("{file_path} in {layer_name} is not UTF-8"))
                    }
                    Some(Content::Link(_)) => bail!("{file_path} in {layer_name} is a link, not a file"),
                    None => bail!("layer {layer_name} has no {file_path}"),
                }
            });
        let engine = Engine::new(&self.names, &self.config.config.env).with_layer_reader(reader);
        if !allow_providers {
            return Ok(engine);
        }
        let providers = self.config.config.provider.clone();
        let stdout_names = providers
            .iter()
            .filter(|(_, p)| p.output == ProviderOutput::Stdout)
            .map(|(name, _)| name.clone())
            .collect();
        let root = self.project.root.clone();
        Ok(engine.with_providers(stdout_names, move |provider_name, args, arguments| {
            let provider =
                providers.get(provider_name).with_context(|| format!("unknown provider {provider_name:?}"))?;
            command::run_function(&root, provider_name, provider, arguments, args)
        }))
    }

    /// Tells every source which of its paths the project has from it.
    fn supply(&self) -> Result<()> {
        for (name, layer) in &self.layers {
            let own = self.plan.entries.iter().filter(|(path, entry)| {
                !self.is_blocked(path)
                    && matches!(entry, Entry::Separate { inplace: true, .. })
                    && !self.plan.parked_path(path)
                    && entry.layers().is_some_and(|(from, _)| from == name)
            });
            layer.source.supply(&own.map(|(path, _)| path.clone()).collect())?;
        }
        Ok(())
    }

    fn find_offers(&self) -> Result<Vec<Offer>> {
        let config = RelPath::parse(CONFIG)?;
        let mut offers = Vec::new();
        let layers = self.config.order.iter().filter(|name| self.layers.get(name).is_some_and(|l| l.problem.is_none()));
        for from in std::iter::once(None).chain(layers.map(Some)) {
            let offered = match from {
                Some(layer) => self.settings_of(layer)?,
                None if self.tracked.contains_key(&config) => self.project.settings(&self.git)?,
                None => String::new(),
            };
            let accepted = self.places.accepted_text(from)?;
            if offered != accepted {
                offers.push(Offer { from: from.cloned(), accepted, offered });
            }
        }
        Ok(offers)
    }

    /// The text of the config a layer carries, with the edits made here. The accepted one if its source is missing.
    pub fn settings_of(&self, layer: &LayerName) -> Result<String> {
        let path = RelPath::parse(CONFIG)?;
        let missing = self.layer(layer)?.problem.is_some() && self.state.edit(self.holder(layer)?, &path).is_none();
        match self.version(layer, &path) {
            Ok(Some(Content::File { bytes, .. })) => {
                String::from_utf8(bytes).with_context(|| format!("the config of {layer} is not text"))
            }
            Ok(_) if missing => self.places.accepted_text(Some(layer)),
            Ok(_) => Ok(String::new()),
            Err(_) => self.places.accepted_text(Some(layer)),
        }
    }

    pub fn layer(&self, name: &LayerName) -> Result<&Opened> {
        self.layers.get(name).with_context(|| format!("the layer {name} is not in use"))
    }

    pub fn layers(&self) -> impl Iterator<Item = &Opened> {
        self.layers.values()
    }

    pub fn holder(&self, name: &LayerName) -> Result<&Holder> {
        Ok(&self.layer(name)?.holder)
    }

    /// What a layer has at a path, with the edits made here.
    pub fn version(&self, name: &LayerName, path: &RelPath) -> Result<Option<Content>> {
        let layer = self.layer(name)?;
        match self.state.edited(&layer.holder, path)? {
            Some(Edited::Changed(content)) => Ok(Some(content)),
            Some(Edited::Gone) => Ok(None),
            None => layer.source.read(path),
        }
    }

    /// The version of a path that belongs into the project folder (for layer entries).
    pub fn shown(&self, path: &RelPath) -> Result<Option<Content>> {
        let Some((from, edits)) = self.plan.entries.get(path).and_then(Entry::layers) else { return Ok(None) };
        match self.state.edited(self.holder(edits)?, path)? {
            Some(Edited::Changed(content)) => Ok(Some(content)),
            _ => self.version(from, path),
        }
    }

    /// Brings the project folder in line with the plan.
    pub fn settle(&mut self) -> Result<()> {
        self.settle_inner(Render::All)
    }

    /// The same, with generated files only if a layer has something new, which can be what they are made from.
    pub fn settle_changes(&mut self) -> Result<()> {
        self.settle_inner(Render::Changed)
    }

    /// Places layer files only (used before pulling layers so generated path providers do not fetch twice).
    pub fn settle_layers_only(&mut self) -> Result<()> {
        self.settle_inner(Render::Nothing)
    }

    fn settle_inner(&mut self, render: Render) -> Result<()> {
        let moved = self.release()?;
        if moved && !self.is_dry() && !self.faults.is_empty() {
            // What left can have been the fault, and edits at that name are not saved yet.
            self.is_stale = true;
            self.load_without_auto_accept()?;
        }
        let moved = self.adopt_roots()? || moved;
        let sparse = self.sync_sparse()?;
        if !self.is_dry() && (moved || sparse || self.state.protected != self.plan.protected) {
            self.state.protected.clone_from(&self.plan.protected);
            self.hide()?;
        }
        let steps = self.steps();
        let generates = match render {
            Render::All => true,
            Render::Nothing => false,
            Render::Changed => {
                let version = |placed: Option<&Placed>| placed.and_then(|placed| placed.version.clone());
                let is_known = |path| !self.plan.is_generated(path) || self.state.placed.contains_key(path);
                self.has_news
                    || !self.plan.entries.keys().all(is_known)
                    || steps
                        .iter()
                        .any(|step| version(self.state.placed.get(&step.path)) != version(step.placed.as_ref()))
            }
        };
        if self.is_dry() {
            if !self.quiet {
                for step in &steps {
                    step.announce();
                }
                if generates {
                    self.announce_generated_dry();
                }
            }
            return Ok(());
        }
        let releasing = steps.iter().any(|step| step.placed.is_none());
        self.carry_out(steps)?;
        self.expose_working();
        if generates {
            self.settle_generated()?;
        }

        let given_back = self.state.replaced() - &self.plan.replaces;
        if !given_back.is_empty() {
            let tracked: BTreeSet<_> = given_back
                .iter()
                .filter(|path| self.tracked.entry(path).is_some_and(|(name, _)| name == *path))
                .cloned()
                .collect();
            for path in &tracked {
                if let Some(on_disk) = self.files.read(path)?
                    && self.state.replacement(path)?.as_ref() != Some(&on_disk)
                    && !matches!(
                        &on_disk,
                        Content::File { bytes, .. } if self.project.version(&self.git, path).is_ok_and(|v| v == *bytes)
                    )
                {
                    let holder = Holder::new(&LayerName::parse("replaced")?, "replaced");
                    let kept = self.state.set_aside(&holder, path, &on_disk)?;
                    eprintln!(
                        "{path}: unsaved edit before restoring tracked file is kept in {}",
                        self.files.relative(&kept).display()
                    );
                }
            }
            let restore = ["-c", "filter.folay.required=false", "-c", "filter.folay.smudge=", "checkout", "-q"];
            self.git.run_on(&self.project.repo(), &restore, &tracked)?;
            for path in &given_back {
                self.state.give_back(path)?;
            }
        }
        self.remember_replacements(generates)?;
        if moved
            || releasing
            || !given_back.is_empty()
            || self.plan.entries.keys().any(|p| p.as_path().ends_with(".gitignore"))
        {
            self.hide()?;
            self.detach_unignored()?;
        }
        if generates {
            crate::hooks::sync_hooks(&self.git, &self.project, &self.config)?;
        }
        self.refresh_replaced()?;
        self.state.store()
    }

    /// Takes away what left the plan. Then the plan is held against what stays, in which a file can have become a folder
    /// or a folder a file.
    fn release(&mut self) -> Result<bool> {
        let leaving = self.leaving();
        if self.is_dry() {
            for step in leaving.iter().filter(|_| !self.quiet) {
                step.announce();
            }
            return Ok(self.retire_roots());
        }
        let is_changed = !leaving.is_empty();
        self.carry_out(leaving)?;
        let is_changed = self.retire_roots() || is_changed;
        if is_changed {
            self.join_roots()?;
            self.hide()?;
            self.check_sparse();
        }
        Ok(is_changed)
    }

    fn carry_out(&mut self, steps: Vec<Step>) -> Result<()> {
        let (private, direct): (Vec<_>, Vec<_>) =
            steps.into_iter().partition(|step| Root::find(&self.state.roots, &step.path).is_some());
        for (files, steps) in [(Some(&self.files), direct), (self.working.as_ref(), private)] {
            if let Some(files) = files.filter(|_| !steps.is_empty()) {
                let failed = place::apply(files, &mut self.state, steps, self.quiet)?;
                self.problems.extend(failed.into_iter().map(|(path, error)| (path.to_string(), format!("{error:#}"))));
            }
        }
        Ok(())
    }

    fn announce_generated_dry(&self) {
        for (path, entry) in &self.plan.entries {
            if let Entry::Generated { generator, .. } = entry {
                let exists = path.join_to(&self.project.root).symlink_metadata().is_ok();
                if self.regenerate || !exists || !self.state.placed.contains_key(path) {
                    println!("generate {path} ({})", generator.label());
                }
            }
        }
    }

    /// Places generated files after layer files are in place (so template sources and provider metadata exist).
    fn settle_generated(&mut self) -> Result<()> {
        let generated: Vec<(RelPath, Generator, Access)> = self
            .plan
            .entries
            .iter()
            .filter_map(|(path, entry)| match entry {
                Entry::Generated { generator, access } => Some((path.clone(), generator.clone(), access.clone())),
                _ => None,
            })
            .collect();
        if generated.is_empty() {
            return Ok(());
        }
        let engine = match self.full_engine() {
            Ok(engine) => engine,
            Err(error) => {
                self.problems.insert("env".to_owned(), format!("{error:#}"));
                return Ok(());
            }
        };
        let hardlink_handles = self.hardlink_handles();
        let mut steps = Vec::new();
        for (path, generator, access) in generated {
            if self.is_blocked(&path) {
                continue;
            }
            if let Generator::Provider { name, args, output: ProviderOutput::Path, has_put } = &generator {
                if let Err(error) = self.settle_path_provider(&path, name, args, *has_put, &access, &engine) {
                    self.problems.insert(path.to_string(), format!("{error:#}"));
                }
                continue;
            }
            match self.generated_step(&path, &generator, access, &engine, &hardlink_handles) {
                Ok(Some(step)) => steps.push(step),
                Ok(None) => {}
                Err(error) => {
                    self.problems.insert(path.to_string(), format!("{error:#}"));
                }
            }
        }
        drop(hardlink_handles);
        if !steps.is_empty() {
            for (path, error) in place::apply(&self.files, &mut self.state, steps, self.quiet)? {
                self.problems.insert(path.to_string(), format!("{error:#}"));
            }
        }
        Ok(())
    }

    fn generated_step(
        &mut self,
        path: &RelPath,
        generator: &Generator,
        access: Access,
        engine: &Engine,
        hardlinks: &HashSet<FileId>,
    ) -> Result<Option<Step>> {
        let existing = self.files.read(path)?;
        let has_put = matches!(generator, Generator::Provider { has_put: true, .. });
        if let Some(prev) = &existing {
            let edited = self.state.placed.get(path).map_or(has_put, |placed| prev.hash() != placed.hash);
            let keep = if has_put { edited || !self.regenerate } else { edited && !self.regenerate };
            if keep {
                return Ok(None);
            }
        }
        let mut content = env::render_generated(self, path, generator, engine)?;
        if let Content::File { private, executable, .. } = &mut content {
            *private = !access.is_inherit();
            if let Access::Custom(spec) = &access
                && let Some(mode) = spec.mode
            {
                *executable = cfg!(unix) && mode & 0o100 != 0;
            }
        }
        self.match_project_mode(path, &mut content, &access)?;
        let placed = Placed::generated(content.hash());
        let action = if self.is_link_with(path, self.state.placed.get(path), hardlinks) {
            Some(Action::Replace(content))
        } else if existing.as_ref() == Some(&content) {
            None
        } else {
            if let Some(prev) = &existing {
                self.keep_before_generation(path, prev)?;
            }
            Some(Action::Write(content))
        };
        let seen = existing.as_ref().map(Content::hash);
        Ok(Some(Step { path: path.clone(), seen, action, placed: Some(placed), access }))
    }

    fn keep_before_generation(&mut self, path: &RelPath, prev: &Content) -> Result<()> {
        if self.state.placed.get(path).is_some_and(|placed| self.is_ours(path, &placed.without_stamp())) {
            return Ok(());
        }
        if self.plan.replaces.contains(path)
            && let Content::File { bytes, .. } = prev
            && *bytes == self.project.version(&self.git, path)?
        {
            return Ok(());
        }
        let holder = Holder::new(&LayerName::parse("generated")?, "generated");
        let kept = self.state.set_aside(&holder, path, prev)?;
        eprintln!("{path}: was here before generation and is kept in {}", self.files.relative(&kept).display());
        Ok(())
    }

    fn settle_path_provider(
        &mut self,
        path: &RelPath,
        name: &str,
        args: &[String],
        has_put: bool,
        access: &Access,
        engine: &Engine,
    ) -> Result<()> {
        let is_edited = |now: &Hash| self.state.placed.get(path).is_none_or(|placed| placed.hash != *now);
        let seen = self.path_fingerprint(path)?;
        if seen.as_ref().is_some_and(is_edited) && (has_put || !self.regenerate) {
            return Ok(());
        }
        let provider =
            self.config.config.provider.get(name).with_context(|| format!("unknown provider {name:?}"))?.clone();
        let project_exec = self.project_executable(path, access)?;
        let get = seen.is_none()
            || self.regenerate
                && command::check_path(&self.project.root, &provider, engine, path.as_str(), args)? != Some(true);
        // What is about to be replaced is read, whatever its stamp says.
        let current = if get { self.output_hash(path, None)? } else { seen };
        let edited = current.as_ref().is_some_and(is_edited);
        if edited && has_put {
            return Ok(());
        }
        if get {
            if edited {
                ensure!(
                    !current.as_ref().is_some_and(Hash::is_folder),
                    "{path} contains local files. Move it aside before fetching from {name}"
                );
                if let Some(prev) = self.files.read(path)? {
                    self.keep_before_generation(path, &prev)?;
                }
            }
            if current.as_ref().is_some_and(|hash| !hash.is_folder()) {
                self.files.detach_shared(path)?;
            }
            command::get_path(&self.project.root, name, &provider, engine, path.as_str(), args)?;
        } else if edited {
            // A passing check does not give folay ownership of a pre-existing file.
            return Ok(());
        }
        let full = self.files.checked_path(path)?;
        let meta = full.symlink_metadata().with_context(|| format!("{name} did not produce {path}"))?;
        if let Some(executable) = project_exec {
            self.files.set_executable(path, executable)?;
        }
        if meta.is_file() || (meta.is_dir() && access.is_private()) {
            access::apply(&full, access)?;
        }
        // Private access preserves the executable bit. Avoid a second pass over large datasets.
        if get || project_exec.is_some() || (meta.is_file() && matches!(access, Access::Custom(_))) {
            let hash = self.path_fingerprint(path)?.with_context(|| format!("{name} did not produce {path}"))?;
            self.state.placed.insert(path.clone(), Placed::generated(hash));
        }
        if get && !self.quiet {
            println!("fetch {path} ({name})");
        }
        Ok(())
    }

    /// The provider owns one output tree. It may never replace a folder containing project files.
    pub fn path_fingerprint(&self, path: &RelPath) -> Result<Option<Hash>> {
        self.output_hash(path, self.state.placed.get(path).map(|placed| &placed.hash))
    }

    fn output_hash(&self, path: &RelPath, known: Option<&Hash>) -> Result<Option<Hash>> {
        let full = self.files.checked_path(path)?;
        let meta = match full.symlink_metadata() {
            Ok(meta) => Some(meta),
            Err(error) if error.kind() == std::io::ErrorKind::NotFound => None,
            Err(error) => return Err(error.into()),
        };
        if meta.as_ref().is_none_or(std::fs::Metadata::is_dir) {
            ensure!(
                !self.tracked.collisions(path).any(|child| child.is_below(path)),
                "{path} contains tracked project files"
            );
        }
        match meta {
            None => Ok(None),
            Some(meta) if meta.is_dir() => files::folder_hash(&full, known),
            Some(meta) if meta.is_file() => self.files.hash_of(path, known),
            Some(_) => bail!("{path} is not a regular file or directory"),
        }
    }

    /// Keeps the copies of replaced files up to date, and lets git look at the files again if it takes them for
    /// changed. It finds the project's version in each of them.
    fn refresh_replaced(&mut self) -> Result<()> {
        let replaced = self.state.replaced() & &self.plan.replaces;
        if replaced.is_empty() {
            return Ok(());
        }
        let repo = self.project.repo();
        let differ = self.git.paths(&repo, &["diff-files", "--name-only", "-z"])?;
        let stale = &replaced & &differ;
        if !stale.is_empty() {
            // A different size defeats --refresh. Reinsert the index entries verbatim to invalidate
            // only their cached stat data. Reading from the worktree would stage deletions and type changes.
            let index = self.git.run(&repo, &["ls-files", "--stage", "-z"])?;
            let mut input = Vec::new();
            for line in index.split(|b| *b == 0).filter_map(|line| std::str::from_utf8(line).ok()) {
                if let Some((info, path)) = line.split_once('\t')
                    && info.ends_with(" 0")
                    && RelPath::parse(path).is_ok_and(|p| stale.contains(&p))
                {
                    input.extend_from_slice(line.as_bytes());
                    input.push(0);
                }
            }
            // An active Git hook can hold the index lock. In that case the next command refreshes it.
            if !input.is_empty() && !self.project.git_dir.join("index.lock").exists() {
                self.git.run_with(&repo, &["update-index", "-z", "--index-info"], &input)?;
            }
        }
        Ok(())
    }

    fn match_project_mode(&self, path: &RelPath, content: &mut Content, access: &Access) -> Result<()> {
        let Content::File { executable, .. } = content else {
            ensure!(
                !matches!(self.plan.root(path), Some((_, Root::File))),
                "{path}: backed placement requires a regular file"
            );
            ensure!(
                !self.plan.replaces.contains(path) && !self.state.unignored.contains(path),
                "{path}: git cannot filter a symlink"
            );
            return Ok(());
        };
        if let Some(tracked) = self.project_executable(path, access)? {
            *executable = tracked;
        }
        Ok(())
    }

    fn project_executable(&self, path: &RelPath, access: &Access) -> Result<Option<bool>> {
        let Some(IndexMode::File { executable }) = self.tracked.get(path) else { return Ok(None) };
        if let Access::Custom(spec) = access
            && let Some(mode) = spec.mode
        {
            ensure!((mode & 0o100 != 0) == *executable, "{path}: mode conflicts with the project's executable bit");
        }
        Ok(Some(cfg!(unix) && *executable))
    }

    fn release_step(&self, path: &RelPath, placed: &Placed) -> Result<Option<Step>> {
        let action = if let Some((link, target)) = &placed.link
            && self.plan.is_generated(path)
            && self.files.shows(path, *link, target)
        {
            // A provider must never write through a link left by a layer.
            Some(self.found(path)?.map_or(Action::Remove, Action::Replace))
        } else if self.plan.entries.contains_key(path) {
            return Ok(None);
        } else {
            let ours = !self.plan.is_generated(path)
                && !self.plan.left.contains(path)
                && !self.is_parked(path)
                && self.is_ours(path, &placed.without_stamp());
            ours.then_some(Action::Remove)
        };
        let seen = action.is_some().then(|| self.seen(path)).transpose()?.flatten();
        Ok(Some(Step::giving_up(path, seen, action)))
    }

    /// Removals run before writes so a removed symlink can never be traversed by a newly placed file.
    fn leaving(&mut self) -> Vec<Step> {
        let mut steps = Vec::new();
        let stays = |path: &RelPath| self.plan.parked_path(path) || self.plan.faults.contains_key(path);
        for (path, placed) in self.state.placed.iter().filter(|(path, _)| !stays(path)) {
            match self.release_step(path, placed) {
                Ok(step) => steps.extend(step),
                Err(error) => drop(self.problems.insert(path.to_string(), format!("{error:#}"))),
            }
        }
        steps
    }

    fn steps(&mut self) -> Vec<Step> {
        let mut steps = Vec::new();
        let mut problems = Vec::new();
        let hardlink_handles = self.hardlink_handles();
        let mut pending = BTreeMap::new();
        for (path, entry) in &self.plan.entries {
            if self.is_blocked(path) || self.plan.parked_path(path) || matches!(entry, Entry::Generated { .. }) {
                continue;
            }
            match self.step(path, entry, &hardlink_handles, &mut pending) {
                // Links are checked together, below.
                Ok(step) => steps.extend(step.filter(|step| {
                    !step.is_done(&self.state) || step.placed.as_ref().is_some_and(|placed| placed.hash.is_link())
                })),
                Err(error) => {
                    problems.push((path.to_string(), format!("{error:#}")));
                    if self.should_remove_refused(path, entry, &error)
                        && let Ok(seen) = self.disk(path).hash_of(path, None)
                    {
                        steps.push(Step::giving_up(path, seen, Some(Action::Remove)));
                    }
                }
            }
        }
        // Validate every symlink in the plan (both newly written and already on disk) against the real project root
        // and all planned symlinks across layers. Folay-managed links to layer regular files are treated as files.
        let is_link = |step: &&Step| step.placed.as_ref().is_some_and(|placed| placed.hash.is_link());
        let target = |step: &Step| match self.shown(&step.path) {
            Ok(Some(Content::Link(target))) => Some((step.path.clone(), target)),
            _ => None,
        };
        let all_links: BTreeMap<_, _> = steps.iter().filter(is_link).filter_map(target).collect();
        if !all_links.is_empty() {
            let mut safe = Vec::with_capacity(steps.len());
            for step in steps {
                if let Some(target) = all_links.get(&step.path)
                    && !self.safe_link(&step.path, target, &|rel| {
                        if let Some(t) = all_links.get(rel) {
                            crate::files::Hop::Link(t.clone())
                        } else if matches!(self.plan.entries.get(rel), Some(Entry::Linked { .. })) {
                            crate::files::Hop::File
                        } else {
                            crate::files::Hop::Disk
                        }
                    })
                {
                    problems.push((step.path.to_string(), "symlink leads outside the project or into .git".to_owned()));
                    if self.state.placed.contains_key(&step.path)
                        && !self.has_saved_edit(&step.path)
                        && let Ok(Some(seen)) = self.files.hash_of(&step.path, None)
                        && seen.is_link()
                    {
                        safe.push(Step::giving_up(&step.path, Some(seen), Some(Action::Remove)));
                    }
                    continue;
                }
                safe.push(step);
            }
            steps = safe;
        }
        self.problems.extend(problems);
        steps
    }

    /// Whether a refused path should be removed from disk: only an escaping symlink that came from a layer, or an
    /// unedited layer-placed file it replaced (never a user's edited file, transient read error, or saved edit).
    fn should_remove_refused(&self, path: &RelPath, entry: &Entry, error: &anyhow::Error) -> bool {
        if error.downcast_ref::<crate::files::EscapingLink>().is_none()
            || self.plan.left.contains(path)
            || self.is_parked(path)
            || self.has_saved_edit(path)
        {
            return false;
        }
        let from_inplace = entry.layers().is_some_and(|(from, _)| {
            self.layer(from).ok().and_then(Opened::repository).is_some_and(|(_, inside)| inside.is_none())
        });
        let layer_symlink =
            path.join_to(&self.project.root).is_symlink() && (self.state.placed.contains_key(path) || from_inplace);
        let unedited_placed = self.state.placed.get(path).is_some_and(|placed| {
            placed.version.as_ref().is_some_and(|(_, ver)| *ver == placed.hash)
                && self.is_ours(path, &placed.without_stamp())
        });
        layer_symlink || unedited_placed
    }

    /// Whether any active layer currently has a saved content edit for `path`.
    fn has_saved_edit(&self, path: &RelPath) -> bool {
        self.config.order.iter().any(|name| {
            self.layer(name)
                .is_ok_and(|layer| matches!(self.state.edit(&layer.holder, path), Some(Edit::Changed { .. })))
        })
    }

    /// Whether a path has an edit for a layer that is no longer in use. Its file stays as an ordinary one.
    fn is_parked(&self, path: &RelPath) -> bool {
        let unused = |holder: &&Holder| !self.config.order.iter().any(|name| holder.is_of(name));
        self.state.holders().filter(unused).any(|holder| self.state.edit(holder, path).is_some())
    }

    /// Keep an editor's replacement separate until the shared checkout has committed it. A pull
    /// for another project can otherwise change the bytes behind the link several times between saves.
    fn relink(&self, path: &RelPath, from: &Opened, pending: &mut BTreeMap<Holder, BTreeSet<RelPath>>) -> Result<bool> {
        let Some(history) = from.source.history() else { return Ok(true) };
        if !self.git.unattended
            || history.kind != source::Kind::Checkout
            || !self.state.placed.contains_key(path)
            || !path.join_to(&self.project.root).is_file()
        {
            return Ok(true);
        }
        let edits = match pending.entry(from.holder.clone()) {
            std::collections::btree_map::Entry::Occupied(entry) => entry.into_mut(),
            std::collections::btree_map::Entry::Vacant(entry) => entry.insert(history.uncommitted()?),
        };
        Ok(!edits.contains(path))
    }

    /// What to do at a path. Nothing if its layer cannot be used. A path the project un-ignores is never a link, since
    /// git filters files only and would take the link.
    fn step(
        &self,
        path: &RelPath,
        entry: &Entry,
        hardlink_handles: &HashSet<FileId>,
        pending: &mut BTreeMap<Holder, BTreeSet<RelPath>>,
    ) -> Result<Option<Step>> {
        let Some((from_name, edits_name)) = entry.layers() else { return Ok(None) };
        let from = self.layer(from_name)?;
        if from.problem.is_some() {
            return Ok(None);
        }
        let destination = self.holder(edits_name)?;
        let edited = match self.state.edited(destination, path)? {
            None | Some(Edited::Gone) if edits_name != from_name => self.state.edited(&from.holder, path)?,
            edited => edited,
        };
        let access = entry.access().clone();
        let custom_mode = matches!(&access, Access::Custom(spec) if spec.mode.is_some());
        let retiring = self.is_below_leaving(path);
        let step = |action: Option<Action>, hash, version: Option<Hash>, link| {
            let link_id = match &link {
                Some((_, target)) if action.is_none() => Some(link_id(&self.project.root.join(target))?),
                _ => None,
            };
            let placed = Placed {
                hash,
                version: version.map(|version| (from.holder.clone(), version)),
                edits: Some(destination.clone()),
                link,
                link_id,
                writing: false,
                custom_mode,
            };
            Ok(Some(Step {
                path: path.clone(),
                seen: if action.is_some() && !retiring { self.seen(path)? } else { None },
                action,
                placed: Some(placed),
                access: access.clone(),
            }))
        };
        let seen = self.state.placed.get(path);
        let is_link = || self.is_link_with(path, seen, hardlink_handles);
        let known = seen.and_then(|p| p.version.as_ref()).filter(|(holder, _)| *holder == from.holder);
        // What the layer has, as it is. The hashes tell whether there is anything to do, without reading what is known.
        if edited.is_none()
            && !custom_mode
            && self.project_executable(path, &access)?.is_none()
            && let Some(version) = from.hash_of(path, known.map(|(_, hash)| hash))?
            && !version.is_link()
        {
            if let Entry::Linked { link, .. } = entry
                && let Some(target) = from.on_disk(path)
                && !self.state.unignored.contains(path)
            {
                // An edit merged in a shared checkout may never have been committed. Keep the bytes
                // that a later atomic save over this link starts from, even after another project pulls.
                if seen.is_some_and(|placed| placed.hash != version)
                    && from.source.history().is_some_and(|history| history.kind == source::Kind::Checkout)
                    && let Some(content) = from.source.read(path)?
                {
                    ensure!(content.hash() == version, Newer);
                    self.state.keep_base(&content)?;
                }
                let linked = self.files.shows(path, *link, &target);
                if linked || self.relink(path, from, pending)? {
                    let action = (!linked).then(|| Action::Link(*link, target.clone()));
                    let link = Some((*link, self.files.relative(&target)));
                    return step(action, version.clone(), Some(version), link);
                }
            }
            if !retiring
                && !is_link()
                && let Some(hash) = self.disk(path).hash_of(path, seen.map(|placed| &placed.hash))?
                && hash == version
            {
                return step(None, hash, Some(version), None);
            }
        }
        let original = from.source.read(path)?;
        let version = original.as_ref().map(Content::hash);
        let content = match edited {
            Some(Edited::Changed(edited)) => edited,
            Some(Edited::Gone) if edits_name != from_name => bail!("the layer {from_name} lost it"),
            _ => original.with_context(|| format!("the layer {from_name} lost it"))?,
        };
        let mut content = self.as_placed(path, content)?;
        self.match_project_mode(path, &mut content, &access)?;
        if !access.is_inherit()
            && let Content::File { private, .. } = &mut content
        {
            *private = true;
        }
        let hash = if custom_mode { content.bytes_hash() } else { content.hash() };
        let action = if is_link() {
            Some(Action::Replace(content))
        } else {
            let on_disk = if retiring { None } else { self.disk(path).read(path)? };
            let unchanged = if custom_mode {
                on_disk.as_ref().is_some_and(|disk| disk.bytes_hash() == content.bytes_hash())
            } else {
                on_disk.as_ref() == Some(&content)
            };
            if unchanged { None } else { Some(Action::Write(content)) }
        };
        step(action, hash, version, None)
    }

    /// What is at a path, if the scan saw it or it is no edit.
    fn seen(&self, path: &RelPath) -> Result<Option<Hash>> {
        let there = self.there(path, self.state.placed.get(path).map(|placed| &placed.hash))?;
        let is_edit = || Ok::<_, anyhow::Error>(self.unseen(path)?.is_some_and(|(_, is_edit)| is_edit));
        ensure!(there.is_none() || self.harmless.get(path) == there.as_ref() || !is_edit()?, Newer);
        Ok(there)
    }

    /// The hash of what is at a path, or of the folder there if `known` is one of a provider.
    fn there(&self, path: &RelPath, known: Option<&Hash>) -> Result<Option<Hash>> {
        if known.is_some_and(Hash::is_folder) {
            self.path_fingerprint(path)
        } else {
            self.disk(path).hash_of(path, known)
        }
    }

    /// Whether something above a path leaves the plan, such as a link or a provider's folder. It is removed before
    /// anything is placed there.
    pub fn is_below_leaving(&self, path: &RelPath) -> bool {
        path.folders().any(|dir| self.state.placed.contains_key(&dir) && !self.plan.entries.contains_key(&dir))
    }

    fn hardlink_handles(&self) -> HashSet<FileId> {
        let mut handles = HashSet::new();
        for placed in self.state.placed.values() {
            if let Some((Link::Hardlink, target)) = &placed.link
                && let Ok(handle) = file_id(&self.project.root.join(target))
            {
                handles.insert(handle);
            }
        }
        handles
    }

    /// Whether a path is one of the links folay made, also if it was made for another path and moved here.
    fn is_link_with(&self, path: &RelPath, seen: Option<&Placed>, hardlink_handles: &HashSet<FileId>) -> bool {
        if let Some((link, target)) = seen.and_then(|placed| placed.link.as_ref())
            && self.files.shows(path, *link, target)
        {
            return true;
        }
        if hardlink_handles.is_empty() {
            return false;
        }
        file_id(&path.join_to(&self.project.root)).is_ok_and(|handle| hardlink_handles.contains(&handle))
    }

    /// Whether what is at a path is what folay put there, or an edit it has seen and saved.
    pub fn is_ours(&self, path: &RelPath, placed: &Placed) -> bool {
        if let Some((link, target)) = &placed.link {
            if self.files.shows(path, *link, target) {
                return true;
            }
            // A save over a link can undo a write through it, even back to the last hash.
            if *link == Link::Symlink
                || placed.link_id.is_some_and(|id| link_id(&self.project.root.join(target)).ok() == Some(id))
            {
                return false;
            }
        }
        let now = self.there(path, Some(&placed.hash));
        now.ok().flatten().is_some_and(|now| {
            now == placed.hash
                || now.bytes() == placed.hash.bytes() && (placed.custom_mode || self.has_custom_mode(path))
        })
    }

    /// The paths of every layer that wait in its source, and those that clash.
    fn pending(&self) -> Result<BTreeMap<LayerName, [BTreeSet<RelPath>; 2]>> {
        std::thread::scope(|scope| {
            let mut asked = Vec::new();
            for (name, layer) in &self.layers {
                asked.push((name, scope.spawn(|| layer.waiting()), scope.spawn(|| layer.clashes())));
            }
            let answers = asked.into_iter();
            answers.map(|(name, waiting, clashes)| Ok((name.clone(), [joined(waiting)?, joined(clashes)?]))).collect()
        })
    }

    pub fn status(&mut self, selected: &[RelPath]) -> Result<Status> {
        let matches = |path: &RelPath| selected.is_empty() || selected.iter().any(|p| path == p || path.is_below(p));
        let mut paths = Vec::new();
        let pending = self.pending()?;
        let mut below_changed_all = self.below_changed_map()?;
        let mut status_engine: Option<Engine> = None;
        let mut problems = self.known_problems();
        problems.extend(self.nameless_settings()?);
        let unfinished = "its upload is not done, and its metadata waits. Run folay push";
        problems.extend(self.state.uploading.keys().map(|path| (path.to_string(), unfinished.to_owned())));
        let removed = self.removed(&pending, matches)?;
        let mut exposed = BTreeMap::new();
        for (path, entry) in &self.plan.entries {
            if !matches(path) {
                continue;
            }
            let mut item = PathStatus {
                path: path.clone(),
                layer: None,
                edits: None,
                generated: None,
                place: self.plan.place(path, entry),
                marks: Vec::new(),
                below: self.plan.below.get(path).cloned().unwrap_or_default(),
                below_changed: Vec::new(),
            };
            match entry {
                Entry::Generated { generator, .. } => {
                    item.generated = Some(generator.label());
                    item.place = entry.place();
                    match self.generated_marks(path, generator, &mut status_engine) {
                        Ok(marks) => item.marks = marks,
                        Err(error) => {
                            problems.insert(path.to_string(), format!("{error:#}"));
                        }
                    }
                }
                Entry::Linked { .. } | Entry::Separate { .. } => {
                    let Some((layer, edits)) = entry.layers() else { continue };
                    let [waiting, clashes] = pending.get(edits).context("the layer is not in use")?;
                    let edited = self.state.edited(self.holder(edits)?, path)?;
                    let marks = &mut item.marks;
                    let is_removed = removed.get(edits).is_some_and(|paths| paths.contains(path));
                    if matches!(edited, Some(Edited::Changed(_))) || waiting.contains(path) && !is_removed {
                        marks.push(Mark::Edited);
                    }
                    if self.is_clash(edits, path)?
                        || clashes.contains(path)
                        || self.failures(layer).any(|failure| failure.clashes.contains(path))
                        || self.state.override_clashes.contains_key(path)
                    {
                        marks.push(Mark::Clash);
                    }
                    let detached = Root::find(&self.state.roots, path)
                        .is_some_and(|(root, _)| !*exposed.entry(root).or_insert_with(|| self.is_exposed(root)));
                    let there = path.join_to(self.disk(path).root()).symlink_metadata();
                    if detached || there.map_or(true, |meta| meta.is_dir()) {
                        marks.push(Mark::Missing);
                    }
                    item.layer = Some(layer.clone());
                    item.edits = Some(edits.clone());
                    if self.state.unignored.contains(path) {
                        item.place = item.place.without_link();
                    }
                    item.below_changed = below_changed_all.remove(path).unwrap_or_default();
                }
            }
            paths.push(item);
        }
        let subset = |set: &BTreeSet<RelPath>| set.iter().filter(|p| matches(p)).cloned().collect::<BTreeSet<_>>();
        let left = subset(&self.plan.left);
        let is_in = |name: &str, path: &RelPath| name == path.as_str() || name.starts_with(&format!("{path}/"));
        let is_selected = |name: &&String| selected.is_empty() || selected.iter().any(|path| is_in(name, path));
        let skipped: BTreeSet<_> = self.skipped.iter().filter(is_selected).cloned().collect();
        ensure!(
            selected.is_empty()
                || !paths.is_empty()
                || !left.is_empty()
                || !skipped.is_empty()
                || !removed.is_empty()
                || self.faults().any(|(path, _)| matches(path)),
            "no matching paths in the overlay"
        );
        let status = Status {
            layers: self.layer_status()?,
            paths,
            removed,
            left,
            unignored: subset(&self.state.unignored),
            skipped,
            unwatched: self.lacks_watcher(),
            offers: self.offers.iter().map(|offer| offer.name().to_owned()).collect(),
            problems,
        };
        // The outputs of providers were compared only now, and they can be large.
        if status.paths.iter().any(|path| path.generated.is_some()) {
            self.state.store()?;
        }
        Ok(status)
    }

    /// What the next push takes out of each layer.
    fn removed(
        &mut self,
        pending: &BTreeMap<LayerName, [BTreeSet<RelPath>; 2]>,
        is_selected: impl Fn(&RelPath) -> bool,
    ) -> Result<BTreeMap<LayerName, BTreeSet<RelPath>>> {
        let mut removed = BTreeMap::new();
        for (name, [waiting, _]) in pending {
            let mut unsent = self.unsent(name, waiting)?;
            unsent.retain(|path, leaves| *leaves && is_selected(path));
            if !unsent.is_empty() {
                removed.insert(name.clone(), unsent.into_keys().collect());
            }
        }
        Ok(removed)
    }

    /// What the user should know although nothing failed.
    pub fn notices(&self) -> Vec<String> {
        let unused = self.layers.iter().filter_map(|(name, layer)| {
            let names = layer.source.history()?.unused().ok().filter(|names| !names.is_empty())?.join(", ");
            Some(format!("{name}: git's {names} is not used, since the settings name other remotes. Name it there too if you want it"))
        });
        self.offers.iter().map(Offer::notice).chain(unused).collect()
    }

    /// What failed with the remotes that a layer still has.
    pub fn failures(&self, name: &LayerName) -> impl Iterator<Item = &Failure> {
        let own = self.layers.get(name).and_then(|layer| layer.source.history()?.own().ok()).unwrap_or_default();
        self.state.failing.get(name).into_iter().flatten().filter(move |failure| match &failure.remote {
            Remote::Own(key) => own.is_empty() || own.iter().any(|own| own.key == *key),
            Remote::Upstream => true,
        })
    }

    fn layer_status(&self) -> Result<Vec<LayerStatus>> {
        let of = |name: &LayerName| {
            let (settings, layer) = (self.config.config.layer.get(name), self.layers.get(name));
            let history = layer.and_then(|layer| layer.source.history());
            let own = history.map_or(Ok(Default::default()), source::History::own)?;
            let distances = history.filter(|_| own.len() > 1).map(source::History::distances).transpose()?;
            let mut failed: Vec<_> = self.failures(name).collect();
            let mut remotes = Vec::new();
            for (own, counts) in distances.unwrap_or_default() {
                let is_its = |failure: &&Failure| failure.remote == Remote::Own(own.key.clone());
                let (its, others): (Vec<_>, Vec<_>) = failed.into_iter().partition(is_its);
                failed = others;
                // It is silent to a pull and to a push for one reason.
                let silent =
                    its.iter().filter(|failure| failure.is_silent).min_by_key(|failure| failure.since).copied();
                let its = its.into_iter().filter(|failure| !failure.is_silent).chain(silent);
                let settings = own.key.as_ref().and_then(|key| settings?.remotes.get(key));
                remotes.push(RemoteStatus {
                    name: own.name().to_owned(),
                    from: settings.and_then(|remote| remote.from.clone()),
                    is_fallback: settings.is_some_and(|remote| remote.fallback),
                    ahead: counts.map(|[ahead, _]| ahead),
                    behind: counts.map(|[_, behind]| behind),
                    unreachable_since: silent
                        .and_then(|failure| Some(failure.since.duration_since(SystemTime::UNIX_EPOCH).ok()?.as_secs())),
                    failed: its.map(|failure| failure.told(true)).collect(),
                });
            }
            let waits = history.and_then(|history| history.ensure_no_merge().err());
            let failed = failed.into_iter().map(|failure| failure.told(false));
            Ok(LayerStatus {
                name: name.clone(),
                from: settings.and_then(|layer| layer.from.clone()),
                problem: layer.and_then(|layer| layer.problem.clone()),
                failed: failed.chain(waits.map(|waits| format!("{waits:#}"))).collect(),
                remotes,
            })
        };
        self.config.order.iter().map(of).collect()
    }

    /// Settings that layers bring along for a layer that has another name here, or none.
    fn nameless_settings(&self) -> Result<BTreeMap<String, String>> {
        let mut found = BTreeMap::new();
        for name in &self.config.order {
            for other in config::parse::<Refused>(&self.places.accepted_text(Some(name))?)?.layer.into_keys() {
                let is_defined = self.config.config.layer.get(&other).is_some_and(|layer| layer.from.is_some());
                if !is_defined && !self.config.order.contains(&other) {
                    let advice =
                        format!("{name} has settings for it, and no layer has this name here. See folay clone --name");
                    found.insert(other.to_string(), advice);
                }
            }
        }
        Ok(found)
    }

    fn lacks_watcher(&self) -> bool {
        let is_timed = |trigger: &Trigger| matches!(trigger, Trigger::Change | Trigger::Every(_));
        let mut layers = self.config.layers();
        layers.any(|(_, layer)| layer.triggers().any(|(_, _, trigger)| is_timed(trigger))) && !self.project.is_watched()
    }

    fn generated_marks(&self, path: &RelPath, generator: &Generator, engine: &mut Option<Engine>) -> Result<Vec<Mark>> {
        let Some(hash) = self.path_fingerprint(path)? else { return Ok(vec![Mark::Missing]) };
        let has_put = matches!(generator, Generator::Provider { has_put: true, .. });
        let edited = self.state.placed.get(path).map_or(has_put, |placed| hash != placed.hash);
        if edited {
            return Ok(vec![Mark::Edited]);
        }
        if !self.is_dry()
            && let Generator::Provider { name, args, output: ProviderOutput::Path, .. } = generator
            && let Some(provider) = self.config.config.provider.get(name)
            && !provider.check.is_empty()
        {
            let engine = match engine {
                Some(engine) => engine,
                None => engine.insert(self.full_engine()?),
            };
            if command::check_path(&self.project.root, provider, engine, path.as_str(), args)? == Some(false) {
                return Ok(vec![Mark::Edited]);
            }
        }
        Ok(Vec::new())
    }

    /// What went wrong, by path or layer. A fault says more about its root than what followed from it.
    fn known_problems(&self) -> BTreeMap<String, String> {
        let faults = self.faults().map(|(root, reason)| (root.to_string(), reason.clone()));
        self.problems.clone().into_iter().chain(faults).collect()
    }

    /// Everything that did not work, for the user.
    pub fn troubles(&self) -> Vec<String> {
        let layers = self.layers.iter().filter_map(|(name, layer)| Some((name.to_string(), layer.problem.clone()?)));
        layers.chain(self.known_problems()).map(|(name, problem)| format!("{name}: {problem}")).collect()
    }
}
