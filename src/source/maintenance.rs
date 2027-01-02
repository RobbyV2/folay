use std::sync::Arc;

use anyhow::{Context, Result, ensure};
use serde::Deserialize;

use super::{AsideTarget, History, Kind, open};
use crate::config::{LayerName, Loaded, parse_duration};
use crate::git::Git;
use crate::project::Project;
use crate::template::Engine;

/// The target is explicit because a layer in a subdirectory still shares its entire history.
#[derive(Clone, Debug, Default, PartialEq, Eq, Deserialize)]
#[serde(default, deny_unknown_fields)]
pub struct Maintenance {
    layer: Option<LayerName>,
    project: bool,
    branch: String,
    older: Option<String>,
    keep: Option<usize>,
    push: Vec<String>,
    gc: bool,
}

impl Maintenance {
    pub fn validate(&self) -> Result<()> {
        ensure!(self.layer.is_some() != self.project, "history needs either a layer or project = true");
        if let Some(age) = &self.older {
            parse_duration(age)?;
        }
        if self.keep.is_some() || self.older.is_some() {
            ensure!(!self.branch.is_empty(), "name the branch to compress");
        } else {
            ensure!(self.gc && self.push.is_empty(), "history needs older, keep, or gc = true without push");
        }
        Ok(())
    }

    pub fn apply(
        &self,
        git: &Arc<Git>,
        project: &Project,
        loaded: &Loaded,
        dry: bool,
        recheck: impl FnOnce() -> Result<bool>,
    ) -> Result<()> {
        let opened;
        let own;
        let history = if let Some(name) = &self.layer {
            let layer = loaded.layers().find(|(key, _)| *key == name).context("history layer is not in use")?.1;
            let mut engine = Engine::new(&project.names(git)?, &loaded.config.env);
            if !dry {
                engine = super::command::with_providers(engine, &project.root, &loaded.config.provider);
            }
            opened = open(git, project, &engine, &loaded.config.layer, name, layer, true)?;
            let history = opened.source.history().context("this layer has no Git history")?;
            if let Some(path) = history.owned_path() {
                let data = if history.kind == Kind::Own { path.join(".git") } else { path.to_owned() };
                ensure!(data.join("HEAD").is_file(), "pull the layer before maintaining its history");
                let from = super::address(project, super::location(&engine, layer)?.0)?;
                let at = super::field(&engine, layer.r#ref.as_deref())?.unwrap_or_default();
                ensure!(
                    history.config("folay.address")? == Some(&from)
                        && history.config("folay.at")? == Some(&at)
                        && history.config("remote.origin.url")? == Some(&from),
                    "layer source changed. Pull and verify its new checkout before maintenance"
                );
            }
            history
        } else {
            ensure!(!project.is_plain(), "a plain folder has no project history");
            let aside = AsideTarget { own: project.own.clone(), root: project.root.clone(), layer: String::new() };
            own = History::new(
                git.clone(),
                project.repo(),
                None,
                Kind::Checkout,
                None,
                std::collections::BTreeMap::new(),
                aside,
            );
            &own
        };
        let _lock = if dry { None } else { Some(history.lock()?) };
        if !recheck()? {
            return Ok(());
        }
        let older = self.older.as_deref().map(parse_duration).transpose()?;
        history.compress(&self.branch, &self.push, older, self.keep, self.gc, dry)
    }
}

impl std::fmt::Display for Maintenance {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        let target = self.layer.as_ref().map_or("project", LayerName::as_str);
        write!(f, "history of {target}")?;
        if self.older.is_some() || self.keep.is_some() {
            write!(f, " on {}", self.branch)?;
        }
        if !self.push.is_empty() {
            write!(f, " with leases on {}", self.push.join(", "))?;
        }
        if self.gc {
            write!(f, " + gc")?;
        }
        Ok(())
    }
}
