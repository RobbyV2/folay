use std::collections::{BTreeMap, BTreeSet};
use std::fmt;
use std::fs;
use std::io::Write;
use std::path::PathBuf;

use anyhow::{Context, Result};
use serde::{Deserialize, Serialize};
use tempfile::NamedTempFile;

use crate::config::LayerName;
use crate::files::{Content, Files};
use crate::path::RelPath;
use crate::plan::{CONFIG, Link, Plan, Root};
use crate::project::Project;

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
#[derive(Serialize)]
pub struct State {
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
    /// Clashes undone by an automatic pull, reported by `status` until resolved or pulled cleanly.
    #[serde(skip_serializing_if = "BTreeMap::is_empty")]
    pub auto_clashes: BTreeMap<LayerName, BTreeSet<RelPath>>,
    /// Base versions of overrides (`(top_layer, path)` -> base in lower layer) for 3-way merge and drift reporting.
    #[serde(skip_serializing_if = "BTreeMap::is_empty")]
    pub override_bases: BTreeMap<LayerName, BTreeMap<RelPath, OverrideBase>>,
    /// Overrides whose 3-way merge with changes below clashed; user's version stays and `status` reports them.
    #[serde(skip_serializing_if = "BTreeMap::is_empty")]
    pub override_clashes: BTreeMap<RelPath, LayerName>,
    #[serde(skip)]
    folder: PathBuf,
    /// Contents, in one folder for each of [`SAVED`], [`BASE`], [`REPLACED`] and [`ASIDE`].
    #[serde(skip)]
    files: Files,
    /// Contents that are of no use once the record without them is written, and not before.
    #[serde(skip)]
    unused: Vec<RelPath>,
    /// Only registrations made in this session may be undone by a rejected rule.
    #[serde(skip)]
    registrations: Vec<(Holder, RelPath)>,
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
    pub hash: String,
}

#[derive(Default, Deserialize)]
#[serde(default)]
struct Stored {
    sparse: BTreeSet<RelPath>,
    checkout: BTreeSet<RelPath>,
    protected: BTreeSet<RelPath>,
    protected_rules: Vec<(String, bool)>,
    roots: BTreeMap<RelPath, Root>,
    placed: BTreeMap<RelPath, Placed>,
    saved: BTreeMap<Holder, BTreeMap<RelPath, Edit>>,
    replaced: BTreeSet<RelPath>,
    unignored: BTreeSet<RelPath>,
    auto_clashes: BTreeMap<LayerName, BTreeSet<RelPath>>,
    override_bases: BTreeMap<LayerName, BTreeMap<RelPath, OverrideBase>>,
    override_clashes: BTreeMap<RelPath, LayerName>,
}

#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
pub struct Placed {
    /// What was in the project when folay last looked. Anything else is an edit.
    pub hash: String,
    /// Where it came from, and the hash of the version there.
    pub version: Option<(Holder, String)>,
    /// The destination when this file was placed, even for an override or a new file with no source version.
    #[serde(skip_serializing_if = "Option::is_none")]
    pub edits: Option<Holder>,
    /// The file in a layer that the path is a link to, from the project folder if it is below it.
    pub link: Option<(Link, PathBuf)>,
    /// Set while a new version is being written. If that was interrupted, the file has the beginning of it.
    pub writing: bool,
    /// Set when `access.mode` controlled this file's mode, so removing the rule does not turn the mode into an edit.
    #[serde(default, skip_serializing_if = "std::ops::Not::not")]
    pub custom_mode: bool,
}

impl Placed {
    pub fn generated(hash: String) -> Self {
        Self { hash, version: None, edits: None, link: None, writing: false, custom_mode: false }
    }
}

/// `base` is the hash of the version the edit started from, if there was one.
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
#[serde(rename_all = "lowercase")]
pub enum Edit {
    Changed {
        base: Option<String>,
    },
    /// The path leaves the layer.
    Gone {
        base: Option<String>,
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
        let mut stored = if file.is_file() {
            serde_json::from_slice(&fs::read(&file)?).with_context(|| format!("cannot read {}", file.display()))?
        } else {
            Stored::default()
        };
        let files = Files::open(&folder)?;
        for (holder, edits) in &mut stored.saved {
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
        stored.saved.retain(|_, edits| !edits.is_empty());
        let Stored {
            sparse,
            checkout,
            protected,
            protected_rules,
            roots,
            placed,
            saved,
            replaced,
            unignored,
            auto_clashes,
            override_bases,
            override_clashes,
        } = stored;
        Ok(Self {
            sparse,
            checkout,
            protected,
            protected_rules,
            roots,
            placed,
            saved,
            replaced,
            unignored,
            auto_clashes,
            override_bases,
            override_clashes,
            folder,
            files,
            unused: Vec::new(),
            registrations: Vec::new(),
        })
    }

    pub fn store(&mut self) -> Result<()> {
        let mut file = NamedTempFile::new_in(&self.folder)?;
        file.write_all(&serde_json::to_vec(self)?)?;
        file.persist(self.folder.join("state.json"))?;
        for path in std::mem::take(&mut self.unused) {
            self.files.remove(&path)?;
        }
        Ok(())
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
        let at = within(BASE, holder, path)?;
        match &base.content {
            Some(content) => self.put(&at, content)?,
            None => self.unused.push(at),
        }
        self.saved.entry(holder.clone()).or_default().insert(path.clone(), Edit::Changed { base: base.hash });
        Ok(())
    }

    fn put(&mut self, at: &RelPath, content: &Content) -> Result<()> {
        self.unused.retain(|unused| unused != at);
        self.files.write(at, content)
    }

    /// Takes a path out of a layer.
    pub fn take_out(&mut self, holder: &Holder, path: &RelPath, base: Option<String>) -> Result<()> {
        self.forget(holder, path)?;
        self.saved.entry(holder.clone()).or_default().insert(path.clone(), Edit::Gone { base });
        Ok(())
    }

    pub fn forget(&mut self, holder: &Holder, path: &RelPath) -> Result<()> {
        if let Some(edits) = self.saved.get_mut(holder) {
            edits.remove(path);
        }
        self.saved.retain(|_, edits| !edits.is_empty());
        self.unused.extend([within(SAVED, holder, path)?, within(BASE, holder, path)?]);
        Ok(())
    }

    /// Keeps a version that gives way to another where the user finds it. Returns that place.
    pub fn set_aside(&mut self, holder: &Holder, path: &RelPath, content: &Content) -> Result<PathBuf> {
        let at = write_set_aside_at(&self.files, holder.layer(), path, content)?;
        self.unused.retain(|unused| unused != &at);
        Ok(at.join_to(&self.folder))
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

    /// The version an edit started from, if its content is known.
    pub fn base(&self, holder: &Holder, path: &RelPath) -> Result<Option<Content>> {
        self.files.read(&within(BASE, holder, path)?)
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
    pub fn replace(&mut self, path: &RelPath, bytes: &[u8]) -> Result<()> {
        let at = replacement(path)?;
        self.unused.retain(|unused| unused != &at);
        let full = at.join_to(&self.folder);
        let parent = full.parent().context("a replacement needs a parent directory")?;
        fs::create_dir_all(parent)?;
        let mut temp = NamedTempFile::new_in(parent)?;
        temp.write_all(bytes)?;
        temp.persist(full)?;
        self.replaced.insert(path.clone());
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
    pub hash: Option<String>,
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
    let name = format!("{ASIDE}/{layer}/{path}");
    let mut at = RelPath::parse(&name)?;
    for number in 1.. {
        if files.read(&at)?.is_none_or(|kept| kept == *content) {
            break;
        }
        at = RelPath::parse(&format!("{name}.{number}"))?;
    }
    files.write(&at, content)?;
    Ok(at)
}

fn within(kind: &str, holder: &Holder, path: &RelPath) -> Result<RelPath> {
    RelPath::parse(&format!("{kind}/{holder}/{path}"))
}

fn replacement(path: &RelPath) -> Result<RelPath> {
    RelPath::parse(&format!("{REPLACED}/{path}"))
}
