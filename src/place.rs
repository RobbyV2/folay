use std::collections::BTreeMap;
use std::fmt;
use std::path::PathBuf;

use anyhow::{Error, Result};

use crate::access::{self, Access};
use crate::files::{self, Content, Files, Hash, Newer, Overtaken};
use crate::path::RelPath;
use crate::plan::Link;
use crate::state::{Placed, State};

/// One change to the project folder.
pub enum Action {
    /// Through the file that is there, if there is one.
    Write(Content),
    /// Instead of a link. Writing through a hard link would change the other file too.
    Replace(Content),
    Link(Link, PathBuf),
    /// Also a folder that a provider made.
    Remove,
}

/// What to do at a path, if anything, and what is there afterwards. `placed` is `None` for a path folay gives up.
pub struct Step {
    pub path: RelPath,
    /// What an action finds there. Nothing else gives way to it.
    pub seen: Option<Hash>,
    pub action: Option<Action>,
    pub placed: Option<Placed>,
    pub access: Access,
}

impl Step {
    pub fn giving_up(path: &RelPath, seen: Option<Hash>, action: Option<Action>) -> Self {
        Self { path: path.clone(), seen, action, placed: None, access: Access::Inherit }
    }

    /// Whether the record already says all of it, and nothing has to be done.
    pub fn is_done(&self, state: &State) -> bool {
        self.action.is_none() && self.access.is_inherit() && self.placed.as_ref() == state.placed.get(&self.path)
    }

    pub fn announce(&self) {
        if let Some(action) = &self.action {
            println!("{action} {}", self.path);
        }
    }

    /// A save can take the link's name just before it is created. Keep a displaced file only
    /// if its bytes are not already at the other end of that link.
    fn layer_has(&self, old: &Content) -> bool {
        let Some(Action::Link(_, target)) = &self.action else { return false };
        let read = || {
            let folder = Files::open(target.parent()?).ok()?;
            let file = RelPath::parse(target.file_name()?.to_str()?).ok()?;
            folder.read(&file).ok()?
        };
        read().as_ref() == Some(old)
    }

    fn carry_out(&mut self, files: &Files) -> Result<()> {
        let Some(action) = &self.action else { return Ok(()) };
        let mut put = || match action {
            Action::Write(content) | Action::Replace(content) => files.create(&self.path, content),
            Action::Link(link, target) => {
                // Where that fails the copy will do.
                let pass_on = || {
                    #[cfg(unix)]
                    if let Some(seen) = &self.seen {
                        let _ = files.pass_on(&self.path, seen, target);
                    }
                };
                if *link == Link::Hardlink {
                    pass_on();
                    files.link(&self.path, *link, target)?;
                } else {
                    files.link(&self.path, *link, target)?;
                    pass_on();
                }
                if let Some(placed) = &mut self.placed {
                    placed.link_id = Some(crate::session::link_id(target)?);
                }
                Ok(())
            }
            Action::Remove => Ok(()),
        };
        let Some(seen) = &self.seen else { return put() };
        if let Action::Write(content) = action
            && files.overwrite(&self.path, Some(seen), content)?
        {
            return Ok(());
        }
        let is_seen = |old: &RelPath| {
            let is_dir = seen.is_folder();
            let there =
                if is_dir { files::folder_hash(&old.join_to(files.root()), None) } else { files.hash_of(old, None) };
            Ok(there?.as_ref() == Some(seen))
        };
        files.exchange(&self.path, is_seen, put)
    }
}

impl fmt::Display for Action {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        f.write_str(match self {
            Self::Write(_) | Self::Replace(_) => "write",
            Self::Link(..) => "link",
            Self::Remove => "remove",
        })
    }
}

/// Carries out the steps and returns those that failed. The record says beforehand which files are written, with what was
/// there, and it says so until they are whole. The beginning of one is then not taken for an edit.
pub fn apply(files: &Files, state: &mut State, steps: Vec<Step>, quiet: bool) -> Result<Vec<(RelPath, Error)>> {
    let mut before = BTreeMap::new();
    for step in &steps {
        if let (Some(placed), Some(Action::Write(content) | Action::Replace(content))) = (&step.placed, &step.action)
            && matches!(content, Content::File { .. })
        {
            let known = state.placed.get(&step.path).cloned();
            let mut writing = known.clone().unwrap_or_else(|| Placed::generated(Hash::from(String::new())));
            writing.writing = true;
            writing.version.clone_from(&placed.version);
            writing.edits.clone_from(&placed.edits);
            state.placed.insert(step.path.clone(), writing);
            before.insert(step.path.clone(), known);
        }
    }
    if !before.is_empty() {
        state.store()?;
    }
    let (mut failed, mut written) = (Vec::new(), Vec::new());
    for mut step in steps {
        let known = before.remove(&step.path);
        if let Err(error) = step.carry_out(files) {
            let is_untouched = || files.hash_of(&step.path, None).is_ok_and(|now| now == step.seen);
            if let Some(known) = known.filter(|_| error.is::<Newer>() || is_untouched()) {
                match known {
                    Some(known) => state.placed.insert(step.path.clone(), known),
                    None => state.placed.remove(&step.path),
                };
            }
            if let Some(Overtaken(old)) = error.downcast_ref()
                && !step.layer_has(old)
            {
                state.keep_overtaken(&step.path, old)?;
            }
            failed.push((step.path, error));
            continue;
        }
        if known.is_some() {
            written.push(step.path.join_to(files.root()));
        }
        if step.placed.is_some()
            && (step.action.is_some() || !step.access.is_inherit())
            && let Err(error) = files.checked_path(&step.path).and_then(|path| access::apply(&path, &step.access))
        {
            failed.push((step.path.clone(), error));
        }
        if !quiet {
            step.announce();
        }
        match step.placed {
            Some(placed) => state.placed.insert(step.path, placed),
            None => state.placed.remove(&step.path),
        };
    }
    files::sync(&written)?;
    state.store()?;
    Ok(failed)
}
