use std::collections::{BTreeMap, BTreeSet};

use anyhow::{Result, bail};
use serde::{Deserialize, Serialize};

use crate::access::Access;
use crate::config::{GeneratorSpec, LayerName, Place, Provider, ProviderOutput, Rule, TemplateRef, Treatment};
use crate::path::{Pattern, RelPath};
use crate::project::IndexMode;

/// What a layer contributes to the plan.
pub struct LayerView {
    pub name: LayerName,
    pub files: BTreeSet<RelPath>,
    pub write: bool,
    pub appears: Appears,
    pub access: Access,
}

/// How the files of a source appear in the project. A source in place has its files there and nowhere else.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum Appears {
    Inplace,
    Linked(Link),
    Copied,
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

/// The path rules, the most specific last.
#[derive(Default)]
pub struct Rules(Vec<(String, Pattern, Rule)>);

impl Rules {
    fn parse(paths: &BTreeMap<String, Rule>, providers: &BTreeMap<String, Provider>) -> Result<Self> {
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
        Ok(Self(rules))
    }

    pub fn for_path(&self, path: &RelPath) -> Option<(&Pattern, &Rule)> {
        self.0.iter().rev().find_map(|(_, pattern, rule)| {
            let excluded = (*rule == Rule::Off || local_only(rule))
                && matches!(pattern, Pattern::Path(root) if path.is_below(root));
            (excluded || pattern.matches(path)).then_some((pattern, rule))
        })
    }

    /// Exact paths declared by generated rules (present even when no layer holds them).
    pub fn generated_paths(&self) -> impl Iterator<Item = &RelPath> {
        self.0.iter().filter_map(|(_, pattern, rule)| match (pattern, rule) {
            (Pattern::Path(path), Rule::On(treatment)) if treatment.is_generated() => Some(path),
            _ => None,
        })
    }

    /// Patterns whose new files belong to the overlay.
    pub fn open(&self) -> impl Iterator<Item = &Pattern> {
        self.0.iter().filter_map(|(_, pattern, rule)| match rule {
            Rule::On(t) if !t.is_generated() && !local_only(rule) => Some(pattern),
            _ => None,
        })
    }

    /// Lines for git's exclude file that hide what belongs to the overlay through rules, and nothing else.
    /// As with the rules, the last line that matches counts.
    pub fn git_lines(&self) -> Vec<String> {
        let mut lines = Vec::new();
        let mut opened_folders: BTreeSet<RelPath> = BTreeSet::new();
        for (index, (_, pattern, rule)) in self.0.iter().enumerate() {
            match (rule, pattern) {
                (Rule::On(_), Pattern::Path(path)) => lines.push(path.git_line()),
                (Rule::On(_), Pattern::Folder(folder)) => {
                    let has_exception = self.0.iter().skip(index + 1).any(|(_, inner, inner_rule)| {
                        *inner_rule == Rule::Off && pattern_can_overlap_folder(inner, folder)
                    });
                    if has_exception {
                        self.open_enclosing_folders(index, folder, &mut opened_folders, &mut lines);
                        let hidden_by_outer =
                            self.0.get(..index).unwrap_or_default().iter().rev().any(|(_, outer, rule)| {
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
                    let matching_on = self.0.iter().take(index).any(|(_, outer, outer_rule)| {
                        matches!(outer_rule, Rule::On(_))
                            && (outer.matches(path) || pattern_can_overlap_folder(outer, path))
                    });
                    if matching_on {
                        self.open_enclosing_folders(index, path, &mut opened_folders, &mut lines);
                        lines.push(format!("!{}", pattern.git_line()));
                        if matches!(pattern, Pattern::Path(_)) {
                            lines.push(format!("!{}/**", pattern.git_line()));
                        }
                    }
                }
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
        let earlier = self.0.get(..index).unwrap_or_default();
        let mut candidates: Vec<RelPath> = path.folders().collect();
        if self.0.get(index).is_some_and(|(_, p, _)| matches!(p, Pattern::Glob { .. })) {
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
    pub entries: BTreeMap<RelPath, Entry>,
    /// Layers whose version is hidden by a higher one, highest first.
    pub below: BTreeMap<RelPath, Vec<LayerName>>,
    /// Paths a layer holds and the project keeps, because it tracks them and no rule names them.
    pub left: BTreeSet<RelPath>,
    /// Entries that replace a file the project tracks.
    pub replaces: BTreeSet<RelPath>,
    pub rules: Rules,
    pub stack: Vec<LayerName>,
}

/// `stack` is lowest first. `tracked` are the paths the project's git tracks.
pub fn resolve(
    stack: &[LayerView],
    paths: &BTreeMap<String, Rule>,
    providers: &BTreeMap<String, Provider>,
    tracked: &BTreeMap<RelPath, IndexMode>,
) -> Result<Plan> {
    let mut plan = Plan {
        entries: BTreeMap::new(),
        below: BTreeMap::new(),
        left: BTreeSet::new(),
        replaces: BTreeSet::new(),
        rules: Rules::parse(paths, providers)?,
        stack: stack.iter().map(|layer| layer.name.clone()).collect(),
    };
    let mut paths: BTreeSet<RelPath> = stack.iter().flat_map(|layer| &layer.files).cloned().collect();
    paths.extend(plan.rules.generated_paths().cloned());
    for path in &paths {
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
        let is_tracked = tracked.contains_key(path);
        if matches!(tracked.get(path), Some(IndexMode::Other)) {
            plan.left.insert(path.clone());
            continue;
        }

        if let Some(generator) = build_generator(path, &treatment, holding.clone().next().copied(), providers)? {
            if is_tracked && !named {
                plan.left.insert(path.clone());
                continue;
            }
            let below: Vec<_> = holding.map(|layer| layer.name.clone()).collect();
            if !below.is_empty() {
                plan.below.insert(path.clone(), below);
            }
            if is_tracked {
                plan.replaces.insert(path.clone());
            }
            let access = treatment.access.unwrap_or(Access::Private);
            plan.entries.insert(path.clone(), Entry::Generated { generator, access });
            continue;
        }

        let (Some(from), Some(top)) = (holding.next(), allowed.last()) else { continue };
        if is_tracked && !named {
            plan.left.insert(path.clone());
            continue;
        }
        let edits = if from.write { from } else { top };
        let access = treatment.access.unwrap_or_else(|| from.access.clone());
        let entry = match appearance(path, from, treatment.place)? {
            Appears::Linked(link)
                if edits.name == from.name && !is_tracked && path.as_str() != CONFIG && access.is_inherit() =>
            {
                Entry::Linked { layer: from.name.clone(), link }
            }
            appears => Entry::Separate {
                from: from.name.clone(),
                edits: edits.name.clone(),
                inplace: appears == Appears::Inplace,
                access,
            },
        };
        let below: Vec<_> = holding.map(|layer| layer.name.clone()).collect();
        if !below.is_empty() {
            plan.below.insert(path.clone(), below);
        }
        if is_tracked {
            plan.replaces.insert(path.clone());
        }
        plan.entries.insert(path.clone(), entry);
    }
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
            let Some(layer) = holding else {
                bail!("{path}: `template = true` requires a layer that supplies {path}");
            };
            Ok(Some(Generator::Template(TemplateSource::Own(layer.name.clone()))))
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

fn appearance(path: &RelPath, from: &LayerView, asked: Option<Place>) -> Result<Appears> {
    Ok(match (asked, from.appears) {
        (None, appears) => appears,
        (Some(Place::Inplace), Appears::Inplace) => Appears::Inplace,
        (Some(Place::Symlink), Appears::Linked(_) | Appears::Copied) => Appears::Linked(Link::Symlink),
        (Some(Place::Hardlink), Appears::Linked(_) | Appears::Copied) => Appears::Linked(Link::Hardlink),
        (Some(Place::Copy), Appears::Linked(_) | Appears::Copied) => Appears::Copied,
        (Some(place), _) => bail!("{path}: the layer {} has no {place} placement", from.name),
    })
}

impl Plan {
    /// A provider owns its scratch paths and an entire output tree, even under broader layer rules.
    pub fn is_generated(&self, path: &RelPath) -> bool {
        let generated = |p: &RelPath| matches!(self.entries.get(p), Some(Entry::Generated { .. }));
        generated(path)
            || path.folders().any(|folder| generated(&folder))
            || self.rules.for_path(path).is_some_and(|(_, rule)| local_only(rule))
    }

    /// The layer a file nobody holds yet belongs to, or `None` if it is not part of the overlay or is generated.
    pub fn edits_for_new(&self, path: &RelPath) -> Option<&LayerName> {
        match self.rules.for_path(path)? {
            (_, Rule::On(treatment)) if !treatment.is_generated() => self.highest(path, treatment),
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
        LayerView {
            name: self::name(name),
            files,
            write: false,
            appears: Appears::Linked(Link::Symlink),
            access: Access::Inherit,
        }
    }

    fn name(text: &str) -> LayerName {
        LayerName::parse(text).unwrap()
    }

    fn path(text: &str) -> RelPath {
        RelPath::parse(text).unwrap()
    }

    fn plan(stack: &[LayerView], rules: &str, tracked: &[&str]) -> Result<Plan> {
        let config = config::parse::<Accept>(&format!("[paths]\n{rules}")).unwrap();
        let tracked = tracked.iter().map(|file| (path(file), IndexMode::File { executable: false })).collect();
        resolve(stack, &config.paths, &config.provider, &tracked)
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
        let mine = LayerView { appears: Appears::Inplace, ..layer("mine", &["A"]) };
        let expected =
            Entry::Separate { from: name("mine"), edits: name("mine"), inplace: true, access: Access::Inherit };
        assert_eq!(plan(&[mine], "", &[]).unwrap().entries[&path("A")], expected);
    }

    #[test]
    fn a_rule_chooses_the_placement() {
        let copy = plan(&[layer("mine", &["A"])], "A = { place = \"copy\" }", &[]).unwrap();
        assert_eq!(copy.entries[&path("A")], separate("mine", "mine"));
        let error = plan(&[layer("mine", &["A"])], "A = { place = \"inplace\" }", &[]).err().unwrap().to_string();
        assert!(error.contains('A') && error.contains("mine") && error.contains("inplace"), "{error}");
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
