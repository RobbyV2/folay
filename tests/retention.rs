use crate::world::{Dir, World};

const CLEAN: &[&str] = &["clean", "compact"];
const PUSH: &str = "push = ['origin', 'backup']";

/// Two projects can sync the same monorepo through a shared checkout or a private clone.
fn pair() -> (World, Dir, Dir, Dir) {
    let w = World::new();
    let first = w.remote("first", &[("app/A", "first\n"), ("app/B", "untouched\n"), ("other/C", "elsewhere\n")]);
    let source = w.checkout(&first, "source");
    source.git(&["remote", "add", "backup", &w.remote("second", &[])]);
    for text in ["second", "third"] {
        source.write("app/A", text);
        source.publish(text);
    }
    source.git(&["push", "backup", "HEAD:archive"]);
    let connect = |name: &str, from: &str| {
        let p = w.project(name);
        p.local(&format!(
            "stack = ['mine']\n[layer.mine]\nfrom = '{from}'\ndir = 'app'\nplace = 'copy'\n\
             [layer.mine.remotes.backup]\nfrom = '{}'\nref = 'archive'\n\
             [cleanup.compact]\non = ['event:nightly']\n\
             history = {{ layer = 'mine', branch = 'main', keep = 1, {PUSH}, gc = true }}",
            w.url("second")
        ));
        p.folay(&["pull"]);
        p
    };
    let one = connect("one", "../source");
    let two = connect("two", &first);
    (w, source, one, two)
}

fn tips(w: &World) -> [String; 2] {
    [("first.git", "main"), ("second.git", "archive")]
        .map(|(name, branch)| w.folder(name, &[]).git(&["rev-parse", branch]))
}

fn head(repo: &Dir) -> String {
    repo.git(&["rev-parse", "HEAD"])
}

#[test]
fn a_peer_can_skip_a_commit_then_adopt_a_rewrite_and_send_its_own_edit() {
    let (w, source, one, two) = pair();
    let project_tip = head(&one);
    one.write("A", "fourth\n");
    one.folay(&["sync"]);
    let old = head(&source);
    let recent = ["log", "-2", "--format=%T %s"];
    let before = source.git(&recent);
    let refs = ["for-each-ref", "--format=%(refname) %(objectname)"];
    let original = source.git(&refs);
    one.folay(&["-n", "clean", "compact"]);
    assert_eq!(original, source.git(&refs));
    assert_eq!(tips(&w), [old.clone(), old.clone()]);

    one.folay(&["clean", "--on", "event:nightly"]);
    let new = head(&source);
    assert_ne!(old, new);
    assert_eq!(project_tip, head(&one));
    assert_eq!(tips(&w), [new.clone(), new.clone()]);
    assert_eq!(source.git(&["rev-list", "--count", "HEAD"]), "2");
    assert_eq!(source.git(&recent), before);
    assert_eq!(source.git(&["show", "HEAD:other/C"]), "elsewhere");
    one.folay(CLEAN);
    assert_eq!(head(&source), new);

    two.write("B", "edited offline\n");
    two.folay(&["sync"]);
    assert_eq!(two.read("A"), "fourth\n");
    one.folay(&["sync"]);
    assert_eq!(one.read("B"), "edited offline\n");
    assert_eq!(tips(&w), [head(&source), head(&source)]);
    assert_eq!(source.git(&["rev-parse", "HEAD^"]), new);
    assert_eq!(source.git(&["rev-list", "--count", "HEAD"]), "3");
}

#[test]
fn never_publish_over_unseen_work_or_abandon_a_mirror() {
    let (w, source, one, _) = pair();
    let old = head(&source);
    one.folay_fails(&["-c", "cleanup.compact.history.push=['origin']", "clean", "compact"]);
    one.folay_fails(&["-c", "layer.mine.remotes.backup.push=false", "clean", "compact"]);
    assert_eq!(tips(&w), [old.clone(), old.clone()]);
    let outside = w.checkout(&w.url("first"), "outside");
    outside.write("elsewhere", "concurrent commit");
    outside.publish("concurrent");
    one.folay_fails(CLEAN);
    assert_eq!(tips(&w), [head(&outside), old.clone()]);
    assert_eq!(head(&source), old);
}

#[test]
fn a_second_push_can_fail_without_importing_old_history_back() {
    let (w, source, one, _) = pair();
    let original = head(&source);
    let first = w.folder("first.git", &[]);
    first.git(&["config", "receive.denyNonFastForwards", "true"]);
    one.folay_fails(CLEAN);
    let [unchanged, rewritten] = tips(&w);
    assert_eq!(unchanged, original);
    assert_ne!(rewritten, original);
    assert_eq!(head(&source), original);

    first.git(&["config", "receive.denyNonFastForwards", "false"]);
    one.folay(CLEAN);
    assert_eq!(tips(&w), [rewritten.clone(), rewritten.clone()]);
    one.folay(&["sync"]);
    assert_eq!(head(&source), rewritten);
    assert_eq!(source.git(&["rev-list", "--count", "HEAD"]), "2");
    assert_eq!(source.git(&["for-each-ref", "refs/folay/compress"]), "");
}

#[test]
fn standalone_gc_and_age_based_retention_leave_other_branches_alone() {
    let w = World::new();
    let p = w.project("project");
    p.git(&["remote", "remove", "origin"]);
    p.local(
        "[cleanup.compact]\nhistory = {project=true, branch='main', older='30d'}\n\
         [cleanup.pack]\nhistory = {project=true, gc=true}\n\
         [cleanup.reset]\nhistory = {project=true, branch='main', keep=0}",
    );
    for n in 1..=3 {
        p.write("main.rs", &n.to_string());
        let status = std::process::Command::new("git")
            .args(["commit", "-qam", "old"])
            .args((n == 1).then_some("--amend"))
            .current_dir(p.path())
            .env("HOME", w.path("home"))
            .env("GIT_CONFIG_NOSYSTEM", "1")
            .env_remove("GIT_CONFIG_GLOBAL")
            .env("GIT_COMMITTER_DATE", "2001-01-01T12:00:00Z")
            .status()
            .unwrap();
        assert!(status.success());
    }
    p.write("main.rs", "new");
    p.git(&["commit", "-qam", "recent"]);
    let before = head(&p);
    p.git(&["worktree", "add", "-b", "topic", "../other"]);
    p.folay(&["clean", "pack"]);
    assert_eq!(before, head(&p));
    p.folay(CLEAN);
    assert_eq!(p.git(&["rev-list", "--count", "HEAD"]), "2");
    p.folay(&["clean", "reset"]);
    assert_eq!(p.git(&["rev-list", "--count", "HEAD"]), "1");
    assert_eq!(p.git(&["show", "HEAD:main.rs"]), "new");
    assert_eq!(head(&w.folder("other", &[])), before);
}

#[cfg(unix)]
#[test]
fn fetching_someone_elses_push_does_not_refresh_the_lease() {
    let (w, source, one, _) = pair();
    let old = head(&source);
    let other = w.checkout(&w.url("first"), "other");
    other.git(&["remote", "add", "backup", &w.url("second")]);
    other.write("other/C", "newer\n");
    other.git(&["commit", "-qam", "other project"]);
    let path = w.path_with_git(
        "case \"$*\" in *'push '*' -- backup '*)\n\
         git -C \"$OTHER\" push -q backup HEAD:archive && git -C \"$SOURCE\" fetch -q backup || exit 1;; esac\n\
         exec git \"$@\"",
    );
    let env = [("PATH", path.as_os_str()), ("OTHER", other.path().as_os_str()), ("SOURCE", source.path().as_os_str())];
    let status = one.spawn_folay(CLEAN, &env).wait().unwrap();
    assert!(!status.success());
    assert_eq!(old, head(&source));
    assert_eq!(tips(&w), [old, head(&other)]);
    assert_eq!(source.git(&["rev-parse", "refs/remotes/backup/archive"]), head(&other));
}

#[test]
fn an_offline_checkout_without_a_retained_base_cannot_restore_discarded_history() {
    let (w, source, one, two) = pair();
    let previous = head(&source);
    two.write("A", "fourth\n");
    two.folay(&["sync"]);
    two.folay(&["-c", "cleanup.compact.history.keep=0", "clean", "compact"]);
    let tip = two.folay(&["git", "rev-parse", "HEAD"]);
    assert_eq!(two.folay(&["git", "rev-list", "--count", "HEAD"]), "1");
    one.write("B", "local edit\n");
    one.folay_fails(&["sync"]);
    assert_eq!(head(&source), previous);
    assert_eq!(one.read("B"), "local edit\n");
    assert_eq!(tips(&w), [tip.clone(), tip]);
}

#[test]
fn changing_the_source_before_a_pull_cannot_rewrite_the_last_clone() {
    let (w, source, _, two) = pair();
    let original = head(&source);
    let replacement = w.remote("replacement", &[("app/A", "replacement")]);
    let error = two.folay_fails(&["-c", &format!("layer.mine.from={replacement}"), "clean", "compact"]);
    assert!(error.contains("layer source changed"), "{error}");
    assert_eq!(tips(&w), [original.clone(), original]);
}
