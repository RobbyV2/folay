use std::collections::{BTreeMap, BTreeSet, HashMap};
use std::fmt;
use std::fs;
use std::path::{Path, PathBuf};
use std::time::Duration;

use anyhow::{Context, Result, bail, ensure};
use config::{ConfigError, Environment, File, FileFormat, Map, Source as ConfigSource, Value, ValueKind};
#[cfg(not(unix))]
use etcetera::BaseStrategy as _;
use serde::de::{DeserializeOwned, Error as _};
use serde::{Deserialize, Deserializer, Serialize};
use toml_edit::{DocumentMut, Item, Key, Table, TableLike};

use crate::access::Access;
use crate::path::RelPath;
use crate::project::Project;

/// Built-in defaults, at the bottom of the hierarchy. Any other config file overrides them.
const DEFAULTS: &str = r#"
[provider.dvc]
get = ["dvc", "pull", "--", "{{ path }}.dvc"]
put = [["dvc", "add", "--", "{{ path }}"], ["dvc", "push", "--", "{{ path }}.dvc"]]
check = ["dvc", "status", "-q", "--", "{{ path }}.dvc"]
output = "path"
files = ["{{ path }}.dvc", ".dvc/config", ".dvcignore"]
ignore = [".dvc/cache/", ".dvc/tmp/", ".dvc/config.local"]
"#;

/// A shell-safe environment variable name (`[A-Za-z_][A-Za-z0-9_]*`).
#[derive(Debug, Clone, PartialEq, Eq, PartialOrd, Ord, Serialize, Deserialize)]
#[serde(try_from = "String")]
pub struct EnvKey(String);

impl EnvKey {
    pub fn parse(text: &str) -> Result<Self> {
        let mut chars = text.chars();
        let valid = chars.next().is_some_and(|c| c.is_ascii_alphabetic() || c == '_')
            && chars.all(|c| c.is_ascii_alphanumeric() || c == '_');
        ensure!(valid, "{text:?} is not a valid environment variable name (use A-Z, a-z, 0-9 and _)");
        Ok(Self(text.to_owned()))
    }

    pub fn as_str(&self) -> &str {
        &self.0
    }
}

impl TryFrom<String> for EnvKey {
    type Error = anyhow::Error;

    fn try_from(text: String) -> Result<Self> {
        Self::parse(&text)
    }
}

impl fmt::Display for EnvKey {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        f.write_str(&self.0)
    }
}

/// The one format of every config file. `A` is what the file may say about accepting a layer's config.
#[derive(Debug, Default, Deserialize)]
#[serde(default, deny_unknown_fields, bound = "A: Default + DeserializeOwned")]
pub struct Config<A = Accept> {
    /// The layers in use, lowest first.
    pub stack: Vec<LayerName>,
    pub layer: BTreeMap<LayerName, Layer<A>>,
    pub paths: BTreeMap<String, Rule>,
    /// Additional names for a managed file or folder on this device.
    pub links: BTreeMap<RelPath, Values>,
    pub env: BTreeMap<EnvKey, String>,
    pub provider: BTreeMap<String, Provider>,
    pub cleanup: BTreeMap<String, crate::cleanup::Job>,
    /// Projects or globs watched by `folay watch` when no path argument is given.
    pub projects: Vec<String>,
    /// Whether the rounds of `folay watch` get a process of their own.
    pub isolate: bool,
}

#[derive(Debug, Default, Deserialize)]
#[serde(default, deny_unknown_fields, bound = "A: Default + DeserializeOwned")]
pub struct Layer<A = Accept> {
    pub from: Option<String>,
    pub r#ref: Option<String>,
    pub dir: Option<String>,
    pub place: Option<Place>,
    pub access: Option<Access>,
    pub conflict: Option<Conflict>,
    /// A layer name or git address that this layer is a fork of.
    pub upstream: Option<String>,
    /// Edits to files this layer supplies go back to it.
    pub write: bool,
    pub git: BTreeMap<String, Values>,
    pub env: BTreeMap<String, String>,
    /// More remotes with the same history, by the names git has or gets for them.
    pub remotes: BTreeMap<RemoteName, Remote>,
    pub pull: When,
    pub push: When,
    pub accept: A,
}

/// An ordered list with a shorthand for one value.
#[derive(Debug, Clone, Deserialize)]
#[serde(untagged, expecting = "a string or list of strings")]
pub enum Values {
    One(String),
    Many(Vec<String>),
}

impl Values {
    pub fn as_slice(&self) -> &[String] {
        match self {
            Self::One(value) => std::slice::from_ref(value),
            Self::Many(values) => values,
        }
    }
}

impl<A> Layer<A> {
    pub fn remote_keys(&self) -> impl Iterator<Item = RemoteKey> {
        std::iter::once(None).chain(self.remotes.keys().cloned().map(Some))
    }

    /// What each remote is pulled from and pushed to for.
    pub fn triggers(&self) -> impl Iterator<Item = (RemoteKey, Flow, &Trigger)> {
        self.remote_keys().flat_map(move |key| {
            [Flow::Pull, Flow::Push].into_iter().flat_map(move |flow| {
                let key = key.clone();
                self.when(&key, flow).triggers().iter().map(move |trigger| (key.clone(), flow, trigger))
            })
        })
    }

    pub fn is_fallback(&self, remote: &RemoteKey) -> bool {
        remote.as_ref().and_then(|name| self.remotes.get(name)).is_some_and(|remote| remote.fallback)
    }

    pub fn when(&self, remote: &RemoteKey, flow: Flow) -> &When {
        let own = remote.as_ref().and_then(|name| self.remotes.get(name));
        match flow {
            Flow::Pull => own.and_then(|own| own.pull.as_ref()).unwrap_or(&self.pull),
            Flow::Push => own.and_then(|own| own.push.as_ref()).unwrap_or(&self.push),
        }
    }
}

/// Another remote of a layer. What it leaves out is as for the layer.
#[derive(Debug, Clone, Default, Deserialize)]
#[serde(default, deny_unknown_fields)]
pub struct Remote {
    /// Its address. Without one it is the remote that the repository's own git config has under this name.
    pub from: Option<String>,
    /// Its branch.
    pub r#ref: Option<String>,
    pub pull: Option<When>,
    pub push: Option<When>,
    /// Used only while no other remote of the layer can be.
    pub fallback: bool,
}

/// A remote of a layer by its name in the settings. The one of `from` has none, unless they name it too.
pub type RemoteKey = Option<RemoteName>;

#[derive(Debug, Clone, PartialEq, Eq, PartialOrd, Ord, Serialize, Deserialize)]
#[serde(try_from = "String")]
pub struct RemoteName(String);

impl RemoteName {
    pub fn parse(text: &str) -> Result<Self> {
        let fits = text.starts_with(|c: char| c.is_ascii_alphanumeric())
            && text.chars().all(|c| c.is_ascii_alphanumeric() || c == '-' || c == '_');
        ensure!(fits, "{text:?} is not a name for a remote: use letters, digits, - and _");
        Ok(Self(text.to_owned()))
    }

    pub fn as_str(&self) -> &str {
        &self.0
    }
}

impl TryFrom<String> for RemoteName {
    type Error = anyhow::Error;

    fn try_from(text: String) -> Result<Self> {
        Self::parse(&text)
    }
}

#[derive(Debug, Clone, Copy, PartialEq, Eq, Serialize, Deserialize)]
pub enum Flow {
    Pull,
    Push,
}

impl Flow {
    pub fn with(self, remote: &str) -> String {
        match self {
            Self::Pull => format!("pull from {remote}"),
            Self::Push => format!("push to {remote}"),
        }
    }
}

impl fmt::Display for Flow {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        f.write_str(match self {
            Self::Pull => "pull",
            Self::Push => "push",
        })
    }
}

#[derive(Debug, Clone, PartialEq, Eq)]
pub enum When {
    /// `false`: not by hand either.
    Never,
    /// Without being asked only for these.
    On(Vec<Trigger>),
}

impl Default for When {
    fn default() -> Self {
        Self::On(Vec::new())
    }
}

impl When {
    pub fn triggers(&self) -> &[Trigger] {
        match self {
            Self::Never => &[],
            Self::On(triggers) => triggers,
        }
    }

    /// Whether it is time. `None` stands for somebody who asks by hand.
    pub fn is_due(&self, fired: Option<&BTreeSet<Trigger>>) -> bool {
        *self != Self::Never && fired.is_none_or(|fired| self.triggers().iter().any(|trigger| fired.contains(trigger)))
    }
}

impl<'de> Deserialize<'de> for When {
    fn deserialize<D: Deserializer<'de>>(deserializer: D) -> Result<Self, D::Error> {
        struct WhenVisitor;
        impl<'de> serde::de::Visitor<'de> for WhenVisitor {
            type Value = When;

            fn expecting(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
                f.write_str("a list of triggers, a comma-separated trigger string or false")
            }

            fn visit_bool<E: serde::de::Error>(self, value: bool) -> Result<When, E> {
                if value { Err(E::invalid_value(serde::de::Unexpected::Bool(value), &self)) } else { Ok(When::Never) }
            }

            fn visit_str<E: serde::de::Error>(self, text: &str) -> Result<When, E> {
                let names = text.split(',').map(str::trim).filter(|name| !name.is_empty());
                names.map(|name| Trigger::parse(name).map_err(E::custom)).collect::<Result<_, _>>().map(When::On)
            }

            fn visit_seq<A: serde::de::SeqAccess<'de>>(self, mut seq: A) -> Result<When, A::Error> {
                let mut triggers = Vec::new();
                while let Some(trigger) = seq.next_element()? {
                    triggers.push(trigger);
                }
                Ok(When::On(triggers))
            }
        }
        deserializer.deserialize_any(WhenVisitor)
    }
}

/// What git starts folay for.
#[derive(Debug, Clone, Copy, PartialEq, Eq, PartialOrd, Ord, clap::ValueEnum)]
pub enum GitEvent {
    Checkout,
    Commit,
    /// Of use to sparse placement only. Layers cannot name it.
    Merge,
}

impl fmt::Display for GitEvent {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        f.write_str(match self {
            Self::Checkout => "checkout",
            Self::Commit => "commit",
            Self::Merge => "merge",
        })
    }
}

/// When a layer syncs automatically.
#[derive(Debug, Clone, Copy, PartialEq, Eq, PartialOrd, Ord)]
pub enum Trigger {
    Git(GitEvent),
    Change,
    Every(Duration),
}

impl Trigger {
    pub fn parse(text: &str) -> Result<Self> {
        match text {
            "checkout" => Ok(Self::Git(GitEvent::Checkout)),
            "commit" => Ok(Self::Git(GitEvent::Commit)),
            "change" => Ok(Self::Change),
            other => Ok(Self::Every(parse_duration(other)?)),
        }
    }
}

impl fmt::Display for Trigger {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        match self {
            Self::Git(event) => event.fmt(f),
            Self::Change => f.write_str("change"),
            Self::Every(interval) => write!(f, "{}s", interval.as_secs()),
        }
    }
}

impl<'de> Deserialize<'de> for Trigger {
    fn deserialize<D: Deserializer<'de>>(deserializer: D) -> Result<Self, D::Error> {
        let text = String::deserialize(deserializer)?;
        Self::parse(&text).map_err(D::Error::custom)
    }
}

/// Parses an interval such as `30s`, `15m`, `1h`, `2h30m`, or `1d`.
pub(crate) fn parse_duration(text: &str) -> Result<Duration> {
    ensure!(!text.is_empty(), "empty trigger; expected checkout, commit, change or an interval such as 15m");
    let mut total_secs: u64 = 0;
    let mut digits = String::new();
    let mut saw_part = false;
    for ch in text.chars() {
        if ch.is_ascii_digit() {
            digits.push(ch);
            continue;
        }
        ensure!(!digits.is_empty(), "{text:?} is not a trigger or interval (for example 15m)");
        let n: u64 = digits.parse()?;
        digits.clear();
        let mult: u64 = match ch {
            's' => 1,
            'm' => 60,
            'h' => 3600,
            'd' => 86_400,
            _ => bail!("{text:?} is not a trigger or interval (use s, m, h or d)"),
        };
        total_secs =
            total_secs.checked_add(n.checked_mul(mult).context("interval too large")?).context("interval too large")?;
        saw_part = true;
    }
    ensure!(digits.is_empty() && saw_part && total_secs > 0, "{text:?} is not a valid trigger or positive interval");
    Ok(Duration::from_secs(total_secs))
}

#[derive(Debug, Clone, Default, PartialEq, Eq, Deserialize)]
#[serde(default, deny_unknown_fields)]
pub struct Provider {
    pub get: Vec<String>,
    pub put: Commands,
    pub check: Vec<String>,
    pub output: ProviderOutput,
    /// Overlay paths that carry this provider's metadata (for example `{{ path }}.meta`).
    pub files: Vec<String>,
    /// Paths kept locally, outside the layers and hidden from project git.
    pub ignore: Vec<String>,
}

#[derive(Debug, Clone, Copy, Default, PartialEq, Eq, Serialize, Deserialize)]
#[serde(rename_all = "lowercase")]
pub enum ProviderOutput {
    #[default]
    Stdout,
    Path,
}

/// One command or several, each as an argument list with no shell.
#[derive(Debug, Clone, Default, PartialEq, Eq, Deserialize)]
#[serde(from = "CommandsText")]
pub struct Commands(pub Vec<Vec<String>>);

#[derive(Deserialize)]
#[serde(untagged, expecting = "a command as a list of arguments, or a list of commands")]
enum CommandsText {
    One(Vec<String>),
    Many(Vec<Vec<String>>),
}

impl From<CommandsText> for Commands {
    fn from(text: CommandsText) -> Self {
        match text {
            CommandsText::One(args) if args.is_empty() => Self(Vec::new()),
            CommandsText::One(args) => Self(vec![args]),
            CommandsText::Many(list) => Self(list),
        }
    }
}

#[derive(Debug, Clone, Copy, PartialEq, Eq, Serialize, Deserialize, clap::ValueEnum)]
#[serde(rename_all = "lowercase")]
pub enum Place {
    Inplace,
    Symlink,
    Hardlink,
    Copy,
    Directory,
    Backed,
    Sparse,
    Protected,
}

#[derive(Debug, Clone, Copy, PartialEq, Eq, Deserialize)]
#[serde(rename_all = "lowercase")]
pub enum LinkTarget {
    Project,
}

#[derive(Debug, Clone, Copy, PartialEq, Eq, Deserialize)]
#[serde(rename_all = "lowercase")]
pub enum Conflict {
    Merge,
    Rebase,
    Mine,
    Theirs,
}

impl Place {
    pub fn without_link(self) -> Self {
        match self {
            Self::Symlink | Self::Hardlink => Self::Copy,
            place => place,
        }
    }
}

impl fmt::Display for Place {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        f.write_str(match self {
            Self::Inplace => "inplace",
            Self::Symlink => "symlink",
            Self::Hardlink => "hardlink",
            Self::Copy => "copy",
            Self::Directory => "directory",
            Self::Backed => "backed",
            Self::Sparse => "sparse",
            Self::Protected => "protected",
        })
    }
}

#[derive(Debug, Clone, Copy, Default, PartialEq, Eq, Deserialize)]
#[serde(rename_all = "lowercase")]
pub enum Accept {
    #[default]
    Ask,
    Auto,
}

/// Takes the place of [`Accept`] in config that came from elsewhere: there is no value a file could give it.
#[derive(Debug, Default)]
pub struct Refused;

impl<'de> Deserialize<'de> for Refused {
    fn deserialize<D: Deserializer<'de>>(_: D) -> Result<Self, D::Error> {
        Err(D::Error::custom("`accept` can be set only on this machine, with --to local or --to user"))
    }
}

/// Reads any config file, whatever it says about accepting.
#[derive(Debug, Default)]
pub struct Anything;

impl<'de> Deserialize<'de> for Anything {
    fn deserialize<D: Deserializer<'de>>(value: D) -> Result<Self, D::Error> {
        serde::de::IgnoredAny::deserialize(value).map(|_| Self)
    }
}

/// What happens to the paths a pattern matches.
#[derive(Debug, Clone, PartialEq, Eq, Deserialize)]
#[serde(try_from = "RuleText")]
pub enum Rule {
    Off,
    On(Box<Treatment>),
}

/// Either `true` (render the layer's file at this path) or a path to a template file.
#[derive(Debug, Clone, PartialEq, Eq, Deserialize)]
#[serde(untagged, expecting = "true or a template path")]
pub enum TemplateRef {
    Own(bool),
    Path(String),
}

/// How a path rule generates content, enforced exclusive at deserialization time.
#[derive(Debug, Clone, PartialEq, Eq)]
pub enum GeneratorSpec {
    Text(String),
    Template(TemplateRef),
    Provider { name: String, args: Vec<String> },
}

#[derive(Debug, Clone, Default, PartialEq, Eq, Deserialize)]
#[serde(try_from = "TreatmentRaw")]
pub struct Treatment {
    /// Only these layers count for the path.
    pub layers: Option<Vec<LayerName>>,
    pub place: Option<Place>,
    /// `project` makes links under a directory placement resolve against project paths.
    pub link: Option<LinkTarget>,
    pub access: Option<Access>,
    pub conflict: Option<Conflict>,
    pub generator: Option<GeneratorSpec>,
}

#[derive(Default, Deserialize)]
#[serde(default, deny_unknown_fields)]
struct TreatmentRaw {
    layers: Option<Vec<LayerName>>,
    place: Option<Place>,
    link: Option<LinkTarget>,
    access: Option<Access>,
    conflict: Option<Conflict>,
    text: Option<String>,
    template: Option<TemplateRef>,
    from: Option<String>,
    args: Vec<String>,
}

impl TryFrom<TreatmentRaw> for Treatment {
    type Error = anyhow::Error;

    fn try_from(raw: TreatmentRaw) -> Result<Self> {
        let template = match raw.template {
            Some(TemplateRef::Own(false)) => None,
            other => other,
        };
        let count = usize::from(raw.text.is_some()) + usize::from(template.is_some()) + usize::from(raw.from.is_some());
        ensure!(count <= 1, "choose only one of `text`, `template` and `from`");
        if !raw.args.is_empty() {
            ensure!(raw.from.is_some(), "`args` can be set only with `from`");
        }
        let generator = if let Some(text) = raw.text {
            Some(GeneratorSpec::Text(text))
        } else if let Some(template) = template {
            Some(GeneratorSpec::Template(template))
        } else {
            raw.from.map(|name| GeneratorSpec::Provider { name, args: raw.args })
        };
        if generator.is_some()
            && let Some(place) = raw.place
            && place != Place::Copy
        {
            bail!("a generated file has only `copy` placement, not `{place}`");
        }
        if raw.access.as_ref().is_some_and(|access| !access.is_inherit())
            && matches!(raw.place, Some(Place::Symlink | Place::Hardlink))
        {
            bail!("`access` does not apply to links");
        }
        Ok(Self {
            layers: raw.layers,
            place: raw.place,
            link: raw.link,
            access: raw.access,
            conflict: raw.conflict,
            generator,
        })
    }
}

impl Treatment {
    pub fn is_generated(&self) -> bool {
        self.generator.is_some()
    }
}

#[derive(Deserialize)]
#[serde(
    untagged,
    expecting = "a rule is true, false, a list of layers, or a table with layers, place, link, access, conflict, text, template or from"
)]
enum RuleText {
    Switch(bool),
    Layers(Vec<LayerName>),
    Table(TreatmentRaw),
}

impl TryFrom<RuleText> for Rule {
    type Error = anyhow::Error;

    fn try_from(text: RuleText) -> Result<Self> {
        Ok(match text {
            RuleText::Switch(false) => Self::Off,
            RuleText::Switch(true) => Self::On(Box::default()),
            RuleText::Layers(layers) => Self::On(Box::new(Treatment { layers: Some(layers), ..Treatment::default() })),
            RuleText::Table(raw) => Self::On(Box::new(Treatment::try_from(raw)?)),
        })
    }
}

/// Lowercase letters, digits, `-` and `_`. It is also the name of the layer's folder.
#[derive(Debug, Clone, PartialEq, Eq, PartialOrd, Ord, Serialize, Deserialize)]
#[serde(try_from = "String")]
pub struct LayerName(String);

impl LayerName {
    pub fn parse(text: &str) -> Result<Self> {
        let allowed = |c: char| c.is_ascii_lowercase() || c.is_ascii_digit() || c == '-' || c == '_';
        let fits = text.starts_with(|c: char| c.is_ascii_alphanumeric()) && text.chars().all(allowed);
        ensure!(fits, "{text:?} is not a layer name: use a-z, 0-9, - and _");
        ensure!(!matches!(text, "local" | "user"), "{text:?} names a place for settings, not a layer");
        Ok(Self(text.to_owned()))
    }

    pub fn as_str(&self) -> &str {
        &self.0
    }
}

impl TryFrom<String> for LayerName {
    type Error = anyhow::Error;

    fn try_from(text: String) -> Result<Self> {
        Self::parse(&text)
    }
}

impl fmt::Display for LayerName {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        f.write_str(&self.0)
    }
}

/// Where a command writes settings.
#[derive(Debug, Clone, PartialEq, Eq)]
pub enum Location {
    Local,
    User,
    Layer(LayerName),
}

impl Location {
    pub fn parse(text: &str) -> Result<Self> {
        Ok(match text {
            "local" => Self::Local,
            "user" => Self::User,
            layer => Self::Layer(LayerName::parse(layer)?),
        })
    }
}

/// The folders config is read from.
pub struct Places {
    user: PathBuf,
    shared: PathBuf,
    /// Local settings and approvals are one change, even when they live in different files.
    pending: BTreeMap<PathBuf, String>,
}

impl Places {
    pub fn of(project: &Project) -> Result<Self> {
        Ok(Self { user: user_config_dir()?, shared: project.shared.clone(), pending: BTreeMap::new() })
    }

    /// The same places with the user folder copied elsewhere, where a dry run can change it.
    pub fn with_copies(self, folder: &Path) -> Result<Self> {
        let user = folder.join("user");
        for file in self.user_files()? {
            write_private(&user.join(file.file_name().context("a file has a name")?), &read_or_empty(&file)?)?;
        }
        Ok(Self { user, ..self })
    }

    pub fn user(&self) -> PathBuf {
        self.user.join("config.toml")
    }

    pub fn user_rule(&self, pattern: &str) -> Result<bool> {
        for file in self.user_files()? {
            if read::<Accept>(&file)?.paths.contains_key(pattern) {
                return Ok(true);
            }
        }
        Ok(false)
    }

    fn of_user() -> Result<Self> {
        Ok(Self { user: user_config_dir()?, shared: PathBuf::new(), pending: BTreeMap::new() })
    }

    /// A list that selects no projects on this device must not fall back to the current directory.
    fn render_projects(config: &mut Config) -> Result<bool> {
        let listed = config.projects.iter().any(|path| !path.is_empty());
        let mut engine = None;
        for path in &mut config.projects {
            if path.contains("{{") || path.contains("{%") {
                let engine = engine
                    .get_or_insert_with(|| crate::template::Engine::new(&crate::project::device_names(), &config.env));
                *path = engine.render(path, None, None).context("in projects")?;
            }
        }
        config.projects.retain(|path| !path.is_empty());
        Ok(listed)
    }

    /// What applies before a project is known: only the user's settings and the overrides of this run.
    pub fn user_config(set: &[String]) -> Result<(Config, bool)> {
        let mut config = typed(with_overrides(user_sources(&Self::of_user()?)?, set)?)?;
        let listed = Self::render_projects(&mut config)?;
        Ok((config, listed))
    }

    /// The `projects` in the user's files, which are all that a service sees.
    pub fn listed_projects() -> Result<Vec<String>> {
        let mut config = typed(user_sources(&Self::of_user()?)?.build()?)?;
        Self::render_projects(&mut config)?;
        Ok(config.projects)
    }

    /// Adds to `projects` in the user's file that sets it, or in `config.toml`.
    pub fn list_projects(paths: &[String]) -> Result<()> {
        let mut places = Self::of_user()?;
        let mut file = places.user();
        for other in places.user_files()? {
            if places.text(&other)?.parse::<DocumentMut>()?.contains_key("projects") {
                file = other;
            }
        }
        let mut document: DocumentMut = places.text(&file)?.parse()?;
        let list = document.entry("projects").or_insert_with(|| toml_edit::value(toml_edit::Array::new()));
        let list = list.as_array_mut().context("`projects` is not a list")?;
        for path in paths {
            append(list, path);
        }
        places.stage(file, document.to_string())?;
        places.save_pending()
    }

    pub fn local(&self) -> PathBuf {
        self.shared.join("config.toml")
    }

    /// Even an empty project stack overrides the user default.
    pub fn has_project_stack(&self) -> Result<bool> {
        for path in [self.local(), self.accepted(None)] {
            if self.text(&path)?.parse::<DocumentMut>()?.contains_key("stack") {
                return Ok(true);
            }
        }
        Ok(false)
    }

    /// The accepted copy of a layer's config, or of the project's own. No layer can be called `@project`.
    fn accepted(&self, layer: Option<&LayerName>) -> PathBuf {
        self.shared.join("accepted").join(format!("{}.toml", layer.map_or("@project", LayerName::as_str)))
    }

    /// The copy of a layer's config, or the project's own, that is in effect. Empty if none was accepted.
    pub fn accepted_text(&self, layer: Option<&LayerName>) -> Result<String> {
        self.text(&self.accepted(layer))
    }

    pub fn text(&self, path: &Path) -> Result<String> {
        self.pending.get(path).map_or_else(|| read_or_empty(path), |text| Ok(text.clone()))
    }

    pub fn stage(&mut self, path: PathBuf, text: String) -> Result<()> {
        parse::<Accept>(&text)?;
        self.pending.insert(path, text);
        Ok(())
    }

    pub fn accept(&mut self, layer: Option<&LayerName>, text: &str) -> Result<()> {
        let from = || format!("in the config of {}", layer.map_or("the project", LayerName::as_str));
        parse::<Refused>(text).with_context(from)?;
        self.pending.insert(self.accepted(layer), text.to_owned());
        Ok(())
    }

    pub fn save_pending(&mut self) -> Result<()> {
        // A failed write must not leave permission to auto-accept a later layer with the same name.
        let mut saved = Vec::new();
        let result = std::mem::take(&mut self.pending).into_iter().try_for_each(|(path, text)| {
            let previous = path.try_exists()?.then(|| fs::read_to_string(&path)).transpose()?;
            write_private(&path, &text)?;
            saved.push((path, previous));
            Ok(())
        });
        if result.is_err() {
            for (path, previous) in saved.into_iter().rev() {
                match previous {
                    Some(text) => write_private(&path, &text)?,
                    None => fs::remove_file(path)?,
                }
            }
        }
        result
    }

    pub fn discard_pending(&mut self) {
        self.pending.clear();
    }

    pub fn forget(&mut self, name: &LayerName) -> Result<()> {
        let path = self.accepted(Some(name));
        self.pending.remove(&path);
        match fs::remove_file(path) {
            Err(error) if error.kind() == std::io::ErrorKind::NotFound => Ok(()),
            other => Ok(other?),
        }
    }

    fn user_files(&self) -> Result<Vec<PathBuf>> {
        let mut files = Vec::new();
        if self.user.is_dir() {
            for entry in fs::read_dir(&self.user)? {
                files.push(entry?.path());
            }
        }
        files.retain(|file| file.extension().is_some_and(|extension| extension == "toml"));
        let user = self.user();
        if self.pending.contains_key(&user) && !files.contains(&user) {
            files.push(user);
        }
        files.sort();
        Ok(files)
    }

    fn add_file<A: Default + DeserializeOwned>(&self, sources: Sources, file: PathBuf) -> Result<Sources> {
        if let Some(text) = self.pending.get(&file) {
            Ok(sources.add_source(NamedToml { name: file.display().to_string(), text: text.clone() }))
        } else if file.is_file() {
            read::<A>(&file)?;
            Ok(sources.add_source(File::from(file)))
        } else {
            Ok(sources)
        }
    }
}

/// Every place merged, later ones over earlier ones.
#[derive(Default)]
pub struct Loaded {
    pub config: Config,
    /// The stack without what layers bring along.
    pub root: Vec<LayerName>,
    /// The layers in use with the ones they bring along, lowest first.
    pub order: Vec<LayerName>,
    merged: config::Config,
    stack_from: Option<String>,
}

pub struct Setting {
    pub key: String,
    pub value: serde_json::Value,
    pub from: String,
}

impl Loaded {
    /// `set` holds the `key=value` texts of the command line.
    pub fn new(places: &Places, set: &[String]) -> Result<Self> {
        let root = merge(places, &[], set)?;
        let stack_from = root.collect()?.get("stack").map(origin);
        let own = |layer: &LayerName| Ok(parse::<Refused>(&places.accepted_text(Some(layer))?)?.stack);
        let root = typed(root)?.stack;
        let order = expand(&root, &own)?;
        let merged = merge(places, &order, set)?;
        Ok(Self { config: typed(merged.clone())?, root, order, merged, stack_from })
    }

    /// The layers in use that a config defines, lowest first.
    pub fn layers(&self) -> impl Iterator<Item = (&LayerName, &Layer)> {
        self.order.iter().filter_map(|name| self.config.layer.get_key_value(name))
    }

    pub fn settings(&self) -> Result<Vec<Setting>> {
        let mut settings = Vec::new();
        for (key, value) in self.merged.collect()? {
            if key != "stack" {
                flatten(quoted(&key), value, &mut settings)?;
            }
        }
        if let Some(from) = &self.stack_from {
            settings.push(Setting { key: "stack".to_owned(), value: self.stack(), from: from.clone() });
        }
        settings.sort_by(|a, b| a.key.cmp(&b.key));
        Ok(settings)
    }

    pub fn json(&self) -> Result<serde_json::Value> {
        let mut all: BTreeMap<String, serde_json::Value> = self.merged.clone().try_deserialize()?;
        if self.stack_from.is_some() {
            all.insert("stack".to_owned(), self.stack());
        }
        Ok(serde_json::to_value(all)?)
    }

    fn stack(&self) -> serde_json::Value {
        self.order.iter().map(LayerName::as_str).collect()
    }
}

/// A TOML text with a fixed origin name, so `--origin` tells defaults apart from `-c`.
#[derive(Debug, Clone)]
struct NamedToml {
    name: String,
    text: String,
}

impl ConfigSource for NamedToml {
    fn clone_into_box(&self) -> Box<dyn ConfigSource + Send + Sync> {
        Box::new(self.clone())
    }

    fn collect(&self) -> Result<Map<String, Value>, ConfigError> {
        let raw = File::from_str(&self.text, FileFormat::Toml).collect()?;
        Ok(tag_origin(raw, &self.name))
    }
}

fn tag_origin(map: Map<String, Value>, name: &str) -> Map<String, Value> {
    map.into_iter().map(|(key, value)| (key, tag_value(value, name))).collect()
}

fn tag_value(value: Value, name: &str) -> Value {
    let kind = match value.kind {
        ValueKind::Table(table) => ValueKind::Table(tag_origin(table, name)),
        ValueKind::Array(items) => ValueKind::Array(items.into_iter().map(|item| tag_value(item, name)).collect()),
        other => other,
    };
    Value::new(Some(&name.to_owned()), kind)
}

/// Case-preserving `FOLAY_ENV__*` source so `FOLAY_ENV__FOO=bar` overrides `[env] FOO` instead of lowercasing to `foo`.
#[derive(Debug, Clone)]
struct EnvVarsSource;

impl ConfigSource for EnvVarsSource {
    fn clone_into_box(&self) -> Box<dyn ConfigSource + Send + Sync> {
        Box::new(self.clone())
    }

    fn collect(&self) -> Result<Map<String, Value>, ConfigError> {
        let mut env_table = Map::new();
        for (name, value) in std::env::vars_os() {
            if let (Ok(name), Ok(value)) = (name.into_string(), value.into_string())
                && let Some(key) = name.strip_prefix("FOLAY_ENV__")
                && !key.is_empty()
            {
                env_table
                    .insert(key.to_owned(), Value::new(Some(&"the environment".to_owned()), ValueKind::String(value)));
            }
        }
        let mut root = Map::new();
        if !env_table.is_empty() {
            root.insert("env".to_owned(), Value::new(Some(&"the environment".to_owned()), ValueKind::Table(env_table)));
        }
        Ok(root)
    }
}

type Sources = config::ConfigBuilder<config::builder::DefaultState>;

fn user_sources(places: &Places) -> Result<Sources> {
    let mut merged =
        config::Config::builder().add_source(NamedToml { name: "default".to_owned(), text: DEFAULTS.to_owned() });
    for file in places.user_files()? {
        merged = places.add_file::<Accept>(merged, file)?;
    }
    Ok(merged)
}

fn merge(places: &Places, layers: &[LayerName], set: &[String]) -> Result<config::Config> {
    let mut merged = user_sources(places)?;
    let offered = std::iter::once(None).chain(layers.iter().map(Some)).map(|layer| places.accepted(layer));
    for file in offered {
        merged = places.add_file::<Refused>(merged, file)?;
    }
    // When to sync is a matter of the device, whatever a layer brings along.
    for file in places.user_files()? {
        let document: DocumentMut = places.text(&file)?.parse()?;
        let layers = document.get("layer").and_then(Item::as_table_like).into_iter().flat_map(TableLike::iter);
        let mut own = String::new();
        for (name, layer) in layers {
            let name = format!("layer.{}", quoted(name));
            let remotes = layer.get("remotes").and_then(Item::as_table_like).into_iter().flat_map(TableLike::iter);
            let remotes = remotes.map(|(remote, item)| (format!("{name}.remotes.{}", quoted(remote)), item));
            for (at, item) in std::iter::once((name.clone(), layer)).chain(remotes) {
                for key in ["pull", "push"] {
                    if let Some(triggers) = item.get(key) {
                        own = edited(&own, &format!("{at}.{key}"), Some(triggers.to_string().trim()))?;
                    }
                }
            }
        }
        merged = merged.add_source(NamedToml { name: file.display().to_string(), text: own });
    }
    merged = places.add_file::<Accept>(merged, places.local())?;
    with_overrides(merged, set)
}

fn with_overrides(merged: Sources, set: &[String]) -> Result<config::Config> {
    let environment = Environment::with_prefix("FOLAY")
        .prefix_separator("_")
        .separator("__")
        .list_separator(",")
        .with_list_parse_key("stack")
        .with_list_parse_key("projects")
        .try_parsing(true)
        .source(Some(environment()));
    let mut flags = String::new();
    for text in set {
        let (key, value) = text.split_once('=').with_context(|| format!("-c {text}: expected key=value"))?;
        flags = edited(&flags, key, Some(value))?;
    }
    let flags = NamedToml { name: "-c".to_owned(), text: flags };
    Ok(merged.add_source(environment).add_source(EnvVarsSource).add_source(flags).build()?)
}

fn environment() -> HashMap<String, String> {
    std::env::vars_os()
        .filter_map(|(name, value)| Some((name.into_string().ok()?, value.into_string().ok()?)))
        .filter(|(name, _)| {
            name.starts_with("FOLAY_")
                && !name.starts_with("FOLAY_ENV__")
                && !matches!(name.as_str(), crate::project::LOCKED_REPOS_ENV | "FOLAY_VERSION" | "FOLAY_INSTALL_DIR")
        })
        .collect()
}

fn typed(merged: config::Config) -> Result<Config> {
    merged.try_deserialize().context("in the FOLAY_ environment variables or -c")
}

/// The stack with every layer's own stack in its place. A layer reached again adds nothing.
fn expand(stack: &[LayerName], own: &dyn Fn(&LayerName) -> Result<Vec<LayerName>>) -> Result<Vec<LayerName>> {
    fn add(
        name: &LayerName,
        own: &dyn Fn(&LayerName) -> Result<Vec<LayerName>>,
        open: &mut Vec<LayerName>,
        order: &mut Vec<LayerName>,
    ) -> Result<()> {
        if open.contains(name) {
            return Ok(());
        }
        open.push(name.clone());
        for layer in own(name)? {
            if layer != *name {
                add(&layer, own, open, order)?;
            } else if !order.contains(name) {
                order.push(layer);
            }
        }
        if !order.contains(name) {
            order.push(name.clone());
        }
        Ok(())
    }
    let (mut open, mut order) = (Vec::new(), Vec::new());
    for name in stack {
        add(name, own, &mut open, &mut order)?;
    }
    Ok(order)
}

pub fn parse<A: Default + DeserializeOwned>(text: &str) -> Result<Config<A>> {
    Ok(toml_edit::de::from_str(text)?)
}

fn read<A: Default + DeserializeOwned>(file: &Path) -> Result<Config<A>> {
    let text = fs::read_to_string(file).with_context(|| format!("cannot read {}", file.display()))?;
    parse(&text).with_context(|| format!("in {}", file.display()))
}

fn flatten(key: String, value: Value, settings: &mut Vec<Setting>) -> Result<()> {
    let from = origin(&value);
    match value.kind {
        ValueKind::Table(table) if !table.is_empty() => {
            for (name, value) in table {
                flatten(format!("{key}.{}", quoted(&name)), value, settings)?;
            }
        }
        // A remote that git's own config describes has nothing else to say. Only values know their file.
        ValueKind::Table(_) => {
            settings.push(Setting { key, value: serde_json::json!({}), from: "a config file".to_owned() });
        }
        _ => settings.push(Setting { key, value: value.try_deserialize()?, from }),
    }
    Ok(())
}

/// Files, defaults and the environment name themselves. Only the command line has no name.
fn origin(value: &Value) -> String {
    value.origin().unwrap_or("-c").to_owned()
}

fn quoted(name: &str) -> String {
    Key::new(name).display_repr().into_owned()
}

/// A dotted key as [`Setting::key`] writes it.
pub fn normal_key(key: &str) -> Result<String> {
    let parts = Key::parse(key).with_context(|| format!("{key:?} is not a key"))?;
    Ok(parts.iter().map(|part| quoted(part.get())).collect::<Vec<_>>().join("."))
}

/// The key of the rule for a pattern.
pub fn rule_key(pattern: &str) -> String {
    format!("paths.{}", quoted(pattern))
}

/// A value that is text, whatever it looks like.
pub fn quoted_value(text: &str) -> String {
    toml_edit::Value::from(text).to_string()
}

pub fn read_or_empty(file: &Path) -> Result<String> {
    match fs::read_to_string(file) {
        Err(error) if error.kind() == std::io::ErrorKind::NotFound => Ok(String::new()),
        text => text.with_context(|| format!("cannot read {}", file.display())),
    }
}

pub fn user_config_dir() -> Result<PathBuf> {
    #[cfg(unix)]
    {
        if let Some(xdg) = std::env::var_os("XDG_CONFIG_HOME").filter(|v| !v.is_empty()) {
            return Ok(PathBuf::from(xdg).join("folay"));
        }
        Ok(etcetera::home_dir()?.join(".config").join("folay"))
    }
    #[cfg(not(unix))]
    {
        Ok(etcetera::choose_base_strategy()?.config_dir().join("folay"))
    }
}

pub fn write_text(file: &Path, text: &str) -> Result<()> {
    write(file, text, false)
}

fn write_private(file: &Path, text: &str) -> Result<()> {
    write(file, text, true)
}

fn write(file: &Path, text: &str, private: bool) -> Result<()> {
    use std::io::Write;
    let target =
        if file.is_symlink() { fs::canonicalize(file).unwrap_or_else(|_| file.to_owned()) } else { file.to_owned() };
    let existing_perms = fs::metadata(&target).ok().map(|m| m.permissions());
    let parent = target.parent().context("a config file has a folder")?;
    fs::create_dir_all(parent)?;
    let mut temp = tempfile::NamedTempFile::new_in(parent)?;
    temp.write_all(text.as_bytes()).with_context(|| format!("cannot write {}", target.display()))?;
    if let Some(perms) = existing_perms {
        temp.as_file().set_permissions(perms)?;
    } else if !private {
        #[cfg(unix)]
        {
            use std::os::unix::fs::PermissionsExt;
            temp.as_file().set_permissions(fs::Permissions::from_mode(0o644))?;
        }
    }
    temp.persist(&target).map_err(|e| e.error).with_context(|| format!("cannot replace {}", target.display()))?;
    Ok(())
}

/// Keeps a list with one entry per line in that form. A comment behind the last entry stays with it.
fn append(list: &mut toml_edit::Array, text: &str) {
    let raw = |text: Option<&toml_edit::RawString>| text.and_then(|raw| raw.as_str()).unwrap_or_default().to_owned();
    let before = raw(list.iter().last().and_then(|last| last.decor().prefix()));
    let after = raw(Some(list.trailing()));
    let mut value = toml_edit::Value::from(text);
    if let Some(line) = before.rfind('\n').and_then(|at| before.get(at..)) {
        value.decor_mut().set_prefix(format!("{}{line}", after.trim_end()));
        list.set_trailing("\n");
        list.push_formatted(value);
    } else {
        list.push(value);
    }
}

/// `text` with one setting changed or, for `None`, removed. Comments stay.
pub fn edited(text: &str, key: &str, value: Option<&str>) -> Result<String> {
    let mut document: DocumentMut = text.parse()?;
    let mut path = Key::parse(key).with_context(|| format!("{key:?} is not a key"))?;
    let parts: Vec<String> = path.iter().map(|p| p.get().to_owned()).collect();
    let git_option = matches!(parts.as_slice(), [first, _, third, _] if first == "layer" && third == "git");
    let force_string = match parts.as_slice() {
        [first, ..] if first == "env" => true,
        [first, _, third, ..] if first == "layer" && matches!(third.as_str(), "env" | "git") => true,
        [.., prev, last] if prev == "access" && last == "mode" => true,
        _ => false,
    };
    let name = path.pop().context("the key is empty")?;
    let mut table: &mut dyn toml_edit::TableLike = document.as_table_mut();
    for (idx, part) in path.iter().enumerate() {
        let new = || {
            let mut table = Table::new();
            table.set_implicit(true);
            Item::Table(table)
        };
        let item = table.entry_format(part).or_insert_with(new);
        // Promote shorthand `paths."A" = true` or `paths."A" = ["corp"]` into an inline table when setting a sub-key.
        if idx == 1 && path.first().is_some_and(|first| first.get() == "paths") && !item.is_table_like() {
            let mut promoted = toml_edit::InlineTable::new();
            match item.as_value() {
                Some(toml_edit::Value::Boolean(b)) if *b.value() => {}
                Some(toml_edit::Value::Array(arr)) => {
                    promoted.insert("layers", toml_edit::Value::Array(arr.clone()));
                }
                _ => bail!("{} in {key} is not a table", part.get()),
            }
            *item = Item::Value(toml_edit::Value::InlineTable(promoted));
        }
        table = item.as_table_like_mut().with_context(|| format!("{} in {key} is not a table", part.get()))?;
    }
    match value {
        None => {
            table.remove(name.get());
        }
        Some(value) => {
            let mut new = match value.parse::<toml_edit::Value>() {
                Ok(parsed) if !force_string || parsed.is_str() || git_option && parsed.is_array() => parsed,
                _ => toml_edit::Value::from(value),
            };
            match table.get_mut(name.get()) {
                Some(Item::Value(old)) => {
                    *new.decor_mut() = old.decor().clone();
                    *old = new;
                }
                _ => {
                    table.insert(name.get(), Item::Value(new));
                }
            }
        }
    }
    Ok(document.to_string())
}

/// The settings of `ours` with what `theirs` changed since `base`, key by key. A key that both changed differently is a
/// clash, for which `side` decides. `None` if there is no side.
pub fn joined(ours: &str, base: &str, theirs: &str, side: Option<Conflict>) -> Result<Option<String>> {
    fn join(ours: &mut dyn TableLike, base: &dyn TableLike, theirs: &dyn TableLike, side: Option<Conflict>) -> bool {
        let keys: BTreeSet<String> = base.iter().chain(theirs.iter()).map(|(key, _)| key.to_owned()).collect();
        // A table prints what is in it only as a value.
        let text = |item: Option<&Item>| Some(item?.clone().into_value().ok()?.to_string().trim().to_owned());
        keys.iter().all(|key| {
            let (before, new) = (base.get(key), theirs.get(key));
            let own = text(ours.get(key));
            if own == text(new) || text(before) == text(new) {
                return true;
            }
            if let (Some(own), Some(new)) =
                (ours.get_mut(key).and_then(Item::as_table_like_mut), new.and_then(Item::as_table_like))
            {
                let empty = Table::new();
                return join(own, before.and_then(Item::as_table_like).unwrap_or(&empty), new, side);
            }
            if own == text(before) || side == Some(Conflict::Theirs) {
                match new {
                    Some(item) => ours.insert(key, item.clone()),
                    None => ours.remove(key),
                };
                return true;
            }
            side == Some(Conflict::Mine)
        })
    }
    let (mut ours, base, theirs): (DocumentMut, DocumentMut, DocumentMut) =
        (ours.parse()?, base.parse()?, theirs.parse()?);
    Ok(join(ours.as_table_mut(), base.as_table(), theirs.as_table(), side).then(|| ours.to_string()))
}

#[cfg(test)]
mod tests {
    use super::*;

    fn names(list: &[&str]) -> Vec<LayerName> {
        list.iter().map(|name| LayerName::parse(name).unwrap()).collect()
    }

    fn expanded(root: &[&str], stacks: &[(&str, &[&str])]) -> Vec<LayerName> {
        let own = |name: &LayerName| {
            Ok(stacks
                .iter()
                .find(|(layer, _)| *layer == name.as_str())
                .map_or_else(Vec::new, |(_, stack)| names(stack)))
        };
        expand(&names(root), &own).unwrap()
    }

    #[test]
    fn a_layer_brings_its_own_stack() {
        let stacks: &[(&str, &[&str])] = &[("mine", &["corp", "mine"]), ("corp", &["base", "corp"])];
        assert_eq!(expanded(&["mine"], stacks), names(&["base", "corp", "mine"]));
    }

    #[test]
    fn a_layer_missing_from_its_own_stack_goes_on_top_of_it() {
        assert_eq!(expanded(&["mine"], &[("mine", &["corp"])]), names(&["corp", "mine"]));
    }

    #[test]
    fn a_loop_ends_and_a_repeat_counts_once() {
        assert_eq!(expanded(&["a", "b"], &[("a", &["b", "a", "a"]), ("b", &["a", "b"])]), names(&["b", "a"]));
    }

    #[test]
    fn config_from_elsewhere_cannot_accept_itself() {
        let text = "[layer.mine]\naccept = \"auto\"\n";
        assert!(parse::<Accept>(text).is_ok());
        assert!(format!("{:#}", parse::<Refused>(text).unwrap_err()).contains("only on this machine"));
    }

    #[test]
    fn a_write_failure_restores_replaced_and_new_settings_files() {
        let root = tempfile::tempdir().unwrap();
        let mut places =
            Places { shared: root.path().to_owned(), user: root.path().join("user"), pending: BTreeMap::new() };
        let layer = LayerName::parse("mine").unwrap();
        places.accept(Some(&layer), "[env]\nMODE = 'mine'\n").unwrap();
        fs::write(places.local(), "# original\n").unwrap();
        places.stage(places.local(), "[layer.mine]\naccept = 'auto'\n".to_owned()).unwrap();
        fs::create_dir_all(places.user()).unwrap();
        places.stage(places.user(), String::new()).unwrap();
        assert!(places.save_pending().is_err());
        assert_eq!(fs::read_to_string(places.local()).unwrap(), "# original\n");
        assert!(!places.accepted(Some(&layer)).exists());
    }

    #[test]
    fn settings_of_two_devices_join_key_by_key() {
        let base = "# mine\n[paths]\nA = true\nB = true\n";
        let ours = "# mine\n[paths]\nA = true\nB = true\n\"docs/\" = true\n[layer.x]\nplace = 'copy'\n";
        let theirs = "# mine\n[paths]\nB = false\nnotes = true\n[layer.x]\npull = ['1m']\n";
        let joined_text = joined(ours, base, theirs, None).unwrap().unwrap();
        let config = parse::<Accept>(&joined_text).unwrap();
        assert_eq!(config.paths.keys().collect::<Vec<_>>(), ["B", "docs/", "notes"]);
        assert_eq!(config.paths["B"], Rule::Off);
        let layer = &config.layer[&LayerName::parse("x").unwrap()];
        assert!(layer.place == Some(Place::Copy) && layer.pull.triggers().len() == 1);
        assert!(joined_text.starts_with("# mine"));

        let base = "[layer.x]\nplace = 'copy'\n[env]\nA = '1'\n";
        let (one, two) = (base.replace("'copy'", "'symlink'"), base.replace("'1'", "'2'"));
        assert_eq!(joined(&one, base, &two, None).unwrap().unwrap(), one.replace("'1'", "'2'"));
        assert_eq!(joined(&one, base, "[env]\nA = '1'\n", None).unwrap(), None);

        let base = "# mine\n[paths]\nA = true\nB = true\n";
        let (one, two) = ("[paths]\nA = false\n", "[paths]\nA = ['x']\n");
        assert_eq!(joined(one, base, two, None).unwrap(), None);
        assert_eq!(joined(one, one, two, Some(Conflict::Mine)).unwrap().as_deref(), Some(two));
        assert_eq!(joined(one, "", two, Some(Conflict::Mine)).unwrap().as_deref(), Some(one));
        assert_eq!(joined(one, "", two, Some(Conflict::Theirs)).unwrap().as_deref(), Some(two));
    }

    #[test]
    fn a_trigger_reads_what_it_prints() {
        for (text, trigger) in [
            ("checkout", Trigger::Git(GitEvent::Checkout)),
            ("commit", Trigger::Git(GitEvent::Commit)),
            ("change", Trigger::Change),
            ("15m", Trigger::Every(Duration::from_mins(15))),
            ("1h30m", Trigger::Every(Duration::from_mins(90))),
        ] {
            assert_eq!(Trigger::parse(text).unwrap(), trigger);
            assert_eq!(Trigger::parse(&trigger.to_string()).unwrap(), trigger);
        }
        for text in ["", "0s", "merge", "nonsense"] {
            assert!(Trigger::parse(text).is_err(), "{text}");
        }
    }

    #[test]
    fn defaults_parse_cleanly() {
        let config = parse::<Accept>(DEFAULTS).unwrap();
        assert!(config.provider.contains_key("dvc"));
    }
}
