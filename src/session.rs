use std::collections::{BTreeMap, BTreeSet, HashSet};
use std::path::{Component, Path, PathBuf};
use std::sync::Arc;

use anyhow::{Context, Result, bail, ensure};
use tempfile::TempDir;

use crate::access::{self, Access};
use crate::cli::Cli;
use crate::config::{Accept, LayerName, LinkTarget, Loaded, Places, ProviderOutput};
use crate::env;
use crate::files;
use crate::files::{Content, Files};
use crate::git::Git;
use crate::hide;
use crate::path::RelPath;
use crate::place::{self, Action, Step};
use crate::plan::{self, CONFIG, Entry, Generator, LayerView, Link, Plan, Root};
use crate::project::{IndexMode, Project, ProjectLock, Tracked};
use crate::source::{self, Opened, command};
use crate::state::{Edit, Edited, Holder, Placed, State};
use crate::status::{LayerStatus, Mark, PathStatus, Status};
use crate::template::Engine;

// A Unix handle per hardlink would exhaust the process's open-file limit. Windows file IDs require a live handle.
#[cfg(unix)]
type FileId = (u64, u64);
#[cfg(not(unix))]
type FileId = same_file::Handle;

fn file_id(path: &Path) -> std::io::Result<FileId> {
    #[cfg(unix)]
    {
        use std::os::unix::fs::MetadataExt;
        let meta = path.metadata()?;
        Ok((meta.dev(), meta.ino()))
    }
    #[cfg(not(unix))]
    same_file::Handle::from_path(path)
}

/// The project with its layers open, every edit found and saved, and the plan that follows from it.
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
    /// Paths where something is that cannot be read. They are left alone.
    pub blocked: BTreeSet<RelPath>,
    /// Repositories in the folders of the overlay. Their files are their own.
    pub skipped: BTreeSet<RelPath>,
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
    /// When set, `save_edits` does not auto-accept merged `folay.toml` files that arrived from a remote pull.
    pub skip_auto_accept: bool,
    can_link: Option<bool>,
    pub tracked: Tracked,
    _lock: ProjectLock,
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
}

impl Session {
    pub fn open(cli: &Cli) -> Result<Self> {
        Self::open_at(&cli.folder, &cli.set, cli.dry_run)
    }

    pub fn open_at(folder: &Path, set: &[String], dry_run: bool) -> Result<Self> {
        let git = Arc::new(Git::find()?);
        let project = Project::find(&git, folder)?;
        let lock = if dry_run { project.read_lock()? } else { project.lock()? };
        Self::open_with_lock(git, project, lock, set, dry_run)
    }

    pub fn try_open_at(folder: &Path, set: &[String], dry_run: bool) -> Result<Option<Self>> {
        let git = Arc::new(Git::find()?);
        let project = Project::find(&git, folder)?;
        let Some(lock) = project.try_lock()? else { return Ok(None) };
        Self::open_with_lock(git, project, lock, set, dry_run).map(Some)
    }

    fn open_with_lock(
        git: Arc<Git>,
        mut project: Project,
        lock: ProjectLock,
        set: &[String],
        dry_run: bool,
    ) -> Result<Self> {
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
            blocked: BTreeSet::new(),
            skipped: BTreeSet::new(),
            names: BTreeMap::new(),
            layers: BTreeMap::new(),
            failed: BTreeMap::new(),
            set: set.to_vec(),
            copies,
            regenerate: false,
            quiet: false,
            skip_auto_accept: false,
            can_link: None,
            tracked: Tracked::default(),
            git,
            project,
            places,
            _lock: lock,
        };
        session.load()?;
        Ok(session)
    }

    pub fn is_dry(&self) -> bool {
        self.copies.is_some()
    }

    pub fn load(&mut self) -> Result<()> {
        self.apply_config(None, None)
    }

    /// A settings change can bring additional layers through automatic approvals.
    /// Keep the whole change provisional until every new layer is usable.
    pub fn load_settings(&mut self, registering: Option<&LayerName>) -> Result<()> {
        let unavailable =
            self.layers.iter().filter(|(_, layer)| layer.problem.is_some()).map(|(name, _)| name.clone()).collect();
        self.apply_config(Some(&unavailable), registering)?;
        // Git can't check ignore rules through a directory link. Keep the change provisional until
        // Git has seen each newly protected file at its final location.
        if !self.is_dry() && self.plan.protected.iter().any(|p| Root::find(&self.state.roots, p).is_some()) {
            self.arrange_working()?;
            hide::hide(&self.git, &self.project, &self.plan, &mut self.state)?;
        }
        self.places.save_pending()
    }

    fn load_plan(&mut self) -> Result<()> {
        self.layers.clear();
        for name in self.config.order.clone() {
            self.reopen(&name);
        }
        self.resolve()
    }

    fn reload_plan(&mut self) -> Result<()> {
        self.config = Loaded::new(&self.places, &self.set)?;
        self.load_plan()
    }

    fn save_and_review(&mut self, strict: bool) -> Result<bool> {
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

    /// Each round of approvals can introduce new layers and offers.
    fn apply_config(
        &mut self,
        unavailable: Option<&BTreeSet<LayerName>>,
        registering: Option<&LayerName>,
    ) -> Result<()> {
        // A checkout must save private edits even while the user is halfway through editing the config.
        self.tracked = self.project.tracked(&self.git)?;
        if !self.is_dry() {
            self.park_sparse()?;
            self.finish_checkout()?;
        }
        self.names = self.project.names(&self.git)?;
        self.config = Loaded::new(&self.places, &self.set)?;
        if let Some(name) = registering {
            ensure!(
                self.config.order.contains(name),
                "the effective stack excludes {name}, check folay config --origin stack"
            );
        }
        self.load_plan()?;
        self.rejoin_files()?;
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
        if !self.plan.roots.is_empty() {
            let can_link = *self.can_link.get_or_insert_with(|| source::can_link(&self.project).unwrap_or(false));
            ensure!(can_link, "private working links require symlinks, use copy or protected on this system");
            self.check_working()?;
        }
        if !self.plan.sparse.is_empty() {
            crate::sparse::check(&self.git, &self.project)?;
        }
        if self.is_dry() {
            self.state.unignored = hide::unignored(&self.git, &self.project, &self.plan, &self.state)?;
        } else {
            self.remember_replacements(false)?;
            hide::hide(&self.git, &self.project, &self.plan, &mut self.state)?;
            if !self.plan.sparse.is_empty() {
                crate::auto::require_checkout(&self.git, &self.project)?;
            }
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
                && let Some(step) = self.step(path, entry, &HashSet::new())?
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
                Ok(Some(Content::File { bytes, .. })) => self.state.replace(path, &bytes)?,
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
        let defined = self.config.config.layer.get(name);
        let needs_probe =
            defined.is_some_and(|l| l.place.is_none() && l.access.as_ref().is_none_or(Access::is_inherit));
        let can_link = if needs_probe {
            match self.can_link {
                Some(v) => v,
                None => {
                    let v = source::can_link(&self.project).unwrap_or(false);
                    self.can_link = Some(v);
                    v
                }
            }
        } else {
            true
        };
        let opened = defined.with_context(|| format!("no config defines the layer {name}")).and_then(|layer| {
            source::open(
                &self.git,
                &self.project,
                &self.full_engine()?,
                &self.config.config.layer,
                name,
                layer,
                can_link,
            )
        });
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

    fn prepare(&self, layer: &mut Opened) -> Result<()> {
        if let Some(problem) = self.failed.get(&layer.holder) {
            anyhow::bail!("{problem}");
        }
        // A dry run leaves the clones alone. Preparing could replace one whose address changed.
        let clone = layer.source.history().and_then(source::History::owned_path);
        if !self.is_dry() || !clone.is_some_and(|clone| clone.starts_with(&self.project.git_dir)) {
            layer.source.prepare()?;
        }
        ensure!(
            layer.source.is_there() || self.placed_from(&layer.holder).is_empty(),
            "the folder it had is gone. If the layer is meant to be empty now, create the folder"
        );
        layer.files = layer.source.files()?;
        Ok(())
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
                    Edit::Changed { .. } => files.insert(path.clone()),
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
                !self.blocked.contains(*path)
                    && matches!(entry, Entry::Separate { inplace: true, .. })
                    && !self.plan.parked_path(path)
                    && entry.layers().is_some_and(|(from, _)| from == name)
            });
            layer.source.supply(&own.map(|(path, _)| path.clone()).collect())?;
        }
        Ok(())
    }

    fn find_offers(&self) -> Result<Vec<Offer>> {
        let mut offers = Vec::new();
        let layers = self.config.order.iter().filter(|name| self.layers.get(name).is_some_and(|l| l.problem.is_none()));
        for from in std::iter::once(None).chain(layers.map(Some)) {
            let offered = match from {
                Some(layer) => self.settings_of(layer)?,
                None => self.project.settings(&self.git)?,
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

    pub(crate) fn project_link(&self, path: &RelPath, target: &Path) -> Option<PathBuf> {
        let logical = path.resolved(target)?;
        let root = self.disk(path).root();
        let parent = path.as_path().parent().map_or_else(|| root.to_owned(), |parent| root.join(parent));
        files::relative_path(&parent, &self.project.root.join(logical.as_path()))
    }

    pub(crate) fn logical_link(&self, path: &RelPath, target: &Path) -> Option<PathBuf> {
        if target.components().any(|component| matches!(component, Component::RootDir | Component::Prefix(_))) {
            return None;
        }
        let root = self.disk(path).root();
        let parent = path.as_path().parent().map_or_else(|| root.to_owned(), |parent| root.join(parent));
        let full = files::plain(&parent.join(target));
        let logical = full.strip_prefix(&self.project.root).ok()?;
        let text =
            logical.components().map(|component| component.as_os_str().to_str()).collect::<Option<Vec<_>>>()?.join("/");
        let logical = RelPath::parse(&text).ok()?;
        files::relative_path(path.as_path().parent().unwrap_or_else(|| Path::new("")), logical.as_path())
    }

    fn project_content(&self, path: &RelPath, content: Content) -> Result<Content> {
        if self.plan.link_target(path) == Some(LinkTarget::Project)
            && let Content::Link(target) = content
        {
            let target = self
                .project_link(path, &target)
                .with_context(|| format!("{path}: link target is outside the project"))?;
            return Ok(Content::Link(target));
        }
        Ok(content)
    }

    /// Brings the project folder in line with the plan.
    pub fn settle(&mut self) -> Result<()> {
        self.settle_inner(true)
    }

    /// Places layer files only (used before pulling layers so generated path providers do not fetch twice).
    pub fn settle_layers_only(&mut self) -> Result<()> {
        self.settle_inner(false)
    }

    fn settle_inner(&mut self, include_generated: bool) -> Result<()> {
        let moved = self.arrange_working()?;
        let sparse = self.sync_sparse()?;
        if !self.is_dry() && (moved || sparse || self.state.protected != self.plan.protected) {
            self.state.protected.clone_from(&self.plan.protected);
            hide::hide(&self.git, &self.project, &self.plan, &mut self.state)?;
        }
        let steps = self.steps();
        if self.is_dry() {
            if !self.quiet {
                for step in &steps {
                    step.announce();
                }
                if include_generated {
                    self.announce_generated_dry();
                }
            }
            return Ok(());
        }
        let releasing = steps.iter().any(|step| step.placed.is_none());
        let (private, direct): (Vec<_>, Vec<_>) =
            steps.into_iter().partition(|step| Root::find(&self.state.roots, &step.path).is_some());
        for (path, error) in place::apply(&self.files, &mut self.state, direct, self.quiet)? {
            self.problems.insert(path.to_string(), format!("{error:#}"));
        }
        if let Some(working) = &self.working {
            if !private.is_empty() {
                for (path, error) in place::apply(working, &mut self.state, private, self.quiet)? {
                    self.problems.insert(path.to_string(), format!("{error:#}"));
                }
            }
            self.expose_working()?;
        }
        if include_generated {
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
        self.remember_replacements(include_generated)?;
        if moved
            || releasing
            || !given_back.is_empty()
            || self.plan.entries.keys().any(|p| p.as_path().ends_with(".gitignore"))
        {
            hide::hide(&self.git, &self.project, &self.plan, &mut self.state)?;
            self.detach_unignored()?;
        }
        crate::auto::sync_hooks(&self.git, &self.project, &self.config, !self.plan.sparse.is_empty())?;
        self.refresh_replaced()?;
        self.state.store()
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
            if self.blocked.contains(&path) {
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
        let action = if self.is_link_with(path, hardlinks) {
            Some(Action::Replace(content))
        } else if existing.as_ref() == Some(&content) {
            None
        } else {
            if let Some(prev) = &existing {
                self.keep_before_generation(path, prev)?;
            }
            Some(Action::Write(content))
        };
        let reapply_access = !access.is_inherit();
        let is_replaced = self.plan.replaces.contains(path);
        Ok(Some(Step { path: path.clone(), action, placed: Some(placed), access, reapply_access, is_replaced }))
    }

    fn keep_before_generation(&mut self, path: &RelPath, prev: &Content) -> Result<()> {
        if self.state.placed.get(path).is_some_and(|placed| self.is_ours(path, placed)) {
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
        let current = self.path_fingerprint(path)?;
        let edited = current.as_ref().is_some_and(|hash| self.state.placed.get(path).is_none_or(|p| p.hash != *hash));
        if edited && (has_put || !self.regenerate) {
            return Ok(());
        }
        let provider =
            self.config.config.provider.get(name).with_context(|| format!("unknown provider {name:?}"))?.clone();
        let project_exec = self.project_executable(path, access)?;
        let get = current.is_none()
            || self.regenerate
                && command::check_path(&self.project.root, &provider, engine, path.as_str(), args)? != Some(true);
        if get {
            if edited {
                ensure!(
                    !current.as_ref().is_some_and(|hash| hash.starts_with("dir:")),
                    "{path} contains local files. Move it aside before fetching from {name}"
                );
                if let Some(prev) = self.files.read(path)? {
                    self.keep_before_generation(path, &prev)?;
                }
            }
            if current.as_ref().is_some_and(|hash| !hash.starts_with("dir:")) {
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
    pub fn path_fingerprint(&self, path: &RelPath) -> Result<Option<String>> {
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
            Some(meta) if meta.is_dir() => Ok(Some(dir_hash(&full)?)),
            Some(meta) if meta.is_file() => self.files.hash_of(path),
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
                && self.is_ours(path, placed);
            let remove = if placed.hash.starts_with("dir:") { Action::RemoveDir } else { Action::Remove };
            ours.then_some(remove)
        };
        Ok(Some(Step {
            path: path.clone(),
            action,
            placed: None,
            access: Access::Inherit,
            reapply_access: false,
            is_replaced: false,
        }))
    }

    fn steps(&mut self) -> Vec<Step> {
        let mut steps = Vec::new();
        let mut problems = Vec::new();
        let hardlink_handles = self.hardlink_handles();
        // Removals run before writes so a removed symlink can never be traversed by a newly placed file.
        for (path, placed) in &self.state.placed {
            if self.plan.parked_path(path) {
                continue;
            }
            match self.release_step(path, placed) {
                Ok(step) => steps.extend(step),
                Err(error) => problems.push((path.to_string(), format!("{error:#}"))),
            }
        }
        for (path, entry) in &self.plan.entries {
            if self.blocked.contains(path) || self.plan.parked_path(path) || matches!(entry, Entry::Generated { .. }) {
                continue;
            }
            match self.step(path, entry, &hardlink_handles) {
                Ok(step) => steps.extend(step),
                Err(error) => {
                    problems.push((path.to_string(), format!("{error:#}")));
                    if self.should_remove_refused(path, entry, &error) {
                        steps.push(Step {
                            path: path.clone(),
                            action: Some(Action::Remove),
                            placed: None,
                            access: Access::Inherit,
                            reapply_access: false,
                            is_replaced: false,
                        });
                    }
                }
            }
        }
        // Validate every symlink in the plan (both newly written and already on disk) against the real project root
        // and all planned symlinks across layers. Folay-managed links to layer regular files are treated as files.
        let managed_files: BTreeSet<RelPath> = self
            .plan
            .entries
            .iter()
            .filter(|(_, entry)| matches!(entry, Entry::Linked { .. }))
            .map(|(path, _)| path.clone())
            .collect();
        let mut all_links: BTreeMap<RelPath, std::path::PathBuf> = BTreeMap::new();
        for step in &steps {
            match &step.action {
                Some(Action::Write(Content::Link(target)) | Action::Replace(Content::Link(target))) => {
                    all_links.insert(step.path.clone(), target.clone());
                }
                None if step.placed.as_ref().is_some_and(|placed| placed.hash.starts_with("link:")) => {
                    if let Ok(Some(Content::Link(target))) = self.shown(&step.path) {
                        all_links.insert(step.path.clone(), target);
                    }
                }
                _ => {}
            }
        }
        if !all_links.is_empty() {
            let mut safe = Vec::with_capacity(steps.len());
            for step in steps {
                if let Some(target) = all_links.get(&step.path)
                    && !self.safe_link(&step.path, target, &|rel| {
                        if let Some(t) = all_links.get(rel) {
                            crate::files::Hop::Link(t.clone())
                        } else if managed_files.contains(rel) {
                            crate::files::Hop::File
                        } else {
                            crate::files::Hop::Disk
                        }
                    })
                {
                    problems.push((step.path.to_string(), "symlink leads outside the project or into .git".to_owned()));
                    if self.state.placed.contains_key(&step.path)
                        && !self.has_saved_edit(&step.path)
                        && step.path.join_to(&self.project.root).is_symlink()
                    {
                        safe.push(Step {
                            path: step.path,
                            action: Some(Action::Remove),
                            placed: None,
                            access: Access::Inherit,
                            reapply_access: false,
                            is_replaced: false,
                        });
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
            placed.version.as_ref().is_some_and(|(_, ver)| *ver == placed.hash) && self.is_ours(path, placed)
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

    /// What to do at a path. Nothing if its layer cannot be used. A path the project un-ignores is never a link, since
    /// git filters files only and would take the link.
    fn step(&self, path: &RelPath, entry: &Entry, hardlink_handles: &HashSet<FileId>) -> Result<Option<Step>> {
        let Some((from_name, edits_name)) = entry.layers() else { return Ok(None) };
        let from = self.layer(from_name)?;
        if from.problem.is_some() {
            return Ok(None);
        }
        let original = from.source.read(path)?;
        let version = original.as_ref().map(|content| (from.holder.clone(), content.hash()));
        // Reuse `original` when there is no saved edit, avoiding a second source read per file.
        let destination = self.holder(edits_name)?;
        let content = match self.state.edited(destination, path)? {
            Some(Edited::Changed(edited)) => edited,
            _ if edits_name == from_name => {
                original.clone().with_context(|| format!("the layer {from_name} lost it"))?
            }
            _ => match self.state.edited(&from.holder, path)? {
                Some(Edited::Changed(edited)) => edited,
                Some(Edited::Gone) => bail!("the layer {from_name} lost it"),
                None => original.clone().with_context(|| format!("the layer {from_name} lost it"))?,
            },
        };
        let mut content = content;
        let access = entry.access().clone();
        content = self.project_content(path, content)?;
        self.match_project_mode(path, &mut content, &access)?;
        if let Entry::Linked { link, .. } = entry
            && matches!(&original, Some(original @ Content::File { .. }) if *original == content)
            && self.state.edit(&from.holder, path).is_none()
            && let Some(target) = from.on_disk(path)
            && !self.state.unignored.contains(path)
        {
            let action = (!self.files.shows(path, *link, &target)).then(|| Action::Link(*link, target.clone()));
            let link = Some((*link, self.files.relative(&target)));
            let placed = Placed {
                hash: content.hash(),
                version,
                edits: Some(destination.clone()),
                link,
                writing: false,
                custom_mode: false,
            };
            return Ok(Some(Step {
                path: path.clone(),
                action,
                placed: Some(placed),
                access: Access::Inherit,
                reapply_access: false,
                is_replaced: self.plan.replaces.contains(path),
            }));
        }
        if !access.is_inherit()
            && let Content::File { private, .. } = &mut content
        {
            *private = true;
        }
        let custom_mode = matches!(&access, Access::Custom(spec) if spec.mode.is_some());
        let hash = if custom_mode { content.bytes_hash() } else { content.hash() };
        let placed =
            Placed { hash, version, edits: Some(destination.clone()), link: None, writing: false, custom_mode };
        let action = if self.is_link_with(path, hardlink_handles) {
            Some(Action::Replace(content))
        } else {
            // A retiring provider removes its whole tree before these files are placed.
            let retiring =
                path.folders().any(|dir| self.state.placed.get(&dir).is_some_and(|p| p.hash.starts_with("dir:")));
            let on_disk = if retiring { None } else { self.disk(path).read(path)? };
            let unchanged = if custom_mode {
                on_disk.as_ref().is_some_and(|disk| disk.bytes_hash() == content.bytes_hash())
            } else {
                on_disk.as_ref() == Some(&content)
            };
            if unchanged { None } else { Some(Action::Write(content)) }
        };
        let reapply_access = !access.is_inherit();
        Ok(Some(Step {
            path: path.clone(),
            action,
            placed: Some(placed),
            access,
            reapply_access,
            is_replaced: self.plan.replaces.contains(path),
        }))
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
    fn is_link_with(&self, path: &RelPath, hardlink_handles: &HashSet<FileId>) -> bool {
        if let Some(placed) = self.state.placed.get(path)
            && let Some((link, target)) = &placed.link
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
        let linked = placed.link.as_ref().is_some_and(|(link, target)| self.files.shows(path, *link, target));
        if linked {
            return true;
        }
        if !placed.hash.starts_with("dir:") && (self.has_custom_mode(path) || placed.custom_mode) {
            let expected = placed.hash.split_whitespace().next().unwrap_or(&placed.hash);
            return self.disk(path).bytes_hash_of(path).ok().flatten().is_some_and(|hash| hash == expected);
        }
        let hash =
            if placed.hash.starts_with("dir:") { self.path_fingerprint(path) } else { self.disk(path).hash_of(path) };
        hash.ok().flatten().is_some_and(|hash| placed.hash == hash)
    }

    pub fn status(&self, selected: &[RelPath]) -> Result<Status> {
        let matches = |path: &RelPath| selected.is_empty() || selected.iter().any(|p| path == p || path.is_below(p));
        let mut paths = Vec::new();
        let (mut waiting, mut clashes) = (BTreeMap::new(), BTreeMap::new());
        for (name, layer) in &self.layers {
            waiting.insert(name, layer.waiting()?);
            clashes.insert(name, layer.clashes()?);
        }
        let mut below_changed_all = self.below_changed_map()?;
        let mut status_engine: Option<Engine> = None;
        let mut problems = self.problems.clone();
        for (path, entry) in &self.plan.entries {
            if !matches(path) {
                continue;
            }
            match entry {
                Entry::Generated { generator, .. } => {
                    let marks = match self.generated_marks(path, generator, &mut status_engine) {
                        Ok(marks) => marks,
                        Err(error) => {
                            problems.insert(path.to_string(), format!("{error:#}"));
                            Vec::new()
                        }
                    };
                    paths.push(PathStatus {
                        path: path.clone(),
                        layer: None,
                        edits: None,
                        generated: Some(generator.label()),
                        place: entry.place(),
                        marks,
                        below: self.plan.below.get(path).cloned().unwrap_or_default(),
                        below_changed: Vec::new(),
                    });
                }
                Entry::Linked { .. } | Entry::Separate { .. } => {
                    let Some((layer, edits)) = entry.layers() else { continue };
                    let is_in =
                        |paths: &BTreeMap<_, BTreeSet<_>>| paths.get(edits).is_some_and(|paths| paths.contains(path));
                    let edited = self.state.edited(self.holder(edits)?, path)?;
                    let mut marks = Vec::new();
                    if matches!(edited, Some(Edited::Changed(_))) || is_in(&waiting) {
                        marks.push(Mark::Edited);
                    }
                    if matches!(&edited, Some(Edited::Changed(content)) if crate::edits::is_marked(content))
                        || is_in(&clashes)
                        || self.state.auto_clashes.get(layer).is_some_and(|p| p.contains(path))
                        || self.state.override_clashes.contains_key(path)
                    {
                        marks.push(Mark::Clash);
                    }
                    if path.join_to(self.disk(path).root()).symlink_metadata().is_err() {
                        marks.push(Mark::Missing);
                    }
                    let below = self.plan.below.get(path).cloned().unwrap_or_default();
                    let below_changed = below_changed_all.remove(path).unwrap_or_default();
                    paths.push(PathStatus {
                        path: path.clone(),
                        layer: Some(layer.clone()),
                        edits: Some(edits.clone()),
                        generated: None,
                        place: if self.state.unignored.contains(path) {
                            self.plan.place(path, entry).without_link()
                        } else {
                            self.plan.place(path, entry)
                        },
                        marks,
                        below,
                        below_changed,
                    });
                }
            }
        }
        let from = |name| self.config.config.layer.get(name).and_then(|layer| layer.from.clone());
        let layers = self.config.order.iter().map(|name| LayerStatus {
            name: name.clone(),
            from: from(name),
            problem: self.layers.get(name).and_then(|layer| layer.problem.clone()),
        });
        let subset = |set: &BTreeSet<RelPath>| set.iter().filter(|p| matches(p)).cloned().collect::<BTreeSet<_>>();
        let left = subset(&self.plan.left);
        let skipped = subset(&self.skipped);
        ensure!(
            selected.is_empty() || !paths.is_empty() || !left.is_empty() || !skipped.is_empty(),
            "no matching paths in the overlay"
        );
        Ok(Status {
            layers: layers.collect(),
            paths,
            left,
            unignored: subset(&self.state.unignored),
            skipped,
            offers: self.offers.iter().map(|offer| offer.name().to_owned()).collect(),
            problems,
        })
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

    /// Everything that did not work, for the user.
    pub fn troubles(&self) -> Vec<String> {
        let layers = self.layers.iter().filter_map(|(name, layer)| Some((name.to_string(), layer.problem.clone()?)));
        let others = self.problems.iter().map(|(name, problem)| (name.clone(), problem.clone()));
        layers.chain(others).map(|(name, problem)| format!("{name}: {problem}")).collect()
    }
}

/// Include empty directories and links by name so adding either keeps the whole tree on removal.
fn dir_hash(root: &Path) -> Result<String> {
    let mut stack = vec![root.to_owned()];
    let mut hasher = blake3::Hasher::new();
    while let Some(dir) = stack.pop() {
        let mut entries = std::fs::read_dir(&dir)?.collect::<std::io::Result<Vec<_>>>()?;
        entries.sort_by_key(std::fs::DirEntry::file_name);
        for entry in entries {
            let path = entry.path();
            let meta = path.symlink_metadata()?;
            hasher.update(path.strip_prefix(root)?.as_os_str().as_encoded_bytes());
            hasher.update(b"\0");
            if meta.is_dir() {
                hasher.update(b"d");
                stack.push(path);
            } else if meta.is_symlink() {
                hasher.update(b"l");
                hasher.update(std::fs::read_link(path)?.as_os_str().as_encoded_bytes());
                hasher.update(b"\0");
            } else {
                ensure!(meta.is_file(), "{} is not a regular file", path.display());
                hasher.update(b"f");
                hasher.update(&meta.len().to_le_bytes());
                hasher.update_reader(&mut std::fs::File::open(path)?)?;
            }
        }
    }
    Ok(format!("dir:{}", hasher.finalize().to_hex()))
}
