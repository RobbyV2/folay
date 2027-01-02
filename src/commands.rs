use std::collections::{BTreeMap, BTreeSet};
use std::ffi::OsString;
use std::io::{IsTerminal, Write};
use std::path::{Path, PathBuf};
use std::process::ExitStatus;
use std::time::SystemTime;

use anyhow::{Context, Result, bail, ensure};
use serde::Serialize;
use similar::TextDiff;

use crate::cli::CloneArgs;
use crate::config::{self, Conflict, Flow, LayerName, Location, Refused, RemoteKey, RemoteName, Rule, When};
use crate::edits::{Joined, clash_text, is_marked};
use crate::files::{self, Content, Files, Newer};
use crate::git::Repo;
use crate::path::{Pattern, RelPath};
use crate::plan::{CONFIG, Entry, Generator, Root};
use crate::session::Session;
use crate::source::{
    self, Answered, ConflictRules, History, HistoryLock, Kind, PullMode, Pushed, Remote, Step, Waits, Way, command,
};
use crate::state::{Base, Edit, Edited, Failure, OverrideBase, Placed};
use crate::sync::{self, Chosen, Remotes, Via};
use crate::template::Engine;

const ATTEMPTS: usize = 5;

struct Removal {
    take: Option<LayerName>,
    ordinary: bool,
    content: Option<Content>,
}

/// Commits that were not merged, since both sides changed these paths of the layer.
#[derive(Debug)]
struct Clash {
    paths: BTreeSet<RelPath>,
    text: String,
}

impl std::fmt::Display for Clash {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        f.write_str(&self.text)
    }
}

impl std::error::Error for Clash {}

impl Session {
    /// Changes settings and puts them into effect. If a layer cannot be used with them, the previous settings stay.
    pub fn set(&mut self, to: &Location, settings: &[(&str, Option<&str>)]) -> Result<()> {
        self.change_settings(to, settings, None)
    }

    fn change_settings(
        &mut self,
        to: &Location,
        settings: &[(&str, Option<&str>)],
        registering: Option<&LayerName>,
    ) -> Result<()> {
        let change = |text: &str| {
            settings.iter().try_fold(text.to_owned(), |text, (key, value)| config::edited(&text, key, *value))
        };
        let text = self.settings_text(to)?;
        let new = change(&text)?;
        match to {
            Location::Local => self.places.stage(self.places.local(), new)?,
            Location::User => self.places.stage(self.places.user(), new)?,
            Location::Layer(layer) => {
                // What was offered and not reviewed stays an offer.
                config::parse::<Refused>(&new)?;
                let accepted = self.places.accepted_text(Some(layer))?;
                self.places.accept(Some(layer), &change(&accepted)?)?;
                self.write_layer_settings(layer, &new)?;
            }
        }
        let known = self.faults().map(|(root, _)| root.clone()).collect();
        let previous = std::mem::take(&mut self.plan);
        let result = self.load_settings(&known, registering);
        if result.is_err() {
            self.places.discard_pending();
            self.state.discard_inputs(&previous, &self.files)?;
            if let Location::Layer(layer) = to {
                self.write_layer_settings(layer, &text)?;
            }
            self.load()?;
            self.settle_layers_only()?;
        }
        result
    }

    fn write_layer_settings(&mut self, name: &LayerName, text: &str) -> Result<()> {
        let path = RelPath::parse(CONFIG)?;
        let layer = self.layer(name)?;
        let (holder, own) = (layer.holder.clone(), layer.source.read(&path).ok().flatten());
        let is_own = own.as_ref().map_or(text.is_empty(), |own| *own == Content::text(text));
        if is_own {
            self.state.forget(&holder, &path)
        } else {
            self.state.save(&holder, &path, &Content::text(text), Base::of(own))
        }
    }

    fn settings_text(&self, at: &Location) -> Result<String> {
        match at {
            Location::Local => self.places.text(&self.places.local()),
            Location::User => self.places.text(&self.places.user()),
            Location::Layer(layer) => self.settings_of(layer),
        }
    }

    /// Where settings go: the named place or the top layer, and this machine if there is no layer.
    pub fn location(&self, named: Option<&str>) -> Result<Location> {
        match (named, self.config.order.last()) {
            (Some(name), _) => {
                let location = Location::parse(name)?;
                if let Location::Layer(layer) = &location {
                    self.layer(layer)?;
                }
                Ok(location)
            }
            (None, Some(top)) => Ok(Location::Layer(top.clone())),
            (None, None) => Ok(Location::Local),
        }
    }

    /// The source is opened first. If that fails, no settings are written.
    pub fn clone_layer(&mut self, folder: &Path, args: &CloneArgs) -> Result<()> {
        let stored = |text: &str| self.clone_address(folder, text, args.relative);
        let from = stored(&args.source)?;
        let name = match &args.name {
            Some(name) => LayerName::parse(name)?,
            None => LayerName::parse(&name_of(&self.address(&from)?)).context("name the layer with --name")?,
        };
        let known = self.config.config.layer.get(&name);
        let taken = known.is_some_and(|layer| layer.from.is_some()) || self.config.order.contains(&name);
        ensure!(!taken, "there is a layer {name} already, choose another name with --name");
        let place = args.place.map(|place| place.to_string());
        let values = [
            ("from", Some(&from)),
            ("ref", args.r#ref.as_ref()),
            ("dir", args.dir.as_ref()),
            ("place", place.as_ref()),
        ];
        let mut definition = Vec::new();
        for (key, value) in values {
            if let Some(value) = value {
                definition.push((format!("layer.{name}.{key}"), config::quoted_value(value)));
            }
        }
        for text in &args.remote {
            let (remote, address) = text.split_once('=').map_or((text.as_str(), None), |(name, at)| (name, Some(at)));
            let key = format!("layer.{name}.remotes.{}", RemoteName::parse(remote)?.as_str());
            definition.push(match address {
                None => (key, "{}".to_owned()),
                Some(path) => (format!("{key}.from"), config::quoted_value(&stored(path)?)),
            });
        }
        // A layer on top is the user's, and what is below it may be shared with others who have no use for it.
        let named = if args.top && args.to.is_none() { Some("local") } else { args.to.as_deref() };
        let to = self.location(named)?;
        let include = |mut stack: Vec<LayerName>| {
            let place = if args.top { stack.len() } else { stack.len().saturating_sub(1) };
            stack.insert(place, name.clone());
            list(&stack)
        };
        definition.push(("stack".to_owned(), include(self.stack_at(&to)?)));
        if let Some(accept) = &args.accept {
            let key = format!("layer.{name}.accept");
            let value = config::quoted_value(accept);
            if matches!(to, Location::Layer(_)) {
                self.stage_local(&key, &value)?;
            } else {
                definition.push((key, value));
            }
        }
        // A project-local stack overrides the one in the user file, so update both in the same change.
        if to == Location::User && self.places.has_project_stack()? {
            self.stage_local("stack", &include(self.config.root.clone()))?;
        }
        let settings: Vec<_> = definition.iter().map(|(key, value)| (key.as_str(), Some(value.as_str()))).collect();
        self.change_settings(&to, &settings, Some(&name))?;
        // A new private clone fetched while opening. A checkout the user already has may be behind, and so may a remote.
        let is_known = |history: &History| history.owned_path().is_some() && args.remote.is_empty();
        if self.layer(&name)?.source.history().is_some_and(|history| !is_known(history)) {
            let mut chosen = self.select(&[], &Via::All, Flow::Pull)?;
            chosen.retain(|other, _| *other == name);
            self.pull(&chosen, false, PullMode::Manual)?;
        }
        Ok(())
    }

    /// Literal arguments start in the caller's folder. Stored paths and templates start at the project root.
    fn clone_address(&self, folder: &Path, text: &str, relative: bool) -> Result<String> {
        if source::is_url(text) || text.contains("{{") || text.contains("{%") || text.contains("{#") {
            return Ok(text.to_owned());
        }
        if !relative {
            return files::portable(folder, text);
        }
        let path = files::expand_tilde(&files::strip_verbatim(&folder.canonicalize()?), text)?;
        // A secondary remote can be offline when the layer is registered.
        let target = path.canonicalize().map_or_else(|_| files::plain(&path), |p| files::strip_verbatim(&p));
        let root = files::strip_verbatim(&self.project.root.canonicalize()?);
        let local = files::relative_path(&root, &target).context("cannot make this path relative to the project")?;
        let value = local.to_str().context("a layer address must be UTF-8")?;
        let mut value = if cfg!(windows) { value.replace('\\', "/") } else { value.to_owned() };
        if value == "~" || value.starts_with("~/") || source::is_url(&value) {
            value.insert_str(0, "./");
        }
        Ok(value)
    }

    /// Settings name their layer, so one repository has to get one name on every device, also from a checkout.
    fn address(&self, from: &str) -> Result<String> {
        let from = self.full_engine()?.render(from, None, None)?;
        ensure!(!from.is_empty(), "the layer source resolved to an empty path");
        if !source::is_url(&from) {
            let path = files::expand_tilde(&self.project.root, &from)?;
            if path.join(".git").exists()
                && let Some(origin) = self.git.ask(&Repo::at(&path), &["config", "--get", "remote.origin.url"])?
            {
                return Ok(origin);
            }
        }
        Ok(from)
    }

    fn stage_local(&mut self, key: &str, value: &str) -> Result<()> {
        let local = self.settings_text(&Location::Local)?;
        self.places.stage(self.places.local(), config::edited(&local, key, Some(value))?)
    }

    /// The stack a place has or, if it has none, the one it would replace. User config never inherits project-local layers.
    fn stack_at(&self, at: &Location) -> Result<Vec<LayerName>> {
        let own = config::parse::<config::Anything>(&self.settings_text(at)?)?.stack;
        Ok(match at {
            _ if !own.is_empty() => own,
            Location::User => Vec::new(),
            Location::Layer(layer) => vec![layer.clone()],
            Location::Local => self.config.root.clone(),
        })
    }

    pub fn add(
        &mut self,
        paths: &[RelPath],
        to: Option<&LayerName>,
        from: Option<&str>,
        place: Option<config::Place>,
    ) -> Result<()> {
        self.project.check_paths(paths)?;
        if let Some(name) = to
            && let Some(problem) = &self.layer(name)?.problem
        {
            bail!("{name}: {problem}");
        }
        if let Some(provider_name) = from {
            return self.add_from_provider(paths, to, provider_name);
        }
        ensure!(!self.config.order.is_empty(), "there is no layer to add to. Add one with: folay clone <source>");
        // Resolve overlapping inputs against the same plan before moving any edits or changing folder rules.
        let mut files = BTreeSet::new();
        let mut rules = BTreeMap::new();
        for path in paths {
            self.check_add_target(path, to)?;
            let full = path.join_to(&self.project.root);
            let folder = self.state.roots.get(path) == Some(&crate::plan::Root::Directory)
                || full.is_dir() && !full.is_symlink();
            if place == Some(config::Place::Directory)
                || !folder
                    && matches!(place, Some(config::Place::Backed | config::Place::Sparse | config::Place::Protected))
            {
                ensure!(!self.tracked.claims(path), "{path} belongs to the project on this branch");
            }
            if folder {
                if to.is_some() {
                    for file in self.files_below(path) {
                        if !self.plan.is_generated(&file) {
                            self.check_add_target(&file, to)?;
                            files.insert(file);
                        }
                    }
                }
                rules.insert(format!("{}/", Pattern::naming(path)), path);
            } else {
                ensure!(place != Some(config::Place::Directory), "{path}: directory placement needs a folder");
                if place.is_some() {
                    rules.insert(Pattern::naming(path), path);
                }
                // Changing placement alone must not turn a lower layer's file into an override.
                if place.is_none() || to.is_some() || !self.plan.entries.contains_key(path) {
                    files.insert(path.clone());
                }
            }
        }
        for file in files {
            self.add_file(&file, to)?;
        }
        if rules.is_empty() {
            return self.load();
        }
        self.add_rules(rules, to, place)
    }

    fn check_add_target(&self, path: &RelPath, to: Option<&LayerName>) -> Result<()> {
        ensure!(!self.plan.parked_path(path), "{path} belongs to the project on this branch");
        ensure!(!self.plan.is_generated(path), "{path} is generated and cannot be added to a layer");
        if let Some(name) = to {
            ensure!(self.plan.may_have(name, path), "{path}: the current path rules exclude layer {name}");
        }
        Ok(())
    }

    fn add_rule(&mut self, pattern: &str, rule: &str) -> Result<()> {
        let local = config::parse::<config::Anything>(&self.settings_text(&Location::Local)?)?;
        let to = if local.paths.contains_key(pattern) { Location::Local } else { self.location(None)? };
        self.set(&to, &[(&config::rule_key(pattern), Some(rule))])
    }

    fn add_rules(
        &mut self,
        rules: BTreeMap<String, &RelPath>,
        to: Option<&LayerName>,
        place: Option<config::Place>,
    ) -> Result<()> {
        let local = config::parse::<config::Anything>(&self.settings_text(&Location::Local)?)?;
        let mut effective = None;
        let (mut here, mut shared) = (Vec::new(), Vec::new());
        for (pattern, path) in rules {
            let key = config::rule_key(&pattern);
            let current = self.config.config.paths.get(&pattern);
            let inherited = self.plan.rules.matching(path).filter(|_| current.is_none());
            let policy = inherited.and_then(|(text, _, rule)| match rule {
                Rule::On(t) if place.is_some() && (t.access.is_some() || t.conflict.is_some()) => Some(text),
                _ => None,
            });
            let private = match policy {
                Some(text) => local.paths.contains_key(text) || self.places.user_rule(text)?,
                None => local.paths.contains_key(&pattern),
            };
            let edits = if private { &mut here } else { &mut shared };
            let route = to.map(std::slice::from_ref).or_else(|| {
                let rule = current.or_else(|| inherited.map(|(_, _, rule)| rule));
                match rule {
                    Some(Rule::On(t)) => t.layers.as_deref(),
                    _ => None,
                }
            });
            if !matches!(current, Some(Rule::On(_))) {
                edits.push((key.clone(), route.map_or_else(|| "true".to_owned(), list)));
            } else if let Some(layers) = route.filter(|_| to.is_some() || place.is_some()) {
                edits.push((format!("{key}.layers"), list(layers)));
            }
            // A more specific rule replaces the whole folder or glob policy, including custom modes and ACLs.
            if let Some(text) = policy {
                let config = match &effective {
                    Some(config) => config,
                    None => effective.insert(self.config.json()?),
                };
                if let Some(rule) = config.get("paths").and_then(|paths| paths.get(text)) {
                    for field in ["access", "conflict"] {
                        if let Some(value) = rule.get(field) {
                            let value = value.serialize(toml_edit::ser::ValueSerializer::new())?;
                            edits.push((format!("{key}.{field}"), value.to_string()));
                        }
                    }
                }
            }
            if let Some(place) = place {
                edits.push((format!("{key}.place"), place.to_string()));
            }
        }
        let (location, edits) = if shared.is_empty() {
            (Location::Local, here)
        } else {
            for (key, value) in here {
                self.stage_local(&key, &value)?;
            }
            (self.location(None)?, shared)
        };
        if edits.is_empty() {
            return self.load();
        }
        self.set(&location, &edits.iter().map(|(k, v)| (k.as_str(), Some(v.as_str()))).collect::<Vec<_>>())
    }

    fn add_from_provider(&mut self, paths: &[RelPath], to: Option<&LayerName>, provider_name: &str) -> Result<()> {
        let provider = self
            .config
            .config
            .provider
            .get(provider_name)
            .with_context(|| format!("unknown provider {provider_name:?}"))?;
        let meta_rule = to.map_or("true".to_owned(), |layer| list(std::slice::from_ref(layer)));
        let location = to.map_or_else(|| self.location(None), |layer| Ok(Location::Layer(layer.clone())))?;
        let local = config::parse::<config::Anything>(&self.settings_text(&Location::Local)?)?;
        let mut edits: Vec<(String, String)> = Vec::new();
        let mut existing_meta = BTreeSet::new();
        let engine = self.full_engine()?;
        for path in paths {
            let pattern = Pattern::naming(path);
            if let Location::Layer(name) = &location {
                ensure!(!local.paths.contains_key(&pattern), "{path}: a local rule overrides layer {name}");
            }
            let rule_value = format!("{{ from = {} }}", config::quoted_value(provider_name));
            edits.push((config::rule_key(&pattern), rule_value));
            for meta in command::meta_files(provider, &engine, path.as_str())? {
                let meta_path = RelPath::parse(&meta)?;
                self.check_add_target(&meta_path, to)?;
                let key = Pattern::naming(&meta_path);
                if !self.config.config.paths.contains_key(&key) {
                    edits.push((config::rule_key(&key), meta_rule.clone()));
                }
                if !self.config.order.is_empty() && meta_path.join_to(&self.project.root).is_file() {
                    existing_meta.insert(meta_path);
                }
            }
        }
        let pairs: Vec<(&str, Option<&str>)> = edits.iter().map(|(k, v)| (k.as_str(), Some(v.as_str()))).collect();
        self.set(&location, &pairs)?;
        for meta_path in existing_meta {
            self.add_file(&meta_path, to)?;
        }
        self.load()
    }

    fn files_below(&self, folder: &RelPath) -> Vec<RelPath> {
        self.plan.entries.keys().filter(|file| file.is_below(folder)).cloned().collect()
    }

    fn add_file(&mut self, path: &RelPath, to: Option<&LayerName>) -> Result<()> {
        let from = self.plan.entries.get(path).and_then(Entry::layers).map(|(from, _)| from.clone());
        let content = match self.shown(path) {
            Ok(Some(shown)) => Some(shown),
            Ok(None) | Err(_) => self.found(path)?,
        };
        let content = content.with_context(|| format!("there is no file {path}"))?;
        if let Content::Link(target) = &content {
            ensure!(self.link_stays_inside(path, target), "{path}: symlink points outside the project or into .git");
        }
        let rule = self.plan.rules.for_path(path);
        let named = rule.is_some_and(|(pattern, rule)| pattern.names(path) && *rule != Rule::Off);
        let excluded = rule.is_some_and(|(_, rule)| *rule == Rule::Off);
        if excluded || !named && self.tracked.contains_key(path) {
            self.add_rule(&Pattern::naming(path), "true")?;
        }
        let name = to.or(self.plan.target(path)).context("no layer may have this path")?.clone();
        let layer = self.layer(&name)?;
        if let Some(problem) = &layer.problem {
            bail!("{name}: {problem}");
        }
        let (holder, own) = (layer.holder.clone(), layer.source.read(path)?);
        if let Some(Edited::Changed(prev)) = self.state.edited(&holder, path)?
            && prev != content
        {
            let kept = self.state.set_aside(&holder, path, &prev)?;
            eprintln!("{path}: previous unsaved edit for {name} is kept in {}", self.files.relative(&kept).display());
        }
        if own.as_ref() == Some(&content) {
            self.state.forget(&holder, path)?;
        } else {
            let seen = self.state.placed.get(path).and_then(|placed| placed.version.as_ref());
            if let Some(previous) = &own
                && !seen.is_some_and(|(source, hash)| *source == holder && *hash == previous.hash())
            {
                let kept = self.state.set_aside(&holder, path, previous)?;
                eprintln!("{path}: previous version of {name} is kept in {}", self.files.relative(&kept).display());
            }
            if let Some(lower) = from.as_ref().filter(|l| *l != &name)
                && let Ok(Some(lower_content)) = self.version(lower, path)
            {
                let commit = self.layer(lower)?.source.history().map(History::override_head).transpose()?.flatten();
                self.state
                    .override_bases
                    .entry(name.clone())
                    .or_default()
                    .insert(path.clone(), OverrideBase { below: lower.clone(), commit, hash: lower_content.hash() });
                self.state.override_clashes.remove(path);
            }
            self.state.save(&holder, path, &content, Base::of(own))?;
            println!("{path} goes to {name} with the next push");
        }
        // The version that moved, or one that is the same, would hide the one it became. Others were hidden before.
        for above in self.config.order.clone().into_iter().skip_while(|layer| *layer != name).skip(1) {
            if from.as_ref() == Some(&above) || self.version(&above, path).ok().flatten().as_ref() == Some(&content) {
                self.take_out(&above, path)?;
            }
        }
        Ok(())
    }

    pub fn rm(&mut self, paths: &[RelPath], keep: bool) -> Result<()> {
        let mut published = BTreeMap::new();
        for name in &self.config.order {
            let layer = self.layer(name)?;
            published.insert(name.clone(), &layer.published()? - &layer.waiting()?);
        }

        // Decide for every input before taking files out.
        let mut unset = BTreeSet::new();
        let mut files = BTreeMap::new();
        let mut generated = BTreeSet::new();
        for path in paths {
            let folder = format!("{}/", Pattern::naming(path));
            for (key, rule) in &self.config.config.paths {
                if key == &folder
                    || key.starts_with(&folder)
                        && matches!(rule, Rule::On(t) if t.place == Some(config::Place::Directory))
                {
                    unset.insert(key.clone());
                }
            }
            let mut selected = self.files_below(path);
            let linked = self.plan.roots.get(path) == Some(&Root::Directory) && !self.plan.parked_path(path);
            if selected.is_empty() && !linked {
                selected.push(path.clone());
            }
            for file in selected {
                let entry =
                    self.plan.entries.get(&file).with_context(|| format!("{file} is not part of the overlay"))?;
                let Some((from, edits)) = entry.layers() else {
                    generated.insert(file);
                    continue;
                };
                let supplied = from != edits || self.plan.below.contains_key(&file);
                let edited = matches!(self.state.edit(self.holder(edits)?, &file), Some(Edit::Changed { .. }));
                let take = (from == edits || edited).then(|| edits.clone());
                let unpushed = edited || !published.get(edits).is_some_and(|sent| sent.contains(&file));
                // A file that stays in a linked folder looks as if it was not removed. Its text is kept aside instead.
                let is_inside = matches!(self.plan.root(&file), Some((root, Root::Directory))
                    if !paths.iter().any(|p| p == root || root.is_below(p)));
                let ordinary = keep || !supplied && unpushed && !is_inside;
                // Removing a folder rule can immediately reveal another layer's version.
                let content = if ordinary || unpushed && take.is_some() {
                    Some(self.shown(&file)?.with_context(|| format!("the layer lost {file}"))?)
                } else {
                    None
                };
                files.insert(file, Removal { take, ordinary, content });
            }
        }
        for (file, removal) in &files {
            if !removal.ordinary && removal.take.is_some() {
                continue;
            }
            if self.plan.rules.for_path(file).is_some_and(|(pattern, _)| pattern.names(file)) {
                unset.insert(Pattern::naming(file));
            }
        }

        for pattern in unset {
            self.unset_rule(&pattern)?;
        }
        for path in generated {
            self.state.override_clashes.remove(&path);
            if keep {
                self.state.placed.remove(&path);
                self.state.give_back(&path)?;
            }
            self.add_rule(&Pattern::naming(&path), "false")?;
        }
        self.remove_files(files, keep)
    }

    fn remove_files(&mut self, files: BTreeMap<RelPath, Removal>, keep: bool) -> Result<()> {
        for (path, removal) in &files {
            if removal.ordinary && !keep {
                println!("{path} has text that was never pushed and stays as an ordinary file");
            }
            self.rm_file(path, removal)?;
        }
        // A layer's directory can disappear with its last file and reopen when a sibling arrives.
        self.resolve()?;
        let mut exclude = Vec::new();
        let mut local = Vec::new();
        for (path, removal) in files {
            let linked = matches!(Root::find(&self.state.roots, &path), Some((_, Root::Directory)))
                && self.plan.target(&path).is_some();
            if (removal.ordinary || removal.take.is_none())
                && (linked || self.plan.entries.contains_key(&path) || self.plan.edits_for_new(&path).is_some())
            {
                exclude.push(config::rule_key(&Pattern::naming(&path)));
            } else if keep && self.plan.target(&path).is_some() {
                // Another device can add the same name again. The copy kept on this device stays private.
                local.push(config::rule_key(&Pattern::naming(&path)));
            }
        }
        if !local.is_empty() {
            let settings: Vec<_> = local.iter().map(|key| (key.as_str(), Some("false"))).collect();
            self.set(&Location::Local, &settings)?;
        }
        if !exclude.is_empty() {
            let settings: Vec<_> = exclude.iter().map(|key| (key.as_str(), Some("false"))).collect();
            return self.set(&self.location(None)?, &settings);
        }
        self.load()
    }

    fn rm_file(&mut self, path: &RelPath, removal: &Removal) -> Result<()> {
        self.state.override_clashes.remove(path);
        let there = if removal.ordinary { self.disk(path).read(path)? } else { None };
        let link = self.state.placed.get(path).and_then(|placed| placed.link.as_ref());
        let is_link = link.is_some_and(|(link, target)| self.files.shows(path, *link, target));
        if let Some(layer) = &removal.take {
            if let Some(content) = &removal.content {
                let holder = self.holder(layer)?.clone();
                // A write through an intact link changed the layer before the removal.
                if is_link
                    && let Some(Placed { version: Some((from, version)), .. }) = self.state.placed.get_mut(path)
                    && *from == holder
                {
                    *version = content.hash();
                }
                if !removal.ordinary {
                    let kept = self.state.set_aside(&holder, path, content)?;
                    println!("{path}: text that was never pushed is kept in {}", self.files.relative(&kept).display());
                }
            }
            self.take_out(layer, path)?;
        }
        if removal.ordinary
            && let Some(content) = &removal.content
        {
            // The retiring folder is scanned again while reloading. This file has already left the overlay.
            self.blocked.insert(path.clone());
            self.state.placed.remove(path);
            let disk = self.disk(path);
            if !self.is_dry() && (is_link || there.is_none()) {
                disk.swap(path, Some(content), || Ok(disk.read(path)? == there))?;
            }
            self.state.give_back(path)?;
        }
        Ok(())
    }

    /// Takes a layer out of the stack. Its source stays as it is, and so does work in it that is nowhere else.
    pub fn rm_layer(&mut self, name: &LayerName) -> Result<()> {
        let layer = self.layer(name)?;
        let holder = layer.holder.clone();
        let data = self.project.layer(name);
        let owned = layer.source.history().and_then(History::owned_path) == Some(data.as_path());
        let is_safe = owned && !layer.has_unsent()?;
        let top = self.config.order.last().filter(|top| *top != name).cloned().map(Location::Layer);
        // Override inherited defaults in this project. A layer's own stack still travels with it.
        if self.config.root.contains(name) {
            let left: Vec<_> = self.config.root.iter().filter(|&layer| layer != name).cloned().collect();
            self.set(&Location::Local, &[("stack", Some(&list(&left)))])?;
        }
        for place in [top, Some(Location::Local)].into_iter().flatten() {
            let own = config::parse::<config::Anything>(&self.settings_text(&place)?)?;
            if place != Location::Local && own.stack.contains(name) {
                let left: Vec<_> = own.stack.into_iter().filter(|layer| layer != name).collect();
                self.set(&place, &[("stack", Some(&list(&left)))])?;
            }
            if own.layer.contains_key(name) && !self.config.order.contains(name) {
                self.set(&place, &[(&format!("layer.{name}"), None)])?;
            }
        }
        ensure!(!self.config.order.contains(name), "another layer brings {name} along. Change that layer's stack");
        self.places.forget(name)?;
        let edits: Vec<_> = self.state.edits(&holder).map(|(path, _)| path.as_str()).collect();
        if !edits.is_empty() {
            let folder = self.state.folder_of(&holder);
            println!("{name}: not pushed and kept in {}: {}", folder.display(), edits.join(", "));
        }
        if data.exists() && !self.is_dry() {
            if is_safe {
                std::fs::remove_dir_all(data)?;
            } else if !owned {
                println!("{name}: previous layer data kept in {}", data.display());
            } else {
                println!("{name}: work that was not pushed is kept in {}", data.display());
            }
        }
        Ok(())
    }

    fn set_rule(&mut self, pattern: &str, rule: Option<&str>) -> Result<()> {
        let to = self.location(None)?;
        self.set(&to, &[(&config::rule_key(pattern), rule)])
    }

    /// Remove project rules at their source, and override user defaults locally.
    fn unset_rule(&mut self, pattern: &str) -> Result<()> {
        let top = self.config.order.last().cloned().map(Location::Layer);
        for place in [top, Some(Location::Local)].into_iter().flatten() {
            if config::parse::<config::Anything>(&self.settings_text(&place)?)?.paths.contains_key(pattern) {
                self.set(&place, &[(&config::rule_key(pattern), None)])?;
            }
        }
        if self.config.config.paths.contains_key(pattern) {
            if self.places.user_rule(pattern)? {
                self.set(&Location::Local, &[(&config::rule_key(pattern), Some("false"))])?;
            } else {
                self.set_rule(pattern, Some("false"))?;
            }
        }
        Ok(())
    }

    /// Reads everything again after a pull or push, if it changed anything.
    pub fn load_without_auto_accept(&mut self) -> Result<()> {
        if !std::mem::take(&mut self.is_stale) {
            return Ok(());
        }
        self.skip_auto_accept = true;
        let loaded = self.load();
        self.skip_auto_accept = false;
        loaded
    }

    /// What a command is for: the named layers or all of them, each with the remotes that its settings allow or with one.
    pub fn select(&self, only: &[LayerName], via: &Via, flow: Flow) -> Result<Chosen> {
        for name in only {
            self.layer(name)?;
        }
        let mut chosen = sync::chosen(&self.config, None, &Via::All, flow);
        chosen.retain(|name, _| only.is_empty() || only.contains(name));
        for name in only {
            ensure!(chosen.contains_key(name), "{name}: `{flow} = false` in its settings keeps it from that");
        }
        let Via::One(wanted) = via else { return Ok(chosen) };
        for (name, remotes) in &mut chosen {
            let own = self.layer(name)?.source.history().map_or(Ok(Default::default()), History::own)?;
            let is_it =
                own.iter().find(|own| own.key == *wanted).or_else(|| own.iter().find(|own| own.is_called(wanted)));
            let key = is_it.map_or(wanted, |own| &own.key);
            let may_go = remotes.first.contains(key) || remotes.fallback.contains(key);
            *remotes = Remotes { first: may_go.then(|| key.clone()).into_iter().collect(), ..Remotes::default() };
        }
        chosen.retain(|_, remotes| !remotes.first.is_empty());
        if let Some(name) = wanted {
            ensure!(!chosen.is_empty(), "no layer has a remote to {}", flow.with(name.as_str()));
        }
        Ok(chosen)
    }

    /// The remotes that a layer has, of those that were chosen.
    fn among(&self, name: &LayerName, keys: &BTreeSet<RemoteKey>, flow: Flow) -> Result<Vec<Remote>> {
        let Some(history) = self.layer(name)?.source.history() else { return Ok(Vec::new()) };
        let own = history.own()?.iter().filter(|own| keys.contains(&own.key)).map(|own| Remote::Own(own.key.clone()));
        let is_fork = flow == Flow::Pull && history.upstream_fork.is_some() && keys.contains(&None);
        Ok(own.chain(is_fork.then_some(Remote::Upstream)).collect())
    }

    /// Whether a remote that is no fallback could be reached the last time.
    fn is_served(&self, name: &LayerName, flow: Flow) -> Result<bool> {
        let (Some(history), Some(layer)) = (self.layer(name)?.source.history(), self.config.config.layer.get(name))
        else {
            return Ok(true);
        };
        Ok(history.own()?.iter().any(|own| {
            let is_out = |failure: &Failure| {
                let is_down = failure.is_silent || flow == Flow::Push;
                is_down && failure.flow == flow && failure.remote == Remote::Own(own.key.clone())
            };
            !layer.is_fallback(&own.key)
                && *layer.when(&own.key, flow) != When::Never
                && !self.failures(name).any(is_out)
        }))
    }

    /// The project folder is put in order first, since layers in place merge right there.
    pub fn pull(&mut self, chosen: &Chosen, is_all: bool, mode: PullMode) -> Result<()> {
        if self.is_dry() {
            self.regenerate = is_all;
            for name in self.config.order.clone() {
                let Some(remotes) = chosen.get(&name) else { continue };
                let from = self.among(&name, &remotes.first, Flow::Pull)?;
                let Some(history) = self.layer(&name)?.source.history() else { continue };
                let (paths, answers) = history.incoming(&from)?;
                announce(&name, "newer versions of", &paths);
                for (remote, answer) in answers {
                    self.note(&name, Flow::Pull, &remote, answer, true);
                }
            }
            return Ok(());
        }
        self.settle_layers_only()?;
        self.regenerate = is_all;
        // Placing files can have ended a problem.
        self.is_stale = !std::mem::take(&mut self.problems).is_empty();
        self.blocked.clear();
        for name in self.config.order.clone() {
            let Some(remotes) = chosen.get(&name) else { continue };
            let _layer_lock = self.lock_layer(&name)?;
            self.pull_from(&name, self.among(&name, &remotes.first, Flow::Pull)?, mode)?;
            if !remotes.fallback.is_empty() && !self.is_served(&name, Flow::Pull)? {
                self.pull_from(&name, self.among(&name, &remotes.fallback, Flow::Pull)?, mode)?;
            }
        }
        self.load_without_auto_accept()?;
        self.merge_overrides()?;
        self.state.store()
    }

    fn pull_from(&mut self, name: &LayerName, remotes: Vec<Remote>, mode: PullMode) -> Result<()> {
        let mut answers = self.answers(name, remotes)?;
        if answers.is_empty() {
            answers.push((Remote::Own(None), Ok(())));
        }
        let (mut is_ready, mut is_whole) = (false, true);
        for (remote, answer) in answers {
            // Without an answer there can still be news in a checkout that others use too.
            let ready = if is_ready { Ok(()) } else { self.ready(name, mode) };
            let news = ready.and_then(|()| self.bring_in(name, &remote, mode));
            // What the last one left can be a merge that waits for the user.
            is_ready = news.is_ok();
            is_whole &= is_ready;
            let is_silent = answer.is_err();
            self.note(name, Flow::Pull, &remote, answer.and(news), is_silent);
        }
        if is_whole
            && self.layer(name)?.repository().is_some()
            && let Err(error) = self.hand_over(name)
        {
            self.problems.insert(name.to_string(), format!("{error:#}"));
        }
        Ok(())
    }

    /// What remotes said before the session began, or say now.
    fn answers(&mut self, name: &LayerName, remotes: Vec<Remote>) -> Result<Answered> {
        let (mut answers, mut open) = (Answered::new(), Vec::new());
        for remote in remotes {
            match self.asked.get(&(name.clone(), remote.clone())) {
                Some([answer, _]) => answers.push((remote, answer.clone().map_err(anyhow::Error::msg))),
                None => open.push(remote),
            }
        }
        let source = self.layer(name)?.source.clone();
        if let Some(history) = source.history().filter(|_| !open.is_empty()) {
            answers.extend(self.apart(|| Ok(history.fetch_all(&open)))?);
        }
        Ok(answers)
    }

    fn note(&mut self, name: &LayerName, flow: Flow, remote: &Remote, result: Result<()>, is_silent: bool) {
        let before = self.state.recovered(name, flow, remote);
        let Err(error) = result else { return };
        let reason = format!("{error:#}");
        // Whether a merge still waits is for its repository to say, whichever remote it is with.
        if error.is::<Waits>() {
            self.problems.insert(name.to_string(), reason);
            return;
        }
        let since = before.map_or_else(SystemTime::now, |before| before.since);
        let clashes = error.downcast_ref::<Clash>().map_or_default(|clash| clash.paths.clone());
        let failure = Failure { flow, remote: remote.clone(), since, reason: reason.clone(), is_silent, clashes };
        self.state.failing.entry(name.clone()).or_default().push(failure);
        let whom = remote.name().map_or_else(|| name.to_string(), |remote| format!("{name}, {}", flow.with(remote)));
        self.problems.insert(whom, reason);
    }

    fn lock_layer(&mut self, name: &LayerName) -> Result<Option<HistoryLock>> {
        let source = self.layer(name)?.source.clone();
        let Some(history) = source.history() else { return Ok(None) };
        match history.try_lock()? {
            Some(lock) => Ok(Some(lock)),
            None => self.apart(|| history.lock()).map(Some),
        }
    }

    /// Carries out the step that was begun, if one was.
    fn finish(&mut self, name: &LayerName, mode: PullMode) -> Result<()> {
        let source = self.layer(name)?.source.clone();
        let Some(history) = source.history() else { return Ok(()) };
        for left in (0..ATTEMPTS).rev() {
            let Some(step) = history.tidy()? else { break };
            match self.advance(name, history, &step)? {
                // A file was saved since, or somebody else moved the branch.
                Err(_) if left > 0 => {}
                moved => {
                    moved?;
                    (self.has_news, self.is_stale) = (true, true);
                    return self.follow(name, mode, Some(&BTreeMap::new()));
                }
            }
        }
        Ok(())
    }

    fn ready(&mut self, name: &LayerName, mode: PullMode) -> Result<()> {
        self.finish(name, mode)?;
        if let Some(history) = self.layer(name)?.source.history() {
            history.ensure_no_merge()?;
        }
        self.reconcile(name, mode)
    }

    /// Brings a layer up to what a remote had when it was asked. Git merges commits, and the edits that are in their way
    /// are merged afterwards, each by itself.
    fn bring_in(&mut self, name: &LayerName, from: &Remote, mode: PullMode) -> Result<()> {
        let source = self.layer(name)?.source.clone();
        let Some(history) = source.history() else { return Ok(()) };
        let per_path = self.path_conflicts_for(name);
        for left in (0..ATTEMPTS).rev() {
            let Some(commit) = history.arrived(from)? else { break };
            ensure!(left > 0, "somebody else keeps moving its branch, try again");
            ensure!(
                !matches!(from, Remote::Own(Some(_))) || !history.is_stranger(&commit)?,
                "it has a history of its own, and folay leaves it alone. If the two belong together, join them once with: \
                 folay git -l {name} merge --allow-unrelated-histories {commit:.12}"
            );
            // Where edits go to another layer, one here would never end.
            let may_hold = |path: &RelPath| match self.plan.entries.get(path).and_then(Entry::layers) {
                _ if path.as_str() == CONFIG => true,
                Some((_, edits)) => edits == name,
                None => self.plan.target(path) == Some(name) && !self.plan.left.contains(path),
            };
            let default = self.layer(name)?.conflict;
            let rules = ConflictRules { default, per_path: &per_path, may_hold: &may_hold };
            match history.way(&commit, from, rules, mode)? {
                Way::Ahead(step, held) => {
                    for (path, before, version) in held {
                        self.hold_version(name, &path, before, version)?;
                    }
                    history.begin(&step)?;
                    self.finish(name, mode)?;
                }
                Way::InFiles(unsettled) => {
                    self.lift(name, history, |_| true)?;
                    history.merge(&unsettled, from, &self.edited_paths(name)?)?;
                    (self.has_news, self.is_stale) = (true, true);
                    self.follow(name, mode, Some(&BTreeMap::new()))?;
                }
                Way::Clash(paths) => {
                    let names = paths.iter().map(RelPath::as_str).collect::<Vec<_>>().join(", ");
                    let text = format!("commits on both sides changed {names}. Merge them with: folay pull {name}");
                    return Err(Clash { paths: paths.iter().filter_map(|p| history.within(p)).collect(), text }.into());
                }
            }
        }
        Ok(())
    }

    /// Two remotes changed the same lines, and the version of one gave way. It waits here as an edit does.
    fn hold_version(
        &mut self,
        name: &LayerName,
        path: &RelPath,
        before: Option<Content>,
        version: Content,
    ) -> Result<()> {
        let holder = self.holder(name)?.clone();
        // A run that was cut short has it already.
        if self.state.edited(&holder, path)? == Some(Edited::Changed(version.clone())) {
            return Ok(());
        }
        // An edit of settings would be in effect without a review.
        if path.as_str() == CONFIG {
            let kept = self.state.set_aside(&holder, path, &version)?;
            let kept = self.files.relative(&kept).display().to_string();
            let problem = format!("two remotes of {name} have settings that do not go together. One is kept in {kept}");
            self.problems.insert(path.to_string(), problem);
        } else {
            self.hold(name, path, Some(version), before)?;
        }
        self.state.store()
    }

    fn edited_paths(&self, name: &LayerName) -> Result<BTreeSet<RelPath>> {
        Ok(self.state.edits(self.holder(name)?).map(|(path, _)| path.clone()).collect())
    }

    /// Moves a layer a step on, and says whether git did its part. Edits in its files are merged before that and where
    /// they are. They are never away, and a run that is cut short only has to merge the same once more.
    fn advance(&mut self, name: &LayerName, history: &History, step: &Step) -> Result<Result<()>> {
        // What was there before the first version of a fork is an edit of that version.
        let own = history.own()?.iter().map(|own| history.arrived(&Remote::Own(own.key.clone())));
        let starts = step.from.is_none() && own.collect::<Result<Vec<_>>>()?.iter().all(Option::is_none);
        let mut stay = BTreeSet::new();
        if history.kind != Kind::Inplace {
            let misfits;
            [stay, misfits] = history.in_the_way(step)?;
            let [before, after] = history.both_versions(step, &(&stay | &misfits))?;
            let before = if starts { &after } else { &before };
            for path in &misfits {
                match history.within(path) {
                    Some(own) => self.take_from_source(name, history, &own, before.get(path), None)?,
                    None => self.join_in_place(name, history, path, before.get(path), None)?,
                }
            }
            for path in &stay {
                self.join_in_place(name, history, path, before.get(path), after.get(path))?;
            }
        }
        let moved = history.advance(step, &stay);
        if starts {
            self.reopen(name);
            let holder = self.holder(name)?.clone();
            for path in self.edited_paths(name)? {
                let now = self.layer(name)?.source.read(&path)?;
                self.state.start(&holder, &path, Base::of(now))?;
            }
        }
        Ok(moved)
    }

    fn join_in_place(
        &mut self,
        name: &LayerName,
        history: &History,
        path: &RelPath,
        before: Option<&Content>,
        now: Option<&Content>,
    ) -> Result<()> {
        let files = Files::open(&history.repo.work_tree)?;
        loop {
            let there = files.file_at(path)?;
            let edited = there.clone().map_or(Edited::Gone, Edited::Changed);
            let joined = match history.within(path) {
                Some(path) => self.join(name, &path, &edited, before, now)?,
                None => self.join_for_others(there.as_ref(), before, now).with_context(|| {
                    format!(
                        "{} has an edit in the same place as a commit that arrived. Nothing arrives in this checkout until \
                         you commit or undo it",
                        path.join_to(&history.repo.work_tree).display()
                    )
                })?,
            };
            let new = match &joined {
                Joined::Over => now,
                Joined::On(Edited::Changed(content)) => Some(content),
                Joined::On(Edited::Gone) => None,
                Joined::Clash(_) => {
                    let path = history.within(path).context("only a file of the layer can wait")?;
                    return self.take_from_source(name, history, &path, before, now);
                }
            };
            if there.as_ref() == new {
                return Ok(());
            }
            match files.swap(path, new, || Ok(files.file_at(path)? == there)) {
                Ok(()) => return self.note_moved(name, history.within(path), there.as_ref(), new),
                Err(error) if error.is::<Newer>() => {}
                swapped => return swapped,
            }
        }
    }

    /// A save that is on its way when a source changes behind a link starts from what the link showed before.
    fn note_moved(
        &mut self,
        name: &LayerName,
        path: Option<RelPath>,
        before: Option<&Content>,
        now: Option<&Content>,
    ) -> Result<()> {
        let (Some(path), Some(before), Some(now)) = (path, before, now) else { return Ok(()) };
        let Some(placed) = self.state.placed.get(&path) else { return Ok(()) };
        let Some((from, version)) = &placed.version else { return Ok(()) };
        if placed.link.is_none() || from != self.holder(name)? {
            return Ok(());
        }
        // More than one pull may finish before the project sees the result. Keep the first base.
        let preserve = *version != placed.hash || self.state.base(version)?.is_some();
        if !preserve {
            self.state.keep_base(before)?;
        }
        if let Some(placed) = self.state.placed.get_mut(&path) {
            if !preserve && let Some((_, version)) = &mut placed.version {
                *version = before.hash();
            }
            placed.hash = now.hash();
        }
        Ok(())
    }

    /// Another folder of a checkout belongs to other projects or to the user, and only they can decide about it. `None`
    /// if they have to.
    fn join_for_others(
        &self,
        there: Option<&Content>,
        before: Option<&Content>,
        now: Option<&Content>,
    ) -> Option<Joined> {
        if there == now {
            return Some(Joined::Over);
        }
        let merged = match (there, now) {
            (Some(there), Some(now)) => self.git.merge_file(there, before, now, "theirs", None).ok(),
            _ => None,
        };
        merged.filter(|merged| !is_marked(merged)).map(|merged| Joined::On(Edited::Changed(merged)))
    }

    /// Takes an edit out of a file of the source, which gets `now` in its place. A link to it becomes a file of the
    /// project first, so that no later save goes into the source.
    fn take_from_source(
        &mut self,
        name: &LayerName,
        history: &History,
        path: &RelPath,
        before: Option<&Content>,
        now: Option<&Content>,
    ) -> Result<()> {
        let (files, full) = (Files::open(&history.repo.work_tree)?, history.full(path)?);
        let holder = self.holder(name)?.clone();
        let is_only = self.state.edit(&holder, path).is_none();
        loop {
            let there = files.file_at(&full)?;
            if is_only {
                self.state.forget(&holder, path)?;
            }
            self.hold(name, path, there.clone(), before.cloned())?;
            if let Some(content) = &there {
                self.cut_link(path, content, &holder)?;
            }
            self.state.store()?;
            if there.as_ref() == now {
                return Ok(());
            }
            match files.swap(&full, now, || Ok(files.file_at(&full)? == there)) {
                Ok(()) if now.is_none() => {
                    files.prune(&full);
                    return Ok(());
                }
                Err(error) if error.is::<Newer>() => {}
                swapped => return swapped,
            }
        }
    }

    /// Takes over an edit that was in the source. One that was made here after it goes on from the same version.
    fn hold(
        &mut self,
        name: &LayerName,
        path: &RelPath,
        there: Option<Content>,
        before: Option<Content>,
    ) -> Result<()> {
        let holder = self.holder(name)?.clone();
        let hash = there.as_ref().map(Content::hash);
        match (self.state.edit(&holder, path), there) {
            (Some(Edit::Changed { base }), _) if *base == hash => self.state.start(&holder, path, Base::of(before)),
            (Some(Edit::Gone { base }), _) if *base == hash => {
                self.state.take_out(&holder, path, before.as_ref().map(Content::hash))
            }
            (Some(_), Some(there)) => {
                let kept = self.state.set_aside(&holder, path, &there)?;
                eprintln!("{path}: another edit in {name} is kept in {}", self.files.relative(&kept).display());
                Ok(())
            }
            (Some(_), None) => Ok(()),
            (None, Some(there)) => self.state.save(&holder, path, &there, Base::of(before)),
            (None, None) => self.state.take_out(&holder, path, before.as_ref().map(Content::hash)),
        }
    }

    /// Takes edits out of the source, such as all where git has to merge or rebase in the files.
    fn lift(&mut self, name: &LayerName, history: &History, which: impl Fn(&RelPath) -> bool) -> Result<()> {
        let is_inplace = history.kind == Kind::Inplace;
        let mut paths = if is_inplace { self.edited_paths(name)? } else { history.uncommitted()? };
        paths.retain(which);
        if is_inplace {
            return history.release(&paths);
        }
        let committed = history.committed(&paths)?;
        // A new file can be where the commit has a folder, or the reverse.
        let (old, new): (Vec<_>, Vec<_>) = paths.iter().partition(|path| committed.contains_key(*path));
        for path in new.into_iter().chain(old) {
            let committed = committed.get(path);
            self.take_from_source(name, history, path, committed, committed)?;
        }
        history.release(&paths)
    }

    pub fn push(&mut self, chosen: &Chosen, is_all: bool, message: Option<&str>, mode: PullMode) -> Result<()> {
        if is_all {
            self.push_providers()?;
        }
        for name in self.config.order.clone() {
            let Some(remotes) = chosen.get(&name) else { continue };
            if self.is_dry() {
                self.preview_push(&name, &remotes.first, mode)?;
                continue;
            }
            let first = self.among(&name, &remotes.first, Flow::Push)?;
            let has_none = self.layer(&name)?.source.history().map_or(Ok(true), |h| h.own().map(<[_]>::is_empty))?;
            if has_none {
                let _layer_lock = self.lock_layer(&name)?;
                let sent = self.send(&name, Vec::new(), message, mode).map(drop);
                self.note(&name, Flow::Push, &Remote::Own(None), sent, false);
                continue;
            }
            self.push_to(&name, first, &remotes.beside, message, mode)?;
            if !remotes.fallback.is_empty() && !self.is_served(&name, Flow::Push)? {
                let fallback = self.among(&name, &remotes.fallback, Flow::Push)?;
                self.push_to(&name, fallback, &BTreeSet::new(), message, mode)?;
            }
        }
        self.load_without_auto_accept()
    }

    fn push_to(
        &mut self,
        name: &LayerName,
        remotes: Vec<Remote>,
        beside: &BTreeSet<RemoteKey>,
        message: Option<&str>,
        mode: PullMode,
    ) -> Result<()> {
        let mut to = Vec::new();
        for remote in remotes {
            match self.asked.get(&(name.clone(), remote.clone())) {
                // A remote that does not answer would only be waited for once more, and now with the project locked.
                Some([answer @ Err(reason), _] | [answer, Err(reason)]) => {
                    let (reason, is_silent) = (anyhow::Error::msg(reason.clone()), answer.is_err());
                    self.note(name, Flow::Push, &remote, Err(reason), is_silent);
                }
                _ => to.push(remote),
            }
        }
        let Some(first) = to.first().cloned() else { return Ok(()) };
        let _layer_lock = self.lock_layer(name)?;
        let source = self.layer(name)?.source.clone();
        let beside = source.history().map_or(Ok(Vec::new()), |history| history.level(beside))?;
        to.extend(beside.iter().cloned());
        match self.send(name, to, message, mode) {
            Ok(answers) => {
                // What went wrong with another one is for its own round to tell.
                for (remote, answer) in answers.into_iter().filter(|(remote, _)| !beside.contains(remote)) {
                    self.note(name, Flow::Push, &remote, answer, false);
                }
            }
            Err(error) => self.note(name, Flow::Push, &first, Err(error), false),
        }
        Ok(())
    }

    fn preview_push(&mut self, name: &LayerName, to: &BTreeSet<RemoteKey>, mode: PullMode) -> Result<()> {
        self.reconcile(name, mode)?;
        let waiting = self.layer(name)?.waiting()?;
        for (path, leaves) in self.unsent(name, &waiting)? {
            println!("{name}: would {} {path}", if leaves { "lose" } else { "get" });
        }
        let Some(history) = self.layer(name)?.source.history() else { return Ok(()) };
        if history.own()?.len() > 1 {
            for (own, counts) in history.distances()?.into_iter().filter(|(own, _)| to.contains(&own.key)) {
                match counts {
                    Some([_, 0]) => {}
                    Some([_, count]) => println!("{name}: {} would get {}", own.name(), commits(count)),
                    None => println!("{name}: {} would get the whole history", own.name()),
                }
            }
        }
        Ok(())
    }

    /// Another device can push at any time. Each attempt starts from what the remotes have by then. One that fails does
    /// not keep the edits from the others.
    fn send(
        &mut self,
        name: &LayerName,
        mut to: Vec<Remote>,
        message: Option<&str>,
        mode: PullMode,
    ) -> Result<Answered> {
        self.finish(name, mode)?;
        let mut failed = Answered::new();
        let mut chosen: Option<BTreeSet<RelPath>> = None;
        let mut refusals = BTreeMap::<Remote, usize>::new();
        loop {
            self.reconcile(name, mode)?;
            self.withhold_metadata(name)?;
            let edits = self.edits_of(name)?.into_iter().map(|(path, _)| path);
            let paths: Vec<RelPath> = edits.chain(self.layer(name)?.waiting()?).collect();
            let source = self.layer(name)?.source.clone();
            let has_more = |history: &History| {
                Ok::<_, anyhow::Error>(
                    history.in_merge_or_rebase()? || history.own()?.len() > 1 && history.is_behind(&to)?,
                )
            };
            if paths.is_empty() && !source.history().map_or(Ok(false), has_more)? {
                break;
            }
            let trailers = self.override_trailers(name, &paths);
            let taken = self.hand_over(name)?;
            let edits = self.edits_of(name)?;
            let holder = self.holder(name)?.clone();
            let base = |(path, _): &(RelPath, Edited)| match self.state.edit(&holder, path) {
                Some(Edit::Changed { base }) => Some((path.clone(), base.clone())),
                _ => None,
            };
            let bases: BTreeMap<_, _> = edits.iter().filter_map(base).collect();
            if let (Some(paths), Some(history)) = (&chosen, source.history()) {
                // A retry stages only what a pull merged. The other entries can differ from what is on disk.
                let merged = paths - &history.staged()?;
                if !merged.is_empty() {
                    source.stage(&edits, Some(&merged))?;
                }
            }
            let delivered = match (source.push(&edits, message, &trailers, &mut chosen)?, source.history()) {
                (Pushed::Ready(last), Some(history)) => self.apart(|| history.deliver(&last, &to))?,
                (Pushed::Kept, _) => {
                    self.is_stale = true;
                    println!("{name}: committed, there is no remote");
                    self.follow(name, mode, Some(&bases))?;
                    break;
                }
                (Pushed::Refused, _) => to.iter().map(|remote| (remote.clone(), Ok(Pushed::Refused))).collect(),
                _ => Answered::new(),
            };
            let (mut is_sent, mut refused) = (false, Vec::new());
            for (remote, result) in delivered {
                match result {
                    Ok(Pushed::Refused) => refused.push(remote),
                    Ok(Pushed::Sent) => {
                        is_sent = true;
                        self.state.recovered(name, Flow::Pull, &remote);
                        println!("{name}: sent{}", remote.name().map_or_default(|name| format!(" to {name}")));
                    }
                    Ok(_) => {}
                    Err(error) => {
                        to.retain(|other| *other != remote);
                        failed.push((remote, Err(error)));
                    }
                }
            }
            if is_sent
                && !trailers.is_empty()
                && let Some(bases) = self.state.override_bases.get_mut(name)
            {
                bases.retain(|path, _| !paths.contains(path));
            }
            if !is_sent && taken && refused.is_empty() && failed.is_empty() {
                println!("{name}: stored");
            }
            if is_sent || taken && refused.is_empty() && failed.is_empty() {
                self.follow(name, mode, Some(&bases))?;
            }
            if refused.is_empty() {
                break;
            }
            for remote in refused {
                let count = refusals.entry(remote.clone()).or_default();
                *count += 1;
                let news = if *count < ATTEMPTS {
                    self.catch_up(name, &remote, mode)
                } else {
                    Err(anyhow::anyhow!("others keep pushing to it, try again"))
                };
                if let Err(error) = news {
                    to.retain(|other| *other != remote);
                    failed.push((remote, Err(error)));
                }
            }
            if to.is_empty() {
                break;
            }
        }
        failed.extend(to.into_iter().map(|remote| (remote, Ok(()))));
        Ok(failed)
    }

    /// Gets the commits that a remote turned a push down for.
    fn catch_up(&mut self, name: &LayerName, remote: &Remote, mode: PullMode) -> Result<()> {
        let source = self.layer(name)?.source.clone();
        let history = source.history().context("only a git layer has remotes")?;
        let remotes = std::slice::from_ref(remote);
        self.apart(|| history.fetch_all(remotes).into_iter().try_for_each(|(_, answer)| answer))?;
        self.ready(name, mode)?;
        if let Remote::Own(key) = remote
            && let Some(layer) = self.config.config.layer.get(name)
            && *layer.when(key, Flow::Pull) == When::Never
        {
            let has_news = history.arrived(remote)?.is_some();
            ensure!(!has_news, "it has commits that are missing here, and `pull = false` keeps them out");
            return Ok(());
        }
        self.bring_in(name, remote, mode)
    }

    fn path_conflicts_for(&self, name: &LayerName) -> BTreeMap<RelPath, Conflict> {
        let mut map = BTreeMap::new();
        let rules = &self.plan.rules;
        let mut record = |path: &RelPath| {
            if let Some((_, Rule::On(treatment))) = rules.for_path(path)
                && let Some(conflict) = treatment.conflict
            {
                map.insert(path.clone(), conflict);
            }
        };
        for (path, entry) in &self.plan.entries {
            if entry.layers().is_some_and(|(from, edits)| from == name || edits == name) {
                record(path);
            }
        }
        if let Ok(layer) = self.layer(name) {
            for path in &layer.files {
                record(path);
            }
            for (path, _) in self.state.edits(&layer.holder) {
                record(path);
            }
        }
        for key in self.config.config.paths.keys() {
            if let Ok(Pattern::Path(path)) = Pattern::parse(key) {
                record(&path);
            }
        }
        map
    }

    /// Runs `put` for any generated path whose provider supports it and whose content changed, then reloads so
    /// updated metadata files are captured and pushed with their layers.
    fn push_providers(&mut self) -> Result<()> {
        let has_put = |(path, entry): (&RelPath, &Entry)| match entry {
            Entry::Generated { generator: Generator::Provider { name, args, has_put: true, .. }, .. } => {
                Some((path.clone(), (name.clone(), args.clone())))
            }
            _ => None,
        };
        let outputs: BTreeMap<_, _> = self.plan.entries.iter().filter_map(has_put).collect();
        let rules = &self.plan.rules;
        self.state.uploading.retain(|path, _| rules.generated_paths().any(|known| known == path));
        let (mut engine, mut ran) = (None, false);
        for (path, (name, args)) in outputs {
            match self.upload(&path, &name, &args, &mut engine) {
                Ok(uploaded) => ran |= uploaded,
                Err(error) => {
                    ran |= self.state.uploading.contains_key(&path);
                    self.problems.insert(path.to_string(), format!("cannot push it: {error:#}"));
                }
            }
        }
        if ran { self.load() } else { Ok(()) }
    }

    /// Returns whether `put` ran. An upload that fails or is cut short can leave new metadata, which waits until a later
    /// one is done.
    fn upload(&mut self, path: &RelPath, name: &str, args: &[String], engine: &mut Option<Engine>) -> Result<bool> {
        let Some(hash) = self.path_fingerprint(path)? else { return Ok(false) };
        let changed = self.state.uploading.contains_key(path)
            || self.state.placed.get(path).is_none_or(|placed| placed.hash != hash);
        if self.is_dry() {
            if changed {
                println!("{name}: would push {path}");
            }
            return Ok(false);
        }
        let provider = self.config.config.provider.get(name).context("missing provider")?;
        if !changed && provider.check.is_empty() {
            return Ok(false);
        }
        let engine = match engine {
            Some(engine) => engine,
            None => engine.insert(self.full_engine()?),
        };
        if !changed && command::check_path(&self.project.root, provider, engine, path.as_str(), args)? != Some(false) {
            return Ok(false);
        }
        let metadata = command::meta_files(provider, engine, path.as_str())?;
        let metadata = metadata.iter().map(|file| RelPath::parse(file)).collect::<Result<_>>()?;
        self.state.uploading.insert(path.clone(), metadata);
        self.state.store()?;
        command::put_path(&self.project.root, name, provider, engine, path.as_str(), args)?;
        println!("{name}: pushed {path}");
        self.state.uploading.remove(path);
        // Bytes written during the upload belong to the next push.
        self.state.placed.insert(path.clone(), Placed::generated(hash));
        self.state.store()?;
        Ok(true)
    }

    /// Takes the metadata of unfinished uploads out of the files that a push commits.
    fn withhold_metadata(&mut self, name: &LayerName) -> Result<()> {
        let metadata: BTreeSet<_> = self.state.uploading.values().flatten().cloned().collect();
        let source = self.layer(name)?.source.clone();
        match source.history().filter(|_| !metadata.is_empty()) {
            Some(history) => self.lift(name, history, |path| metadata.contains(path)),
            None => Ok(()),
        }
    }

    /// Runs git on a layer, with its edits in reach. Files that are not the layer's are as they were afterwards,
    /// whatever git writes there.
    pub fn git(&mut self, folder: &Path, name: Option<&str>, args: &[OsString]) -> Result<ExitStatus> {
        ensure!(!self.is_dry(), "folay cannot tell what a git command would do");
        let name = match name {
            Some(name) => LayerName::parse(name)?,
            None => self.config.order.last().context("there is no layer")?.clone(),
        };
        let layer_lock = self.lock_layer(&name)?;
        self.reconcile(&name, PullMode::Manual)?;
        if self.layer(&name)?.repository().is_some() {
            self.hand_over(&name)?;
        }
        let layer = self.layer(&name)?;
        let (_, inside) = layer.repository().with_context(|| format!("the layer {name} is not a git repository"))?;
        let own = |path: &RelPath| layer.source.supplied(path);
        let protect_worktree = inside.is_none() && git_may_touch_worktree(args);
        let mut protected: BTreeSet<RelPath> =
            layer.files.iter().filter(|path| protect_worktree && !own(path)).cloned().collect();
        if protect_worktree
            && let Some(history) = layer.source.history()
            && history.is_born()?
            && history.ask(&["rev-parse", "-q", "--verify", "@{u}"])?.is_some()
        {
            for path in history.paths(&["diff", "--name-only", "--diff-filter=D", "-z", "@{u}..HEAD"])? {
                if !own(&path) && path.join_to(&self.project.root).symlink_metadata().is_ok() {
                    protected.insert(path);
                }
            }
        }
        let history = layer.source.history().context("missing layer history")?;
        let remembered = self.files.remember(history.worktree_roots(protected))?;
        let mut repo = history.reaching(history.own()?);
        if let Some(lock) = &layer_lock {
            let mut locked: Vec<PathBuf> = std::env::var_os(crate::project::LOCKED_REPOS_ENV)
                .map_or_else(Vec::new, |val| std::env::split_paths(&val).collect());
            locked.push(lock.path.clone());
            let joined = std::env::join_paths(&locked)
                .map_or_else(|_| lock.path.display().to_string(), |val| val.to_string_lossy().into_owned());
            repo.env.insert(crate::project::LOCKED_REPOS_ENV.to_owned(), joined);
        }
        let before = history.head_commit()?;
        let is_inplace = inside.is_none();
        let status = self.git.show(&repo, &inside.unwrap_or(folder.canonicalize()?), args)?;
        self.files.put_back(remembered)?;
        let moved = is_inplace && before != history.head_commit()?;
        if moved {
            history.join_split_conflicts()?;
        }
        self.follow(&name, PullMode::Manual, None)?;
        // A mixed reset moves HEAD while leaving the previous bytes as a local edit.
        if moved {
            let holder = self.holder(&name)?.clone();
            let placed_paths: Vec<RelPath> = self
                .state
                .placed
                .iter()
                .filter(|(_, placed)| placed.version.as_ref().is_some_and(|(from, _)| *from == holder))
                .map(|(path, _)| path.clone())
                .collect();
            for path in placed_paths {
                if self.plan.root(&path).is_some() || self.plan.parked_path(&path) {
                    continue;
                }
                match self.layer(&name)?.source.read(&path) {
                    Ok(Some(now)) => {
                        if let Some(placed) = self.state.placed.get_mut(&path) {
                            placed.hash = if placed.custom_mode { now.bytes_hash() } else { now.hash() };
                            placed.version = Some((holder.clone(), now.hash()));
                        }
                    }
                    Ok(None) => {
                        self.state.placed.remove(&path);
                    }
                    Err(error) => {
                        self.problems.insert(path.to_string(), format!("{error:#}"));
                    }
                }
            }
        }
        drop(layer_lock);
        self.problems.clear();
        self.blocked.clear();
        self.is_stale = true;
        self.load_without_auto_accept()?;
        Ok(status)
    }

    /// The saved edits of a layer that can be sent: not those of paths that the project tracks at the moment, not
    /// metadata whose data is not uploaded, and not those with a clash.
    fn edits_of(&mut self, name: &LayerName) -> Result<Vec<(RelPath, Edited)>> {
        let holder = self.holder(name)?.clone();
        let mut edits = Vec::new();
        for path in self.state.edits(&holder).map(|(path, _)| path.clone()).collect::<Vec<_>>() {
            let waits = self.plan.parked_path(&path)
                || self.plan.left.contains(&path) && path.as_str() != CONFIG
                || self.state.uploading.values().any(|metadata| metadata.contains(&path));
            let Some(edited) = self.state.edited(&holder, &path)?.filter(|_| !waits) else { continue };
            if matches!(&edited, Edited::Changed(content) if is_marked(content)) {
                self.problems.insert(path.to_string(), clash_text(name));
            }
            if let Edited::Changed(Content::Link(target)) = &edited
                && !self.link_stays_inside(&path, target)
            {
                self.problems.insert(path.to_string(), "symlink points outside the project or into .git".to_owned());
            }
            if !self.problems.contains_key(path.as_str()) {
                edits.push((path, edited));
            }
        }
        Ok(edits)
    }

    /// What a push sends of a layer, its edits and what is `waiting` in its source, and whether a path leaves it by that.
    pub fn unsent(&mut self, name: &LayerName, waiting: &BTreeSet<RelPath>) -> Result<BTreeMap<RelPath, bool>> {
        let layer = self.layer(name)?;
        // In place a new file that is only staged is not in the layer yet either.
        let absent = waiting - &layer.files;
        let gone = if absent.is_empty() { absent } else { &absent & &layer.published()? };
        let mut unsent: BTreeMap<_, _> = waiting.iter().map(|path| (path.clone(), gone.contains(path))).collect();
        unsent.extend(self.edits_of(name)?.into_iter().map(|(path, edited)| (path, edited == Edited::Gone)));
        if !waiting.is_empty()
            && let Some(history) = self.layer(name)?.source.history()
        {
            unsent.extend(history.staged_removals()?.into_iter().map(|path| (path, true)));
        }
        Ok(unsent)
    }

    /// Gives a source its edits and ends those it has now. Returns whether there were any.
    fn hand_over(&mut self, name: &LayerName) -> Result<bool> {
        let edits = self.edits_of(name)?;
        let holder = self.holder(name)?.clone();
        for (path, error) in self.give(name, &edits)? {
            self.problems.insert(path.to_string(), format!("{error:#}"));
        }
        let mut taken = false;
        for (path, edited) in edits {
            let now = match self.layer(name)?.source.read(&path) {
                Ok(now) => now,
                Err(error) => {
                    if error.downcast_ref::<files::EscapingLink>().is_none() {
                        self.problems.insert(path.to_string(), format!("{error:#}"));
                    }
                    continue;
                }
            };
            if now.map_or(Edited::Gone, Edited::Changed) == edited && self.layer(name)?.problem.is_none() {
                self.end_edit(&holder, &path, &edited)?;
                (taken, self.is_stale) = (true, true);
            }
        }
        Ok(taken)
    }

    /// Shows settings from elsewhere and puts them into effect if the answer is yes.
    pub fn accept(&mut self, only: Option<&str>, yes: bool) -> Result<()> {
        let mut matched = false;
        for offer in self.offers.iter().filter(|offer| only.is_none_or(|name| name == offer.name())) {
            matched = true;
            println!("Settings from {}:", offer.name());
            let changes = TextDiff::from_lines(&offer.accepted, &offer.offered);
            print!("{}", changes.unified_diff().header("in effect", "offered"));
            if self.is_dry() || yes || confirmed()? {
                self.places.accept(offer.from.as_ref(), &offer.offered)?;
            }
        }
        if let Some(name) = only {
            ensure!(matched, "{name} has no pending settings to accept");
        }
        self.load()
    }

    /// A path from the command line, which is relative to the folder folay was started in.
    pub fn path(&self, folder: &Path, text: &Path, follow: bool) -> Result<RelPath> {
        let base = files::strip_verbatim(&folder.canonicalize()?);
        let root = files::strip_verbatim(&self.project.root.canonicalize()?);
        let base = match &self.working {
            Some(working) if base.starts_with(working.root()) => root.join(base.strip_prefix(working.root())?),
            _ => base,
        };
        let plain = files::plain(&base.join(files::strip_verbatim(text)));
        for (key, source) in &self.plan.links {
            if let Ok(rest) = plain.strip_prefix(root.join(key)) {
                ensure!(follow, "{} is a link, use {source} instead", text.display());
                return crate::links::relative(&source.as_path().join(rest));
            }
        }
        let inside =
            plain.strip_prefix(&root).with_context(|| format!("{} is not inside the project", text.display()))?;
        crate::links::relative(inside)
    }
}

pub fn commits(count: usize) -> String {
    format!("{count} commit{}", if count == 1 { "" } else { "s" })
}

fn announce(layer: &LayerName, what: &str, paths: &BTreeSet<RelPath>) {
    for path in paths {
        println!("{layer}: {what} {path}");
    }
}

fn confirmed() -> Result<bool> {
    if !std::io::stdin().is_terminal() {
        bail!("there is no terminal to ask on. Accept with --yes");
    }
    print!("Accept? [y/N] ");
    std::io::stdout().flush()?;
    let mut answer = String::new();
    std::io::stdin().read_line(&mut answer)?;
    Ok(answer.trim().eq_ignore_ascii_case("y"))
}

/// The last part of a source as a layer's name.
fn name_of(source: &str) -> String {
    let last = source.trim_end_matches(['/', '\\']).rsplit(['/', '\\', ':']).next().unwrap_or_default();
    let plain = last.trim_end_matches(".git").to_lowercase();
    plain.chars().map(|c| if c.is_ascii_alphanumeric() || c == '_' { c } else { '-' }).collect()
}

/// Whether a `folay git ...` subcommand can modify files in the working tree.
/// Commands like `commit` or `log` never touch non-layer files, so skipping `remember`/`put_back` avoids reverting
/// concurrent edits made by the user while an editor is open.
fn git_may_touch_worktree(args: &[OsString]) -> bool {
    let sub = args.iter().filter_map(|a| a.to_str()).find(|a| !a.starts_with('-'));
    !matches!(
        sub,
        Some(
            "commit"
                | "status"
                | "diff"
                | "log"
                | "show"
                | "branch"
                | "tag"
                | "remote"
                | "config"
                | "add"
                | "push"
                | "fetch"
        )
    )
}

fn list(layers: &[LayerName]) -> String {
    let names: Vec<_> = layers.iter().map(|layer| config::quoted_value(layer.as_str())).collect();
    format!("[{}]", names.join(", "))
}
