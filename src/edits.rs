use std::collections::{BTreeMap, BTreeSet};

use anyhow::{Context, Result, bail};

use crate::access::Access;
use crate::config::{self, Conflict, LayerName, Rule};
use crate::files::{self, Content, Hash, Newer, is_beginning};
use crate::path::{Pattern, RelPath};
use crate::plan::{CONFIG, Entry, Link, Root};
use crate::session::Session;
use crate::source::{self, History, Opened, PullMode};
use crate::state::{Base, Edit, Edited, Holder, OverrideBase, Placed};

/// What becomes of an edit when its layer has another version by now.
pub enum Joined {
    /// The layer has all of it, or it gave way.
    Over,
    /// It goes on from the layer's version, in this form.
    On(Edited),
    /// It waits for a decision. With marks at the places in question, unless it is not text.
    Clash(Option<Content>),
}

impl Session {
    /// Finds edits in the project folder and keeps them. Returns whether settings were among them, which are then
    /// in effect.
    pub fn save_edits(&mut self) -> Result<bool> {
        let (mut accepted, mut changed) = (false, false);
        let mut waiting = BTreeMap::new();
        let mut retiring = BTreeSet::new();
        let placed = self.state.placed.keys().filter(|path| self.belongs(path));
        for path in self.plan.entries.keys().chain(placed).cloned().collect::<BTreeSet<_>>() {
            // What folay placed is still an edit when it changes, also where it can place nothing more.
            if self.plan.aliases.contains(&path)
                || self.plan.parked_path(&path)
                || self.is_blocked(&path) && !self.state.placed.contains_key(&path)
                || self.plan.is_generated(&path)
                || self.in_provider_tree(&path, &mut retiring)?
                || self.is_below_leaving(&path)
            {
                continue;
            }
            let full = path.join_to(self.disk(&path).root());
            if full.symlink_metadata().is_ok_and(|m| m.is_dir() && !m.is_symlink()) {
                continue;
            }
            match self.unseen(&path) {
                Ok(None) => changed |= self.undo_linked_override(&path, &mut waiting)?,
                Ok(Some((content, false))) => drop(self.harmless.insert(path, content.hash())),
                Ok(Some((content, true))) => {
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

    /// What the user has at a path. A link into a layer stands for the file it leads to, also if it was moved there.
    pub fn found(&self, path: &RelPath) -> Result<Option<Content>> {
        let content = self.disk(path).read(path)?;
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
        Ok(Some(Content::Link(self.layer_text(path, text))))
    }

    /// Whether the path's `access` policy sets an explicit Unix mode, which controls its executable bit on disk.
    pub(crate) fn has_custom_mode(&self, path: &RelPath) -> bool {
        self.plan.replaces.contains(path)
            || matches!(self.plan.entries.get(path).map(Entry::access), Some(Access::Custom(spec)) if spec.mode.is_some())
    }

    /// What is at a path, if the record says something else, and whether that is an edit.
    pub fn unseen(&self, path: &RelPath) -> Result<Option<(Content, bool)>> {
        let placed = self.state.placed.get(path);
        if placed.is_some_and(|placed| self.is_ours(path, placed)) {
            return Ok(None);
        }
        let Some(content) = self.found(path)? else { return Ok(None) };
        let shown = self.shown(path)?;
        let is_interrupted = match placed.filter(|placed| placed.writing) {
            Some(placed) => {
                is_beginning(&content, shown.as_ref()) || is_beginning(&content, self.placing(path, placed)?.as_ref())
            }
            None => false,
        };
        let ignore_exec = self.has_custom_mode(path) || placed.is_some_and(|placed| placed.custom_mode);
        let matches_shown = match (&content, &shown) {
            (Content::Link(_), Some(expected @ Content::Link(_))) => {
                self.as_placed(path, content.clone()).ok() == self.as_placed(path, expected.clone()).ok()
            }
            _ if ignore_exec => shown.as_ref().is_some_and(|s| s.bytes_hash() == content.bytes_hash()),
            _ => shown.as_ref() == Some(&content),
        };
        if is_interrupted || matches_shown && self.former_destination(path)?.is_none() {
            return Ok(Some((content, false)));
        }
        if let Content::File { bytes, .. } = &content
            && self.plan.replaces.contains(path)
            && *bytes == self.project.version(&self.git, path)?
        {
            // Git put its version there.
            return Ok(Some((content, false)));
        }
        Ok(Some((content, true)))
    }

    /// The version that a run which was cut short was putting there. Its layer can have a newer one by now.
    fn placing(&self, path: &RelPath, placed: &Placed) -> Result<Option<Content>> {
        let Some((holder, hash)) = &placed.version else { return Ok(None) };
        let layer = self.layers().find(|layer| layer.holder == *holder);
        layer.and_then(|layer| layer.source.history()).map_or(Ok(None), |history| history.version_with(path, hash))
    }

    /// A switch can change where an edit goes. The new branch having the same bytes says nothing about the old one.
    fn former_destination(&self, path: &RelPath) -> Result<Option<(&Placed, &Holder)>> {
        if let Some(placed) = self.state.placed.get(path)
            && let Some(holder) = &placed.edits
            && let Some(name) = self.config.order.iter().find(|name| holder.is_of(name))
            && self.holder(name)? != holder
        {
            return Ok(Some((placed, holder)));
        }
        Ok(None)
    }

    fn save_edit(&mut self, path: &RelPath, content: &Content) -> Result<()> {
        self.ensure_own(path, content)?;
        let edits = if let Some((placed, holder)) = self.former_destination(path)? {
            let hash = placed.version.as_ref().filter(|(from, _)| from == holder).map(|(_, hash)| hash.clone());
            let holder = holder.clone();
            self.state.save(&holder, path, content, Base { hash, content: None })?;
            holder
        } else if let Some(whole) = self.with_news(path, content)? {
            let edits = self.save_for_plan(path, &whole)?;
            self.see(path, content, edits);
            return self.state.keep_base(content);
        } else {
            self.save_for_plan(path, content)?
        };
        self.see(path, content, edits);
        Ok(())
    }

    /// The project can still show an edit as it was before news were merged into it. Another edit on top of that lacks
    /// the news. Returns it with them, or starts it anew if they do not go together.
    fn with_news(&mut self, path: &RelPath, content: &Content) -> Result<Option<Content>> {
        let Some((_, edits)) = self.plan.entries.get(path).and_then(Entry::layers) else { return Ok(None) };
        let holder = self.holder(edits)?.clone();
        let Some(placed) = self.state.placed.get(path) else { return Ok(None) };
        let shown = placed.hash.clone();
        let merged = match self.state.edited(&holder, path)? {
            Some(Edited::Changed(merged)) if merged.hash() != shown && merged.bytes_hash() != shown => merged,
            _ => return Ok(None),
        };
        let before = self.state.base(&shown)?;
        let both = before.and_then(|before| self.git.merge_file(content, Some(&before), &merged, "", None).ok());
        let both = both.filter(|both| !is_marked(both));
        if both.is_none() {
            let now = self.layer(edits)?.source.read(path).ok().flatten().as_ref().map(Content::hash);
            if !matches!(self.state.edit(&holder, path), Some(Edit::Changed { base }) if *base == now) {
                // Another remote has it, and nobody saw it here yet.
                self.keep_aside(&holder, path, &merged)?;
            }
            self.state.forget(&holder, path)?;
        }
        Ok(both)
    }

    /// Lets an edit go on from another version, with other content if there is one. What the project shows until then is
    /// kept, since the next edit is made on top of it.
    fn go_on(
        &mut self,
        holder: &Holder,
        path: &RelPath,
        content: Option<&Content>,
        now: Option<Content>,
    ) -> Result<()> {
        if let Some(Edited::Changed(before)) = self.state.edited(holder, path)? {
            self.state.keep_base(&before)?;
        }
        if let Some(content) = content {
            self.state.save(holder, path, content, Base::default())?;
        }
        self.state.start(holder, path, Base::of(now))
    }

    /// Ends an edit that its layer has now.
    pub fn end_edit(&mut self, holder: &Holder, path: &RelPath, edited: &Edited) -> Result<()> {
        let (Edited::Changed(content), Some(placed)) = (edited, self.state.placed.get_mut(path)) else {
            return self.state.forget(holder, path);
        };
        if placed.edits.as_ref() != Some(holder) || placed.link.is_some() {
            return self.state.forget(holder, path);
        }
        let is_shown = placed.hash == if placed.custom_mode { content.bytes_hash() } else { content.hash() };
        if is_shown || !placed.custom_mode {
            placed.version = Some((holder.clone(), if is_shown { content.hash() } else { placed.hash.clone() }));
        }
        self.state.forget(holder, path)?;
        if is_shown { self.state.keep_base(content) } else { Ok(()) }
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
        // Kept as an edit instead if somebody else works in the layer now.
        let layer_lock = layer.source.history().map(History::try_lock).transpose()?;
        if matches!(layer_lock, Some(None)) {
            return Ok(false);
        }
        let mut there = layer.source.read(path)?;
        if self.is_dry() || there.as_ref().is_none_or(|there| there.hash() != *version) {
            return Ok(false);
        }
        let (name, holder, edited) = (layer_name.clone(), holder.clone(), Edited::Changed(content.clone()));
        if *link == Link::Hardlink {
            // A previous hard link can now be at another path. Leave that inode untouched.
            if !self.give(&name, &[(path.clone(), Edited::Gone)])?.is_empty() {
                return Ok(false);
            }
            there = None;
        }
        self.state.save(&holder, path, content, Base::of(there))?;
        self.see(path, content, holder);
        if !self.give(&name, &[(path.clone(), edited.clone())])?.is_empty() {
            return Ok(false);
        }
        self.end_edit(&self.holder(&name)?.clone(), path, &edited)?;
        Ok(true)
    }

    /// Writes edits into the files of their layer, in the place of the versions they started from. The record knows them
    /// by then, and a run that is cut short does not take them for the work of others.
    pub fn give(&mut self, name: &LayerName, edits: &source::Edits) -> Result<source::Failed> {
        let layer = self.layer(name)?;
        let (holder, source) = (layer.holder.clone(), layer.source.clone());
        let started_from = |(path, _): &(RelPath, _)| match self.state.edit(&holder, path) {
            Some(Edit::Changed { base } | Edit::Gone { base }) if !self.plan.left.contains(path) => Ok(base.clone()),
            _ => Ok(source.read(path)?.as_ref().map(Content::hash)),
        };
        let seen = edits.iter().map(started_from).collect::<Result<Vec<_>>>()?;
        if source.history().is_none() || source.root().is_none() {
            for (path, edited) in edits {
                if let Edited::Changed(content) = edited {
                    self.state.give(&holder, path, content.hash());
                }
            }
        }
        self.state.store()?;
        source.take(edits, &seen)
    }

    /// Where writing an edit into its layer was cut short, the edit goes on from the beginning of itself that is there.
    pub fn resume_giving(&mut self) -> Result<()> {
        for (holder, given) in self.state.giving.clone() {
            let is_open = |layer: &&Opened| layer.holder == holder && layer.problem.is_none();
            let Some(source) = self.layers().find(is_open).map(|layer| layer.source.clone()) else { continue };
            for path in given.into_keys().filter(|_| source.history().is_none()) {
                if let Some(Edited::Changed(edited)) = self.state.edited(&holder, &path)?
                    && let Some(now) = source.read(&path)?
                    && is_beginning(&now, Some(&edited))
                {
                    self.state.start(&holder, &path, Base::of(Some(now)))?;
                }
            }
        }
        Ok(())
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
                let commit = self.layer(&lower)?.source.history().map(History::override_head).transpose()?.flatten();
                let had_clash = self.state.override_clashes.remove(path).is_some();
                let entry = self.state.override_bases.entry(edits.clone()).or_default();
                if had_clash || !entry.contains_key(path) {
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
                    Some(Some((from, version)))
                        if from == holder
                            && (Some(&version) == own_hash.as_ref()
                                || self.went_through_link(&edits, path, &version, own.as_ref())?) =>
                    {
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

    /// Whether a source has another version than the one that was linked because somebody saved through the link. What
    /// folay changed there itself is noted, and what git brings is committed.
    fn went_through_link(
        &self,
        name: &LayerName,
        path: &RelPath,
        version: &Hash,
        own: Option<&Content>,
    ) -> Result<bool> {
        let Some(Placed { link: Some((_, target)), hash, link_id, .. }) = self.state.placed.get(path) else {
            return Ok(false);
        };
        if hash != version {
            return Ok(false);
        }
        let Some(history) = self.layer(name)?.source.history() else { return Ok(true) };
        // Another project can merge commits into this checkout. It replaces the source file while
        // a local write through the link keeps it, even if both changes produce uncommitted text.
        if history.kind == source::Kind::Checkout
            && let Some(id) = link_id
        {
            return Ok(crate::session::link_id(&self.project.root.join(target)).ok().as_ref() == Some(id));
        }
        Ok(history.committed(&BTreeSet::from([path.clone()]))?.get(path) != own)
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

    /// Puts a file of the project's own in the place of a link into a layer, unless the user did.
    pub fn cut_link(&mut self, path: &RelPath, content: &Content, holder: &Holder) -> Result<()> {
        let Some(Placed { link: Some((link, target)), version: Some((from, _)), .. }) = self.state.placed.get(path)
        else {
            return Ok(());
        };
        if from != holder {
            return Ok(());
        }
        match self.files.swap(path, Some(content), || Ok(self.files.shows(path, *link, target))) {
            Ok(()) => self.see(path, content, holder.clone()),
            Err(error) if error.is::<Newer>() => {}
            Err(error) => return Err(error),
        }
        Ok(())
    }

    fn see(&mut self, path: &RelPath, content: &Content, edits: Holder) {
        let version = self.state.placed.remove(path).and_then(|placed| placed.version);
        let custom_mode = self.has_custom_mode(path);
        let hash = if custom_mode { content.bytes_hash() } else { content.hash() };
        let placed =
            Placed { hash, version, edits: Some(edits), link: None, link_id: None, writing: false, custom_mode };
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
                && placed.hash.is_folder()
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
        let (mut files, mut skipped) = self.project.untracked(&self.git, &open)?;
        let unknown = self.working_files(&mut files, &mut skipped)?;
        self.skipped = skipped;
        let mut previous = BTreeMap::new();
        for path in &unknown {
            let Some(name) = self.plan.target(path).cloned() else { continue };
            // The layer can have a link where the folder of this file is now. Once that is gone, git can say.
            self.replace_misfits(&self.holder(&name)?.clone(), path, &mut previous)?;
            let problem = format!("git cannot say yet whether {name} ignores it. It waits, and other files go on");
            self.problems.insert(path.to_string(), problem);
        }
        if !unknown.is_empty() {
            self.resolve()?;
        }
        let mut changed = false;
        for path in files {
            if self.is_blocked(&path)
                || self.plan.aliases.contains(&path)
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
            self.ensure_own(&path, &content)?;
            let own = match self.layer(&name)?.source.read(&path) {
                Ok(own) => Base::of(own),
                Err(error) => {
                    self.problems.insert(path.to_string(), format!("{error:#}"));
                    Base::default()
                }
            };
            let holder = self.holder(&name)?.clone();
            self.replace_misfits(&holder, &path, &mut previous)?;
            // Written again after a removal: it takes the place of the version that was removed, and of no other.
            let was_removed = matches!(self.state.edit(&holder, &path), Some(Edit::Gone { base }) if *base == own.hash);
            self.state.save(&holder, &path, &content, if was_removed { own } else { Base::default() })?;
            self.see(&path, &content, holder);
            changed = true;
        }
        Ok(changed)
    }

    /// A folder where a file was removes it, and so does a file where a folder was. That holds for the version that was
    /// seen here. The children of a new folder all replace the same old file, just once.
    fn replace_misfits(
        &mut self,
        holder: &Holder,
        new: &RelPath,
        previous: &mut BTreeMap<Holder, BTreeSet<RelPath>>,
    ) -> Result<()> {
        let known = previous.entry(holder.clone()).or_insert_with(|| {
            let edited = self.state.edits(holder).filter(|(_, edit)| matches!(edit, Edit::Changed { .. }));
            self.state.placed.keys().chain(edited.map(|(path, _)| path)).cloned().collect()
        });
        for old in &new.misfits(known).cloned().collect::<Vec<_>>() {
            known.remove(old);
            if let Some(Edited::Changed(content)) = self.state.edited(holder, old)? {
                self.keep_aside(holder, old, &content)?;
            }
            match self.state.placed.get(old).and_then(|placed| placed.version.clone()) {
                Some((from, version)) if from == *holder => self.state.take_out(holder, old, Some(version))?,
                _ => self.state.forget(holder, old)?,
            }
        }
        Ok(())
    }

    /// What the layer has where an edit is a file and it has a folder, or the reverse. Nobody here has seen it.
    fn misfits(&self, name: &LayerName, path: &RelPath) -> Result<Vec<RelPath>> {
        let layer = self.layer(name)?;
        let stays = |path: &&RelPath| !matches!(self.state.edit(&layer.holder, path), Some(Edit::Gone { .. }));
        Ok(path.misfits(&layer.files).filter(stays).cloned().collect())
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
                    self.end_edit(&holder, &path, &edited)?;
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
            self.keep_aside(&holder, path, &content)?;
        }
        self.state.forget(&holder, path)
    }

    fn keep_aside(&mut self, holder: &Holder, path: &RelPath, content: &Content) -> Result<()> {
        let kept = self.state.set_aside(holder, path, content)?;
        eprintln!("{path}: your edit gave way and is kept in {}", self.files.relative(&kept).display());
        Ok(())
    }

    /// Brings edits together with versions that came into their layer since they were made.
    pub fn reconcile(&mut self, name: &LayerName, mode: PullMode) -> Result<()> {
        let holder = self.holder(name)?.clone();
        let edits: Vec<_> = self.state.edits(&holder).map(|(path, edit)| (path.clone(), edit.clone())).collect();
        for (path, edit) in edits {
            if self.plan.parked_path(&path) {
                continue;
            }
            let misfits = if matches!(edit, Edit::Changed { .. }) { self.misfits(name, &path)? } else { Vec::new() };
            if !misfits.is_empty() {
                self.join_misfits(name, &path, misfits)?;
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
            if hash.as_ref().is_some_and(|hash| self.state.gave(&holder, &path, hash)) {
                self.go_on(&holder, &path, None, now)?;
                continue;
            }
            let Some(edited) = self.state.edited(&holder, &path)? else { continue };
            self.problems.remove(path.as_str());
            let base = self.base(name, &path)?;
            self.is_stale = true;
            match self.join(name, &path, &edited, base.as_ref(), now.as_ref())? {
                Joined::Over => self.state.forget(&holder, &path)?,
                Joined::On(Edited::Gone) => self.state.take_out(&holder, &path, hash)?,
                Joined::On(Edited::Changed(content)) => self.go_on(&holder, &path, Some(&content), now)?,
                Joined::Clash(marked) => {
                    let problem = match marked {
                        Some(marked) if mode == PullMode::Manual => {
                            self.go_on(&holder, &path, Some(&marked), now)?;
                            clash_text(name)
                        }
                        Some(_) => format!(
                            "changed here and in {name}. It waits, and other files go on. Merge it with: folay pull {name}"
                        ),
                        None => {
                            let key = config::rule_key(&Pattern::naming(&path));
                            format!(
                                "changed here and in {name}. Take a side with: folay config '{key}.conflict' mine (or theirs)"
                            )
                        }
                    };
                    self.problems.insert(path.to_string(), problem);
                }
            }
        }
        self.resolve()
    }

    /// The same where a file and a folder want one name. Nothing merges them.
    fn join_misfits(&mut self, name: &LayerName, path: &RelPath, misfits: Vec<RelPath>) -> Result<()> {
        let holder = self.holder(name)?.clone();
        match self.conflict(name, path)? {
            Conflict::Theirs => {
                self.is_stale = true;
                self.give_way(name, path)
            }
            Conflict::Mine => {
                self.is_stale = true;
                for old in misfits {
                    if let Some(content) = self.layer(name)?.source.read(&old)? {
                        let kept = self.state.set_aside(&holder, &old, &content)?;
                        eprintln!("{old}: gives way to {path} and is kept in {}", self.files.relative(&kept).display());
                        self.state.take_out(&holder, &old, Some(content.hash()))?;
                    }
                }
                self.state.start(&holder, path, Base::default())
            }
            _ => {
                let problem = format!(
                    "{name} has {} there. It waits, and other files go on. Rename one, or take a side with: folay config \
                     '{}.conflict' mine (or theirs)",
                    misfits.iter().map(RelPath::as_str).collect::<Vec<_>>().join(", "),
                    config::rule_key(&Pattern::naming(path))
                );
                self.problems.insert(path.to_string(), problem);
                Ok(())
            }
        }
    }

    /// What becomes of an edit now that its layer has another version than `base`. A rule for a side decides about what
    /// both changed, and what gives way is kept aside.
    pub fn join(
        &mut self,
        name: &LayerName,
        path: &RelPath,
        edited: &Edited,
        base: Option<&Content>,
        now: Option<&Content>,
    ) -> Result<Joined> {
        let side = self.conflict(name, path)?;
        // A folder has no history to find a common version in.
        let is_git = self.layer(name)?.source.history().is_some();
        let holder = self.holder(name)?.clone();
        let (content, now) = match (edited, now) {
            (Edited::Gone, None) => return Ok(Joined::Over),
            (Edited::Gone, Some(_)) if side == Conflict::Mine => return Ok(Joined::On(Edited::Gone)),
            (Edited::Gone, Some(_)) => {
                eprintln!("{path}: stays in {name}, where it changed since you removed it");
                return Ok(Joined::Over);
            }
            (Edited::Changed(content), None) if is_git && side == Conflict::Theirs => {
                self.keep_aside(&holder, path, content)?;
                return Ok(Joined::Over);
            }
            (Edited::Changed(content), None) => return Ok(Joined::On(Edited::Changed(content.clone()))),
            (Edited::Changed(content), Some(now)) => (content, now),
        };
        if content == now {
            return Ok(Joined::Over);
        }
        let merged = if is_git || !matches!(side, Conflict::Mine | Conflict::Theirs) {
            self.merged(name, path, content, base, now, None).ok()
        } else {
            None
        };
        let decided = match (merged, side) {
            (Some(merged), _) if !is_marked(&merged) => merged,
            (_, Conflict::Mine) if !is_git => content.clone(),
            (_, Conflict::Mine) => {
                self.merged(name, path, content, base, now, Some(side)).unwrap_or_else(|_| content.clone())
            }
            (_, Conflict::Theirs) => {
                self.keep_aside(&holder, path, content)?;
                if is_git {
                    self.merged(name, path, content, base, now, Some(side)).unwrap_or_else(|_| now.clone())
                } else {
                    now.clone()
                }
            }
            (marked, _) => return Ok(Joined::Clash(marked)),
        };
        Ok(if decided == *now { Joined::Over } else { Joined::On(Edited::Changed(decided)) })
    }

    /// The version an edit started from. Where only its hash was noted, the layer's commits still have it.
    fn base(&self, name: &LayerName, path: &RelPath) -> Result<Option<Content>> {
        let layer = self.layer(name)?;
        let Some(Edit::Changed { base: Some(hash) }) = self.state.edit(&layer.holder, path) else { return Ok(None) };
        match (self.state.base(hash)?, layer.source.history()) {
            (None, Some(history)) => history.version_with(path, hash),
            (known, _) => Ok(known),
        }
    }

    /// Whether an edit and the version its layer has by now cannot be joined without a decision.
    pub fn is_clash(&self, name: &LayerName, path: &RelPath) -> Result<bool> {
        let layer = self.layer(name)?;
        let Some(Edited::Changed(edited)) = self.state.edited(&layer.holder, path)? else { return Ok(false) };
        if is_marked(&edited) {
            return Ok(true);
        }
        let Some(Edit::Changed { base }) = self.state.edit(&layer.holder, path) else { return Ok(false) };
        if !self.misfits(name, path)?.is_empty() {
            return Ok(true);
        }
        let Ok(Some(now)) = layer.source.read(path) else { return Ok(false) };
        if *base == Some(now.hash())
            || edited == now
            || matches!(self.conflict(name, path)?, Conflict::Mine | Conflict::Theirs)
        {
            return Ok(false);
        }
        let merged = self.merged(name, path, &edited, self.base(name, path)?.as_ref(), &now, None);
        Ok(merged.map_or(true, |merged| is_marked(&merged)))
    }

    /// The edit with the changes of the layer's version, as git merges them. Settings are merged by key.
    fn merged(
        &self,
        name: &LayerName,
        path: &RelPath,
        edited: &Content,
        base: Option<&Content>,
        now: &Content,
        side: Option<Conflict>,
    ) -> Result<Content> {
        if path.as_str() == CONFIG
            && let (Content::File { executable, private, .. }, Some(ours), Some(theirs)) =
                (edited, edited.as_text(), now.as_text())
            && let Ok(Some(text)) =
                config::joined(ours, base.and_then(Content::as_text).unwrap_or_default(), theirs, side)
        {
            return Ok(Content::File { bytes: text.into_bytes(), executable: *executable, private: *private });
        }
        let side = side.map(|side| if side == Conflict::Mine { "--ours" } else { "--theirs" });
        self.git.merge_file(edited, base, now, name.as_str(), side)
    }

    /// Looks at a layer again after git worked in it. In place, edits that `went` with a commit go on from there, if they
    /// still have the base they had then. `None` stands for all that git had in its sight.
    pub fn follow(
        &mut self,
        name: &LayerName,
        mode: PullMode,
        went: Option<&BTreeMap<RelPath, Option<Hash>>>,
    ) -> Result<()> {
        let merging = self.layer(name)?.source.clone();
        self.reopen(name);
        let holder = self.holder(name)?.clone();
        if matches!(self.layer(name)?.repository(), Some((_, None))) {
            let continues = |(path, edit): (&RelPath, &Edit)| match edit {
                Edit::Changed { base } => went
                    .map_or_else(|| merging.supplied(path), |went| went.get(path) == Some(base))
                    .then(|| path.clone()),
                Edit::Gone { .. } => None,
            };
            for path in self.state.edits(&holder).filter_map(continues).collect::<Vec<_>>() {
                if !self.plan.left.contains(&path)
                    && let Ok(now) = self.layer(name)?.source.read(&path)
                {
                    self.go_on(&holder, &path, None, now)?;
                }
            }
        }
        // The other edits are merged from the version they started from.
        self.reconcile(name, mode)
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
                let commit = self.layer(&lower)?.source.history().and_then(|h| h.override_head().ok().flatten());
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
            if let Some(history) = self.layer(&lower)?.source.history()
                && let Ok(map) = history.override_versions(&commit, &paths)
            {
                trees.insert((lower, commit), map);
            }
        }
        let mut changed = false;
        for (path, top, lower, base_commit, now_commit) in pending {
            let Some(base_content) = trees.get(&(lower.clone(), base_commit.clone())).and_then(|m| m.get(&path)) else {
                if let Some(ours) = self.version(&top, &path)? {
                    self.state.override_clashes.insert(path.clone(), ours.hash());
                    self.problems.insert(path.to_string(), format!("override base {base_commit:.12} in {lower} is unavailable. Compare the layers, edit the override and push"));
                }
                continue;
            };
            let Some(now_content) = trees.get(&(lower.clone(), now_commit.clone())).and_then(|m| m.get(&path)) else {
                continue;
            };
            if base_content == now_content {
                self.override_starts_from(top, path, lower, now_commit, now_content);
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
            let was_edited = self.state.override_clashes.get(&path).is_some_and(|hash| *hash != ours.hash());
            if was_edited {
                self.override_starts_from(top, path, lower, now_commit, now_content);
                continue;
            }
            match self.merged(&lower, &path, &ours, Some(base_content), now_content, None) {
                Ok(merged) if !is_marked(&merged) => {
                    if merged == *now_content && !self.layer(&top)?.has_upstream {
                        self.take_out(&top, &path)?;
                    } else {
                        let holder = self.holder(&top)?.clone();
                        let own = self.layer(&top)?.source.read(&path).ok().flatten();
                        self.state.save(&holder, &path, &merged, Base::of(own))?;
                        self.override_starts_from(top, path, lower, now_commit, now_content);
                    }
                    changed = true;
                }
                _ => {
                    // Keep the user's version untouched and report the clash in `status`.
                    self.state.override_clashes.insert(path, ours.hash());
                }
            }
        }
        if changed {
            self.resolve()?;
        }
        Ok(())
    }

    /// An override now has all that a lower layer had in a commit.
    fn override_starts_from(&mut self, top: LayerName, path: RelPath, below: LayerName, commit: String, now: &Content) {
        self.state.override_clashes.remove(&path);
        let base = OverrideBase { below, commit: Some(commit), hash: now.hash() };
        self.state.override_bases.entry(top).or_default().insert(path, base);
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
            if let Some(lower_history) = self.layer(&lower)?.source.history()
                && let Ok(map) = lower_history.override_versions(&commit, &paths)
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

/// Whether a file has the marks of a clash that nobody resolved.
pub fn is_marked(content: &Content) -> bool {
    let mark = format!("<<<<<<< {}", crate::git::OURS);
    let Content::File { bytes, .. } = content else { return false };
    bytes.split(|byte| *byte == b'\n').any(|line| line.starts_with(mark.as_bytes()))
}

pub fn clash_text(name: &LayerName) -> String {
    format!("changed here and in {name}. Both versions are marked in it. Edit it, and push again")
}
