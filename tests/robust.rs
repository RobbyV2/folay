use serde_json::json;

use crate::world::World;

#[cfg(unix)]
#[test]
fn a_layer_can_have_more_hardlinks_than_open_files() {
    let w = World::new();
    let p = w.project("app");
    let layer = w.folder("mine", &[]);
    for index in 0..128 {
        layer.write(&format!("d/{index}"), "before");
    }
    p.folay(&["clone", "../mine", "--place", "hardlink"]);
    layer.replace("d/127", "after");
    p.git(&["-c", "alias.limited=!ulimit -n 64 && exec folay pull", "limited"]);
    assert_eq!(p.read("d/127"), "after");
    assert!(same_file::is_same_file(p.path().join("d/127"), layer.path().join("d/127")).unwrap());
}

#[test]
fn adding_overlapping_paths_moves_each_file_once() {
    let w = World::new();
    let p = w.project("app");
    let corp = w.folder("corp", &[("d/y", "old")]);
    let mine = w.folder("mine", &[("d/x", "x"), ("d/y", "y")]);
    p.folay(&["clone", "../mine", "--place", "copy"]);
    p.folay(&["clone", "../corp", "--place", "copy"]);
    p.write("d/new", "new");
    let added = p.folay(&["add", "--to", "corp", "d/x", "d", "d/y", "d/x", "d/new"]);
    assert_eq!(added.matches("d/x goes to corp").count(), 1);
    p.folay(&["push"]);
    for path in ["x", "y", "new"] {
        let file = format!("d/{path}");
        assert_eq!(corp.read(&file), path);
        assert!(!mine.exists(&file));
    }
    assert_eq!(p.read(".git/folay/set-aside/corp/d/y"), "old");
}

#[test]
fn a_disallowed_add_keeps_the_edit_in_its_current_layer() {
    let w = World::new();
    let p = w.project("app");
    let corp = w.folder("corp", &[("d/A", "team")]);
    let mine = w.folder("mine", &[("d/A", "mine"), ("d/B", "other")]);
    p.local(
        "stack = ['corp', 'mine']\n[layer.corp]\nfrom = '../corp'\nplace = 'copy'\n\
         [layer.mine]\nfrom = '../mine'\nplace = 'copy'\n[paths]\n'd/A' = ['mine']\n",
    );
    p.folay(&["pull"]);
    p.write("d/A", "local");
    for paths in [&["d/A"][..], &["d"], &["d/B", "d/A"]] {
        let error = p.folay_fails(&[&["add", "--to", "corp"][..], paths].concat());
        assert!(error.contains("d/A") && error.contains("corp"), "{error}");
    }
    assert!(!p.exists(".git/folay/set-aside"));
    assert_eq!(p.read("d/A"), "local");
    p.folay(&["push"]);
    assert_eq!(mine.read("d/A"), "local");
    assert_eq!(mine.read("d/B"), "other");
    assert_eq!(corp.read("d/A"), "team");
    assert!(!corp.exists("d/B"));
}

#[test]
fn add_respects_a_local_exclusion_before_writing_layer_settings() {
    let w = World::new();
    let p = w.project("app");
    let mine = w.folder("mine", &[]);
    p.local("stack = ['mine']\n[layer.mine]\nfrom = '../mine'\n[paths]\nA = false\n");
    p.write("A", "local");
    let error = p.folay_fails(&["add", "--to", "mine", "A"]);
    assert!(error.contains('A') && error.contains("mine"), "{error}");
    assert!(!p.exists("folay.toml"));
    p.folay(&["push"]);
    assert!(!mine.exists("A") && !mine.exists("folay.toml"));
    assert_eq!(p.read("A"), "local");

    p.folay(&["add", "A"]);
    p.folay(&["push"]);
    assert_eq!(mine.read("A"), "local");
    assert!(!mine.exists("folay.toml"));
}

#[test]
fn adding_a_tracked_path_preserves_the_unseen_layer_version() {
    let w = World::new();
    let p = w.project("app");
    let mine = w.folder("mine", &[("main.rs", "other version")]);
    p.folay(&["clone", "../mine", "--place", "copy"]);
    p.folay(&["add", "main.rs"]);
    p.folay(&["push"]);
    assert_eq!(mine.read("main.rs"), "fn main() {}\n");
    assert_eq!(p.read(".git/folay/set-aside/mine/main.rs"), "other version");
    assert_eq!(p.git(&["status", "--porcelain"]), "");
}

#[test]
fn conflicting_output_or_metadata_rules_leave_the_provider_unconfigured() {
    let w = World::new();
    let p = w.project("app");
    let corp = w.folder("corp", &[]);
    w.folder("mine", &[]);
    p.local(
        "stack = ['corp', 'mine']\n[layer.corp]\nfrom = '../corp'\n[layer.mine]\nfrom = '../mine'\n\
         [provider.blob]\nget = ['git', '--version']\nfiles = ['{{ path }}.meta']\n\
         [paths]\n'model.meta' = ['mine']\n'data' = false\n",
    );
    for (file, conflict) in [("model", "model.meta"), ("data", "data")] {
        p.write(file, "original");
        let error = p.folay_fails(&["add", "--to", "corp", "--from", "blob", file]);
        assert!(error.contains(conflict) && error.contains("corp"), "{error}");
        assert_eq!(p.read(file), "original");
    }
    p.folay(&["push"]);
    assert!(!corp.exists("folay.toml"));
}

#[test]
fn a_linked_worktree_has_its_own_files_and_both_are_hidden() {
    let w = World::new();
    let p = w.project("app");
    p.folay(&["clone", &w.remote("mine", &[("A", "1")])]);
    p.git(&["worktree", "add", "-q", "../wt"]);
    let wt = w.folder("wt", &[]);
    wt.folay(&["pull"]);
    wt.write("A", "2");
    assert_eq!((wt.read("A").as_str(), p.read("A").as_str()), ("2", "1"));
    assert_eq!((wt.git(&["status", "--porcelain"]), p.git(&["status", "--porcelain"])), (String::new(), String::new()));
    wt.folay(&["push"]);
    p.folay(&["pull"]);
    assert_eq!(p.read("A"), "2");
    assert_eq!(p.read(".git/info/exclude").matches("# folay end").count(), 2);

    p.git(&["worktree", "remove", "--force", "../wt"]);
    p.folay(&["pull"]);
    assert_eq!(p.read(".git/info/exclude").matches("# folay end").count(), 1);
}

#[test]
fn worktree_exceptions_leave_shared_overlay_paths_hidden() {
    let w = World::new();
    let p = w.project("app");
    w.folder("mine", &[("main/docs.txt", "private"), ("linked/note[1].md", "private")]);
    p.local("stack = ['mine']\n[layer.mine]\nfrom = '../mine'\ndir = '{{ branch }}'\nplace = 'copy'\n");
    p.folay(&["-c", "paths.\"*.md\"=false", "pull"]);
    p.git(&["worktree", "add", "-q", "../linked"]);
    let linked = w.folder("linked", &[]);
    linked.folay(&["-c", "paths.\"*.txt\"=false", "status"]);
    p.git(&["add", "-A"]);
    assert_eq!(p.git(&["diff", "--cached", "--name-only"]), "");

    linked.folay(&["-c", "paths.\"*.txt\"=false", "pull"]);
    p.folay(&["-c", "paths.\"*.md\"=false", "status"]);
    let exclude = p.read(".git/info/exclude");
    assert_eq!(exclude.matches("/docs.txt\n").count(), 1);
    linked.folay(&["-c", "paths.\"*.txt\"=false", "status"]);
    assert_eq!(p.read(".git/info/exclude"), exclude);
    linked.write("other.md", "ordinary");
    linked.git(&["add", "-A"]);
    assert_eq!(linked.git(&["diff", "--cached", "--name-only"]), "other.md");

    p.git(&["worktree", "remove", "--force", "../linked"]);
    p.folay(&["-c", "paths.\"*.md\"=false", "status"]);
    p.write("note[1].md", "ordinary");
    p.git(&["add", "-A"]);
    assert_eq!(p.git(&["diff", "--cached", "--name-only"]), "note[1].md");
    assert!(!p.read(".git/info/exclude").contains("linked"));
}

#[test]
fn a_half_written_file_is_not_an_edit() {
    let w = World::new();
    let p = w.project("app");
    p.folay(&["clone", w.folder("mine", &[("A", "whole")]).path().to_str().unwrap(), "--place", "copy"]);
    let mut state: serde_json::Value = serde_json::from_str(&p.read(".git/folay/state.json")).unwrap();
    state["placed"]["A"]["writing"] = json!(true);
    p.write(".git/folay/state.json", &state.to_string());
    p.write("A", "wh");
    assert_eq!(p.status().of("A", "marks"), json!([]));
    p.folay(&["pull"]);
    assert_eq!(p.read("A"), "whole");
}

#[test]
fn projects_that_share_a_checkout_can_push_at_the_same_time() {
    let w = World::new();
    let url = w.remote("o", &[("K", "k")]);
    let c = w.checkout(&url, "overlays");
    let projects: Vec<_> = ["a", "b", "c", "d"].iter().map(|name| w.project(name)).collect();
    for p in &projects {
        p.folay(&["clone", c.path().to_str().unwrap(), "--dir", "{{ project }}"]);
        p.write("A", "1");
        p.folay(&["add", "A"]);
    }
    std::thread::scope(|scope| {
        for p in &projects {
            scope.spawn(|| p.folay(&["push"]));
        }
    });
    let after = w.checkout(&url, "after");
    assert!(["a/A", "b/A", "c/A", "d/A"].iter().all(|path| after.exists(path)));
    assert_eq!(c.git(&["status", "--porcelain"]), "");
}

#[test]
fn a_moved_project_keeps_working() {
    let w = World::new();
    let p = w.project("app");
    p.folay(&["clone", &w.remote("mine", &[("d/A", "1")]), "--place", "symlink"]);
    std::fs::rename(p.path(), w.path("moved")).unwrap();
    let moved = w.folder("moved", &[]);
    assert_eq!((moved.read("d/A").as_str(), moved.status().of("d/A", "marks")), ("1", json!([])));
    moved.write("d/A", "2");
    moved.folay(&["push"]);
    assert_eq!(moved.read("d/A"), "2");
    assert_eq!(moved.git(&["status", "--porcelain"]), "");
}
