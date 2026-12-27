use std::fs;
use std::path::PathBuf;

use crate::world::{Dir, World};

const FILES: &[(&str, &str)] = &[("notes/sub", "original"), ("NOTES.md", "original")];
const CONFIG: &str = "stack = ['mine']\n[layer.mine]\nfrom = '../mine'\n[paths]\n\
                      'notes/' = { place = 'directory' }\n'NOTES.md' = { place = 'backed' }\n";

fn working_file(project: &Dir, path: &str) -> PathBuf {
    let file = PathBuf::from(project.folay(&["path", path]));
    let git = PathBuf::from(project.git(&["rev-parse", "--absolute-git-dir"]));
    assert_eq!(file, git.join("folay/working").join(path));
    assert!(file.is_file() && !file.is_symlink());
    file
}

#[test]
fn atomic_saves_survive_an_immediate_switch_to_a_branch_that_owns_the_paths() {
    for tracked in ["notes/sub", "notes/sibling"] {
        let w = World::new();
        let p = w.project("app");
        let mine = w.folder("mine", FILES);
        p.git(&["switch", "-qc", "team"]);
        p.write(tracked, "project");
        p.write("NOTES.md", "public");
        p.git(&["add", "-A"]);
        p.git(&["commit", "-qm", "team notes"]);
        p.git(&["switch", "-q", "main"]);
        p.local(CONFIG);
        p.folay(&["pull"]);
        assert!(p.path().join("notes").is_symlink() && p.path().join("NOTES.md").is_symlink());
        assert_eq!(p.git(&["status", "--porcelain"]), "");
        let sub = working_file(&p, "notes/sub");
        let standalone = working_file(&p, "NOTES.md");

        p.write("notes/new", "new");
        p.replace("notes/sub", "edited");
        p.replace(standalone.to_str().unwrap(), "private");
        p.git(&["switch", "-q", "team"]);
        p.folay(&["status"]);
        p.folay(&["pull"]);
        p.folay(&["push"]);
        assert_ne!(mine.read("notes/sub"), "project");
        assert_ne!(mine.read("NOTES.md"), "public");
        assert!(!mine.exists("notes/sibling"));
        assert_eq!(p.read(tracked), "project");
        assert_eq!(p.read("NOTES.md"), "public");
        assert!(!p.exists("notes/new"));
        if tracked == "notes/sibling" {
            assert!(!p.exists("notes/sub"));
        }
        assert_eq!(fs::read_to_string(&sub).unwrap(), "edited");
        assert_eq!(fs::read_to_string(&standalone).unwrap(), "private");
        p.git(&["add", "-A"]);
        assert_eq!(p.git(&["diff", "--cached", "--name-only"]), "");

        p.git(&["switch", "-q", "main"]);
        p.folay(&["pull"]);
        assert_eq!(p.read("notes/sub"), "edited");
        assert_eq!(p.read("notes/new"), "new");
        assert_eq!(p.read("NOTES.md"), "private");
        assert_eq!(working_file(&p, "NOTES.md"), standalone);
        p.folay(&["push"]);
        assert_eq!(mine.read("notes/sub"), "edited");
        assert_eq!(mine.read("notes/new"), "new");
        assert_eq!(mine.read("NOTES.md"), "private");
        assert!(!mine.exists("notes/sibling"));
    }
}

#[test]
fn working_files_follow_their_edit_routes() {
    let w = World::new();
    let p = w.project("app");
    let corp = w.folder("corp", FILES);
    let mine = w.folder("mine", &[]);
    p.local(
        "stack = ['corp', 'mine']\n[layer.corp]\nfrom = '../corp'\n[layer.mine]\nfrom = '../mine'\n\
         [paths]\n'notes/' = { place = 'directory', layers = ['corp'] }\n'NOTES.md' = { place = 'backed' }\n",
    );
    p.folay(&["pull"]);
    p.replace("notes/sub", "shared");
    p.write("notes/deep/new", "added");
    p.write("NOTES.md", "personal");
    assert_eq!(corp.read("notes/sub"), "original");
    assert_eq!(corp.read("NOTES.md"), "original");
    p.folay(&["push"]);
    assert_eq!(corp.read("notes/sub"), "shared");
    assert_eq!(corp.read("notes/deep/new"), "added");
    assert!(!mine.exists("notes"));
    assert_eq!(mine.read("NOTES.md"), "personal");
    assert_eq!(corp.read("NOTES.md"), "original");
}

#[test]
fn changing_a_layer_default_includes_new_files_in_the_outgoing_folder() {
    for place in ["copy", "backed"] {
        let w = World::new();
        let p = w.project("app");
        let mine = w.folder("mine", &[("notes/a", "original")]);
        let config = "stack=['mine']\n[layer.mine]\nfrom='../mine'\nplace='directory'\n";
        p.local(config);
        p.folay(&["pull"]);
        p.write("notes/new", "private");
        p.local(&config.replace("directory", place));
        p.folay(&["push"]);
        p.git(&["add", "-A"]);
        assert_eq!(p.git(&["diff", "--cached", "--name-only"]), "");
        assert_eq!(mine.read("notes/new"), "private");
        assert_eq!(p.read("notes/new"), "private");
    }
}

#[test]
fn linked_worktrees_have_independent_working_files() {
    let w = World::new();
    let p = w.project("app");
    let url = w.remote("mine", &[("notes/sub", "original")]);
    p.folay(&["clone", &url, "--place", "directory"]);
    p.git(&["worktree", "add", "-q", "-b", "topic", "../other"]);
    let other = p.at("../other");
    other.folay(&["pull"]);
    assert_ne!(working_file(&p, "notes/sub"), working_file(&other, "notes/sub"));
    p.replace("notes/sub", "main");
    other.replace("notes/sub", "topic");
    other.folay(&["push"]);
    assert_eq!(p.read("notes/sub"), "main");
    assert_eq!(w.checkout(&url, "check").read("notes/sub"), "topic");
}

#[test]
fn switching_placement_preserves_existing_files_and_previews_leave_them_in_place() {
    let w = World::new();
    let p = w.project("app");
    let mine = w.folder("mine", FILES);
    p.write("notes/sub", "here first");
    p.write("notes/extra", "extra");
    p.write("NOTES.md", "local");
    p.local(CONFIG);
    p.folay(&["--dry-run", "pull"]);
    assert!(!p.exists(".git/folay/working"));
    assert_eq!(p.read("notes/sub"), "here first");
    assert_eq!(p.read("NOTES.md"), "local");
    p.folay(&["pull"]);
    assert_eq!(p.read("notes/sub"), "here first");
    assert_eq!(p.read("NOTES.md"), "local");
    p.replace("notes/sub", "latest");
    p.local(&CONFIG.replace("directory", "copy").replace("backed", "copy"));
    p.folay(&["--dry-run", "pull"]);
    assert!(p.path().join("notes").is_symlink() && p.path().join("NOTES.md").is_symlink());
    p.folay(&["pull"]);
    assert!(!p.path().join("notes").is_symlink() && !p.path().join("NOTES.md").is_symlink());
    assert_eq!(p.read("notes/sub"), "latest");
    assert_eq!(p.read("notes/extra"), "extra");
    assert_eq!(p.read("NOTES.md"), "local");
    assert_eq!(mine.read("notes/sub"), "original");
    assert_eq!(mine.read("NOTES.md"), "original");
}

#[test]
fn an_editor_replacing_the_file_link_is_reconciled_before_a_read_or_layout_change() {
    let w = World::new();
    let p = w.project("app");
    let mine = w.folder("mine", FILES);
    p.local(CONFIG);
    p.folay(&["pull"]);
    let file = working_file(&p, "NOTES.md");
    p.replace("NOTES.md", "atomic");
    p.folay(&["--dry-run", "status"]);
    assert_eq!(fs::read_to_string(&file).unwrap(), "original");
    assert_eq!(p.status().of("NOTES.md", "marks"), serde_json::json!(["edited"]));
    assert_eq!(fs::read_to_string(&file).unwrap(), "atomic");
    assert!(p.path().join("NOTES.md").is_symlink());
    assert!(!p.exists(".git/folay/set-aside"));
    p.replace("NOTES.md", "second");
    p.folay(&["add", "--place", "copy", "NOTES.md"]);
    assert_eq!(p.read("NOTES.md"), "second");
    assert!(!file.exists());
    p.folay(&["push"]);
    assert_eq!(mine.read("NOTES.md"), "second");
}

#[test]
fn a_file_link_and_a_folder_link_can_replace_each_other() {
    let w = World::new();
    let p = w.project("app");
    let mine = w.folder("mine", &[("d/a", "A"), ("d/sub/b", "B")]);
    p.folay(&["clone", "../mine", "--place", "backed"]);
    for place in ["directory", "backed", "directory", "copy"] {
        p.write("d/a", place);
        p.folay(&["config", "--to", "local", "layer.mine.place", place]);
        assert_eq!(p.path().join("d").is_symlink(), place == "directory");
        assert_eq!(p.path().join("d/sub/b").is_symlink(), place == "backed");
        assert_eq!(p.read("d/a"), place);
        assert_eq!(p.read("d/sub/b"), "B");
        assert_eq!(p.git(&["status", "--porcelain"]), "");
    }
    assert_eq!(mine.read("d/a"), "A");
    assert!(!p.exists(".git/folay/working/d"));
}

#[cfg(unix)]
#[test]
fn a_directory_move_preserves_existing_relative_links() {
    let w = World::new();
    let p = w.project("app");
    w.folder("mine", &[]);
    p.write("top", "local");
    p.write("notes/sub", "draft");
    std::os::unix::fs::symlink("../top", p.path().join("notes/link")).unwrap();
    p.folay(&["clone", "../mine", "--place", "copy"]);
    p.folay_fails(&["add", "--place", "directory", "notes"]);
    p.folay(&["push"]);
    assert!(!p.path().join("notes").is_symlink());
    assert!(!w.path("mine/notes").exists());
    assert_eq!(p.read("notes/link"), "local");
    assert_eq!(p.read("notes/sub"), "draft");
}

#[test]
fn a_later_collision_leaves_earlier_files_in_place() {
    let w = World::new();
    let p = w.project("app");
    w.folder("mine", &[("A", "original"), ("Z", "original")]);
    p.write("A", "local");
    p.write("Z/sub", "unrelated");
    p.local("stack = ['mine']\n[layer.mine]\nfrom = '../mine'\nplace = 'backed'\n");
    p.folay_fails(&["pull"]);
    assert!(!p.path().join("A").is_symlink());
    assert_eq!(p.read("A"), "local");
    assert_eq!(p.read("Z/sub"), "unrelated");
}

#[test]
fn private_files_without_a_record_are_never_overwritten() {
    let w = World::new();
    let p = w.project("app");
    w.folder("mine", FILES);
    p.write(".git/folay/working/NOTES.md", "private");
    p.write(".git/folay/working/notes/sub", "draft");
    p.local(CONFIG);
    p.folay_fails(&["pull"]);
    assert_eq!(p.read(".git/folay/working/NOTES.md"), "private");
    assert_eq!(p.read(".git/folay/working/notes/sub"), "draft");
    assert!(!p.exists("notes") && !p.exists("NOTES.md"));
}

#[cfg(unix)]
#[test]
fn changing_a_hardlink_to_a_backed_file_preserves_execution() {
    use std::os::unix::fs::PermissionsExt;

    let w = World::new();
    let p = w.project("app");
    let mine = w.folder("mine", &[("run", "#!/bin/sh\n")]);
    fs::set_permissions(mine.path().join("run"), fs::Permissions::from_mode(0o755)).unwrap();
    p.folay(&["clone", "../mine", "--place", "hardlink"]);
    p.folay(&["config", "--to", "local", "layer.mine.place", "backed"]);
    let file = working_file(&p, "run");
    assert_ne!(fs::metadata(file).unwrap().permissions().mode() & 0o100, 0);
    assert_eq!(p.status().of("run", "marks"), serde_json::json!([]));
}

#[test]
fn adopting_existing_hardlinks_keeps_edits_private() {
    let w = World::new();
    let p = w.project("app");
    let mine = w.folder("mine", FILES);
    fs::create_dir(p.path().join("notes")).unwrap();
    for (name, _) in FILES {
        fs::hard_link(mine.path().join(name), p.path().join(name)).unwrap();
    }
    p.local(CONFIG);
    p.folay(&["pull"]);
    for (name, original) in FILES {
        p.write(name, "private");
        assert_eq!(mine.read(name), *original);
    }
}

#[cfg(unix)]
#[test]
fn backing_links_cannot_redirect_into_other_working_files_or_git_metadata() {
    use std::os::unix::fs::symlink;

    let w = World::new();
    let mine = w.folder("mine", FILES);
    symlink("sub", mine.path().join("notes/local")).unwrap();
    let p = w.project("app");
    p.local(CONFIG);
    p.folay(&["pull"]);
    p.folay(&["pull"]);
    assert_eq!(p.read("notes/local"), "original");
    symlink("../NOTES.md", mine.path().join("notes/foreign")).unwrap();
    assert!(p.folay_fails(&["pull"]).contains("foreign"));
    assert!(!p.exists("notes/foreign"));

    let standalone = w.project("other");
    symlink("NOTES.md", mine.path().join("alias")).unwrap();
    standalone.local("stack = ['mine']\n[layer.mine]\nfrom = '../mine'\n[paths]\nalias = {place='backed'}\n");
    assert!(standalone.folay_fails(&["pull"]).contains("alias"));
    assert!(!standalone.exists(".git/folay/working/alias"));
}

#[test]
fn a_private_folder_is_a_valid_starting_directory_even_in_a_linked_worktree() {
    let w = World::new();
    let p = w.project("app");
    w.folder("mine", &[("notes/deep/doc", "file")]);
    p.folay(&["clone", "../mine", "--place", "directory"]);
    p.git(&["worktree", "add", "-q", "-b", "other", "../other"]);
    let wt = p.at("../other");
    wt.folay(&["pull"]);
    for project in [&p, &wt] {
        let folder = project.at("notes/deep");
        assert_eq!(folder.folay(&["get", "doc"]), "file");
        assert_eq!(folder.folay(&["path", "doc"]), project.folay(&["path", "notes/deep/doc"]));
        assert!(folder.folay(&["status", "doc"]).contains("notes/deep/doc"));
        folder.folay_fails(&["get", "../../.git/config"]);
    }
}

#[test]
fn switching_away_after_a_status_keeps_atomic_edits() {
    let w = World::new();
    let p = w.project("app");
    w.folder("mine", FILES);
    p.git(&["switch", "-qc", "project"]);
    p.write("NOTES.md", "public");
    p.git(&["add", "NOTES.md"]);
    p.git(&["commit", "-qm", "public notes"]);
    p.git(&["switch", "-q", "main"]);
    p.local(CONFIG);
    p.folay(&["pull"]);
    p.replace("NOTES.md", "changed through a replacement");
    p.folay(&["status"]);
    p.git(&["switch", "-q", "project"]);
    assert_eq!(p.read("NOTES.md"), "public");
    p.git(&["switch", "-q", "main"]);
    p.folay(&["pull"]);
    assert_eq!(p.read("NOTES.md"), "changed through a replacement");
}

#[test]
fn a_collision_at_an_ancestor_parks_the_private_tree() {
    let w = World::new();
    let p = w.project("app");
    w.folder("mine", &[("d/notes/a", "mine")]);
    p.git(&["switch", "-qc", "project"]);
    p.write("d", "project");
    p.git(&["add", "d"]);
    p.git(&["commit", "-qm", "ancestor"]);
    p.git(&["switch", "-q", "main"]);
    p.local("stack=['mine']\n[layer.mine]\nfrom='../mine'\n[paths]\n'd/notes/'={place='directory'}\n");
    p.folay(&["pull"]);
    p.replace("d/notes/a", "private");
    // Older Git versions may decline to replace the parent. Even a forced checkout only loses the link.
    p.git(&["switch", "-qf", "project"]);
    p.folay(&["pull"]);
    assert_eq!(p.read("d"), "project");
    p.git(&["switch", "-q", "main"]);
    p.folay(&["pull"]);
    assert_eq!(p.read("d/notes/a"), "private");
}

#[test]
fn a_detached_file_keeps_concurrent_edits_to_the_private_copy() {
    let w = World::new();
    let p = w.project("app");
    w.folder("mine", FILES);
    p.local(CONFIG);
    p.folay(&["pull"]);
    let file = working_file(&p, "NOTES.md");
    p.replace("NOTES.md", "public path");
    fs::write(&file, "working path").unwrap();
    p.folay(&["pull"]);
    assert_eq!(p.read("NOTES.md"), "public path");
    assert_eq!(p.read(".git/folay/set-aside/working/NOTES.md"), "working path");
}

#[test]
fn rejected_placements_cannot_queue_a_later_push() {
    let w = World::new();
    let p = w.project("app");
    let mine = w.folder("mine", &[]);
    p.folay(&["clone", "../mine", "--place", "copy"]);
    p.write(".gitignore", "*.private\n!/notes\n");
    p.write("new.private", "unpublished");
    p.write("notes/a", "unpublished");
    p.write("unrelated", "keep this edit");
    p.folay(&["add", "unrelated"]);
    p.folay_fails(&["add", "--place", "protected", "new.private"]);
    p.folay_fails(&["add", "--place", "directory", "notes"]);
    p.folay(&["push"]);
    assert!(!mine.exists("new.private") && !mine.exists("notes/a"));
    assert_eq!(p.read("new.private"), "unpublished");
    assert_eq!(p.read("notes/a"), "unpublished");
    assert_eq!(mine.read("unrelated"), "keep this edit");
}

#[test]
fn rejected_protection_restores_the_previous_working_link() {
    let w = World::new();
    let p = w.project("app");
    let mine = w.folder("mine", FILES);
    p.local(CONFIG);
    p.folay(&["pull"]);
    p.write(".gitignore", "/NOTES.md\n/notes/sub\n");
    for (root, path) in [("NOTES.md", "NOTES.md"), ("notes", "notes/sub")] {
        let working = working_file(&p, path);
        p.write(path, "local edit");
        assert!(p.folay_fails(&["add", "--place", "protected", root]).contains("check-ignore"));
        assert!(p.path().join(root).is_symlink());
        assert_eq!(working_file(&p, path), working);
        assert_eq!(p.read(path), "local edit");
        assert_eq!(mine.read(path), "original");
    }
    p.folay(&["push"]);
    assert_eq!(mine.read("NOTES.md"), "local edit");
    assert_eq!(mine.read("notes/sub"), "local edit");
}

#[test]
fn rejecting_a_rule_keeps_unpublished_edits_for_inactive_layers() {
    let w = World::new();
    let p = w.project("app");
    let mine = w.folder("mine", &[]);
    w.folder("other", &[]);
    let config = "stack=['mine']\n[layer.mine]\nfrom='../mine'\nplace='copy'\n";
    p.local(config);
    p.write("draft", "pending");
    p.folay(&["add", "draft"]);
    p.local(&config.replace("mine", "other"));
    p.folay(&["pull"]);
    p.write(".gitignore", "*.private\n");
    p.write("rejected.private", "stay local");
    p.folay_fails(&["add", "--place", "protected", "rejected.private"]);
    fs::remove_file(p.path().join("draft")).unwrap();
    p.local(config);
    p.folay(&["push"]);
    assert_eq!(mine.read("draft"), "pending");
}
