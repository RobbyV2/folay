use std::collections::{BTreeMap, BTreeSet};
use std::fmt;

use serde::Serialize;

use crate::config::{LayerName, Place};
use crate::path::RelPath;

/// What `folay status` shows.
#[derive(Serialize)]
pub struct Status {
    /// Lowest first.
    pub layers: Vec<LayerStatus>,
    pub paths: Vec<PathStatus>,
    /// Paths a layer holds and the project keeps.
    pub left: BTreeSet<RelPath>,
    /// Paths the project's `.gitignore` un-ignores, so that its git shows them.
    pub unignored: BTreeSet<RelPath>,
    /// Repositories in the folders of the overlay. They are not part of it.
    pub skipped: BTreeSet<RelPath>,
    /// Who has settings that are not accepted.
    pub offers: Vec<String>,
    /// What went wrong, by path or layer.
    pub problems: BTreeMap<String, String>,
}

#[derive(Serialize)]
pub struct LayerStatus {
    pub name: LayerName,
    pub from: Option<String>,
    pub problem: Option<String>,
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
            if let Some(problem) = &layer.problem {
                writeln!(f, "  {problem}")?;
            }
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
        for path in &self.skipped {
            writeln!(f, "  {path}: a repository of its own, and not part of the overlay")?;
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
