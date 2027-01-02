use std::collections::{BTreeMap, BTreeSet};
use std::fmt;
use std::fs;
use std::path::PathBuf;
use std::time::SystemTime;

use anyhow::{Context, Error, Result};
use serde::{Deserialize, Serialize};

use crate::config::{Flow, LayerName};
use crate::files::{Content, Files, Hash};
use crate::path::RelPath;
use crate::plan::{CONFIG, Link, Plan, Root};
use crate::project::Project;
use crate::source::Remote;

/// A layer together with the place its files come from. When a layer moves to another address, branch or folder, edits
/// made before stay with the old place and are not mistaken for edits of the new one.
#[derive(Debug, Clone, PartialEq, Eq, PartialOrd, Ord, Serialize, Deserialize)]
pub struct Holder(String);

impl Holder {
    /// `place` is anything that differs between two places.
    pub fn new(layer: &LayerName, place: &str) -> Self {
        let hex = blake3::hash(place.as_bytes()).to_hex();
        let short = hex.as_str().get(..8).unwrap_or(hex.as_str());
        Self(format!("{layer}@{short}"))
    }

    pub fn is_of(&self, layer: &LayerName) -> bool {
        self.layer() == layer.as_str()
    }

    pub fn layer(&self) -> &str {
        self.0.split('@').next().unwrap_or_default()
    }
}

impl fmt::Display for Holder {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        f.write_str(&self.0)
    }
}

/// What folay did in one worktree, and the edits that are not in their layer yet.
#[derive(Default, Serialize, Deserialize)]
#[serde(default)]
pub struct Record {
    /// Only withdraw a link whose text still matches the one we created.
    #[serde(skip_serializing_if = "BTreeMap::is_empty")]
    pub links: BTreeMap<PathBuf, PathBuf>,
    pub placed: BTreeMap<RelPath, Placed>,
    /// The private working files outlive their symlinks in the project.
    #[serde(skip_serializing_if = "BTreeMap::is_empty")]
    pub roots: BTreeMap<RelPath, Root>,
    /// Git left these names in place during checkout. Only they can still hold private edits.
    #[serde(skip_serializing_if = "BTreeSet::is_empty")]
    pub sparse: BTreeSet<RelPath>,
    /// Tracked files still to materialize after moving the private bytes out of Git's way.
    #[serde(skip_serializing_if = "BTreeSet::is_empty")]
    pub checkout: BTreeSet<RelPath>,
    #[serde(skip_serializing_if = "BTreeSet::is_empty")]
    pub protected: BTreeSet<RelPath>,
    #[serde(skip_serializing_if = "Vec::is_empty")]
    pub protected_rules: Vec<(String, bool)>,
    saved: BTreeMap<Holder, BTreeMap<RelPath, Edit>>,
    /// Paths where the project's git gets the project's version and the folder has ours.
    replaced: BTreeSet<RelPath>,
    /// The filter must also protect unpublished provider inputs which are not yet placements.
    #[serde(skip_serializing_if = "BTreeSet::is_empty")]
    pub unignored: BTreeSet<RelPath>,
    /// What the last pull and the last push with each remote of a layer failed on.
    #[serde(skip_serializing_if = "BTreeMap::is_empty")]
    pub failing: BTreeMap<LayerName, Vec<Failure>>,
    /// The metadata of each generated file whose upload has begun and is not done. No push sends it.
    #[serde(skip_serializing_if = "BTreeMap::is_empty")]
    pub uploading: BTreeMap<RelPath, BTreeSet<RelPath>>,
    /// Versions of edits on their way into a layer that does not get them in one step: a plain folder, whose files are
    /// written through and can have the beginning of one, or a remote that may have one before folay hears of it.
    #[serde(skip_serializing_if = "BTreeMap::is_empty")]
    pub giving: BTreeMap<Holder, BTreeMap<RelPath, Vec<Hash>>>,
    /// Base versions of overrides (`(top_layer, path)` -> base in lower layer) for 3-way merge and drift reporting.
    #[serde(skip_serializing_if = "BTreeMap::is_empty")]
    pub override_bases: BTreeMap<LayerName, BTreeMap<RelPath, OverrideBase>>,
    /// Overrides that clashed with changes below, by the hash they had then. The user's version stays, and another one
    /// ends the clash.
    #[serde(skip_serializing_if = "BTreeMap::is_empty")]
    pub override_clashes: BTreeMap<RelPath, Hash>,
}

#[derive(Serialize, Deserialize)]
pub struct Failure {
    pub flow: Flow,
    pub remote: Remote,
    /// When it first failed after it had succeeded.
    pub since: SystemTime,
    pub reason: String,
    /// Whether the remote could not even be asked.
    pub is_silent: bool,
    /// Paths that commits on both sides changed.
    pub clashes: BTreeSet<RelPath>,
}

impl Failure {
    /// For the user, who may know already which remote it is about.
    pub fn told(&self, is_known: bool) -> String {
        let seconds = self.since.elapsed().unwrap_or_default().as_secs();
        let time = match seconds {
            0..60 => format!("{seconds} s"),
            60..3600 => format!("{} min", seconds / 60),
            3600..86_400 => format!("{} h", seconds / 3600),
            _ => format!("{} d", seconds / 86_400),
        };
        let what = match self.remote.name().filter(|_| !is_known) {
            Some(remote) => self.flow.with(remote),
            None => self.flow.to_string(),
        };
        let state = if is_known && self.is_silent { "unreachable".to_owned() } else { format!("{what} fails") };
        format!("{state} for {time}: {}", self.reason)
    }
}

/// The record of a worktree, and the contents that belong to it.
pub struct State {
    record: Record,
    folder: PathBuf,
    /// The record as it is on disk. One that has not changed is not written again, since that waits for the disk.
    written: Option<blake3::Hash>,
    /// Contents, in one folder for each of [`SAVED`], [`BASE`], [`REPLACED`] and [`ASIDE`].
    files: Files,
    /// Contents that are of no use once the record without them is written, and not before.
    unused: Vec<RelPath>,
    /// Only registrations made in this session may be undone by a rejected rule.
    registrations: Vec<(Holder, RelPath)>,
}

impl std::ops::Deref for State {
    type Target = Record;

    fn deref(&self) -> &Record {
        &self.record
    }
}

impl std::ops::DerefMut for State {
    fn deref_mut(&mut self) -> &mut Record {
        &mut self.record
    }
}

const SAVED: &str = "saved";
/// The versions that edits started from, for merging.
const BASE: &str = "base";
/// Our versions of replaced files, which git asks for at any time.
const REPLACED: &str = "replaced";
/// Versions that gave way to another without being merged with it.
const ASIDE: &str = "set-aside";

#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
pub struct OverrideBase {
    pub below: LayerName,
    pub commit: Option<String>,
    pub hash: Hash,
}

#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
pub struct Placed {
    /// What was in the project when folay last looked. Anything else is an edit.
    pub hash: Hash,
    /// Where it came from, and the hash of the version there.
    pub version: Option<(Holder, Hash)>,
    /// The destination when this file was placed, even for an override or a new file with no source version.
    #[serde(skip_serializing_if = "Option::is_none")]
    pub edits: Option<Holder>,
    /// The file in a layer that the path is a link to, from the project folder if it is below it.
    #[serde(skip_serializing_if = "Option::is_none")]
    pub link: Option<(Link, PathBuf)>,
    /// The source file behind a link. Writing through the link preserves its identity, replacing it does not.
    #[serde(alias = "hardlink", skip_serializing_if = "Option::is_none")]
    pub link_id: Option<(u64, u64)>,
    /// Set while a new version is being written. If that was interrupted, the file has the beginning of it.
    pub writing: bool,
    /// Set when `access.mode` controlled this file's mode, so removing the rule does not turn the mode into an edit.
    #[serde(default, skip_serializing_if = "std::ops::Not::not")]
    pub custom_mode: bool,
}

impl Placed {
    pub fn generated(hash: Hash) -> Self {
        Self { hash, version: None, edits: None, link: None, link_id: None, writing: false, custom_mode: false }
    }

    pub fn without_stamp(&self) -> Self {
        Self { hash: self.hash.without_stamp(), ..self.clone() }
    }
}

/// `base` is the hash of the version the edit started from, if there was one.
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
#[serde(rename_all = "lowercase")]
pub enum Edit {
    Changed {
        base: Option<Hash>,
    },
    /// The path leaves the layer.
    Gone {
        base: Option<Hash>,
    },
}

/// An edit with its content.
#[derive(Debug, Clone, PartialEq, Eq)]
pub enum Edited {
    Changed(Content),
    Gone,
}

impl State {
    pub fn load(project: &Project) -> Result<Self> {
        let folder = project.own.clone();
        let file = folder.join("state.json");
        let text = file.is_file().then(|| fs::read(&file)).transpose()?;
        let mut record = match &text {
            Some(text) => serde_json::from_slice(text).with_context(|| format!("cannot read {}", file.display()))?,
            None => Record::default(),
        };
        for (holder, edits) in &mut record.saved {
            let mut lost = BTreeSet::new();
            for (path, edit) in edits.iter() {
                if matches!(edit, Edit::Changed { .. })
                    && within(SAVED, holder, path)?.join_to(&folder).symlink_metadata().is_err()
                {
                    lost.insert(path.clone());
                }
            }
            edits.retain(|path, _| !lost.contains(path));
        }
        record.saved.retain(|_, edits| !edits.is_empty());
        Ok(Self {
            record,
            files: Files::open(&folder)?,
            folder,
            written: text.as_deref().map(blake3::hash),
            unused: Vec::new(),
            registrations: Vec::new(),
        })
    }

    pub fn store(&mut self) -> Result<()> {
        let text = serde_json::to_vec(&self.record)?;
        let digest = Some(blake3::hash(&text));
        let is_new = self.written != digest;
        if is_new {
            let content = Content::File { bytes: text, executable: false, private: false };
            self.files.replace(&RelPath::parse("state.json")?, &content)?;
            self.written = digest;
        }
        for path in std::mem::take(&mut self.unused) {
            // Its name can belong to a folder by now.
            if !path.join_to(&self.folder).is_dir() {
                self.files.remove(&path)?;
                self.files.prune(&path);
            }
        }
        if is_new { self.drop_bases() } else { Ok(()) }
    }

    /// Removes the versions that no edit started from and that the project does not show.
    fn drop_bases(&self) -> Result<()> {
        let Ok(kept) = self.folder.join(BASE).read_dir() else { return Ok(()) };
        let mut used = BTreeSet::new();
        for edit in self.saved.values().flat_map(BTreeMap::values) {
            let (Edit::Changed { base } | Edit::Gone { base }) = edit;
            used.extend(base.iter().map(Hash::bytes));
        }
        for placed in self.placed.values() {
            used.insert(placed.hash.bytes());
            used.extend(placed.version.iter().map(|(_, seen)| seen.bytes()));
        }
        for entry in kept {
            let entry = entry?;
            let name = Hash::from(entry.file_name().to_string_lossy().into_owned());
            if entry.file_type()?.is_dir() {
                fs::remove_dir_all(entry.path())?;
            } else if !used.contains(name.bytes()) {
                fs::remove_file(entry.path())?;
            }
        }
        Ok(())
    }

    /// Ends what is noted about a failure, and returns it.
    pub fn recovered(&mut self, layer: &LayerName, flow: Flow, remote: &Remote) -> Option<Failure> {
        let failing = self.failing.get_mut(layer)?;
        let at = failing.iter().position(|failure| (failure.flow, &failure.remote) == (flow, remote))?;
        let failure = failing.remove(at);
        self.failing.retain(|_, failing| !failing.is_empty());
        Some(failure)
    }

    /// Undo new registrations discovered by a rejected rule. Files already in the previous
    /// plan or whose only remaining copy is here must stay saved.
    pub fn discard_inputs(&mut self, previous: &Plan, files: &Files) -> Result<()> {
        for (holder, path) in std::mem::take(&mut self.registrations) {
            if !previous.entries.contains_key(&path)
                && !previous.left.contains(&path)
                && matches!(self.edit(&holder, &path), Some(Edit::Changed { base: None }))
                && let Some(Edited::Changed(saved)) = self.edited(&holder, &path)?
                && files.read(&path).is_ok_and(|file| file.as_ref() == Some(&saved))
            {
                self.forget(&holder, &path)?;
                self.placed.remove(&path);
            }
        }
        Ok(())
    }

    /// Keeps the latest version of a path for a layer. An edit that goes on keeps its base.
    pub fn save(&mut self, holder: &Holder, path: &RelPath, content: &Content, base: Base) -> Result<()> {
        if path.as_str() != CONFIG && base.hash.is_none() && self.edit(holder, path).is_none() {
            self.registrations.push((holder.clone(), path.clone()));
        }
        self.put(&within(SAVED, holder, path)?, content)?;
        if !matches!(self.edit(holder, path), Some(Edit::Changed { .. })) {
            self.start(holder, path, base)?;
        }
        Ok(())
    }

    /// Makes an edit continue from another version.
    pub fn start(&mut self, holder: &Holder, path: &RelPath, base: Base) -> Result<()> {
        if let Some(content) = &base.content {
            self.keep_base(content)?;
        }
        self.end_giving(holder, path);
        let edit = Edit::Changed { base: base.hash };
        let before = self.saved.entry(holder.clone()).or_default().insert(path.clone(), edit.clone());
        // Whatever is saved from now on is made on top of this one, and the record has to say so before.
        if before.is_some_and(|before| before != edit) { self.store() } else { Ok(()) }
    }

    fn put(&mut self, at: &RelPath, content: &Content) -> Result<()> {
        // The record on disk can still name what is there, for an edit that is over.
        if self.unused.iter().any(|unused| unused == at || unused.is_below(at) || at.is_below(unused)) {
            self.store()?;
        }
        self.files.replace(at, content)
    }

    pub fn give(&mut self, holder: &Holder, path: &RelPath, version: Hash) {
        let given = self.giving.entry(holder.clone()).or_default().entry(path.clone()).or_default();
        if !given.contains(&version) {
            given.push(version);
        }
    }

    pub fn gave(&self, holder: &Holder, path: &RelPath, version: &Hash) -> bool {
        self.giving.get(holder).and_then(|given| given.get(path)).is_some_and(|given| given.contains(version))
    }

    /// An edit that ends or goes on from another version leaves nothing on its way.
    fn end_giving(&mut self, holder: &Holder, path: &RelPath) {
        if let Some(given) = self.giving.get_mut(holder) {
            given.remove(path);
        }
        self.giving.retain(|_, given| !given.is_empty());
    }

    /// Keeps a version that an edit starts from, or that the project still shows after the edit went on from another. One
    /// that is cut off does not have its hash. Nothing merges links, and not every system can keep one.
    pub fn keep_base(&self, content: &Content) -> Result<()> {
        let hash = content.hash();
        if matches!(content, Content::File { .. }) && self.base(&hash)?.is_none() {
            let at = base_at(&hash)?;
            self.files.remove(&at)?;
            self.files.create(&at, content)?;
        }
        Ok(())
    }

    /// Takes a path out of a layer.
    pub fn take_out(&mut self, holder: &Holder, path: &RelPath, base: Option<Hash>) -> Result<()> {
        self.forget(holder, path)?;
        self.saved.entry(holder.clone()).or_default().insert(path.clone(), Edit::Gone { base });
        Ok(())
    }

    pub fn forget(&mut self, holder: &Holder, path: &RelPath) -> Result<()> {
        if let Some(edits) = self.saved.get_mut(holder) {
            edits.remove(path);
        }
        self.saved.retain(|_, edits| !edits.is_empty());
        self.end_giving(holder, path);
        self.unused.push(within(SAVED, holder, path)?);
        Ok(())
    }

    /// Keeps a version that gives way to another where the user finds it. Returns that place.
    pub fn set_aside(&mut self, holder: &Holder, path: &RelPath, content: &Content) -> Result<PathBuf> {
        let at = write_set_aside_at(&self.files, holder.layer(), path, content)?;
        self.unused.retain(|unused| unused != &at);
        Ok(at.join_to(&self.folder))
    }

    /// Keeps a text whose name another file took while folay was at work.
    pub fn keep_overtaken(&mut self, path: &RelPath, old: &Content) -> Result<()> {
        let placed = self.placed.get(path);
        let known = placed.and_then(|placed| placed.edits.as_ref().or(Some(&placed.version.as_ref()?.0)));
        let holder =
            known.cloned().map_or_else(|| Ok(Holder::new(&LayerName::parse("project")?, "")), Ok::<_, Error>)?;
        let kept = self.set_aside(&holder, path, old)?;
        eprintln!("{path}: another file took its place, and the earlier one is kept in {}", kept.display());
        Ok(())
    }

    pub fn edit(&self, holder: &Holder, path: &RelPath) -> Option<&Edit> {
        self.saved.get(holder)?.get(path)
    }

    pub fn edited(&self, holder: &Holder, path: &RelPath) -> Result<Option<Edited>> {
        Ok(match self.edit(holder, path) {
            None => None,
            Some(Edit::Gone { .. }) => Some(Edited::Gone),
            Some(Edit::Changed { .. }) => {
                let content = self.files.read(&within(SAVED, holder, path)?)?;
                Some(Edited::Changed(content.with_context(|| format!("the saved copy of {path} is gone"))?))
            }
        })
    }

    /// A version that was kept with [`State::keep_base`].
    pub fn base(&self, hash: &Hash) -> Result<Option<Content>> {
        Ok(self.files.read(&base_at(hash)?)?.filter(|content| content.hash() == *hash))
    }

    pub fn edits(&self, holder: &Holder) -> impl Iterator<Item = (&RelPath, &Edit)> {
        self.saved.get(holder).into_iter().flatten()
    }

    pub fn holders(&self) -> impl Iterator<Item = &Holder> {
        self.saved.keys()
    }

    /// The folder with the saved edits of a layer.
    pub fn folder_of(&self, holder: &Holder) -> PathBuf {
        self.folder.join(SAVED).join(holder.to_string())
    }

    pub fn replaced(&self) -> &BTreeSet<RelPath> {
        &self.replaced
    }

    pub fn replacement(&self, path: &RelPath) -> Result<Option<Content>> {
        if self.replaced.contains(path) { self.files.read(&replacement(path)?) } else { Ok(None) }
    }

    /// A filter running concurrently must see the whole file from one placement.
    pub fn replace(&mut self, path: &RelPath, bytes: Vec<u8>) -> Result<()> {
        let content = Content::File { bytes, executable: false, private: false };
        if self.replacement(path)?.as_ref() != Some(&content) {
            self.put(&replacement(path)?, &content)?;
            self.replaced.insert(path.clone());
        }
        Ok(())
    }

    pub fn give_back(&mut self, path: &RelPath) -> Result<()> {
        self.replaced.remove(path);
        self.unused.push(replacement(path)?);
        Ok(())
    }
}

/// A version, by its hash and, where it can still be read, its content.
#[derive(Default)]
pub struct Base {
    pub hash: Option<Hash>,
    pub content: Option<Content>,
}

impl Base {
    pub fn of(content: Option<Content>) -> Self {
        Self { hash: content.as_ref().map(Content::hash), content }
    }
}

/// Writes a set-aside copy directly under `<own_folder>/set-aside/<layer>/<path>` without overwriting prior copies.
pub fn write_set_aside(
    own_folder: &std::path::Path,
    layer: &str,
    path: &RelPath,
    content: &Content,
) -> Result<PathBuf> {
    let files = Files::open(own_folder)?;
    let at = write_set_aside_at(&files, layer, path, content)?;
    Ok(at.join_to(own_folder))
}

fn write_set_aside_at(files: &Files, layer: &str, path: &RelPath, content: &Content) -> Result<RelPath> {
    let is_folder = |at: &RelPath| Some(at.join_to(files.root()).symlink_metadata().ok()?.is_dir());
    // An earlier version can be a file where this one has a folder, or the reverse.
    let mut number = 0;
    let folder = loop {
        let folder = RelPath::parse(&numbered(&format!("{ASIDE}/{layer}"), number))?;
        let at = RelPath::parse(&format!("{folder}/{path}"))?;
        let is_taken = at.folders().any(|above| above.is_below(&folder) && is_folder(&above) == Some(false));
        if !is_taken && is_folder(&at) != Some(true) {
            break folder;
        }
        number += 1;
    };
    for number in 0.. {
        let at = RelPath::parse(&numbered(&format!("{folder}/{path}"), number))?;
        if files.read(&at)?.is_none_or(|kept| kept == *content) {
            files.replace(&at, content)?;
            return Ok(at);
        }
    }
    unreachable!()
}

fn numbered(name: &str, number: usize) -> String {
    if number == 0 { name.to_owned() } else { format!("{name}.{number}") }
}

fn base_at(hash: &Hash) -> Result<RelPath> {
    RelPath::parse(&format!("{BASE}/{hash}"))
}

fn within(kind: &str, holder: &Holder, path: &RelPath) -> Result<RelPath> {
    RelPath::parse(&format!("{kind}/{holder}/{path}"))
}

fn replacement(path: &RelPath) -> Result<RelPath> {
    RelPath::parse(&format!("{REPLACED}/{path}"))
}
