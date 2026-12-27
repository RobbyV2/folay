use std::collections::{BTreeMap, BTreeSet};
use std::fs;
use std::path::Path;

use anyhow::{Context, Result, bail};

use crate::access::Access;
use crate::config::{Conflict, LayerName, Rule};
use crate::files::{self, Content};
use crate::path::{Pattern, RelPath};
use crate::plan::{CONFIG, Entry, Link, Root};
use crate::session::Session;
use crate::state::{Base, Edit, Edited, Holder, OverrideBase, Placed};

impl Session {
    /// Finds edits in the project folder and keeps them. Returns whether settings were among them, which are then
    /// in effect.
    pub fn save_edits(&mut self) -> Result<bool> {
        let (mut accepted, mut changed) = (false, false);
        let mut waiting = BTreeMap::new();
        let mut retiring = BTreeSet::new();
        let placed = self.state.placed.keys().filter(|path| self.belongs(path));
        for path in self.plan.entries.keys().chain(placed).cloned().collect::<BTreeSet<_>>() {
            if self.plan.parked_path(&path)
                || self.plan.is_generated(&path)
                || self.in_provider_tree(&path, &mut retiring)?
            {
                continue;
            }
            let full = path.join_to(self.disk(&path).root());
            if full.symlink_metadata().is_ok_and(|m| m.is_dir() && !m.is_symlink()) {
                continue;
            }
            match self.unseen(&path) {
                Ok(None) => changed |= self.undo_linked_override(&path, &mut waiting)?,
                Ok(Some(content)) => {
                    if let Content::Link(target) = &content
                        && !self.link_stays_inside(&path, target)
                    {
                        self.problems
                            .insert(path.to_string(), "symlink points outside the project or into .git".to_owned());
                        self.blocked.insert(path);
                        continue;
                    }
                    let is_accepted = !self.skip_auto_accept
                        && path.as_str() == CONFIG
                        && !self.top_in_merge_or_rebase()?
                        && self.shows_accepted(&path)?;
                    self.save_edit(&path, &content)?;
                    if is_accepted {
                        accepted |= self.accept_edit()?;
                    }
                    changed = true;
                }
                Err(error) => {
                    self.problems.insert(path.to_string(), format!("{error:#}"));
                    // Keep escaping layer symlinks unblocked so `steps()` can still remove a refused link from disk.
                    if error.downcast_ref::<files::EscapingLink>().is_none() {
                        self.blocked.insert(path);
                    }
                }
            }
        }
        changed |= self.save_new_files(&mut retiring)?;
        if changed {
            self.resolve()?;
        }
        Ok(accepted)
    }

    /// Whether a path that no layer has any more is still a matter of the overlay.
    fn belongs(&self, path: &RelPath) -> bool {
        let excluded = matches!(self.plan.rules.for_path(path), Some((_, Rule::Off)));
        let generated = matches!(self.plan.rules.for_path(path), Some((_, Rule::On(t))) if t.is_generated());
        !self.plan.entries.contains_key(path) && !self.plan.left.contains(path) && !excluded && !generated
    }

    /// A link folay placed for an ordinary file is a terminal path, even when its bytes live in another checkout.
    pub fn link_stays_inside(&self, path: &RelPath, target: &Path) -> bool {
        self.safe_link(path, target, &|rel| {
            if let Some((Link::Symlink, file)) = self.state.placed.get(rel).and_then(|placed| placed.link.as_ref())
                && self.files.shows(rel, Link::Symlink, file)
                && self.project.root.join(file).symlink_metadata().is_ok_and(|meta| meta.is_file())
            {
                files::Hop::File
            } else {
                files::Hop::Disk
            }
        })
    }

    /// What the user has at a path. A link into a layer stands for the file it leads to, also if it was moved there.
    pub fn found(&self, path: &RelPath) -> Result<Option<Content>> {
        let content = self.disk(path).read(path)?;
        if self.plan.link_target(path) == Some(crate::config::LinkTarget::Project)
            && let Some(Content::Link(target)) = &content
            && let Some(target) = self.logical_link(path, target)
        {
            return Ok(Some(Content::Link(target)));
        }
        let Some(Content::Link(text)) = &content else { return Ok(content) };
        for (origin, placed) in &self.state.placed {
            if let Some((Link::Symlink, target)) = &placed.link
                && self.files.text(origin, Link::Symlink, &self.project.root.join(target)) == *text
                && let Some((holder, _)) = &placed.version
                && let Some(layer) = self.layers().find(|layer| layer.holder == *holder)
            {
                return layer.source.read(origin);
            }
        }
        // An interrupted placement may have made the link before saving its new target.
        if let Some(Entry::Linked { layer, link: Link::Symlink }) = self.plan.entries.get(path) {
            let source = self.layer(layer)?;
            if let Some(target) = source.on_disk(path)
                && self.files.text(path, Link::Symlink, &target) == *text
            {
                return source.source.read(path);
            }
        }
        Ok(content)
    }

    /// Whether the path's `access` policy sets an explicit Unix mode, which controls its executable bit on disk.
    pub(crate) fn has_custom_mode(&self, path: &RelPath) -> bool {
        self.plan.replaces.contains(path)
            || matches!(self.plan.entries.get(path).map(Entry::access), Some(Access::Custom(spec)) if spec.mode.is_some())
    }

    /// The content of a path, if it is neither what belongs there nor something folay has seen.
    fn unseen(&self, path: &RelPath) -> Result<Option<Content>> {
        let placed = self.state.placed.get(path);
        if placed.is_some_and(|placed| self.is_ours(path, placed)) {
            return Ok(None);
        }
        let Some(content) = self.found(path)? else { return Ok(None) };
        let shown = self.shown(path)?;
        let is_interrupted = placed.is_some_and(|placed| placed.writing) && is_beginning(&content, shown.as_ref());
        let ignore_exec = self.has_custom_mode(path) || placed.is_some_and(|placed| placed.custom_mode);
        let matches_shown = if self.plan.link_target(path) == Some(crate::config::LinkTarget::Project)
            && let (Content::Link(actual), Some(Content::Link(expected))) = (&content, &shown)
        {
            self.project_link(path, actual) == self.project_link(path, expected)
        } else if ignore_exec {
            shown.as_ref().is_some_and(|s| s.bytes_hash() == content.bytes_hash())
        } else {
            shown.as_ref() == Some(&content)
        };
        if matches_shown || is_interrupted {
            return Ok(None);
        }
        if let Content::File { bytes, .. } = &content
            && self.plan.replaces.contains(path)
            && *bytes == self.project.version(&self.git, path)?
        {
            // Git put its version there.
            return Ok(None);
        }
        Ok(Some(content))
    }

    fn save_edit(&mut self, path: &RelPath, content: &Content) -> Result<()> {
        // A branch switch may have changed the destination while the project still has the previous file.
        let edits = if let Some(placed) = self.state.placed.get(path)
            && let Some(holder) = &placed.edits
            && let Some(name) = self.config.order.iter().find(|name| holder.is_of(name))
            && self.holder(name)? != holder
        {
            let hash = placed.version.as_ref().filter(|(from, _)| from == holder).map(|(_, hash)| hash.clone());
            let holder = holder.clone();
            self.state.save(&holder, path, content, Base { hash, content: None })?;
            holder
        } else {
            self.save_for_plan(path, content)?
        };
        self.see(path, content, edits);
        Ok(())
    }

    /// A write through a link has already changed the source. Only undo this observed version on push.
    fn undo_linked_override(
        &mut self,
        path: &RelPath,
        waiting: &mut BTreeMap<LayerName, BTreeSet<RelPath>>,
    ) -> Result<bool> {
        let Some(lower) = self.plan.below.get(path).and_then(|layers| layers.first()) else { return Ok(false) };
        let Some(Entry::Linked { layer, .. }) = self.plan.entries.get(path) else { return Ok(false) };
        let Some(Placed { link: Some((link, target)), version: Some((holder, before)), .. }) =
            self.state.placed.get(path)
        else {
            return Ok(false);
        };
        let upper = self.layer(layer)?;
        if upper.has_upstream || upper.holder != *holder || !self.files.shows(path, *link, target) {
            return Ok(false);
        }
        let Ok(Some(own @ Content::File { .. })) = upper.source.read(path) else { return Ok(false) };
        let base = own.hash();
        if base == *before || self.version(lower, path).ok().flatten() != Some(own) {
            return Ok(false);
        }
        // A checkout can change behind an intact symlink when git receives a commit.
        if let Some(history) = upper.source.history() {
            let paths = match waiting.get(layer) {
                Some(paths) => paths,
                None => waiting.entry(layer.clone()).or_insert(history.waiting()?),
            };
            if !paths.contains(path) {
                return Ok(false);
            }
        }
        let layer = layer.clone();
        if let Some(Placed { hash, version: Some((_, version)), .. }) = self.state.placed.get_mut(path) {
            // After the source name is removed, a hardlink becomes a regular file with these bytes.
            hash.clone_from(&base);
            *version = base;
        }
        self.take_out(&layer, path)?;
        Ok(true)
    }

    /// A file that was a link and got replaced belongs to where the link led, at once, as if it still were one. Not if
    /// that changed as well, or if the plan no longer links this path to that exact layer holder.
    fn write_behind_link(&mut self, path: &RelPath, content: &Content) -> Result<bool> {
        let Some(Placed { link: Some((link, _)), version: Some((holder, version)), .. }) = self.state.placed.get(path)
        else {
            return Ok(false);
        };
        let Some(Entry::Linked { layer: layer_name, .. }) = self.plan.entries.get(path) else {
            return Ok(false);
        };
        if self.holder(layer_name).ok() != Some(holder) {
            return Ok(false);
        }
        let layer = self.layer(layer_name)?;
        let _layer_lock = layer.source.history().map(crate::source::History::lock).transpose()?;
        let can_write = layer.source.read(path)?.is_some_and(|there| there.hash() == *version);
        if can_write && !self.is_dry() {
            // A previous hard link can now be at another path. Leave that inode untouched.
            let mut edits = Vec::new();
            if *link == Link::Hardlink {
                edits.push((path.clone(), Edited::Gone));
            }
            edits.push((path.clone(), Edited::Changed(content.clone())));
            layer.source.take(&edits)?;
            if let Some(Placed { version: Some((_, version)), .. }) = self.state.placed.get_mut(path) {
                *version = content.hash();
            }
        }
        Ok(can_write)
    }

    fn save_for_plan(&mut self, path: &RelPath, content: &Content) -> Result<Holder> {
        let (from, edits) = match self.plan.entries.get(path).and_then(Entry::layers) {
            Some((from, edits)) => (Some(from.clone()), edits.clone()),
            // Its layer dropped the file. The edit brings it back.
            None => (None, self.plan.target(path).context("no layer may have it")?.clone()),
        };
        let below = self.plan.below.get(path).and_then(|below| below.first()).cloned();
        let beneath = if from.as_ref() == Some(&edits) { below } else { from };
        let holder = self.holder(&edits)?.clone();
        let (own, own_unreadable) = match self.layer(&edits)?.source.read(path) {
            Ok(own) => (own, false),
            Err(error) => {
                self.problems.insert(path.to_string(), format!("{error:#}"));
                (None, true)
            }
        };
        let beneath_content = match &beneath {
            Some(layer) => self.version(layer, path).ok().flatten(),
            None => None,
        };
        let content = if self.has_custom_mode(path)
            && let Content::File { bytes, private, .. } = content
        {
            let executable = match (own.as_ref(), beneath_content.as_ref()) {
                (Some(Content::File { executable, .. }), _) | (_, Some(Content::File { executable, .. })) => {
                    *executable
                }
                _ => false,
            };
            std::borrow::Cow::Owned(Content::File { bytes: bytes.clone(), executable, private: *private })
        } else {
            std::borrow::Cow::Borrowed(content)
        };
        let content = content.as_ref();
        let is_beneath = !self.layer(&edits)?.has_upstream && beneath_content.as_ref() == Some(content);
        if !own_unreadable && own.as_ref() == Some(content) {
            self.state.forget(&holder, path)
        } else if is_beneath {
            self.take_out(&edits, path)
        } else if self.write_behind_link(path, content)? {
            Ok(())
        } else {
            if let Some(lower) = beneath
                && let Some(lower_content) = beneath_content
            {
                let commit = self
                    .layer(&lower)?
                    .source
                    .history()
                    .map(crate::source::History::head_commit)
                    .transpose()?
                    .flatten();
                let entry = self.state.override_bases.entry(edits.clone()).or_default();
                if self.state.override_clashes.remove(path).is_some() || !entry.contains_key(path) {
                    entry.insert(path.clone(), OverrideBase { below: lower, commit, hash: lower_content.hash() });
                }
            }
            let placed = self.state.placed.get(path).map(|placed| placed.version.clone());
            let own_hash = own.as_ref().map(Content::hash);
            let in_merge =
                self.layer(&edits)?.source.history().is_some_and(|h| h.in_merge_or_rebase().unwrap_or(false));
            let base = if own_unreadable {
                let hash = match self.state.edit(&holder, path) {
                    Some(Edit::Changed { base } | Edit::Gone { base }) => base.clone(),
                    None => placed.flatten().and_then(|(from, version)| (from == holder).then_some(version)),
                };
                Base { hash, content: None }
            } else if in_merge {
                // Resolving an open git merge/rebase starts from the layer's current HEAD, not a pre-push version.
                Base::of(own)
            } else {
                match placed {
                    // The file was here before the layer's version ever was.
                    None => {
                        if let Some(own) = &own {
                            let kept = self.state.set_aside(&holder, path, own)?;
                            let kept = self.files.relative(&kept);
                            eprintln!(
                                "{path}: was here before and is kept. The version of {edits} is in {}",
                                kept.display()
                            );
                        }
                        Base::of(own)
                    }
                    Some(Some((from, version))) if from == holder && Some(&version) == own_hash.as_ref() => {
                        Base::of(own)
                    }
                    Some(Some((from, version))) if from == holder => Base { hash: Some(version), content: None },
                    // It started from a version of another layer. One that is here now was not seen.
                    Some(_) => Base::default(),
                }
            };
            self.state.save(&holder, path, content, base)
        }?;
        Ok(holder)
    }

    /// Makes a layer have nothing at a path from the next push on, unless it has another version by then than the one
    /// that was shown here.
    pub fn take_out(&mut self, name: &LayerName, path: &RelPath) -> Result<()> {
        let holder = self.holder(name)?.clone();
        self.state.override_clashes.remove(path);
        if let Some(bases) = self.state.override_bases.get_mut(name) {
            bases.remove(path);
        }
        if let Ok(None) = self.layer(name)?.source.read(path) {
            return self.state.forget(&holder, path);
        }
        // Another layer's version says nothing about what was seen in this one.
        let base = match self.state.edit(&holder, path) {
            Some(Edit::Changed { base } | Edit::Gone { base }) => base.clone(),
            None => self
                .state
                .placed
                .get(path)
                .and_then(|p| p.version.as_ref())
                .filter(|(from, _)| *from == holder)
                .map(|(_, version)| version.clone()),
        };
        self.state.take_out(&holder, path, base)
    }

    fn see(&mut self, path: &RelPath, content: &Content, edits: Holder) {
        let version = self.state.placed.remove(path).and_then(|placed| placed.version);
        let custom_mode = self.has_custom_mode(path);
        let hash = if custom_mode { content.bytes_hash() } else { content.hash() };
        let placed = Placed { hash, version, edits: Some(edits), link: None, writing: false, custom_mode };
        self.state.placed.insert(path.clone(), placed);
    }

    /// Whether the settings in the project folder were in effect before they were edited there. If they were not, the
    /// user may not have seen what else is in them.
    fn shows_accepted(&self, path: &RelPath) -> Result<bool> {
        let Some(top) = self.config.order.last() else { return Ok(false) };
        let accepted = self.places.accepted_text(Some(top))?;
        let accepted_content = Content::text(&accepted);
        let top_holder = self.holder(top)?;
        let Ok(source) = self.layer(top)?.source.read(path) else { return Ok(false) };
        match self.state.edit(top_holder, path) {
            Some(Edit::Changed { base }) => {
                let placed_matches =
                    self.state.placed.get(path).is_some_and(|placed| placed.hash == accepted_content.hash());
                let saved_matches = self.state.edited(top_holder, path)? == Some(Edited::Changed(accepted_content));
                let source_unchanged = source.as_ref().map(Content::hash) == *base;
                Ok(placed_matches && saved_matches && source_unchanged)
            }
            Some(Edit::Gone { .. }) => Ok(false),
            None => {
                let placed_matches = match self.state.placed.get(path) {
                    Some(placed) => placed.hash == accepted_content.hash(),
                    None => accepted.is_empty() && self.settings_of(top)?.is_empty(),
                };
                let source_matches = match source {
                    Some(content) => content == accepted_content,
                    None => accepted.is_empty(),
                };
                Ok(placed_matches && source_matches)
            }
        }
    }

    fn accept_edit(&mut self) -> Result<bool> {
        let top = self.config.order.last().context("there is no layer")?.clone();
        let accepted = self.settings_of(&top).and_then(|text| self.places.accept(Some(&top), &text));
        if let Err(error) = &accepted {
            self.problems.insert(CONFIG.to_owned(), format!("{error:#}"));
        }
        Ok(accepted.is_ok())
    }

    fn top_in_merge_or_rebase(&self) -> Result<bool> {
        let Some(top) = self.config.order.last() else { return Ok(false) };
        let Some(history) = self.layer(top)?.source.history() else { return Ok(false) };
        history.in_merge_or_rebase()
    }

    /// A provider's tree stays one output until it is removed, even if a layer now covers its files.
    fn in_provider_tree(&self, path: &RelPath, retiring: &mut BTreeSet<RelPath>) -> Result<bool> {
        for folder in path.folders() {
            if let Some(placed) = self.state.placed.get(&folder)
                && placed.hash.starts_with("dir:")
            {
                if retiring.insert(folder.clone())
                    && self.path_fingerprint(&folder)?.is_some_and(|hash| hash != placed.hash)
                {
                    bail!("{folder} contains local edits. Move it aside or run folay rm --keep {folder} first");
                }
                return Ok(true);
            }
        }
        Ok(false)
    }

    /// Files in the folders of the overlay that no layer has. A file its layer dropped is not new.
    fn save_new_files(&mut self, retiring: &mut BTreeSet<RelPath>) -> Result<bool> {
        let open: Vec<_> = self.plan.rules.open().map(Pattern::pathspec).collect();
        let (mut files, repositories) = self.project.untracked(&self.git, &open)?;
        self.working_files(&mut files)?;
        self.skipped = repositories;
        let mut changed = false;
        for path in files {
            if self.blocked.contains(&path)
                || self.plan.entries.contains_key(&path)
                || self.state.placed.get(&path).is_some_and(|placed| self.is_ours(&path, placed))
            {
                continue;
            }
            // A layer default can change before the first scan of a newly created file.
            let target = if !self.plan.parked_path(&path)
                && matches!(Root::find(&self.state.roots, &path), Some((_, Root::Directory)))
            {
                self.plan.target(&path)
            } else {
                self.plan.edits_for_new(&path)
            };
            let Some(name) = target.cloned() else { continue };
            if self.in_provider_tree(&path, retiring)? {
                continue;
            }
            let content = match self.found(&path) {
                Ok(Some(content)) => content,
                Ok(None) => continue,
                Err(error) => {
                    self.problems.insert(path.to_string(), format!("{error:#}"));
                    self.blocked.insert(path);
                    continue;
                }
            };
            if let Content::Link(target) = &content
                && !self.link_stays_inside(&path, target)
            {
                self.problems.insert(path.to_string(), "symlink points outside the project or into .git".to_owned());
                continue;
            }
            let own = match self.layer(&name)?.source.read(&path) {
                Ok(own) => Base::of(own),
                Err(error) => {
                    self.problems.insert(path.to_string(), format!("{error:#}"));
                    Base::default()
                }
            };
            let holder = self.holder(&name)?.clone();
            // Written again after a removal: it takes the place of the version that was removed, and of no other.
            let was_removed = matches!(self.state.edit(&holder, &path), Some(Edit::Gone { base }) if *base == own.hash);
            self.state.save(&holder, &path, &content, if was_removed { own } else { Base::default() })?;
            self.see(&path, &content, holder);
            changed = true;
        }
        Ok(changed)
    }

    /// Ends edits that their layer has now, and moves those whose layer may no longer have the path to the one that may.
    /// If none may, the file is an ordinary one from now on.
    pub fn rehome_edits(&mut self) -> Result<()> {
        let mut changed = false;
        for name in self.config.order.clone() {
            let holder = self.holder(&name)?.clone();
            for path in self.state.edits(&holder).map(|(path, _)| path.clone()).collect::<Vec<_>>() {
                if self.plan.parked_path(&path) {
                    continue;
                }
                let Some(edited) = self.state.edited(&holder, &path)? else { continue };
                let layer = self.layer(&name)?;
                let now = match layer.source.read(&path) {
                    Ok(now) => now.map_or(Edited::Gone, Edited::Changed),
                    Err(error) => {
                        self.problems.insert(path.to_string(), format!("{error:#}"));
                        continue;
                    }
                };
                if layer.problem.is_none() && edited == now {
                    self.state.forget(&holder, &path)?;
                    changed = true;
                    continue;
                }
                let stays =
                    path.as_str() == CONFIG || self.plan.left.contains(&path) || self.plan.may_have(&name, &path);
                let Edited::Changed(content) = edited else { continue };
                if stays {
                    continue;
                }
                changed = true;
                let is_generated = self.plan.is_generated(&path);
                if let Some(target) = self.plan.target(&path).cloned() {
                    let target = self.holder(&target)?.clone();
                    if matches!(self.state.edit(&target, &path), Some(Edit::Changed { .. })) {
                        self.give_way(&name, &path)?;
                    } else {
                        self.state.save(&target, &path, &content, Base::default())?;
                        self.state.forget(&holder, &path)?;
                    }
                } else if !is_generated
                    && !self.state.replaced().contains(&path)
                    && self.disk(&path).read(&path)?.as_ref() == Some(&content)
                {
                    self.state.forget(&holder, &path)?;
                    self.state.placed.remove(&path);
                } else {
                    self.give_way(&name, &path)?;
                }
            }
        }
        if changed { self.resolve() } else { Ok(()) }
    }

    /// Ends an edit in favour of the layer's version.
    fn give_way(&mut self, name: &LayerName, path: &RelPath) -> Result<()> {
        let holder = self.holder(name)?.clone();
        if let Some(Edited::Changed(content)) = self.state.edited(&holder, path)? {
            let kept = self.state.set_aside(&holder, path, &content)?;
            eprintln!("{path}: your edit gave way and is kept in {}", self.files.relative(&kept).display());
        }
        self.state.forget(&holder, path)
    }

    /// Brings edits together with versions that came into their layer since they were made.
    pub fn reconcile(&mut self, name: &LayerName) -> Result<()> {
        let holder = self.holder(name)?.clone();
        let edits: Vec<_> = self.state.edits(&holder).map(|(path, edit)| (path.clone(), edit.clone())).collect();
        for (path, edit) in edits {
            if self.plan.parked_path(&path) {
                continue;
            }
            let now = match self.layer(name)?.source.read(&path) {
                Ok(now) => now,
                Err(error) => {
                    if error.downcast_ref::<files::EscapingLink>().is_none() {
                        self.problems.insert(path.to_string(), format!("{error:#}"));
                    }
                    continue;
                }
            };
            let (Edit::Changed { base } | Edit::Gone { base }) = edit;
            let hash = now.as_ref().map(Content::hash);
            if hash == base || self.plan.left.contains(&path) || self.layer(name)?.problem.is_some() {
                continue;
            }
            match (self.state.edited(&holder, &path)?, now) {
                (None, _) => {}
                (Some(Edited::Gone), None) => self.state.forget(&holder, &path)?,
                (Some(Edited::Changed(_)), None) => self.state.start(&holder, &path, Base::default())?,
                (Some(Edited::Changed(edited)), Some(now)) if edited == now => self.state.forget(&holder, &path)?,
                (Some(edited), Some(now)) => match (self.conflict(name, &path)?, edited) {
                    (Conflict::Mine, Edited::Changed(_)) => self.state.start(&holder, &path, Base::of(Some(now)))?,
                    (Conflict::Mine, Edited::Gone) => self.state.take_out(&holder, &path, hash)?,
                    (Conflict::Theirs, Edited::Changed(_)) => self.give_way(name, &path)?,
                    (_, Edited::Gone) => {
                        eprintln!("{path}: stays in {name}, where it changed since you removed it");
                        self.state.forget(&holder, &path)?;
                    }
                    (Conflict::Merge | Conflict::Rebase, Edited::Changed(edited)) => {
                        self.merge(name, &path, &edited, now)?;
                    }
                },
            }
        }
        self.resolve()
    }

    fn merge(&mut self, name: &LayerName, path: &RelPath, edited: &Content, now: Content) -> Result<()> {
        let holder = self.holder(name)?.clone();
        let base = self.state.base(&holder, path)?;
        match self.merged(name, edited, base.as_ref(), &now) {
            Ok(merged) => {
                if is_marked(&merged) {
                    self.problems.insert(path.to_string(), clash_text(name));
                }
                self.state.save(&holder, path, &merged, Base::default())?;
                self.state.start(&holder, path, Base::of(Some(now)))
            }
            Err(_) => {
                let key = crate::config::rule_key(&Pattern::naming(path));
                let decide =
                    format!("changed here and in {name}. Take a side with: folay config '{key}.conflict' mine");
                self.problems.insert(path.to_string(), format!("{decide} (or theirs)"));
                Ok(())
            }
        }
    }

    /// The edit with the changes of the layer's version, as git merges them.
    fn merged(&self, name: &LayerName, edited: &Content, base: Option<&Content>, now: &Content) -> Result<Content> {
        let folder = tempfile::tempdir()?;
        let mut names = Vec::new();
        for (part, content) in [("edited", Some(edited)), ("base", base), ("now", Some(now))] {
            let bytes = match content {
                Some(Content::File { bytes, .. }) => bytes.as_slice(),
                None => &[],
                Some(Content::Link(_)) => bail!("a link cannot be merged"),
            };
            fs::write(folder.path().join(part), bytes)?;
            names.push(part);
        }
        let labels = ["-L", MARK, "-L", "before", "-L", name.as_str()];
        let args = [&["merge-file", "-p"], labels.as_slice(), &names].concat();
        let output = self.git.try_run(&crate::git::Repo::at(folder.path()), &args)?;
        // The exit code is the number of clashes, and above that an error, for example for files that are not text.
        if output.status.code().is_none_or(|code| code > 127) {
            bail!("{}", String::from_utf8_lossy(&output.stderr));
        }
        let Content::File { executable, private, .. } = *edited else { bail!("a link cannot be merged") };
        Ok(Content::File { bytes: output.stdout, executable, private })
    }

    /// Git merged a layer in place with the files in the project. Edits go on from the version it merged.
    pub fn follow_merge(&mut self, name: &LayerName) -> Result<()> {
        if !matches!(self.layer(name)?.repository(), Some((_, None))) {
            return Ok(());
        }
        let merging = self.layer(name)?.source.clone();
        self.reopen(name);
        let holder = self.holder(name)?.clone();
        for path in self.state.edits(&holder).map(|(path, _)| path.clone()).collect::<Vec<_>>() {
            let is_changed = matches!(self.state.edit(&holder, &path), Some(Edit::Changed { .. }));
            if is_changed
                && merging.supplied(&path)
                && !self.plan.left.contains(&path)
                && let Ok(now) = self.layer(name)?.source.read(&path)
            {
                self.state.start(&holder, &path, Base::of(now))?;
            }
        }
        // Keep `placed.version` aligned with HEAD after push/pull commits so resolving a clash does not use a stale base.
        let placed_paths: Vec<RelPath> = self
            .state
            .placed
            .iter()
            .filter(|(_, placed)| placed.version.as_ref().is_some_and(|(from, _)| *from == holder))
            .map(|(path, _)| path.clone())
            .collect();
        for path in placed_paths {
            if let Ok(Some(now)) = self.layer(name)?.source.read(&path)
                && let Some(placed) = self.state.placed.get_mut(&path)
            {
                placed.version = Some((holder.clone(), now.hash()));
            }
        }
        // Git never saw the edits hidden by a different layer. Merge those from their original base.
        self.reconcile(name)
    }

    /// Builds `Folay-Base: <path> <lower> <commit-or-hash>` trailers for overrides being committed to `name`.
    pub fn override_trailers(&self, name: &LayerName, paths: &[RelPath]) -> Vec<String> {
        let Some(bases) = self.state.override_bases.get(name) else { return Vec::new() };
        let mut trailers = Vec::new();
        for path in paths {
            if let Some(base) = bases.get(path) {
                let reference = match &base.commit {
                    Some(commit) => commit.clone(),
                    None => format!("hash:{}", base.hash),
                };
                trailers.push(format!("Folay-Base: {path} {} {reference}", base.below));
            }
        }
        trailers
    }

    /// Merges changes from a lower git layer into overrides in an upper git layer, using the recorded base commit.
    /// If they clash, the user's version stays and `status` reports it.
    pub fn merge_overrides(&mut self) -> Result<()> {
        let overrides: Vec<(RelPath, LayerName, LayerName)> = self
            .plan
            .below
            .iter()
            .filter_map(|(path, below)| {
                let (top, _) = self.plan.entries.get(path)?.layers()?;
                Some((path.clone(), top.clone(), below.first()?.clone()))
            })
            .collect();
        let mut head_commits: BTreeMap<LayerName, Option<String>> = BTreeMap::new();
        let mut pending = Vec::new();
        let mut batches: BTreeMap<(LayerName, String), BTreeSet<RelPath>> = BTreeMap::new();
        for (path, top, lower) in overrides {
            let (top_has_git, lower_has_git) = (
                self.layer(&top).is_ok_and(|l| l.problem.is_none() && l.source.history().is_some()),
                self.layer(&lower).is_ok_and(|l| l.problem.is_none() && l.source.history().is_some()),
            );
            if !top_has_git || !lower_has_git {
                continue;
            }
            let Some(base_commit) = self.recorded_override_commit(&top, &path, &lower)? else {
                continue;
            };
            let now_commit = if let Some(cached) = head_commits.get(&lower) {
                cached.clone()
            } else {
                let commit = self.layer(&lower)?.source.history().and_then(|h| h.head_commit().ok().flatten());
                head_commits.insert(lower.clone(), commit.clone());
                commit
            };
            let Some(now_commit) = now_commit else {
                continue;
            };
            if base_commit == now_commit {
                self.state.override_clashes.remove(&path);
                continue;
            }
            batches.entry((lower.clone(), base_commit.clone())).or_default().insert(path.clone());
            batches.entry((lower.clone(), now_commit.clone())).or_default().insert(path.clone());
            pending.push((path, top, lower, base_commit, now_commit));
        }
        let mut trees: BTreeMap<(LayerName, String), BTreeMap<RelPath, Content>> = BTreeMap::new();
        for ((lower, commit), paths) in batches {
            let paths: Vec<RelPath> = paths.into_iter().collect();
            if let Some(history) = self.layer(&lower)?.source.history()
                && let Ok(map) = history.read_tree_at(&commit, &paths)
            {
                trees.insert((lower, commit), map);
            }
        }
        let mut changed = false;
        for (path, top, lower, base_commit, now_commit) in pending {
            let Some(base_content) = trees.get(&(lower.clone(), base_commit)).and_then(|m| m.get(&path)) else {
                continue;
            };
            let Some(now_content) = trees.get(&(lower.clone(), now_commit.clone())).and_then(|m| m.get(&path)) else {
                continue;
            };
            if base_content == now_content {
                self.state.override_bases.entry(top).or_default().insert(
                    path.clone(),
                    OverrideBase { below: lower, commit: Some(now_commit), hash: now_content.hash() },
                );
                self.state.override_clashes.remove(&path);
                continue;
            }
            let ours = match self.version(&top, &path) {
                Ok(Some(ours)) => ours,
                Ok(None) => continue,
                Err(error) => {
                    self.problems.insert(path.to_string(), format!("{error:#}"));
                    continue;
                }
            };
            match self.merged(&lower, &ours, Some(base_content), now_content) {
                Ok(merged) if !is_marked(&merged) => {
                    if merged == *now_content && !self.layer(&top)?.has_upstream {
                        self.take_out(&top, &path)?;
                    } else {
                        let holder = self.holder(&top)?.clone();
                        let own = self.layer(&top)?.source.read(&path).ok().flatten();
                        self.state.save(&holder, &path, &merged, Base::of(own))?;
                        self.state.override_bases.entry(top).or_default().insert(
                            path.clone(),
                            OverrideBase { below: lower, commit: Some(now_commit), hash: now_content.hash() },
                        );
                    }
                    self.state.override_clashes.remove(&path);
                    changed = true;
                }
                _ => {
                    // Keep the user's version untouched and report the clash in `status`.
                    self.state.override_clashes.insert(path, lower);
                }
            }
        }
        if changed {
            self.resolve()?;
        }
        Ok(())
    }

    fn recorded_override_commit(&self, top: &LayerName, path: &RelPath, lower: &LayerName) -> Result<Option<String>> {
        if let Some(base) = self.state.override_bases.get(top).and_then(|m| m.get(path))
            && base.below == *lower
            && let Some(commit) = &base.commit
        {
            return Ok(Some(commit.clone()));
        }
        if let Some(history) = self.layer(top)?.source.history()
            && let Some(reference) = history.override_base_trailer(path, lower)?
            && !reference.starts_with("hash:")
        {
            return Ok(Some(reference));
        }
        Ok(None)
    }

    /// Lower layers whose version of each overridden path changed since the override started, batched per `(layer, commit)`.
    pub fn below_changed_map(&self) -> Result<BTreeMap<RelPath, Vec<LayerName>>> {
        let mut changed: BTreeMap<RelPath, BTreeSet<LayerName>> = BTreeMap::new();
        let mut needs_tree: Vec<(RelPath, LayerName, String, Content)> = Vec::new();
        let mut batches: BTreeMap<(LayerName, String), BTreeSet<RelPath>> = BTreeMap::new();
        for (path, entry) in &self.plan.entries {
            let Some((top, _)) = entry.layers() else { continue };
            let Some(below) = self.plan.below.get(path) else { continue };
            let top_history = self.layer(top)?.source.history();
            for lower in below {
                let Ok(Some(now_content)) = self.version(lower, path) else { continue };
                if let Some(base) = self.state.override_bases.get(top).and_then(|m| m.get(path))
                    && base.below == *lower
                {
                    if base.hash != now_content.hash() {
                        changed.entry(path.clone()).or_default().insert(lower.clone());
                    }
                    continue;
                }
                if let Some(history) = top_history
                    && let Some(reference) = history.override_base_trailer(path, lower)?
                {
                    if let Some(hash) = reference.strip_prefix("hash:") {
                        if hash != now_content.hash() {
                            changed.entry(path.clone()).or_default().insert(lower.clone());
                        }
                    } else {
                        batches.entry((lower.clone(), reference.clone())).or_default().insert(path.clone());
                        needs_tree.push((path.clone(), lower.clone(), reference, now_content));
                    }
                }
            }
        }
        let mut trees: BTreeMap<(LayerName, String), BTreeMap<RelPath, Content>> = BTreeMap::new();
        for ((lower, commit), paths) in batches {
            let paths: Vec<RelPath> = paths.into_iter().collect();
            if let Some(lower_history) = self.layer(&lower)?.source.history()
                && let Ok(map) = lower_history.read_tree_at(&commit, &paths)
            {
                trees.insert((lower, commit), map);
            }
        }
        for (path, lower, commit, now_content) in needs_tree {
            if trees
                .get(&(lower.clone(), commit))
                .and_then(|m| m.get(&path))
                .is_some_and(|base_content| *base_content != now_content)
            {
                changed.entry(path).or_default().insert(lower);
            }
        }
        let mut result = BTreeMap::new();
        for (path, below) in &self.plan.below {
            if let Some(set) = changed.get(path) {
                let ordered: Vec<LayerName> = below.iter().filter(|l| set.contains(*l)).cloned().collect();
                if !ordered.is_empty() {
                    result.insert(path.clone(), ordered);
                }
            }
        }
        Ok(result)
    }

    fn conflict(&self, name: &LayerName, path: &RelPath) -> Result<Conflict> {
        let rule = match self.plan.rules.for_path(path) {
            Some((_, Rule::On(treatment))) => treatment.conflict,
            _ => None,
        };
        Ok(rule.unwrap_or(self.layer(name)?.conflict))
    }
}

/// Whether a file is what was written of another before that was interrupted.
fn is_beginning(content: &Content, of: Option<&Content>) -> bool {
    match (content, of) {
        (Content::File { bytes: beginning, .. }, Some(Content::File { bytes, .. })) => bytes.starts_with(beginning),
        _ => false,
    }
}

const MARK: &str = "edited here";

/// Whether a file has the marks of a clash that nobody resolved.
pub fn is_marked(content: &Content) -> bool {
    let mark = format!("<<<<<<< {MARK}");
    let Content::File { bytes, .. } = content else { return false };
    bytes.split(|byte| *byte == b'\n').any(|line| line.starts_with(mark.as_bytes()))
}

pub fn clash_text(name: &LayerName) -> String {
    format!("changed here and in {name}. Both versions are marked in it. Edit it, and push again")
}
