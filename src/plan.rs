use std::collections::{BTreeMap, BTreeSet};

use anyhow::{Result, bail};
use serde::{Deserialize, Serialize};

use crate::access::Access;
use crate::config::{GeneratorSpec, LayerName, Place, Provider, ProviderOutput, Rule, TemplateRef, Treatment};
use crate::path::{Pattern, RelPath};
use crate::project::{IndexMode, Tracked};

/// What a layer contributes to the plan.
pub struct LayerView {
    pub name: LayerName,
    pub files: BTreeSet<RelPath>,
    pub write: bool,
    pub place: Place,
    pub access: Access,
}

impl LayerView {
    fn has(&self, place: Place) -> bool {
        if self.place == Place::Inplace {
            !matches!(place, Place::Symlink | Place::Hardlink)
        } else {
            place != Place::Inplace
        }
    }
}

/// A single link in the project, backed by this worktree's private working files.
#[derive(Debug, Clone, Copy, PartialEq, Eq, Serialize, Deserialize)]
#[serde(rename_all = "lowercase")]
pub enum Root {
    Directory,
    File,
}

#[derive(Debug, Clone, Copy, PartialEq, Eq, Serialize, Deserialize)]
#[serde(rename_all = "lowercase")]
pub enum Link {
    Symlink,
    Hardlink,
}

/// How a generated path produces its content. Generated paths belong to no layer.
#[derive(Debug, Clone, PartialEq, Eq)]
pub enum Generator {
    Text(String),
    Template(TemplateSource),
    Provider { name: String, args: Vec<String>, output: ProviderOutput, has_put: bool },
}

/// Where the template text for a `template` rule comes from.
#[derive(Debug, Clone, PartialEq, Eq)]
pub enum TemplateSource {
    /// A template file at another path (read from layers, or from the project).
    File(RelPath),
    /// The file supplied by the highest allowed layer at the same path.
    Own(LayerName),
}

impl Generator {
    pub fn label(&self) -> String {
        match self {
            Self::Text(_) => "text".to_owned(),
            Self::Template(_) => "template".to_owned(),
            Self::Provider { name, .. } => name.clone(),
        }
    }

    pub fn is_path_provider(&self) -> bool {
        matches!(self, Self::Provider { output: ProviderOutput::Path, .. })
    }
}

/// A path in the plan is either held by a layer or generated, and only the first kind has a place for edits.
/// Links carry no `access`, since the file belongs to its source.
#[derive(Debug, PartialEq, Eq)]
pub enum Entry {
    Linked { layer: LayerName, link: Link },
    Separate { from: LayerName, edits: LayerName, inplace: bool, access: Access },
    Generated { generator: Generator, access: Access },
}

impl Entry {
    /// The layer a path comes from, and the one its edits go to. `None` for generated paths.
    pub fn layers(&self) -> Option<(&LayerName, &LayerName)> {
        match self {
            Self::Linked { layer, .. } => Some((layer, layer)),
            Self::Separate { from, edits, .. } => Some((from, edits)),
            Self::Generated { .. } => None,
        }
    }

    pub fn access(&self) -> &Access {
        match self {
            Self::Linked { .. } => &Access::Inherit,
            Self::Separate { access, .. } | Self::Generated { access, .. } => access,
        }
    }

    pub fn place(&self) -> Place {
        match self {
            Self::Linked { link: Link::Symlink, .. } => Place::Symlink,
            Self::Linked { link: Link::Hardlink, .. } => Place::Hardlink,
            Self::Separate { inplace: true, .. } => Place::Inplace,
            Self::Separate { inplace: false, .. } | Self::Generated { .. } => Place::Copy,
        }
    }
}

/// The path rules, the most specific last. Those that name one path come after all others, and are found by it.
#[derive(Default)]
pub struct Rules {
    all: Vec<(String, Pattern, Rule)>,
    named: BTreeMap<RelPath, usize>,
    generates: bool,
}

impl Rules {
    pub(crate) fn parse(paths: &BTreeMap<String, Rule>, providers: &BTreeMap<String, Provider>) -> Result<Self> {
        // Provider scratch paths default to `layers = []`. An explicit path rule wins.
        let mut effective = paths.clone();
        for rule in paths.values() {
            let Rule::On(treatment) = rule else { continue };
            let Some(GeneratorSpec::Provider { name, .. }) = &treatment.generator else { continue };
            let Some(provider) = providers.get(name) else { continue };
            for path in &provider.ignore {
                effective.entry(path.clone()).or_insert_with(|| {
                    Rule::On(Box::new(Treatment { layers: Some(Vec::new()), ..Treatment::default() }))
                });
            }
        }
        let parsed = effective.into_iter().map(|(text, rule)| {
            let pattern = Pattern::parse(&text)?;
            Ok((text, pattern, rule))
        });
        let mut rules = parsed.collect::<Result<Vec<_>>>()?;
        // An exact output or exclusion cannot be routed into a layer by a longer glob.
        rules.sort_by_key(|(text, pattern, rule)| {
            let literal = matches!(pattern, Pattern::Path(_));
            (literal, !literal && local_only(rule), text.len())
        });
        let named = rules.iter().enumerate().filter_map(|(at, (_, pattern, _))| match pattern {
            Pattern::Path(path) => Some((path.clone(), at)),
            _ => None,
        });
        let generates = rules.iter().any(|(_, _, rule)| matches!(rule, Rule::On(t) if t.is_generated()));
        Ok(Self { named: named.collect(), generates, all: rules })
    }

    pub fn for_path(&self, path: &RelPath) -> Option<(&Pattern, &Rule)> {
        self.matching(path).map(|(_, pattern, rule)| (pattern, rule))
    }

    pub fn matching(&self, path: &RelPath) -> Option<(&str, &Pattern, &Rule)> {
        let named = |name: &str| self.all.get(*self.named.get(name)?);
        let excludes = |(_, _, rule): &&(_, _, Rule)| *rule == Rule::Off || local_only(rule);
        let wider = self.all.get(..self.all.len() - self.named.len()).unwrap_or_default();
        let (text, pattern, rule) = named(path.as_str())
            .or_else(|| path.above().rev().find_map(|folder| named(folder).filter(excludes)))
            .or_else(|| wider.iter().rev().find(|(_, pattern, _)| pattern.matches(path)))?;
        Some((text, pattern, rule))
    }

    /// Exact paths declared by generated rules (present even when no layer holds them).
    pub fn generated_paths(&self) -> impl Iterator<Item = &RelPath> {
        self.all.iter().filter_map(|(_, pattern, rule)| match (pattern, rule) {
            (Pattern::Path(path), Rule::On(treatment)) if treatment.is_generated() => Some(path),
            _ => None,
        })
    }

    /// A declared folder is writable even when the layer has no files in it yet.
    fn declared_roots(&self) -> Result<BTreeMap<RelPath, Root>> {
        let mut roots = BTreeMap::new();
        for (text, pattern, rule) in &self.all {
            if matches!(rule, Rule::On(t) if t.place == Some(Place::Directory)) {
                let Pattern::Folder(folder) = pattern else {
                    bail!("{text}: directory placement needs a folder rule ending in /, such as \"notes/\"");
                };
                roots.insert(folder.clone(), Root::Directory);
            }
        }
        Ok(roots)
    }

    /// Patterns whose new files belong to the overlay.
    pub fn open(&self) -> impl Iterator<Item = &Pattern> {
        self.all.iter().filter_map(|(_, pattern, rule)| match rule {
            Rule::On(t) if !t.is_generated() && !local_only(rule) => Some(pattern),
            _ => None,
        })
    }

    /// Git can see a new file before folay does. Later rules can exempt it from an earlier protected pattern.
    pub fn protected_rules(&self) -> impl Iterator<Item = (&str, &Pattern, bool)> {
        self.all
            .iter()
            .skip_while(|(_, _, rule)| !protects(rule))
            .map(|(text, pattern, rule)| (text.as_str(), pattern, protects(rule)))
    }

    /// Lines for git's exclude file that hide what belongs to the overlay through rules, and nothing else.
    /// As with the rules, the last line that matches counts.
    pub fn git_lines(&self, plan: &Plan, protected: &BTreeSet<RelPath>) -> Vec<String> {
        let mut lines = Vec::new();
        let mut opened_folders: BTreeSet<RelPath> = BTreeSet::new();
        let exceptions = protected.iter().chain(&plan.parked);
        let open: BTreeSet<_> = exceptions.clone().flat_map(RelPath::folders).collect();
        let has_protection = self.protected_rules().next().is_some();
        for (index, (_, pattern, rule)) in self.all.iter().enumerate() {
            // The project sees only the link. Its exact exclude line depends on whether the root is parked.
            let managed = |path: &RelPath| plan.root(path).is_some() || plan.parked_path(path);
            let hidden_by_link = match pattern {
                Pattern::Path(path) | Pattern::Folder(path) => managed(path),
                Pattern::Glob { text, .. } => glob_folder_prefix(text).is_some_and(|p| managed(&p)),
            };
            if hidden_by_link
                || matches!((pattern, rule), (Pattern::Path(path), Rule::On(t))
                if protected.contains(path) || matches!(t.place, Some(Place::Backed | Place::Sparse)) || protects(rule) && plan.left.contains(path))
            {
                continue;
            }
            if protects(rule) {
                lines.push(format!("!{}", pattern.git_line()));
                if matches!(pattern, Pattern::Folder(_)) {
                    lines.push(format!("!{}**", pattern.git_line()));
                }
                continue;
            }
            match (rule, pattern) {
                (Rule::On(_), Pattern::Path(path)) => lines.push(path.git_line()),
                // Leave every matching directory traversable. Future protected files can occur at any depth.
                (Rule::On(_), _) if has_protection => {
                    let mut line = pattern.git_line();
                    if matches!(pattern, Pattern::Folder(_)) {
                        line.push_str("**");
                    }
                    lines.push(line.clone());
                    lines.push(format!("!{line}/"));
                }
                (Rule::On(_), Pattern::Folder(folder)) => {
                    let has_exception = open.contains(folder)
                        || self.all.iter().skip(index + 1).any(|(_, inner, inner_rule)| {
                            *inner_rule == Rule::Off && pattern_can_overlap_folder(inner, folder)
                        });
                    if has_exception {
                        self.open_enclosing_folders(index, folder, &mut opened_folders, &mut lines);
                        let hidden_by_outer =
                            self.all.get(..index).unwrap_or_default().iter().rev().any(|(_, outer, rule)| {
                                matches!(rule, Rule::On(_))
                                    && match outer {
                                        Pattern::Folder(f) => folder.is_below(f),
                                        Pattern::Glob { .. } => outer.matches(folder),
                                        Pattern::Path(_) => false,
                                    }
                            });
                        if hidden_by_outer {
                            lines.push(format!("!{}/", folder.git_line()));
                        }
                        lines.push(folder.git_line() + "/*");
                        opened_folders.insert(folder.clone());
                    } else {
                        lines.push(folder.git_line() + "/");
                    }
                }
                (Rule::On(_), Pattern::Glob { .. }) => lines.push(pattern.git_line()),
                (Rule::Off, Pattern::Glob { .. }) if has_protection => lines.push(format!("!{}", pattern.git_line())),
                (Rule::Off, Pattern::Glob { text, .. }) => {
                    if let Some(prefix) = glob_folder_prefix(text) {
                        self.open_enclosing_folders(index, &prefix, &mut opened_folders, &mut lines);
                    }
                    if let Some(parent_glob) = text.rsplit_once('/').map(|(p, _)| p)
                        && parent_glob.contains(['*', '?', '['])
                    {
                        let mut built = String::new();
                        for seg in parent_glob.split('/') {
                            if !built.is_empty() {
                                built.push('/');
                            }
                            built.push_str(seg);
                            if built.contains(['*', '?', '[']) {
                                lines.push(format!("!/{built}/"));
                                lines.push(format!("/{built}/*"));
                            }
                        }
                    }
                    lines.push(format!("!{}", pattern.git_line()));
                }
                (Rule::Off, Pattern::Path(path) | Pattern::Folder(path)) => {
                    let matching_on = self.all.iter().take(index).any(|(_, outer, outer_rule)| {
                        matches!(outer_rule, Rule::On(_))
                            && (outer.matches(path) || pattern_can_overlap_folder(outer, path))
                    });
                    if matching_on {
                        if !has_protection {
                            self.open_enclosing_folders(index, path, &mut opened_folders, &mut lines);
                        }
                        lines.push(format!("!{}", pattern.git_line()));
                        if has_protection || matches!(pattern, Pattern::Path(_)) {
                            lines.push(format!("!{}/**", pattern.git_line()));
                        }
                    }
                }
            }
        }
        // Git cannot unignore a file until every ignored folder leading to it is open.
        for path in exceptions {
            if !has_protection {
                self.open_enclosing_folders(self.all.len(), path, &mut opened_folders, &mut lines);
            }
            if plan.parked.contains(path)
                && self.all.iter().any(|(_, p, rule)| matches!(rule, Rule::On(_)) && !p.names(path) && p.matches(path))
            {
                lines.push(format!("!{}", path.git_line()));
                lines.push(format!("!{}/**", path.git_line()));
            }
        }
        lines
    }

    /// Opens intermediate folders on the path to an exception whenever an enclosing `Rule::On(Folder)` is active.
    fn open_enclosing_folders(
        &self,
        index: usize,
        path: &RelPath,
        opened_folders: &mut BTreeSet<RelPath>,
        lines: &mut Vec<String>,
    ) {
        let earlier = self.all.get(..index).unwrap_or_default();
        let mut candidates: Vec<RelPath> = path.folders().collect();
        if self.all.get(index).is_some_and(|(_, p, _)| matches!(p, Pattern::Glob { .. })) {
            candidates.push(path.clone());
        }
        for folder in candidates {
            let active_on = earlier
                .iter()
                .rev()
                .find(|(_, outer, _)| match outer {
                    Pattern::Folder(f) => folder == *f || folder.is_below(f),
                    Pattern::Path(p) => folder == *p,
                    Pattern::Glob { .. } => outer.matches(&folder),
                })
                .is_some_and(|(_, outer, rule)| {
                    matches!(rule, Rule::On(_)) && matches!(outer, Pattern::Folder(_) | Pattern::Glob { .. })
                });
            if active_on && opened_folders.insert(folder.clone()) {
                lines.push(format!("!{}/", folder.git_line()));
                lines.push(format!("{}/*", folder.git_line()));
            }
        }
    }
}

fn protects(rule: &Rule) -> bool {
    matches!(rule, Rule::On(t) if t.place == Some(Place::Protected) && !local_only(rule))
}

fn local_only(rule: &Rule) -> bool {
    matches!(rule, Rule::On(t) if !t.is_generated() && t.layers.as_ref().is_some_and(Vec::is_empty))
}

fn glob_folder_prefix(text: &str) -> Option<RelPath> {
    let first_meta = text.find(['*', '?', '['])?;
    let prefix = text.get(..first_meta)?.rsplit_once('/')?.0;
    RelPath::parse(prefix).ok()
}

fn pattern_can_overlap_folder(inner: &Pattern, folder: &RelPath) -> bool {
    match inner {
        Pattern::Path(path) | Pattern::Folder(path) => path.is_below(folder) || path == folder,
        Pattern::Glob { text, .. } => {
            text.starts_with(&format!("{folder}/")) || text.starts_with('*') || text.contains("**")
        }
    }
}

/// Where every path of the overlay comes from, how it appears and where edits to it go.
#[derive(Default)]
pub struct Plan {
    /// Additional local names for managed paths. Absolute destinations are outside the project.
    pub links: BTreeMap<std::path::PathBuf, RelPath>,
    pub aliases: BTreeSet<RelPath>,
    pub entries: BTreeMap<RelPath, Entry>,
    /// Layers whose version is hidden by a higher one, highest first.
    pub below: BTreeMap<RelPath, Vec<LayerName>>,
    /// Paths a layer holds and the project keeps, because it tracks them and no rule names them.
    pub left: BTreeSet<RelPath>,
    /// Entries that replace a file the project tracks.
    pub replaces: BTreeSet<RelPath>,
    /// Outermost links to the private working tree, including those hidden on this branch.
    pub roots: BTreeMap<RelPath, Root>,
    /// Paths whose rules cannot be fulfilled, and why. For a private file or folder the reason stands at its root. What
    /// is there is left alone, and everything else goes on.
    pub faults: BTreeMap<RelPath, String>,
    /// Backed files whose project names are excluded from Git's checkout while private.
    pub sparse: BTreeSet<RelPath>,
    /// A single tracked name in a directory gives the project that entire directory on this branch.
    pub parked: BTreeSet<RelPath>,
    /// Regular files that must remain visible to Git's untracked-file checks.
    pub protected: BTreeSet<RelPath>,
    /// Directory roots with `link = "project"`.
    pub link_targets: BTreeSet<RelPath>,
    pub rules: Rules,
    pub stack: Vec<LayerName>,
}

/// `stack` is lowest first. `tracked` are the paths the project's git tracks.
fn directory_link_targets(rules: &Rules) -> BTreeSet<RelPath> {
    rules
        .all
        .iter()
        .filter_map(|(_, pattern, rule)| match (pattern, rule) {
            (Pattern::Folder(folder), Rule::On(treatment))
                if treatment.link.is_some() && treatment.place == Some(Place::Directory) =>
            {
                Some(folder.clone())
            }
            _ => None,
        })
        .collect()
}

pub fn resolve(
    stack: &[LayerView],
    paths: &BTreeMap<String, Rule>,
    providers: &BTreeMap<String, Provider>,
    tracked: &Tracked,
) -> Result<Plan> {
    let rules = Rules::parse(paths, providers)?;
    let mut plan = Plan {
        roots: rules.declared_roots()?,
        link_targets: directory_link_targets(&rules),
        rules,
        stack: stack.iter().map(|layer| layer.name.clone()).collect(),
        ..Plan::default()
    };
    let mut layer_folders = BTreeSet::new();
    let generated: Vec<_> = plan.rules.generated_paths().cloned().collect();
    let paths: BTreeSet<&RelPath> = stack.iter().flat_map(|layer| &layer.files).chain(&generated).collect();
    for path in paths.iter().copied() {
        // Parents precede their children in the sorted path set.
        if plan.is_generated(path) {
            continue;
        }
        let (named, treatment) = match plan.rules.for_path(path) {
            Some((_, Rule::Off)) => continue,
            Some((pattern, Rule::On(treatment))) => (pattern.names(path), treatment.as_ref().clone()),
            None => (false, Treatment::default()),
        };
        let allowed: Vec<_> = stack.iter().filter(|layer| plan.allows(&layer.name, path, &treatment)).collect();
        let mut holding = allowed.iter().rev().filter(|layer| layer.files.contains(path));
        // The clean filter gets the index spelling. Only that exact name can replace a tracked file.
        let indexed = tracked.entry(path);
        let is_tracked = indexed.is_some();
        let leave = indexed.is_some_and(|(name, mode)| !named || name != path || matches!(mode, IndexMode::Other));
        if leave && treatment.is_generated() {
            plan.left.insert(path.clone());
            continue;
        }

        if let Some(generator) = build_generator(path, &treatment, holding.clone().next().copied(), providers)? {
            let access = treatment.access.unwrap_or(Access::Private);
            plan.insert(
                path,
                Entry::Generated { generator, access },
                is_tracked,
                holding.map(|layer| layer.name.clone()),
            );
            continue;
        }

        let (Some(from), Some(top)) = (holding.next(), allowed.last()) else {
            if treatment.generator == Some(GeneratorSpec::Template(TemplateRef::Own(true))) {
                plan.fault(path, "`template = true` requires a layer that supplies it".to_owned());
            }
            continue;
        };
        let place = treatment.place.unwrap_or(from.place);
        if !leave && !from.has(place) {
            plan.fault(path, format!("the layer {} has no {place} placement", from.name));
            continue;
        }
        if place == Place::Protected && tracked.claims(path) {
            plan.left.insert(path.clone());
            continue;
        }
        if treatment.link.is_some() && place == Place::Directory {
            plan.link_targets.extend(path.folders().next());
        }
        // A route or access rule within a declared folder can change a file's treatment without splitting the link.
        if !matches!(plan.root(path), Some((_, Root::Directory))) {
            match place {
                Place::Directory | Place::Backed | Place::Sparse => {
                    if place == Place::Directory
                        && let Some(folder) = path.folders().next()
                    {
                        layer_folders.insert(folder.clone());
                    } else {
                        plan.roots.insert(path.clone(), Root::File);
                        if place == Place::Sparse {
                            plan.sparse.insert(path.clone());
                        }
                    }
                }
                Place::Protected => {
                    plan.protected.insert(path.clone());
                }
                _ => {}
            }
        }
        if leave {
            plan.left.insert(path.clone());
            continue;
        }
        let edits = if from.write { from } else { top };
        let access = treatment.access.unwrap_or_else(|| from.access.clone());
        let can_link = edits.name == from.name && !is_tracked && path.as_str() != CONFIG && access.is_inherit();
        let entry = match place {
            Place::Symlink if can_link => Entry::Linked { layer: from.name.clone(), link: Link::Symlink },
            Place::Hardlink if can_link => Entry::Linked { layer: from.name.clone(), link: Link::Hardlink },
            _ => Entry::Separate {
                from: from.name.clone(),
                edits: edits.name.clone(),
                inplace: place == Place::Inplace,
                access,
            },
        };
        plan.insert(path, entry, is_tracked, holding.map(|layer| layer.name.clone()));
    }
    plan.finish_roots(layer_folders, &paths, tracked);
    Ok(plan)
}

fn build_generator(
    path: &RelPath,
    treatment: &Treatment,
    holding: Option<&LayerView>,
    providers: &BTreeMap<String, Provider>,
) -> Result<Option<Generator>> {
    let Some(spec) = &treatment.generator else { return Ok(None) };
    match spec {
        GeneratorSpec::Text(text) => Ok(Some(Generator::Text(text.clone()))),
        GeneratorSpec::Template(TemplateRef::Own(true)) => {
            Ok(holding.map(|layer| Generator::Template(TemplateSource::Own(layer.name.clone()))))
        }
        GeneratorSpec::Template(TemplateRef::Own(false)) => Ok(None),
        GeneratorSpec::Template(TemplateRef::Path(file)) => {
            Ok(Some(Generator::Template(TemplateSource::File(RelPath::parse(file)?))))
        }
        GeneratorSpec::Provider { name, args } => {
            let Some(provider) = providers.get(name) else {
                bail!("{path}: unknown provider {name:?}");
            };
            Ok(Some(Generator::Provider {
                name: name.clone(),
                args: args.clone(),
                output: provider.output,
                has_put: !provider.put.0.is_empty(),
            }))
        }
    }
}

impl Root {
    pub fn find<'a>(roots: &'a BTreeMap<RelPath, Self>, path: &RelPath) -> Option<(&'a RelPath, Self)> {
        if roots.is_empty() {
            return None;
        }
        let (name, kind) =
            roots.get_key_value(path).or_else(|| path.above().find_map(|folder| roots.get_key_value(folder)))?;
        Some((name, *kind))
    }
}

impl Plan {
    fn insert(&mut self, path: &RelPath, entry: Entry, tracked: bool, below: impl Iterator<Item = LayerName>) {
        let below: Vec<_> = below.collect();
        if !below.is_empty() {
            self.below.insert(path.clone(), below);
        }
        if tracked {
            self.replaces.insert(path.clone());
        }
        self.entries.insert(path.clone(), entry);
    }

    #[cfg(test)]
    pub fn git_lines(&self) -> Vec<String> {
        self.rules.git_lines(self, &self.protected)
    }

    pub fn root(&self, path: &RelPath) -> Option<(&RelPath, Root)> {
        Root::find(&self.roots, path)
    }

    pub fn parked_path(&self, path: &RelPath) -> bool {
        !self.parked.is_empty() && path.is_within(|name| self.parked.contains(name))
    }

    /// Whether links at this path mean the paths of the project, also where the file lies in a private folder.
    pub fn links_to_project(&self, path: &RelPath) -> bool {
        matches!(self.root(path), Some((root, Root::Directory)) if self.link_targets.contains(root))
    }

    /// A contradiction at or below a root is a fault of the whole root.
    fn fault(&mut self, path: &RelPath, reason: String) {
        let at = self.root(path).map_or(path, |(root, _)| root).clone();
        self.faults.entry(at).or_insert(reason);
    }

    pub fn place(&self, path: &RelPath, entry: &Entry) -> Place {
        match self.root(path) {
            Some((_, Root::Directory)) => Place::Directory,
            Some((_, Root::File)) if self.sparse.contains(path) => Place::Sparse,
            Some((_, Root::File)) => Place::Backed,
            None if self.protected.contains(path) => Place::Protected,
            None => entry.place(),
        }
    }

    /// A directory link covers every layer and every file below it, independent of the order in which they were seen.
    fn finish_roots(&mut self, layer_folders: BTreeSet<RelPath>, paths: &BTreeSet<&RelPath>, tracked: &Tracked) {
        for folder in layer_folders {
            if self.roots.insert(folder.clone(), Root::Directory) == Some(Root::File) {
                self.fault(&folder, "one layer has a file here, and another one a folder".to_owned());
            }
        }
        if self.roots.is_empty() {
            return;
        }
        // Parents sort first. Two nested directory rules share one link.
        for (path, kind) in std::mem::take(&mut self.roots) {
            if let Some((_, parent)) = self.root(&path) {
                if parent != Root::Directory || kind != Root::Directory {
                    self.fault(&path, format!("the placement of {path} does not fit into it"));
                }
                continue;
            }
            if tracked.claims(&path) {
                self.parked.insert(path.clone());
            }
            self.roots.insert(path.clone(), kind);
            if kind == Root::Directory && self.entries.contains_key(&path)
                || path.above().any(|folder| self.entries.contains_key(folder))
            {
                self.fault(&path, "a file occupies a folder needed for placement".to_owned());
            }
        }
        self.check_directory_rules(paths);
        self.apply_roots();
        self.faults.retain(|root, _| !self.parked.contains(root));
    }

    /// A file that a rule keeps out of the overlay fits in. It stays in the private folder, where the project's git
    /// never looks.
    fn check_directory_rules(&mut self, paths: &BTreeSet<&RelPath>) {
        let splits = |rule: &Rule| matches!(rule, Rule::On(t) if t.is_generated() || t.place.is_some_and(|p| p != Place::Directory));
        let named = self.rules.all.iter().filter(|(_, _, rule)| splits(rule)).filter_map(|(text, pattern, _)| {
            let at = match pattern {
                Pattern::Path(path) | Pattern::Folder(path) => path.clone(),
                Pattern::Glob { text, .. } => glob_folder_prefix(text)?,
            };
            Some((at, text.clone()))
        });
        // A glob can cross the boundary without a literal prefix (for example **/*.local).
        let matched = paths.iter().filter(|path| self.rules.for_path(path).is_some_and(|(_, rule)| splits(rule)));
        for (path, name) in named.chain(matched.map(|path| ((*path).clone(), path.to_string()))).collect::<Vec<_>>() {
            if matches!(self.root(&path), Some((_, Root::Directory))) {
                self.fault(&path, format!("the rule for {name} conflicts with directory placement"));
            }
        }
    }

    fn apply_roots(&mut self) {
        let mut entries = std::mem::take(&mut self.entries);
        for (path, entry) in &mut entries {
            let Some((root, kind)) = self.root(path) else { continue };
            if self.parked.contains(root) {
                self.left.insert(path.clone());
                self.below.remove(path);
                self.replaces.remove(path);
                self.protected.remove(path);
            } else if kind == Root::File {
                if path != root {
                    self.fault(path, format!("a layer has {path}, and this is a file"));
                }
            } else {
                if self.protected.contains(path) {
                    self.fault(path, format!("{path} is protected, and that conflicts with directory placement"));
                }
                match entry {
                    Entry::Separate { inplace, .. } => *inplace = false,
                    Entry::Linked { layer, .. } => {
                        *entry = Entry::Separate {
                            from: layer.clone(),
                            edits: layer.clone(),
                            inplace: false,
                            access: Access::Inherit,
                        }
                    }
                    Entry::Generated { .. } => {}
                }
            }
        }
        entries.retain(|path, _| !self.left.contains(path));
        self.entries = entries;
    }

    /// A provider owns its scratch paths and an entire output tree, even under broader layer rules.
    pub fn is_generated(&self, path: &RelPath) -> bool {
        self.rules.generates && path.is_within(|name| matches!(self.entries.get(name), Some(Entry::Generated { .. })))
            || self.rules.for_path(path).is_some_and(|(_, rule)| local_only(rule))
    }

    /// The layer a file nobody holds yet belongs to, or `None` if it is not part of the overlay or is generated.
    pub fn edits_for_new(&self, path: &RelPath) -> Option<&LayerName> {
        if self.parked_path(path) || self.roots.get(path) == Some(&Root::Directory) {
            return None;
        }
        match self.rules.for_path(path) {
            Some((_, Rule::On(treatment))) if !treatment.is_generated() => self.highest(path, treatment),
            None if matches!(self.root(path), Some((_, Root::Directory))) => self.highest(path, &Treatment::default()),
            _ => None,
        }
    }

    fn highest(&self, path: &RelPath, treatment: &Treatment) -> Option<&LayerName> {
        if self.is_generated(path) {
            return None;
        }
        self.stack.iter().rev().find(|layer| self.allows(layer, path, treatment))
    }

    /// The highest layer that may have a path.
    pub fn target(&self, path: &RelPath) -> Option<&LayerName> {
        match self.rules.for_path(path) {
            Some((_, Rule::Off)) => None,
            Some((_, Rule::On(treatment))) if treatment.is_generated() => None,
            Some((_, Rule::On(treatment))) => self.highest(path, treatment),
            None => self.highest(path, &Treatment::default()),
        }
    }

    pub fn may_have(&self, layer: &LayerName, path: &RelPath) -> bool {
        if self.is_generated(path) {
            return false;
        }
        match self.rules.for_path(path) {
            Some((_, Rule::Off)) => false,
            Some((_, Rule::On(treatment))) if treatment.is_generated() => false,
            Some((_, Rule::On(treatment))) => self.allows(layer, path, treatment),
            None => self.allows(layer, path, &Treatment::default()),
        }
    }

    /// The config a layer carries configures its own place in the stack. Only the top layer's is the project's.
    fn allows(&self, layer: &LayerName, path: &RelPath, treatment: &Treatment) -> bool {
        treatment.layers.as_ref().is_none_or(|layers| layers.contains(layer))
            && (path.as_str() != CONFIG || self.stack.last() == Some(layer))
    }
}

/// The name of a layer's config, at its root. It is never linked, so that an edit made here can be told from others.
pub const CONFIG: &str = "folay.toml";

#[cfg(test)]
mod tests {
    use super::*;
    use crate::config::{self, Accept};

    fn layer(name: &str, files: &[&str]) -> LayerView {
        let files = files.iter().map(|file| path(file)).collect();
        LayerView { name: self::name(name), files, write: false, place: Place::Symlink, access: Access::Inherit }
    }

    fn name(text: &str) -> LayerName {
        LayerName::parse(text).unwrap()
    }

    fn path(text: &str) -> RelPath {
        RelPath::parse(text).unwrap()
    }

    fn plan(stack: &[LayerView], rules: &str, tracked: &[&str]) -> Result<Plan> {
        let config = config::parse::<Accept>(&format!("[paths]\n{rules}")).unwrap();
        let mut index = Tracked::default();
        for file in tracked {
            index.insert(path(file), IndexMode::File { executable: false });
        }
        resolve(stack, &config.paths, &config.provider, &index)
    }

    fn linked(layer: &str) -> Entry {
        Entry::Linked { layer: name(layer), link: Link::Symlink }
    }

    fn separate(from: &str, edits: &str) -> Entry {
        Entry::Separate { from: name(from), edits: name(edits), inplace: false, access: Access::Inherit }
    }

    #[test]
    fn the_highest_layer_supplies() {
        let plan = plan(&[layer("corp", &["A"]), layer("mine", &["A"])], "", &[]).unwrap();
        assert_eq!(plan.entries[&path("A")], linked("mine"));
        assert_eq!(plan.below[&path("A")], [name("corp")]);
    }

    #[test]
    fn edits_of_a_lower_layer_go_to_the_top() {
        let plan = plan(&[layer("corp", &["A"]), layer("mine", &[])], "", &[]).unwrap();
        assert_eq!(plan.entries[&path("A")], separate("corp", "mine"));
        assert!(plan.below.is_empty());
    }

    #[test]
    fn write_sends_edits_back() {
        let corp = LayerView { write: true, ..layer("corp", &["A"]) };
        assert_eq!(plan(&[corp, layer("mine", &[])], "", &[]).unwrap().entries[&path("A")], linked("corp"));
    }

    #[test]
    fn a_route_skips_layers() {
        let plan = plan(&[layer("corp", &["A"]), layer("mine", &["A"])], "A = [\"corp\", \"gone\"]", &[]).unwrap();
        assert_eq!(plan.entries[&path("A")], linked("corp"));
        assert!(plan.below.is_empty());
    }

    #[test]
    fn false_removes() {
        let plan = plan(&[layer("mine", &["A"])], "A = false", &["A"]).unwrap();
        assert!(plan.entries.is_empty() && plan.left.is_empty());
    }

    #[test]
    fn the_longest_pattern_applies() {
        let plan = plan(&[layer("mine", &["d/a", "d/b"])], "\"d/\" = false\n\"d/a\" = true", &[]).unwrap();
        assert_eq!(plan.entries.into_keys().collect::<Vec<_>>(), [path("d/a")]);
    }

    #[test]
    fn a_literal_exception_beats_a_glob_and_can_still_name_one_descendant() {
        let plan = plan(
            &[layer("mine", &["out/private", "out/shared"])],
            r#""out/**/*" = true
            out = false
            "out/shared" = true"#,
            &[],
        )
        .unwrap();
        assert_eq!(plan.entries.into_keys().collect::<Vec<_>>(), [path("out/shared")]);
    }

    #[test]
    fn a_tracked_path_stays_with_the_project_unless_a_rule_names_it() {
        for (rules, replaced) in [("", false), ("\"d/\" = true", false), ("\"d/a\" = true", true)] {
            let plan = plan(&[layer("mine", &["d/a"])], rules, &["d/a"]).unwrap();
            assert_eq!(plan.left.contains(&path("d/a")), !replaced, "{rules}");
            assert_eq!(plan.replaces.contains(&path("d/a")), replaced, "{rules}");
            let expected = replaced.then(|| separate("mine", "mine"));
            assert_eq!(plan.entries.get(&path("d/a")), expected.as_ref(), "{rules}");
        }
    }

    #[test]
    fn new_files_go_to_the_highest_layer_of_their_rule() {
        let rules = "\"d/\" = true\n\"d/x\" = false\n\"d/c/\" = [\"corp\"]\n\"*.meta\" = true";
        let plan = plan(&[layer("corp", &[]), layer("mine", &[])], rules, &[]).unwrap();
        let target = |file| plan.edits_for_new(&path(file)).map(LayerName::as_str);
        assert_eq!(target("d/n"), Some("mine"));
        assert_eq!(target("d/x"), None);
        assert_eq!(target("d/c/n"), Some("corp"));
        assert_eq!(target("a.meta"), Some("mine"));
        assert_eq!(target("other"), None);
    }

    #[test]
    fn a_layer_in_place_is_not_linked() {
        let mine = LayerView { place: Place::Inplace, ..layer("mine", &["A"]) };
        let expected =
            Entry::Separate { from: name("mine"), edits: name("mine"), inplace: true, access: Access::Inherit };
        assert_eq!(plan(&[mine], "", &[]).unwrap().entries[&path("A")], expected);
    }

    #[test]
    fn a_rule_chooses_the_placement() {
        let copy = plan(&[layer("mine", &["A"])], "A = { place = \"copy\" }", &[]).unwrap();
        assert_eq!(copy.entries[&path("A")], separate("mine", "mine"));
    }

    #[test]
    fn a_rule_that_cannot_be_fulfilled_is_a_fault_of_its_path_alone() {
        for (rule, reason) in
            [("A = { place = \"inplace\" }", "mine has no inplace"), ("X = { template = true }", "requires")]
        {
            let plan = plan(&[layer("mine", &["A", "B"])], rule, &[]).unwrap();
            let named = path(rule.get(..1).unwrap());
            assert!(plan.faults.len() == 1 && plan.faults[&named].contains(reason), "{:?}", plan.faults);
            assert!(!plan.entries.contains_key(&named) && plan.entries.contains_key(&path("B")));
        }
    }

    #[test]
    fn directory_rules_cover_empty_folders_and_preserve_nested_routes() {
        let rules = r#"
            "docs/notes/" = { place = "directory" }
            "docs/notes/empty/" = { place = "directory" }
            "docs/notes/shared" = { layers = ["corp"], access = "private" }
        "#;
        let stack = [layer("corp", &["docs/notes/shared", "docs/notes/mine"]), layer("mine", &[])];
        let p = plan(&stack, rules, &[]).unwrap();
        let root = path("docs/notes");
        assert_eq!(p.roots, BTreeMap::from([(root.clone(), Root::Directory)]));
        assert_eq!(p.root(&path("docs/notes/empty/new")), Some((&root, Root::Directory)));
        assert_eq!(p.root(&path("docs/notes2/a")), None);
        assert_eq!(p.entries[&path("docs/notes/mine")], separate("corp", "mine"));
        let shared = &p.entries[&path("docs/notes/shared")];
        assert_eq!(shared.layers(), Some((&name("corp"), &name("corp"))));
        assert_eq!(shared.access(), &Access::Private);
        assert_eq!(p.place(&path("docs/notes/shared"), shared), Place::Directory);
        assert_eq!(p.git_lines(), Vec::<String>::new());
        let empty = plan(&[layer("mine", &[])], rules, &[]).unwrap();
        assert_eq!(empty.roots, p.roots);
        assert_eq!(empty.edits_for_new(&path("docs/notes/new")), Some(&name("mine")));
    }

    #[test]
    fn directory_layers_group_top_folders_and_back_individual_files() {
        let stack = [
            layer("corp", &["d/a"]),
            LayerView { place: Place::Directory, ..layer("mine", &["d/sub/b", "README", "other/a", "file"]) },
        ];
        let rules = r#""other/" = { place = "backed" }
            file = { place = "copy" }"#;
        let p = plan(&stack, rules, &[]).unwrap();
        assert_eq!(
            p.roots,
            BTreeMap::from(
                [(path("d"), Root::Directory), (path("README"), Root::File), (path("other/a"), Root::File),]
            )
        );
        assert_eq!(p.edits_for_new(&path("d/new")), Some(&name("mine")));
        assert_eq!(p.edits_for_new(&path("outside/new")), None);
        for (file, expected) in [("d/a", Place::Directory), ("README", Place::Backed), ("file", Place::Copy)] {
            let file = path(file);
            assert_eq!(p.place(&file, &p.entries[&file]), expected);
        }
    }

    #[test]
    fn a_directory_link_can_target_project_paths() {
        let p = plan(&[layer("mine", &["notes/a"])], r#""notes/" = { place = "directory", link = "project" }"#, &[])
            .unwrap();
        assert!(p.links_to_project(&path("notes/a")));
    }

    #[test]
    fn a_tracked_name_parks_the_whole_link_on_this_branch() {
        let stack = [layer("mine", &["x/d/a", "x/d/b", "single", "other"])];
        let rules = r#""x/d/" = { place = "directory" }
            "x/d/a" = true
            single = { place = "backed" }"#;
        for tracked in ["x", "x/d", "x/d/a", "x/d/project"] {
            let p = plan(&stack, rules, &[tracked, "single/descendant"]).unwrap();
            assert_eq!(p.parked, BTreeSet::from([path("x/d"), path("single")]));
            assert!(p.parked_path(&path("x/d/new")));
            assert_eq!(p.edits_for_new(&path("x/d/new")), None);
            assert_eq!(p.left, BTreeSet::from([path("x/d/a"), path("x/d/b"), path("single")]));
            assert_eq!(p.entries, BTreeMap::from([(path("other"), linked("mine"))]));
            assert!(p.replaces.is_empty() && p.git_lines().is_empty());
        }
    }

    #[test]
    fn private_placements_override_an_inplace_layer_and_keep_edit_destinations() {
        let stack = [LayerView { place: Place::Inplace, ..layer("corp", &["a", "b", "d/file"]) }, layer("mine", &[])];
        let rules = r#"a = { place = "backed" }
            b = { place = "protected" }
            "d/" = { place = "directory" }"#;
        let p = plan(&stack, rules, &[]).unwrap();
        assert!(p.entries.values().all(|entry| *entry == separate("corp", "mine")));
        assert_eq!(p.protected, BTreeSet::from([path("b")]));
        assert_eq!(p.place(&path("b"), &p.entries[&path("b")]), Place::Protected);
        let p = plan(&stack, rules, &["a", "b"]).unwrap();
        assert_eq!(p.left, BTreeSet::from([path("a"), path("b")]));
        assert!(p.protected.is_empty() && p.replaces.is_empty() && p.git_lines().is_empty());
    }

    #[test]
    fn protected_files_need_open_parent_folders() {
        let stack = [LayerView { place: Place::Protected, ..layer("mine", &["d/sub/file"]) }];
        let p = plan(&stack, r#""d/" = true"#, &[]).unwrap();
        assert_eq!(p.git_lines(), ["/d/*", "!/d/sub/", "/d/sub/*"]);
        let rules = r#""d/" = true
            "d/sub/" = { place = "directory" }"#;
        let parked = plan(&stack, rules, &["d/sub/project"]).unwrap();
        assert_eq!(parked.git_lines(), ["/d/*", "!/d/sub", "!/d/sub/**"]);
    }

    #[test]
    fn a_project_file_above_or_below_a_protected_name_keeps_its_place() {
        let stack = [LayerView { place: Place::Protected, ..layer("mine", &["d/file"]) }];
        for tracked in ["d", "d/file", "d/file/project"] {
            let p = plan(&stack, "", &["d/file-2", tracked]).unwrap();
            assert!(p.entries.is_empty() && p.protected.is_empty());
            assert_eq!(p.left, BTreeSet::from([path("d/file")]));
        }
        let p = plan(&stack, "", &["d/file-2"]).unwrap();
        assert_eq!(p.protected, BTreeSet::from([path("d/file")]));
    }

    #[test]
    fn a_directory_link_cannot_hide_contradictory_placements() {
        let stack = [layer("mine", &["d/file"])];
        let error = plan(&stack, r#"d = { place = "directory" }"#, &[]).err().unwrap();
        assert!(error.to_string().contains("folder"));
        for rule in
            [r#"{ text = "value" }"#, r#"{ place = "copy" }"#, r#"{ place = "backed" }"#, r#"{ place = "protected" }"#]
        {
            let rules = format!("\"d/\" = {{ place = \"directory\" }}\n\"d/file\" = {rule}");
            let faults = plan(&stack, &rules, &[]).unwrap().faults;
            assert!(faults.len() == 1 && faults[&path("d")].contains("d/file"), "{faults:?}");
            assert!(plan(&stack, &rules, &["d/x"]).unwrap().faults.is_empty());
        }
        let rules = r#""d/" = { place = "directory" }
            "**/file" = { place = "copy" }"#;
        assert!(plan(&stack, rules, &[]).unwrap().faults.contains_key(&path("d")));
        let kept = plan(&stack, &rules.replace(r#"{ place = "copy" }"#, "false"), &[]).unwrap();
        assert!(kept.faults.is_empty() && kept.entries.is_empty() && kept.edits_for_new(&path("d/file")).is_none());
    }

    #[test]
    fn only_the_top_layers_config_is_placed() {
        let stack = [layer("corp", &["folay.toml", "d/folay.toml"]), layer("mine", &[])];
        assert_eq!(plan(&stack, "", &[]).unwrap().entries.into_keys().collect::<Vec<_>>(), [path("d/folay.toml")]);
    }

    #[test]
    fn generated_rule_wins_over_layer_and_belongs_to_no_layer() {
        let plan = plan(&[layer("mine", &[".env"])], "\".env\" = { text = \"A=1\\n\" }", &[]).unwrap();
        assert_eq!(
            plan.entries[&path(".env")],
            Entry::Generated { generator: Generator::Text("A=1\n".to_owned()), access: Access::Private }
        );
        assert_eq!(plan.entries[&path(".env")].layers(), None);
        assert_eq!(plan.below[&path(".env")], [name("mine")]);
    }
}
