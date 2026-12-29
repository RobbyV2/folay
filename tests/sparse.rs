use crate::world::{Dir, World};

const PATTERNS: &str = ".git/info/sparse-checkout";

fn project_with_branch(w: &World, paths: &[&str]) -> Dir {
    let p = w.project("app");
    p.git(&["switch", "-qc", "team"]);
    for path in paths {
        p.write(path, "project");
    }
    p.git(&["add", "-A"]);
    p.git(&["commit", "-qm", "team files"]);
    p.git(&["switch", "-q", "main"]);
    p
}

#[test]
fn project_side_saves_survive_switching_both_ways_without_a_watcher() {
    let w = World::new();
    let p = project_with_branch(&w, &["NOTES.md", "local.conf"]);
    let mine = w.folder("mine", &[("NOTES.md", "original"), ("local.conf", "original")]);
    p.folay(&["clone", "../mine", "--place", "sparse"]);
    assert_eq!(p.status().of("NOTES.md", "place"), "sparse");
    assert!(p.path().join("NOTES.md").is_symlink());
    assert_eq!(p.git(&["status", "--porcelain"]), "");

    p.write("local.conf", "through the link");
    p.replace("NOTES.md", "atomic save");
    assert!(!p.path().join("NOTES.md").is_symlink());
    p.git(&["switch", "-q", "team"]);
    assert_eq!(p.read("NOTES.md"), "project");
    assert_eq!(p.read("local.conf"), "project");
    assert_eq!(p.git(&["status", "--porcelain"]), "");
    p.write("NOTES.md", "team edit");
    p.git(&["switch", "-q", "team"]);
    assert_eq!(p.read("NOTES.md"), "team edit");
    p.git(&["add", "-A"]);
    p.git(&["commit", "-qm", "team edit"]);
    assert_eq!(p.git(&["show", "HEAD:NOTES.md"]), "team edit");
    assert_eq!(p.git(&["show", "HEAD:local.conf"]), "project");

    p.git(&["switch", "-q", "main"]);
    assert_eq!(p.read("NOTES.md"), "atomic save");
    assert_eq!(p.read("local.conf"), "through the link");
    assert!(p.path().join("NOTES.md").is_symlink());
    assert_eq!(p.git(&["status", "--porcelain"]), "");
    assert_eq!(mine.read("NOTES.md"), "original");
    p.folay(&["push"]);
    assert_eq!(mine.read("NOTES.md"), "atomic save");
    assert_eq!(mine.read("local.conf"), "through the link");
}

#[test]
fn a_config_error_cannot_prevent_saving_a_private_edit_on_switch() {
    let w = World::new();
    let p = project_with_branch(&w, &["local"]);
    let mine = w.folder("mine", &[("local", "original")]);
    p.folay(&["clone", "../mine", "--place", "sparse"]);
    let config = p.read(".git/folay/config.toml");
    p.replace("local", "atomic");
    p.local("[");
    p.git(&["switch", "-q", "team"]);
    assert_eq!(p.read("local"), "project");
    p.git(&["switch", "-q", "main"]);
    p.local(&config);
    p.folay(&["pull"]);
    assert_eq!(p.read("local"), "atomic");
    p.folay(&["push"]);
    assert_eq!(mine.read("local"), "atomic");
}

#[test]
fn a_branch_cannot_expose_working_links_to_staging() {
    let w = World::new();
    let p = w.project("app");
    p.git(&["switch", "-qc", "team"]);
    p.write(".gitignore", "!/notes\n!/local\n");
    p.git(&["add", ".gitignore"]);
    p.git(&["commit", "-qm", "ignore rules"]);
    p.git(&["switch", "-q", "main"]);
    w.folder("mine", &[("local", "original"), ("notes", "original")]);
    p.folay(&["clone", "../mine", "--place", "sparse"]);
    p.replace("local", "atomic");
    p.write("notes", "private");
    p.git(&["switch", "-q", "team"]);
    assert!(p.folay_fails(&["pull"]).contains(".gitignore"));
    p.git(&["add", "-A"]);
    assert_eq!(p.git(&["diff", "--cached", "--name-only"]), "");
    p.git(&["switch", "-q", "main"]);
    assert_eq!(p.read("local"), "atomic");
    assert_eq!(p.read("notes"), "private");
}

#[test]
fn cherry_picking_a_tracked_file_preserves_the_private_edit() {
    let w = World::new();
    let p = project_with_branch(&w, &["local"]);
    w.folder("mine", &[("local", "original")]);
    p.folay(&["clone", "../mine", "--place", "sparse"]);
    p.replace("local", "atomic");
    p.git(&["branch", "base"]);
    p.git(&["cherry-pick", "team"]);
    assert_eq!(p.read("local"), "project");
    p.git(&["switch", "-q", "base"]);
    assert_eq!(p.read("local"), "atomic");
    assert_eq!(p.git(&["status", "--porcelain"]), "");
}

#[test]
fn a_nested_file_survives_tracked_parents_descendants_and_siblings() {
    for tracked in ["notes", "notes/local", "notes/local/child", "notes/peer"] {
        let w = World::new();
        let p = project_with_branch(&w, &[tracked]);
        let mine = w.folder("mine", &[("notes/local", "original")]);
        p.folay(&["clone", "../mine", "--place", "sparse"]);
        p.replace("notes/local", "private");
        p.git(&["switch", "-q", "team"]);
        assert_eq!(p.read(tracked), "project", "{tracked}");
        if tracked == "notes/peer" {
            assert_eq!(p.read("notes/local"), "private");
        }
        assert_eq!(p.git(&["status", "--porcelain"]), "", "{tracked}");
        p.git(&["switch", "-q", "main"]);
        assert_eq!(p.read("notes/local"), "private", "{tracked}");
        assert_eq!(p.git(&["status", "--porcelain"]), "", "{tracked}");
        p.folay(&["push"]);
        assert_eq!(mine.read("notes/local"), "private", "{tracked}");
    }
}

#[test]
fn explicit_path_checkout_does_not_import_the_projects_file() {
    let w = World::new();
    let p = project_with_branch(&w, &["local"]);
    let mine = w.folder("mine", &[("local", "private")]);
    p.folay(&["clone", "../mine", "--place", "sparse"]);
    p.git(&["checkout", "team", "--", "local"]);
    p.folay(&["status"]);
    assert_eq!(p.read("local"), "project");
    p.git(&["switch", "-q", "main"]);
    assert_eq!(p.read("local"), "project");
    assert_eq!(p.git(&["show", ":local"]), "project");
    p.git(&["reset", "--hard", "HEAD"]);
    p.folay(&["push"]);
    assert_eq!(mine.read("local"), "private");
    assert_eq!(p.read("local"), "private");
}

#[test]
fn a_merge_cannot_stage_a_private_sparse_alias() {
    let w = World::new();
    let p = project_with_branch(&w, &["local"]);
    let mine = w.folder("mine", &[("local", "private")]);
    p.folay(&["clone", "../mine", "--place", "sparse"]);
    p.replace("local", "atomic");
    p.git(&["merge", "--ff-only", "team"]);
    p.write("unrelated", "keep");
    p.git(&["add", "unrelated"]);
    p.folay(&["pull"]);
    p.git(&["add", "-A"]);
    assert_eq!(p.git(&["show", ":local"]), "project");
    assert_eq!(mine.read("local"), "private");
    assert!(p.git(&["status", "--porcelain"]).contains("unrelated"));
}

#[test]
fn case_insensitive_checkout_uses_the_projects_spelling() {
    let w = World::new();
    let p = project_with_branch(&w, &["NOTES.md"]);
    p.git(&["config", "core.ignoreCase", "true"]);
    w.folder("mine", &[("notes.md", "original")]);
    p.folay(&["clone", "../mine", "--place", "sparse"]);
    p.replace("notes.md", "last edit");
    p.git(&["switch", "-q", "team"]);
    assert_eq!(p.read("NOTES.md"), "project");
    assert_eq!(p.git(&["status", "--porcelain"]), "");
    p.git(&["switch", "-q", "main"]);
    assert_eq!(p.read("notes.md"), "last edit");
}

#[test]
fn an_obstructed_checkout_retries_without_deleting_other_files() {
    let w = World::new();
    let p = project_with_branch(&w, &["notes"]);
    w.folder("mine", &[("notes/a", "private"), ("notes/b", "other")]);
    p.folay(&["clone", "../mine", "--place", "sparse"]);
    p.replace("notes/a", "first edit");
    p.replace("notes/b", "second edit");
    p.write("notes/unrelated", "keep");
    p.git(&["switch", "-q", "team"]);
    assert!(p.folay_fails(&["pull"]).contains("blocks the project file"));
    assert_eq!(p.read("notes/unrelated"), "keep");
    std::fs::rename(p.path().join("notes"), p.path().join("aside")).unwrap();
    p.folay(&["pull"]);
    assert_eq!(p.read("notes"), "project");
    p.git(&["switch", "-q", "main"]);
    assert_eq!(p.read("notes/a"), "first edit");
    assert_eq!(p.read("notes/b"), "second edit");
    assert_eq!(p.read("aside/unrelated"), "keep");
}

#[test]
fn parked_files_keep_their_edit_destinations() {
    let w = World::new();
    let p = project_with_branch(&w, &["shared", "personal"]);
    let corp = w.folder("corp", &[("shared", "base"), ("personal", "base")]);
    let mine = w.folder("mine", &[]);
    p.local(
        "stack = ['corp', 'mine']\n[layer.corp]\nfrom = '../corp'\n[layer.mine]\nfrom = '../mine'\n\
         [paths]\nshared = { place = 'sparse', layers = ['corp'] }\npersonal = { place = 'sparse' }\n",
    );
    p.folay(&["pull"]);
    p.replace("shared", "for corp");
    p.replace("personal", "for mine");
    p.git(&["switch", "-q", "team"]);
    p.folay(&["push"]);
    assert_eq!(p.read("personal"), "project");
    assert_eq!(p.read("shared"), "project");
    assert_eq!(p.git(&["status", "--porcelain"]), "");
    p.git(&["switch", "-q", "main"]);
    p.folay(&["push"]);
    assert_eq!(corp.read("shared"), "for corp");
    assert_eq!(corp.read("personal"), "base");
    assert_eq!(mine.read("personal"), "for mine");
    assert!(!mine.exists("shared"));
}

#[test]
fn a_users_sparse_checkout_is_never_taken_over() {
    let w = World::new();
    let p = w.project("app");
    w.folder("mine", &[("NOTES.md", "private")]);
    p.git(&["config", "core.sparseCheckout", "true"]);
    p.git(&["config", "core.sparseCheckoutCone", "false"]);
    p.write(PATTERNS, "/main.rs\n");
    let config = p.read(".git/config");
    let index = p.git(&["ls-files", "-v"]);
    assert!(p.folay_fails(&["clone", "../mine", "--place", "sparse"]).contains("sparse"));
    assert_eq!(p.read(PATTERNS), "/main.rs\n");
    assert_eq!(p.read(".git/config"), config);
    assert_eq!(p.git(&["ls-files", "-v"]), index);
    assert!(!p.exists("NOTES.md"));
}

#[test]
fn previews_and_returning_to_copy_leave_no_sparse_patterns() {
    let w = World::new();
    let p = w.project("app");
    w.folder("mine", &[("NOTES.md", "private")]);
    p.folay(&["clone", "../mine", "--place", "copy"]);
    let config = p.read(".git/config");
    p.folay(&["--dry-run", "add", "--place", "sparse", "NOTES.md"]);
    assert_eq!(p.read(".git/config"), config);
    assert!(!p.exists(PATTERNS) && !p.exists(".git/config.worktree"));
    assert!(!p.path().join("NOTES.md").is_symlink());

    p.folay(&["add", "--place", "sparse", "NOTES.md"]);
    assert!(p.path().join("NOTES.md").is_symlink());
    assert!(p.read(PATTERNS).contains("NOTES.md"));
    assert_eq!(p.git(&["config", "--bool", "core.sparseCheckout"]), "true");
    p.replace("NOTES.md", "latest");
    p.folay(&["add", "--place", "copy", "NOTES.md"]);
    assert_eq!(p.read("NOTES.md"), "latest");
    assert!(!p.path().join("NOTES.md").is_symlink());
    assert!(!p.exists(PATTERNS));
    assert!(!p.git(&["config", "--list"]).contains("core.sparsecheckout=true"));
    assert_eq!(p.git(&["status", "--porcelain"]), "");
}

#[test]
fn removed_worktrees_leave_no_sparse_include() {
    let w = World::new();
    let p = w.project("app");
    w.folder("mine", &[("local", "private")]);
    p.folay(&["clone", "../mine", "--place", "copy"]);
    p.folay(&["add", "--place", "sparse", "local"]);
    for name in ["gone", "live"] {
        p.git(&["worktree", "add", "-q", "-b", name, &format!("../{name}")]);
    }
    let gone = "includeIf.gitdir:./worktrees/gone.path";
    let live = "includeIf.gitdir:./worktrees/live.path";
    let custom = "includeIf.gitdir:./worktrees/custom.path";
    p.git(&["config", "--local", custom, "worktrees/other/folay/sparse"]);
    p.git(&["config", "--local", "--add", custom, "worktrees/custom/folay/sparse"]);
    assert_eq!(p.git(&["config", "--local", gone]), "worktrees/gone/folay/sparse");
    p.git(&["worktree", "remove", "../gone"]);
    p.folay(&["add", "--place", "copy", "local"]);
    p.git_fails(&["config", "--local", gone]);
    assert_eq!(p.git(&["config", "--local", live]), "worktrees/live/folay/sparse");
    assert_eq!(
        p.git(&["config", "--local", "--get-all", custom]),
        "worktrees/other/folay/sparse\nworktrees/custom/folay/sparse"
    );
}

#[test]
fn sparse_files_wait_alone_where_another_tool_owns_the_hooks_or_the_patterns() {
    let w = World::new();
    let p = w.project("app");
    let mine = w.folder("mine", &[("S", "1"), ("X", "1")]);
    p.git(&["config", "core.hooksPath", "../hooks"]);
    p.local("stack = ['mine']\n[layer.mine]\nfrom = '../mine'\n[paths]\nS = { place = 'sparse' }\n");
    assert!(p.folay_fails(&["pull"]).starts_with("folay: S: sparse placement requires local hooks"));
    assert!(p.read("X") == "1" && !p.exists("S") && !p.exists(PATTERNS));
    p.folay(&["config", "--to", "local", "paths.S.place", "copy"]);
    assert_eq!(p.read("S"), "1");

    p.git(&["config", "--unset", "core.hooksPath"]);
    p.folay(&["config", "--to", "local", "paths.S.place", "sparse"]);
    let patterns = p.read(PATTERNS);
    p.write(PATTERNS, "/main.rs\n");
    p.write("S", "2");
    p.write("X", "2");
    assert!(p.folay_fails(&["push"]).contains("S: "));
    assert_eq!((mine.read("S").as_str(), mine.read("X").as_str(), p.read("S").as_str()), ("2", "2", "2"));
    assert_eq!(p.read(PATTERNS), "/main.rs\n");
    p.write(PATTERNS, &patterns);
    p.folay(&["pull"]);
}
