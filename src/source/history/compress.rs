use std::collections::{BTreeMap, BTreeSet};
use std::fmt::Write as _;
use std::io::{BufRead as _, Write as _};
use std::time::{Duration, SystemTime, UNIX_EPOCH};

use anyhow::{Context, Result, bail, ensure};

use super::{Content, History, Kind, Own, RelPath, When, git, project};
use crate::config::RemoteName;

/// Keep the original id across rewrites. A device can skip generations and still tell which history is newer.
const MARK: &str = "Folay-Rewrite: ";

fn marker(message: &[u8]) -> Option<(&str, u64)> {
    let line = message.trim_ascii_end().rsplit(|b| *b == b'\n').next()?;
    let (id, generation) = std::str::from_utf8(line).ok()?.strip_prefix(MARK)?.split_once(' ')?;
    if !matches!(id.len(), 40 | 64) || !id.bytes().all(|b| b.is_ascii_hexdigit()) {
        return None;
    }
    Some((id, generation.parse().ok()?))
}

impl History {
    /// Called only for histories without a merge base. A device can skip a rewrite if its exact tip is still
    /// represented, with the same tree. Never merge the discarded history back in from a lagging mirror.
    pub(super) fn compressed_base(&self, start: &str, commit: &str) -> Result<Option<String>> {
        let message = self.run(&["cat-file", "commit", start])?;
        let (original, generation) = marker(&message).unwrap_or((start, 0));
        let expected = message
            .strip_prefix(b"tree ")
            .and_then(|rest| rest.split(|b| *b == b'\n').next())
            .context("missing commit tree")?;
        if let Some(id) = self.equivalent(commit, original, generation, Some(expected))? {
            return Ok(Some(id));
        }
        let rewritten = self.run(&["rev-list", "-1", "--basic-regexp", &format!("--grep=^{MARK}"), start, commit])?;
        ensure!(
            rewritten.is_empty(),
            "histories differ after compression. Preserve local commits and reconcile the branches before syncing"
        );
        Ok(None)
    }

    fn equivalent(
        &self,
        commit: &str,
        original: &str,
        generation: u64,
        expected: Option<&[u8]>,
    ) -> Result<Option<String>> {
        let matches = self.run(&[
            "log",
            "--no-show-signature",
            "--encoding=none",
            "-z",
            "--format=%H %T%x00%B",
            "--basic-regexp",
            &format!("--grep=^{MARK}{original} "),
            commit,
        ])?;
        let mut fields = matches.split(|b| *b == 0);
        while let (Some(facts), Some(body)) = (fields.next(), fields.next()) {
            if let Some((id, age)) = marker(body)
                && id == original
                && age > generation
            {
                let (next, tree) = std::str::from_utf8(facts)?.split_once(' ').context("missing commit tree")?;
                if expected.is_none_or(|expected| expected == tree.as_bytes()) {
                    return Ok(Some(next.to_owned()));
                }
            }
        }
        Ok(None)
    }

    /// An upper layer names the lower commit by the id it had before any rewrites.
    pub fn override_head(&self) -> Result<Option<String>> {
        let Some(head) = self.head_commit()? else { return Ok(None) };
        let commit = self.run(&["cat-file", "commit", &head])?;
        Ok(Some(marker(&commit).map_or(head, |(original, _)| original.to_owned())))
    }

    pub fn override_versions(&self, base: &str, paths: &BTreeSet<RelPath>) -> Result<BTreeMap<RelPath, Content>> {
        ensure!(matches!(base.len(), 40 | 64) && base.bytes().all(|b| b.is_ascii_hexdigit()), "invalid override base");
        self.read_tree_at(base, paths).or_else(|error| {
            let Some(rewritten) = self.equivalent("HEAD", base, 0, None)? else { return Err(error) };
            self.read_tree_at(&rewritten, paths)
        })
    }

    /// A layer-relative trailer belongs to the file changed in that commit. Resolve it before discarding those changes.
    fn snapshot_bases(&self, tip: &str) -> Result<String> {
        let log = self.run(&[
            "log",
            "--no-show-signature",
            "-m",
            "--no-renames",
            "--name-only",
            "-z",
            "--format=%x00%B",
            "--grep",
            "Folay-Base: ",
            "-F",
            tip,
        ])?;
        let mut bases = BTreeMap::new();
        for item in String::from_utf8_lossy(&log).trim_start_matches('\0').split("\0\0") {
            let Some((body, files)) = item.split_once('\0') else { continue };
            let paths = files
                .trim_start_matches('\n')
                .split('\0')
                .filter_map(|name| RelPath::parse(name).ok())
                .collect::<BTreeSet<_>>();
            for (path, layer, reference, full) in Self::base_trailers(body) {
                let path = if full || paths.contains(&path) {
                    path
                } else {
                    let mut candidates = paths.iter().filter(|p| p.as_path().ends_with(path.as_path()));
                    let Some(found) = candidates.next() else { continue };
                    ensure!(candidates.next().is_none(), "cannot tell which folder supplied the override of {path}");
                    found.clone()
                };
                bases.entry((path, layer)).or_insert_with(|| reference.to_owned());
            }
        }
        let mut text = String::new();
        if !bases.is_empty() {
            let live = self.git.paths(&self.repo, &["ls-tree", "-r", "--name-only", "-z", tip])?;
            for ((path, layer), base) in bases {
                if live.contains(&path) {
                    writeln!(text, "Folay-Base: /{path} {layer} {base}")?;
                }
            }
        }
        Ok(text)
    }

    /// The caller holds the repository lock. No checkout, reset, staging, or worktree writes.
    pub fn compress(
        &self,
        branch: &str,
        remotes: &[String],
        age: Option<Duration>,
        keep: Option<usize>,
        gc: bool,
        dry_run: bool,
    ) -> Result<()> {
        let _fetching =
            if dry_run { None } else { Some(project::lock(&self.facts()?.common_dir.join("folay.fetching"))?) };
        if age.is_some() || keep.is_some() {
            self.shorten(branch, remotes, age, keep, dry_run)?;
        }
        if gc {
            if dry_run {
                println!("Would run git gc in {}", self.repo.work_tree.display());
            } else {
                self.run(&["gc", "--quiet"])?;
                println!("Ran git gc in {}", self.repo.work_tree.display());
            }
        }
        Ok(())
    }

    fn shorten(
        &self,
        branch: &str,
        remotes: &[String],
        age: Option<Duration>,
        keep: Option<usize>,
        dry_run: bool,
    ) -> Result<()> {
        let here = format!("refs/heads/{branch}");
        ensure!(self.facts()?.branch.as_deref() == Some(branch), "compression requires {branch} to be checked out");
        self.run(&["check-ref-format", &here])?;
        ensure!(self.upstream_fork.is_none(), "cannot compress a fork that must merge its upstream history");
        let targets = self.targets(remotes, branch)?;
        let Some(head) = self.start()? else { return Ok(()) };
        let mut key = blake3::Hasher::new();
        key.update(format!("{here}\0{age:?}\0{keep:?}").as_bytes());
        for target in &targets {
            key.update(target.key().as_bytes());
        }
        let pending = format!("refs/folay/compress/{}", key.finalize());
        let outstanding = git::text(&self.run(&["for-each-ref", "--format=%(refname) %(objectname)", &pending])?)?;
        let retry = outstanding.split_once(' ');
        let commits = if retry.is_none() { self.retain(&head, age, keep)? } else { Vec::new() };
        if retry.is_none() && commits.is_empty() {
            if dry_run {
                println!("{branch} has no history to compress");
            }
            return Ok(());
        }
        self.ready_to_rewrite(&here, &head)?;
        let note = if remotes.is_empty() { "locally".to_owned() } else { format!("on {}", remotes.join(", ")) };
        let (old, new) = match retry {
            Some((name, new)) => {
                let old = name.rsplit_once('/').context("invalid compression record")?.1;
                ensure!(
                    old.len() == head.len() && old.bytes().all(|b| b.is_ascii_hexdigit()),
                    "invalid compression record"
                );
                if dry_run {
                    println!("Would resume compressing {branch} {note} ({old:.12} to {new:.12})");
                    return Ok(());
                }
                (old, Some(new))
            }
            None => (&*head, None),
        };
        let record = format!("{pending}/{old}");
        let stream = if new.is_none() { self.rewrite(&commits, &record)? } else { Vec::new() };
        if dry_run {
            println!("Would compress {branch} {note} to a snapshot and {} recent commits", commits.len() - 1);
            return Ok(());
        }

        // Check every destination before changing any. Use the same exact lease even when retrying after a crash.
        let tips = targets.iter().map(|target| self.remote_tip(target)).collect::<Result<Vec<_>>>()?;
        if let Some(new) = new
            && head != old
            && tips.iter().all(|there| *there == head)
        {
            self.run(&["update-ref", "-d", &record, new])?;
            return Ok(());
        }
        let ahead = |id: &str| -> Result<bool> {
            Ok(match new {
                Some(new) => id == new || self.is_ancestor(new, id)?,
                None => false,
            })
        };
        ensure!(head == old || ahead(&head)?, "branch moved during compression. Reconcile the pending rewrite");
        for (target, tip) in targets.iter().zip(&tips) {
            ensure!(
                tip == old || ahead(tip)?,
                "{} {} differs from {branch}. Sync before compressing",
                target.name(),
                target.branch
            );
        }
        let new = match new {
            Some(new) => new.to_owned(),
            None => {
                self.git.run_with(&self.repo, &["fast-import", "--quiet", "--done"], &stream)?;
                self.commit_of(&record)?.context("Git did not save the rewritten commits")?
            }
        };
        ensure!(self.compressed_base(old, &new)?.as_deref() == Some(&new), "rewritten tip differs from the original");

        for (target, tip) in targets.iter().zip(&tips) {
            if tip == old {
                self.check_tip(&here, &head)?;
                self.push_rewrite(target, old, &new)?;
            }
        }
        self.ready_to_rewrite(&here, &head)?;
        let mut changes = format!("delete {record} {new}\n");
        if head == old {
            writeln!(changes, "update {here} {new} {old}")?;
        }
        for (target, tip) in targets.iter().zip(&tips) {
            if tip == old || tip == &new {
                for name in [target.tracking(), target.loaded()] {
                    let before = self.commit_of(&name)?.unwrap_or_default();
                    if before.is_empty() || before == old {
                        writeln!(changes, "update {name} {new} {before}")?;
                    }
                }
            }
        }
        self.move_refs("folay compress", &changes)?;
        println!("Compressed {branch} {note} ({old:.12} to {new:.12})");
        Ok(())
    }

    fn push_rewrite(&self, target: &Own, old: &str, new: &str) -> Result<()> {
        let branch = format!("refs/heads/{}", target.branch);
        let lease = format!("--force-with-lease={branch}:{old}");
        let to = format!("{new}:{branch}");
        let args =
            ["push", "--progress", "--no-follow-tags", "--recurse-submodules=no", &lease, "--", &target.remote, &to];
        let repo = self.reaching(std::slice::from_ref(target));
        git::printed(&args, self.git.network(&repo, &args, false)?)
            .map(drop)
            .context("compression interrupted. Run the same cleanup rule again to resume")
    }

    fn targets(&self, remotes: &[String], branch: &str) -> Result<Vec<Own>> {
        let mut targets = self.own()?.to_vec();
        for own in &targets {
            ensure!(
                remotes.iter().any(|name| name == own.name()),
                "compression must name every synced remote, including {}",
                own.name()
            );
            let policy = self.remotes.get(&own.key);
            ensure!(
                policy.is_none_or(|p| p.pull != Some(When::Never) && p.push != Some(When::Never)),
                "{} is not a two-way remote",
                own.name()
            );
        }
        for name in remotes {
            RemoteName::parse(name)?;
            if !targets.iter().any(|own| own.name() == name) {
                let url =
                    self.config(&format!("remote.{name}.url"))?.with_context(|| format!("unknown remote {name}"))?;
                targets.push(Own::named(name, Some(url.to_owned()), None, branch.to_owned()));
            }
        }
        ensure!(targets.len() == remotes.len(), "duplicate remote in compression rule");
        targets.sort_by(|one, two| one.name().cmp(two.name()));
        Ok(targets)
    }

    fn remote_tip(&self, target: &Own) -> Result<String> {
        let repo = self.reaching(std::slice::from_ref(target));
        let remote = &target.remote;
        if target.url.is_some() {
            let fetch = self.git.run(&repo, &["remote", "get-url", "--all", remote])?;
            let push = self.git.run(&repo, &["remote", "get-url", "--all", "--push", remote])?;
            ensure!(
                fetch == push && git::text(&fetch)?.lines().count() == 1,
                "{remote} needs one shared push and fetch URL"
            );
        } else {
            // `git remote get-url` only knows configured remotes, not a URL supplied on this command line.
            ensure!(target.given.is_some() || target.name() != remote, "unknown remote {remote}");
            let push_url = format!("remote.{remote}.pushurl");
            let config = self.git.run(&repo, &["config", "--list", "-z"])?;
            for item in config.split(|b| *b == 0).filter_map(|entry| std::str::from_utf8(entry).ok()) {
                let Some((key, value)) = item.split_once('\n') else { continue };
                let rewrites =
                    key.starts_with("url.") && key.ends_with(".pushinsteadof") && target.address().starts_with(value);
                ensure!(!rewrites && key != push_url, "{} needs one shared push and fetch URL", target.name());
            }
        }
        let branch = format!("refs/heads/{}", target.branch);
        self.run(&["check-ref-format", &branch])?;
        let answer = self.network(&repo, &["ls-remote", "--refs", "--", remote, &branch])?;
        let text = git::text(&answer)?;
        let id = text.lines().filter_map(|line| line.split_once('\t')).find(|(_, name)| *name == branch);
        Ok(id.with_context(|| format!("{} has no {branch}", target.name()))?.0.to_owned())
    }

    fn check_tip(&self, here: &str, head: &str) -> Result<()> {
        ensure!(
            self.ask(&["symbolic-ref", "-q", "HEAD"])?.as_deref() == Some(here)
                && self.start()?.as_deref() == Some(head),
            "the branch changed during compression"
        );
        Ok(())
    }

    fn ready_to_rewrite(&self, here: &str, head: &str) -> Result<()> {
        self.check_tip(here, head)?;
        self.ensure_no_merge()?;
        self.ensure_index_free()?;
        for name in ["CHERRY_PICK_HEAD", "REVERT_HEAD", "sequencer", "BISECT_START", "shallow"] {
            ensure!(!self.data(name)?.try_exists()?, "cannot compress with {name} present");
        }
        ensure!(
            !self.facts()?.common_dir.join("info/grafts").try_exists()? && self.run(&["replace", "-l"])?.is_empty(),
            "cannot compress a repository with replaced commits"
        );
        ensure!(!self.is_signing()?, "compression would invalidate commit signatures");
        let trees = git::text(&self.run(&["worktree", "list", "--porcelain"])?)?;
        ensure!(
            trees.lines().filter(|line| line.strip_prefix("branch ") == Some(here)).count() == 1,
            "{here} is checked out in another worktree"
        );
        let untracked = if self.kind == Kind::Inplace { "-uno" } else { "-unormal" };
        ensure!(
            self.run(&["status", "--porcelain", "-z", untracked])?.is_empty(),
            "commit or set aside changes before compressing history"
        );
        ensure!(self.pending_push()?.is_none(), "finish the interrupted push before compressing history");
        Ok(())
    }

    /// A prefix in child-before-parent order retains recent merges as well as commits made on a clock running late.
    /// The first discarded commit supplies the snapshot. If it is the only old one, rewriting would save nothing.
    fn retain(&self, head: &str, age: Option<Duration>, keep: Option<usize>) -> Result<Vec<String>> {
        let cutoff =
            age.map(|d| SystemTime::now().duration_since(UNIX_EPOCH).unwrap_or_default().saturating_sub(d).as_secs());
        let mut retained = keep.unwrap_or_default();
        let limit = format!("--max-count={}", retained.saturating_add(2));
        let mut args = vec!["rev-list", "--date-order", "--timestamp"];
        if cutoff.is_none() {
            args.push(&limit);
        }
        args.push(head);
        let output = self.run(&args)?;
        let mut commits = Vec::new();
        for line in std::str::from_utf8(&output)?.lines() {
            let (time, id) = line.split_once(' ').context("missing commit timestamp")?;
            let timestamp: u64 = time.parse()?;
            commits.push(id);
            if cutoff.is_some_and(|cutoff| timestamp >= cutoff) {
                retained = retained.max(commits.len());
            }
        }
        if commits.len() <= retained.saturating_add(1) {
            return Ok(Vec::new());
        }
        commits.truncate(retained + 1);
        Ok(commits.into_iter().rev().map(str::to_owned).collect())
    }

    /// Batch both reading and writing. Reuse each whole tree, so even very large blobs need never be read.
    fn rewrite(&self, commits: &[String], record: &str) -> Result<Vec<u8>> {
        let input = commits.join("\n");
        let raw = self.git.run_with(&self.repo, &["cat-file", "--batch=%(objectsize)"], input.as_bytes())?;
        let mut raw = raw.as_slice();
        let mut marks = BTreeMap::new();
        let mut stream = Vec::new();
        for (index, id) in commits.iter().enumerate() {
            let mut size = String::new();
            raw.read_line(&mut size)?;
            let (commit, next) = raw.split_at_checked(size.trim().parse()?).context("truncated commit")?;
            raw = next.strip_prefix(b"\n").context("truncated commit stream")?;
            let end = commit.windows(2).position(|line| line == b"\n\n").context("missing commit headers")?;
            let (headers, body) = commit.split_at(end);
            let body = body.strip_prefix(b"\n\n").unwrap_or_default();
            let mut tree = None;
            let mut parents = Vec::new();
            let mark = index + 1;
            writeln!(stream, "commit {record}\nmark :{mark}")?;
            for line in headers.split(|b| *b == b'\n') {
                if let Some(value) = line.strip_prefix(b"tree ") {
                    tree = Some(std::str::from_utf8(value)?);
                } else if let Some(parent) = line.strip_prefix(b"parent ") {
                    let parent = marks.get(std::str::from_utf8(parent)?).copied().unwrap_or(1);
                    if index > 0 && !parents.contains(&parent) {
                        parents.push(parent);
                    }
                } else if line.starts_with(b"author ")
                    || line.starts_with(b"committer ")
                    || line.starts_with(b"encoding ")
                {
                    stream.extend_from_slice(line);
                    stream.push(b'\n');
                } else {
                    bail!("cannot preserve signatures or extra headers on {id:.12}");
                }
            }
            let (body, original, generation) = match marker(body) {
                Some((original, generation)) => {
                    let text = body.trim_ascii_end().rsplitn(2, |b| *b == b'\n').nth(1).unwrap_or_default();
                    (text.strip_suffix(b"\n").unwrap_or(text), original, generation)
                }
                None => (body, id.as_str(), 0),
            };
            let snapshot;
            let body = if index == 0 {
                let mut text = body
                    .split_inclusive(|b| *b == b'\n')
                    .filter(|line| !line.starts_with(b"Folay-Base: "))
                    .flatten()
                    .copied()
                    .collect::<Vec<_>>();
                let bases = self.snapshot_bases(commits.last().context("missing tip")?)?;
                if !bases.is_empty() {
                    write!(text, "\n\n{bases}")?;
                }
                snapshot = text;
                snapshot.as_slice()
            } else {
                body
            };
            let trailer =
                format!("\n\n{MARK}{original} {}\n", generation.checked_add(1).context("invalid rewrite generation")?);
            writeln!(stream, "data {}", body.len() + trailer.len())?;
            stream.extend_from_slice(body);
            stream.extend_from_slice(trailer.as_bytes());
            for (pos, parent) in parents.iter().enumerate() {
                let relation = if pos == 0 { "from" } else { "merge" };
                writeln!(stream, "{relation} :{parent}")?;
            }
            writeln!(stream, "M 040000 {} \"\"\n", tree.context("missing commit tree")?)?;
            marks.insert(id.as_str(), mark);
        }
        writeln!(stream, "done")?;
        Ok(stream)
    }
}

#[cfg(test)]
mod tests {
    use std::fs;
    use std::sync::Arc;

    use super::super::{AsideTarget, Git, Repo};
    use super::*;

    fn sample() -> (tempfile::TempDir, History) {
        let temp = tempfile::tempdir().unwrap();
        let folder = temp.path().join("source");
        fs::create_dir(&folder).unwrap();
        let mut repo = Repo::at(&folder);
        repo.env.insert("GIT_CONFIG_GLOBAL".into(), folder.join("absent").display().to_string());
        let aside = AsideTarget { own: folder.clone(), root: folder, layer: "test".into() };
        let h = History::new(Arc::new(Git::find().unwrap()), repo, None, Kind::Checkout, None, BTreeMap::new(), aside);
        h.run(&["init", "-q"]).unwrap();
        h.run(&["symbolic-ref", "HEAD", "refs/heads/main"]).unwrap();
        h.run(&["config", "user.name", "Test"]).unwrap();
        h.run(&["config", "user.email", "test@example.org"]).unwrap();
        for i in 1..=5 {
            let mut here = h.repo.clone();
            if i <= 3 {
                here.env.insert("GIT_COMMITTER_DATE".into(), format!("2000-01-0{i}T12:00:00Z"));
            }
            fs::write(here.work_tree.join("x"), format!("{i}\n")).unwrap();
            h.run(&["add", "x"]).unwrap();
            h.git.run(&here, &["commit", "-qm", &i.to_string()]).unwrap();
        }
        (temp, h)
    }

    fn value(h: &History, args: &[&str]) -> String {
        git::text(&h.run(args).unwrap()).unwrap()
    }

    #[test]
    fn retain_recent_trees_and_recognize_a_peer_after_two_rewrites() {
        let (_temp, h) = sample();
        let current = value(&h, &["rev-parse", "HEAD"]);
        let behind = value(&h, &["rev-parse", "HEAD^"]);
        let trees = ["log", "--format=%T %an %ae %at %ct %s", "-3"];
        let recent = value(&h, &trees);
        let trim = |dry| h.compress("main", &[], Some(Duration::from_hours(24)), None, true, dry).unwrap();
        trim(true);
        assert_eq!(current, value(&h, &["rev-parse", "HEAD"]));
        trim(false);
        assert_eq!(recent, value(&h, &trees));
        assert_eq!("3", value(&h, &["rev-list", "--count", "HEAD"]));
        let compact = value(&h, &["rev-parse", "HEAD"]);
        trim(false);
        assert_eq!(compact, value(&h, &["rev-parse", "HEAD"]));
        h.compress("main", &[], None, Some(1), false, false).unwrap();
        let next = value(&h, &["rev-parse", "HEAD"]);
        let base = value(&h, &["rev-parse", "HEAD^"]);
        assert_eq!(h.compressed_base(&current, &next).unwrap(), Some(next.clone()));
        assert_eq!(h.compressed_base(&behind, &next).unwrap(), Some(base));
        assert_eq!(h.compressed_base(&compact, &next).unwrap(), Some(next.clone()));
        assert!(h.compressed_base(&next, &current).is_err());
        assert_eq!(value(&h, &["log", "-1", "--format=%B"]).matches(MARK).count(), 1);
        h.compress("main", &[], None, Some(0), false, false).unwrap();
        assert_eq!("1", value(&h, &["rev-list", "--count", "HEAD"]));
        assert_eq!("5", value(&h, &["show", "HEAD:x"]));
        assert!(h.compressed_base(&behind, &value(&h, &["rev-parse", "HEAD"])).is_err());
    }

    #[test]
    fn retain_a_merge_and_leave_other_worktrees_alone() {
        let (temp, h) = sample();
        let other = temp.path().join("side");
        let side = other.to_str().unwrap();
        h.run(&["worktree", "add", "-b", "side", side, "HEAD^"]).unwrap();
        fs::write(other.join("y"), "other\n").unwrap();
        h.run(&["-C", side, "add", "y"]).unwrap();
        h.run(&["-C", side, "commit", "-qm", "side"]).unwrap();
        h.run(&["merge", "--no-edit", "side"]).unwrap();
        let side_id = value(&h, &["rev-parse", "side"]);
        let trees = ["log", "--format=%T %s", "--date-order", "-4"];
        let before = value(&h, &trees);
        h.compress("main", &[], None, Some(3), false, false).unwrap();
        assert_eq!(before, value(&h, &trees));
        assert_eq!("4", value(&h, &["rev-list", "--count", "HEAD"]));
        assert_eq!(3, value(&h, &["rev-list", "--parents", "-1", "HEAD"]).split_whitespace().count());
        assert_eq!(side_id, value(&h, &["rev-parse", "side"]));
        assert_eq!(value(&h, &["-C", side, "status", "--porcelain"]), "");
        assert_eq!(value(&h, &["status", "--porcelain"]), "");
    }

    #[test]
    fn refuse_branch_switches_dirty_indexes_and_shared_branches() {
        let (temp, h) = sample();
        let head = value(&h, &["rev-parse", "HEAD"]);
        let reset = || h.compress("main", &[], None, Some(0), false, false);
        assert!(h.compress("side", &[], None, Some(0), false, false).is_err());
        h.run(&["checkout", "--detach"]).unwrap();
        assert!(reset().is_err());
        h.run(&["checkout", "main"]).unwrap();
        fs::write(h.repo.work_tree.join("x"), "unfinished").unwrap();
        assert!(reset().is_err());
        h.run(&["add", "x"]).unwrap();
        assert!(reset().is_err());
        h.run(&["reset", "--hard"]).unwrap();
        h.run(&["worktree", "add", "--force", temp.path().join("other").to_str().unwrap(), "main"]).unwrap();
        assert!(reset().is_err());
        assert_eq!(head, value(&h, &["rev-parse", "HEAD"]));
    }

    #[test]
    fn no_rewrite_can_silently_drop_a_signature() {
        let (_temp, h) = sample();
        let original = value(&h, &["cat-file", "commit", "HEAD"]);
        let signed = original.replacen("\n\n", "\ngpgsig test signature\n\n", 1);
        let hashed =
            h.git.run_with(&h.repo, &["hash-object", "-t", "commit", "-w", "--stdin"], signed.as_bytes()).unwrap();
        let head = git::text(&hashed).unwrap();
        h.run(&["update-ref", "HEAD", &head]).unwrap();
        let reason = h.compress("main", &[], None, Some(2), false, false).unwrap_err();
        assert!(reason.to_string().contains("signature"));
        assert_eq!(head, value(&h, &["rev-parse", "HEAD"]));
    }

    #[test]
    fn preflight_every_remote_and_resume_after_a_partial_push() {
        let (_temp, h) = sample();
        let remotes = ["a".to_owned(), "b".to_owned()];
        for name in &remotes {
            let folder = format!("../{name}");
            h.run(&["init", "--bare", &folder]).unwrap();
            h.run(&["remote", "add", name, &folder]).unwrap();
            h.run(&["push", name, "main"]).unwrap();
        }
        let original = value(&h, &["rev-parse", "HEAD"]);
        let tip = |name| value(&h, &["-C", name, "rev-parse", "refs/heads/main"]);
        let reset = || h.compress("main", &remotes, None, Some(0), false, false);
        assert!(h.compress("main", &[], None, Some(0), false, false).is_err());
        h.run(&["config", "remote.b.pushurl", "../a"]).unwrap();
        assert!(reset().is_err());
        assert_eq!(original, tip("../a"));
        h.run(&["config", "--unset", "remote.b.pushurl"]).unwrap();
        h.run(&["-C", "../b", "update-ref", "refs/heads/main", "refs/heads/main^"]).unwrap();
        assert!(reset().is_err());
        assert_eq!(original, tip("../a"));
        h.run(&["-C", "../b", "update-ref", "refs/heads/main", &original]).unwrap();
        h.run(&["-C", "../b", "config", "receive.denyNonFastForwards", "true"]).unwrap();
        assert!(reset().is_err());
        let shorter = tip("../a");
        assert_ne!(original, shorter);
        assert_eq!(original, tip("../b"));
        assert_eq!(original, tip("."));
        // Another round already adopted the rewrite from a.
        h.run(&["update-ref", "refs/heads/main", &shorter]).unwrap();
        h.run(&["-C", "../b", "config", "receive.denyNonFastForwards", "false"]).unwrap();
        reset().unwrap();
        assert_eq!(shorter, tip("."));
        assert_eq!(shorter, tip("../b"));
        assert_eq!("", value(&h, &["for-each-ref", "refs/folay/compress"]));
        assert_eq!("", value(&h, &["status", "--porcelain"]));
    }
}
