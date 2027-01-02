use std::collections::{BTreeMap, BTreeSet};
use std::fmt;

use serde::Serialize;

use crate::commands::commits;
use crate::config::{LayerName, Place};
use crate::path::RelPath;

/// What `folay status` shows.
#[derive(Serialize)]
pub struct Status {
    /// Lowest first.
    pub layers: Vec<LayerStatus>,
    pub paths: Vec<PathStatus>,
    /// Resolved destinations and their managed paths.
    #[serde(skip_serializing_if = "BTreeMap::is_empty")]
    pub links: BTreeMap<std::path::PathBuf, RelPath>,
    /// Paths that the next push takes out of a layer.
    pub removed: BTreeMap<LayerName, BTreeSet<RelPath>>,
    /// Paths a layer holds and the project keeps.
    pub left: BTreeSet<RelPath>,
    /// Paths the project's `.gitignore` un-ignores, so that its git shows them.
    pub unignored: BTreeSet<RelPath>,
    /// Repositories, special files and names no path can have, in the folders of the overlay. They are not part of it.
    pub skipped: BTreeSet<String>,
    /// Who has settings that are not accepted.
    pub offers: Vec<String>,
    /// Whether layers have triggers that only a watcher can run, and there is none.
    pub unwatched: bool,
    /// What went wrong, by path or layer.
    pub problems: BTreeMap<String, String>,
}

#[derive(Serialize)]
pub struct LayerStatus {
    pub name: LayerName,
    pub from: Option<String>,
    pub problem: Option<String>,
    /// What the last pull and the last push failed on, and a merge that waits for the user.
    #[serde(skip_serializing_if = "Vec::is_empty")]
    pub failed: Vec<String>,
    /// Each remote, if the layer has more than one.
    #[serde(skip_serializing_if = "Vec::is_empty")]
    pub remotes: Vec<RemoteStatus>,
}

/// How a remote compares to what is here, as far as it could be asked.
#[derive(Serialize)]
pub struct RemoteStatus {
    pub name: String,
    pub from: Option<String>,
    pub is_fallback: bool,
    /// How many commits it has that are missing here. `None` if it was not asked yet or is empty.
    pub ahead: Option<usize>,
    /// How many it lacks.
    pub behind: Option<usize>,
    /// In seconds since 1970.
    pub unreachable_since: Option<u64>,
    #[serde(skip_serializing_if = "Vec::is_empty")]
    pub failed: Vec<String>,
}

impl fmt::Display for RemoteStatus {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        write!(f, "{}: ", self.name)?;
        match (self.ahead, self.behind) {
            (Some(0), Some(0)) => f.write_str("equal")?,
            (Some(0), Some(behind)) => write!(f, "{} behind", commits(behind))?,
            (Some(ahead), Some(0)) => write!(f, "{} ahead", commits(ahead))?,
            (Some(ahead), Some(behind)) => write!(f, "diverged, {} ahead and {behind} behind", commits(ahead))?,
            _ => f.write_str("no commits known yet")?,
        }
        if self.is_fallback { f.write_str(" (fallback)") } else { Ok(()) }
    }
}

#[derive(Serialize)]
pub struct PathStatus {
    pub path: RelPath,
    pub layer: Option<LayerName>,
    /// The layer that edits go to, or `None` for generated paths.
    pub edits: Option<LayerName>,
    #[serde(skip_serializing_if = "Option::is_none")]
    pub generated: Option<String>,
    pub place: Place,
    pub marks: Vec<Mark>,
    /// Layers whose version is hidden, highest first.
    pub below: Vec<LayerName>,
    /// Layers below whose version changed since this override was made.
    #[serde(default, skip_serializing_if = "Vec::is_empty")]
    pub below_changed: Vec<LayerName>,
}

#[derive(Debug, Clone, Copy, Serialize)]
#[serde(rename_all = "lowercase")]
pub enum Mark {
    /// Changed here, and not in its layer yet.
    Edited,
    Missing,
    /// Changed on both sides, and git could not merge it.
    Clash,
}

impl fmt::Display for Status {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        if self.layers.is_empty() && self.offers.is_empty() && self.paths.is_empty() {
            return writeln!(f, "No layers. Add one with: folay clone <source>");
        }
        for layer in &self.layers {
            writeln!(f, "{}: {}", layer.name, layer.from.as_deref().unwrap_or_default())?;
            for problem in layer.problem.iter().chain(&layer.failed) {
                writeln!(f, "  {}", problem.replace('\n', "\n  "))?;
            }
            for remote in &layer.remotes {
                writeln!(f, "  {remote}")?;
                for problem in &remote.failed {
                    writeln!(f, "    {}", problem.replace('\n', "\n    "))?;
                }
            }
        }
        if self.unwatched {
            writeln!(f, "Its triggers wait for a watcher. Start one with: folay service install")?;
        }
        for from in &self.offers {
            writeln!(f, "{from} offers settings. Review them with: folay accept")?;
        }
        let mut others = 0;
        for path in &self.paths {
            let marks = path.marks.iter().map(|mark| format!("{mark:?}").to_lowercase());
            let below = path.below.iter().map(|layer| {
                if path.below_changed.contains(layer) {
                    format!("hides the version of {layer} (changed below)")
                } else {
                    format!("hides the version of {layer}")
                }
            });
            let mut facts = Vec::new();
            if f.alternate() {
                facts.push(path.place.to_string());
                if let Some(layer) = &path.edits {
                    facts.push(format!("edits go to {layer}"));
                }
            }
            facts.extend(marks.chain(below));
            if facts.is_empty() {
                others += 1;
            } else {
                let source =
                    path.layer.as_ref().map(LayerName::as_str).or(path.generated.as_deref()).unwrap_or("generated");
                writeln!(f, "  {} ({source}): {}", path.path, facts.join(", "))?;
            }
        }
        if f.alternate() {
            for (target, source) in &self.links {
                writeln!(f, "  {} -> {source}", target.display())?;
            }
        }
        for (layer, paths) in &self.removed {
            for path in paths {
                writeln!(f, "  {path} ({layer}): removed")?;
            }
        }
        for path in &self.left {
            writeln!(f, "  {path}: left to the project, which tracks it")?;
        }
        for path in &self.unignored {
            if !self.paths.iter().any(|entry| entry.path == *path && entry.place == Place::Protected) {
                writeln!(f, "  {path}: the project's .gitignore un-ignores it, and git shows it")?;
            } else if !f.alternate() {
                writeln!(f, "  {path}: protected against checkout, visible to git")?;
            }
        }
        for name in &self.skipped {
            let name = name.replace(char::is_control, "?");
            writeln!(
                f,
                "  {name}: not part of the overlay. It is a repository of its own, a special file, or has a name that \
                 not every system can have"
            )?;
        }
        for (name, problem) in &self.problems {
            writeln!(f, "  {name}: {problem}")?;
        }
        if !f.alternate() {
            writeln!(f, "{others} {} as in the layers", if others == 1 { "path" } else { "paths" })?;
        }
        Ok(())
    }
}
