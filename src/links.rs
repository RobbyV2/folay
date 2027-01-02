//! A link is another name for an existing placement. Only its original path participates in sync.
use std::collections::{BTreeMap, BTreeSet};
use std::fs;
use std::path::{Path, PathBuf};

use anyhow::{Context, Result, ensure};

use crate::files::{self, Content, Files};
use crate::path::RelPath;
use crate::session::Session;
use crate::template::Engine;

pub(crate) fn relative(path: &Path) -> Result<RelPath> {
    let parts = path.iter().map(|part| part.to_str()).collect::<Option<Vec<_>>>().context("link path is not UTF-8")?;
    RelPath::parse(&parts.join("/"))
}

/// Resolve existing ancestors even when the layer's subdirectory has never been created.
fn location(path: &Path) -> PathBuf {
    let path = files::plain(path);
    let resolved = path.ancestors().find_map(|prefix| {
        let base = files::strip_verbatim(&prefix.canonicalize().ok()?);
        Some(base.join(path.strip_prefix(prefix).ok()?))
    });
    PathBuf::from(resolved.unwrap_or(path).as_os_str().to_ascii_lowercase())
}

/// Resolve the parent without following directory links. Use the same boundary when withdrawing an old link.
fn destination(root: &Path, key: &Path) -> Result<(Files, RelPath)> {
    let (base, path) = if key.is_absolute() {
        let home = etcetera::home_dir().ok().filter(|dir| key.starts_with(dir));
        let base = home.as_deref().or_else(|| key.ancestors().last()).context("missing filesystem root")?;
        let path = relative(key.strip_prefix(base)?)?;
        (base.to_owned(), path)
    } else {
        (root.to_owned(), relative(key)?)
    };
    let disk = Files::open_below(&base, &base, false)?;
    let full = disk.checked_path(&path)?;
    for dir in full.ancestors().skip(1).take_while(|dir| *dir != root) {
        ensure!(
            !(dir.join(".git").try_exists()? || dir.join("HEAD").is_file() && dir.join("objects").is_dir()),
            "{} is a separate repository",
            dir.display()
        );
    }
    Ok((disk, path))
}

impl Session {
    pub fn is_alias(&self, path: &RelPath) -> bool {
        self.plan.aliases.contains(path)
            || self.plan.aliases.iter().any(|other| {
                other.as_str().eq_ignore_ascii_case(path.as_str())
                    && self
                        .state
                        .links
                        .get(other.as_path())
                        .is_some_and(|text| fs::read_link(path.join_to(&self.project.root)).as_ref().ok() == Some(text))
            })
    }

    fn link_text(&self, key: &Path, source: &RelPath) -> Result<PathBuf> {
        let target = source.join_to(&self.project.root);
        Ok(if key.is_relative() {
            self.files.text(&relative(key)?, crate::plan::Link::Symlink, &target)
        } else {
            target.components().collect()
        })
    }

    pub fn link_status(
        &self,
        selected: &[RelPath],
        problems: &mut BTreeMap<String, String>,
    ) -> BTreeMap<PathBuf, RelPath> {
        let mut links = BTreeMap::new();
        for (key, source) in &self.plan.links {
            if selected.is_empty() || selected.iter().any(|p| source == p || source.is_below(p) || p.is_below(source)) {
                links.insert(key.clone(), source.clone());
                let full = self.project.root.join(key);
                let expected = self.link_text(key, source).ok();
                if self.state.links.get(key) != expected.as_ref() || fs::read_link(&full).ok() != expected {
                    problems.insert(key.display().to_string(), format!("expected a link to {source}"));
                }
            }
        }
        links
    }

    pub fn plan_links(&mut self) -> Result<()> {
        if self.config.config.links.is_empty() && self.state.links.is_empty() {
            return Ok(());
        }
        let root = &self.project.root;
        let engine = Engine::new(&self.names, &self.config.config.env);
        for (source, destinations) in &self.config.config.links {
            if !self.plan.entries.contains_key(source) && !self.plan.roots.contains_key(source)
                || self.plan.parked_path(source)
                || self.plan.left.contains(source)
            {
                continue;
            }
            for template in destinations.as_slice() {
                let text = engine
                    .render(template, Some(source.as_str()), None)
                    .with_context(|| format!("in links for {source}"))?;
                if text.is_empty() {
                    continue;
                }
                let full = files::plain(&files::expand_tilde(root, &text)?);
                let key = full.strip_prefix(root).unwrap_or(&full).to_owned();
                ensure!(!key.as_os_str().is_empty(), "cannot link over the project root");
                if let Some(previous) = self.plan.links.insert(key.clone(), source.clone()) {
                    ensure!(previous == *source, "{} has two link sources", full.display());
                }
            }
        }
        let layers: Vec<_> = self.layers().filter_map(|layer| layer.source.root()).map(location).collect();
        for key in self.plan.links.keys() {
            let full = root.join(key);
            let target = location(full.parent().context("a link needs a parent")?)
                .join(full.file_name().context("a link needs a name")?.to_ascii_lowercase());
            ensure!(!layers.iter().any(|p| target.starts_with(p)), "{} overlaps the layer folder", full.display());
            ensure!(
                !key.ancestors().skip(1).any(|p| self.plan.links.contains_key(p)),
                "nested link destination {}",
                key.display()
            );
            if key.is_relative() {
                let path = relative(key)?;
                let overlaps = |p: &RelPath| p == &path || p.is_below(&path) || path.is_below(p);
                ensure!(!self.tracked.claims(&path), "{path} belongs to the project on this branch");
                ensure!(
                    !self.plan.entries.keys().chain(self.plan.roots.keys()).any(overlaps),
                    "{path} overlaps an overlay path"
                );
                ensure!(
                    !path.is_within(|part| part.eq_ignore_ascii_case(crate::plan::CONFIG)),
                    "cannot link over Folay settings"
                );
                self.project.check_paths([&path])?;
            } else {
                ensure!(!root.starts_with(key), "{} contains the project", key.display());
            }
        }
        for key in self.plan.links.keys().chain(self.state.links.keys()) {
            if key.is_relative() {
                let path = relative(key)?;
                let full = self.files.checked_path(&path)?;
                let owned =
                    self.state.links.get(key).is_some_and(|old| fs::read_link(&full).as_ref().ok() == Some(old));
                if !self.tracked.claims(&path) && (full.symlink_metadata().is_err() || owned) {
                    self.plan.aliases.insert(path);
                }
            }
        }
        Ok(())
    }

    pub fn place_links(&mut self, retiring: bool) -> Result<()> {
        let names: BTreeSet<_> = if retiring {
            self.state.links.keys().filter(|name| !self.plan.links.contains_key(*name)).cloned().collect()
        } else {
            self.plan.links.keys().cloned().collect()
        };
        if names.is_empty() {
            return Ok(());
        }
        let mut retired = false;
        for key in names {
            let result = self.place_link(&key);
            match result {
                Ok(Some(text)) if !self.is_dry() => {
                    self.state.links.insert(key, text);
                }
                Ok(None) if !self.is_dry() => {
                    retired |= self.state.links.remove(&key).is_some() && key.is_relative();
                }
                Err(error) => {
                    self.problems.insert(key.display().to_string(), format!("{error:#}"));
                }
                _ => {}
            }
        }
        if retired {
            self.plan.aliases.retain(|path| {
                self.state.links.contains_key(path.as_path()) || self.plan.links.contains_key(path.as_path())
            });
            self.hide()?;
        }
        Ok(())
    }

    fn place_link(&self, key: &Path) -> Result<Option<PathBuf>> {
        let root = &self.project.root;
        let (disk, path) = destination(root, key)?;
        let full = path.join_to(disk.root());
        let old = self.state.links.get(key);
        let actual = fs::read_link(&full).ok();
        let ours = old.is_some() && old == actual.as_ref();
        if key.is_relative() && self.tracked.claims(&path) {
            return Ok(None);
        }
        let desired = self
            .plan
            .links
            .get(key)
            .filter(|source| !self.is_blocked(source) && (key.is_absolute() || !self.is_blocked(&path)));
        let text = desired.map(|source| self.link_text(key, source)).transpose()?;
        if ours && text.is_some() && actual == text {
            return Ok(old.cloned());
        }
        if ours && let Some(previous) = old {
            if self.is_dry() {
                println!("would unlink {}", full.display());
            } else {
                disk.unlink(&path, previous)?;
            }
        }
        if let (Some(text), Some(source)) = (text, desired) {
            ensure!(ours || full.symlink_metadata().is_err(), "{} is occupied, leaving it alone", full.display());
            if self.is_dry() {
                println!("would link {} to {source}", full.display());
            } else {
                ensure!(source.join_to(root).try_exists()?, "{source} is missing");
                disk.create(&path, &Content::Link(text.clone()))?;
                if !self.quiet {
                    println!("link {} to {source}", full.display());
                }
            }
            return Ok(Some(text));
        }
        Ok(None)
    }
}
