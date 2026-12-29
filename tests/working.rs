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
fn an_edit_belongs_to_its_branch_even_when_the_next_one_has_the_same_text() {
    for place in ["directory", "copy", "symlink"] {
        let w = World::new();
        let p = w.project("app");
        let mine = w.folder("mine", &[("main/notes/a", "one"), ("team/notes/a", "two")]);
        p.local(&CONFIG.replace("directory", place).replace("../mine'", "../mine'\ndir = '{{ branch }}'"));
        p.folay(&["pull"]);
        p.replace("notes/a", "two");
        p.git(&["switch", "-qc", "team"]);
        p.folay(&["sync"]);
        assert_eq!(mine.read("main/notes/a"), "one", "{place}");
        p.git(&["switch", "-q", "main"]);
        p.folay(&["sync"]);
        assert_eq!((p.read("notes/a").as_str(), mine.read("main/notes/a").as_str()), ("two", "two"), "{place}");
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
fn an_interrupted_link_keeps_only_a_different_file_aside() {
    let w = World::new();
    let p = w.project("app");
    let mine = w.folder("mine", &[("A", "same"), ("B", "now"), ("C", "known")]);
    p.folay(&["clone", "../mine", "--place", "symlink"]);
    p.write(".A.folay~", "same");
    p.write(".B.folay~", "before");
    p.write(".C.folay~", "known");
    p.replace("C", "latest");
    p.folay(&["sync"]);
    assert!(!p.exists(".git/folay/set-aside/mine/A"));
    assert_eq!(p.read(".git/folay/set-aside/mine/B"), "before");
    assert!(!p.exists(".git/folay/set-aside/mine/C"));
    assert_eq!(mine.read("C"), "latest");
    assert!(!p.exists(".A.folay~") && !p.exists(".B.folay~"));
}

#[test]
#[cfg(unix)]
fn atomic_saves_while_merging_keep_the_other_devices_line() {
    let w = World::new();
    let p = w.project("app");
    let url = w.remote("mine", &[("app/N", "one\n2\n3\n")]);
    let other = w.checkout(&url, "other");
    w.checkout(&url, "mine");
    p.local("stack = ['mine']\n[layer.mine]\nfrom = '../mine'\ndir = 'app'\npush = ['change']\n");
    p.folay(&["pull"]);
    other.write("app/N", "one\n2\nthree\n");
    other.publish("last line");
    p.replace("N", "first\n2\n3\n");
    let path = w.path_with_git(
        r#"save() { printf '%s\n2\n3\n' "$1" > "$FILE.new" && mv "$FILE.new" "$FILE"; }
case "$1" in
    push) save second ;;
    merge-file) if grep -q '^second$' ours; then save third; fi ;;
esac
exec git "$@""#,
    );
    let file = p.path().join("N");
    p.folay_env(&["sync", "--on", "change"], &[("PATH", &path), ("FILE", file.as_os_str())]);
    p.folay(&["sync"]);
    other.git(&["pull", "-q"]);
    assert_eq!(other.read("app/N"), "third\n2\nthree\n");
}

#[test]
fn an_atomic_undo_after_writing_through_a_link_reaches_the_layer() {
    for place in ["symlink", "hardlink"] {
        let w = World::new();
        let p = w.project("app");
        let url = w.remote("mine", &[("app/A", "original"), ("app/B", "original")]);
        let other = w.checkout(&url, "other");
        p.folay(&["clone", &url, "--dir", "app", "--place", place]);
        p.replace("B", "next");
        p.folay(&["push"]);
        for (path, text) in [("A", "original"), ("B", "next")] {
            p.write(path, "temporary");
            p.replace(path, text);
        }
        p.folay(&["push"]);
        other.git(&["pull", "-q"]);
        for (dir, a, b) in [(&p, "A", "B"), (&other, "app/A", "app/B")] {
            assert_eq!((dir.read(a).as_str(), dir.read(b).as_str()), ("original", "next"), "{place}");
        }
        other.write("app/A", "incoming");
        other.publish("incoming");
        p.folay(&["pull"]);
        assert_eq!(p.read("A"), "incoming", "{place}");
    }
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
fn status_marks_private_files_missing_when_the_project_link_is_gone() {
    let w = World::new();
    let p = w.project("app");
    w.folder("mine", FILES);
    p.local(CONFIG);
    p.folay(&["pull"]);
    p.git(&["clean", "-qfdx"]);
    let status = p.status();
    for (path, _) in FILES {
        assert_eq!(status.of(path, "marks"), serde_json::json!(["missing"]));
    }
    p.write("notes", "in the way");
    let shown = p.folay(&["status", "notes/sub"]);
    assert!(shown.contains("missing") && shown.contains("notes: cannot replace"), "{shown}");
    fs::remove_file(p.path().join("notes")).unwrap();
    p.folay(&["pull"]);
    assert!(p.folay(&["status"]).ends_with("2 paths as in the layers"));
}

#[test]
fn a_collision_blocks_its_own_name_and_no_other() {
    let w = World::new();
    let p = w.project("app");
    w.folder("mine", &[("A", "original"), ("Z", "original")]);
    p.write("A", "local");
    p.write("Z/sub", "unrelated");
    p.local("stack = ['mine']\n[layer.mine]\nfrom = '../mine'\nplace = 'backed'\n");
    assert!(p.folay_fails(&["pull"]).starts_with("A: was here before"));
    assert!(p.folay_fails(&["pull"]).starts_with("folay: Z: cannot replace"));
    assert!(p.path().join("A").is_symlink());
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

#[cfg(unix)]
#[test]
fn links_to_and_through_private_files_belong_to_the_project() {
    use std::os::unix::fs::symlink;

    let rules = "'.agents/' = { place = 'directory' }\n'notes/' = { place = 'directory', link = 'project' }\n";
    for (place, in_place) in [("backed", false), ("sparse", false), ("backed", true)] {
        let w = World::new();
        let url = w.remote("mine", &[("CLAUDE.md", "rules"), (".agents/skills/s", "skill"), ("notes/a", "note")]);
        let mine = w.checkout(&url, "mine");
        fs::create_dir(mine.path().join(".claude")).unwrap();
        for (link, target) in [
            ("AGENTS.md", "CLAUDE.md"),
            (".claude/skills", "../.agents/skills"),
            ("notes/guide", "../CLAUDE.md"),
            ("notes/skill", "../.agents/skills/s"),
        ] {
            symlink(target, mine.path().join(link)).unwrap();
        }
        mine.publish("links");
        let p = w.project("app");
        let from = if in_place { url.as_str() } else { "../mine" };
        p.local(&format!(
            "stack = ['mine']\n[layer.mine]\nfrom = '{from}'\n[paths]\n{rules}'CLAUDE.md' = {{ place = '{place}' }}\n"
        ));
        p.folay(&["pull"]);
        symlink("CLAUDE.md", p.path().join("GEMINI.md")).unwrap();
        symlink("../CLAUDE.md", p.path().join("notes/new")).unwrap();
        p.folay(&["add", "GEMINI.md"]);
        assert_eq!(p.folay(&["pull"]), "");
        for link in ["AGENTS.md", "GEMINI.md", "notes/guide", "notes/new"] {
            assert_eq!(p.read(link), "rules", "{link}");
        }
        assert_eq!((p.read(".claude/skills/s"), p.read("notes/skill")), ("skill".into(), "skill".into()));
        p.folay(&["push"]);
        mine.git(&["pull", "-q"]);
        for (link, target) in [("GEMINI.md", "CLAUDE.md"), ("notes/new", "../CLAUDE.md")] {
            assert_eq!(fs::read_link(mine.path().join(link)).unwrap(), PathBuf::from(target));
        }
    }
}

#[test]
fn a_folder_at_the_name_of_a_folder_link_joins_the_private_one() {
    let w = World::new();
    let p = w.project("app");
    p.git(&["switch", "-qc", "team"]);
    p.write("notes/tracked", "project");
    p.git(&["add", "notes"]);
    p.git(&["commit", "-qm", "notes"]);
    p.git(&["switch", "-q", "main"]);
    let mine = w.folder("mine", &[("notes/a", "1"), ("notes/b", "1"), ("notes/in/c", "1"), ("X", "1")]);
    p.local(&format!("{CONFIG}'notes/d' = false\n"));
    p.folay(&["pull"]);
    p.write("notes/a", "private edit");
    p.write("notes/d", "private edit");
    p.git(&["switch", "-q", "team"]);
    for (name, text) in [("a", "later"), ("b", "later"), ("in", "a file"), ("d/e", "in a folder"), ("new/f", "new")] {
        p.write(&format!("notes/{name}"), text);
    }
    p.git(&["switch", "-q", "main"]);
    // A git that has not finished may be about to call this file the project's.
    p.write("notes/tracked", "project");
    p.write(".git/index.lock", "");
    assert!(p.folay_fails(&["pull"]).contains("git is at work"));
    assert_eq!(p.read("notes/tracked"), "project");
    fs::remove_file(p.path().join(".git/index.lock")).unwrap();
    fs::remove_file(p.path().join("notes/tracked")).unwrap();
    p.write("X", "edited");
    p.folay(&["push"]);
    assert!(p.path().join("notes").is_symlink());
    for folder in [&p, &mine] {
        for (name, text) in [("notes/a", "later"), ("notes/b", "later"), ("notes/in/c", "1"), ("notes/new/f", "new")] {
            assert_eq!(folder.read(name), text, "{name}");
        }
    }
    assert_eq!((p.read("notes/d/e").as_str(), mine.read("X").as_str()), ("in a folder", "edited"));
    let aside = p.at(".git/folay/set-aside/working/notes");
    for (name, text) in [("a", "private edit"), ("b", "1"), ("d", "private edit"), ("in", "a file")] {
        assert_eq!(aside.read(name), text, "{name}");
    }
}

#[test]
fn files_that_git_or_a_rule_leaves_out_stay_in_the_private_folder() {
    let w = World::new();
    w.folder("home", &[("config/git/ignore", "*.swp\n")]);
    let url = w.remote(
        "mine",
        &[(".gitignore", "*.log\n!keep.swp\n"), ("app/notes/.gitignore", "tmp/\n"), ("app/notes/a", "1")],
    );
    let mine = w.checkout(&url, "mine");
    let p = w.project("app");
    for from in ["../mine", &url] {
        let config = CONFIG.replace("../mine'", &format!("{from}'\ndir = 'app'"));
        p.local(&(config + "'notes/out' = false\n'**/own/' = false\n"));
        p.folay(&["pull"]);
        for name in [".a.swp", "keep.swp", "x.log", "tmp/x", "sub/tmp/x", "out", "own/x", "new"] {
            p.write(&format!("notes/{name}"), from);
        }
        p.folay(&["push"]);
        assert_eq!(p.read("notes/.a.swp"), from);
        assert!(p.folay(&["status"]).ends_with("\n4 paths as in the layers"));
    }
    mine.git(&["pull", "-q"]);
    let sent = mine.git(&["ls-files", "app/notes"]);
    assert_eq!(sent, "app/notes/.gitignore\napp/notes/a\napp/notes/keep.swp\napp/notes/new");
    // A layer that is no repository has only the ignore files of the folder and of the user.
    let q = w.project("other");
    w.folder("plain", &[("notes/a", "1")]);
    q.local(&CONFIG.replace("../mine", "../plain"));
    q.folay(&["pull"]);
    for name in [".a.swp", "x.log", ".gitignore", "tmp/x"] {
        q.write(&format!("notes/{name}"), "tmp/\n");
    }
    q.folay(&["push"]);
    let plain = w.folder("plain/notes", &[]);
    assert!(plain.exists(".gitignore") && plain.exists("x.log") && !plain.exists("tmp") && !plain.exists(".a.swp"));
}

#[cfg(unix)]
#[test]
fn a_file_that_git_cannot_judge_waits_and_does_not_make_ignored_files_new() {
    let w = World::new();
    let url = w.remote("mine", &[(".gitignore", "*.key\n"), ("p/notes/v1/a", "1")]);
    let other = w.checkout(&url, "other");
    std::os::unix::fs::symlink("v1", other.path().join("p/notes/current")).unwrap();
    other.publish("link");
    let p = w.project("app");
    p.local(&CONFIG.replace("../mine'", &format!("{url}'\ndir = 'p'")));
    p.folay(&["pull"]);
    fs::remove_file(p.path().join("notes/current")).unwrap();
    for name in ["a.key", "current/n", "current/b.key", "z.key", "new"] {
        p.write(&format!("notes/{name}"), "1");
    }
    // The layer has a link where the folder is now, and git does not look beyond it.
    assert!(p.folay_fails(&["push"]).contains("notes/current/n: git cannot say yet whether mine ignores it"));
    let sent = || w.folder("mine.git", &[]).git(&["ls-tree", "-r", "--name-only", "main", "p/"]);
    assert_eq!(sent(), "p/notes/new\np/notes/v1/a");
    p.folay(&["push"]);
    assert_eq!(sent(), "p/notes/current/n\np/notes/new\np/notes/v1/a");
    assert_eq!(p.folay(&["push"]), "");
    assert!(p.exists("notes/a.key") && p.exists("notes/current/b.key"));
}

#[cfg(target_os = "linux")]
#[test]
fn status_lists_files_with_names_that_no_overlay_can_have() {
    use std::os::unix::ffi::OsStrExt;

    for place in ["copy", "directory"] {
        let w = World::new();
        let p = w.project("app");
        let mine = w.folder("mine", &[("notes/a", "1")]);
        p.local(&CONFIG.replace("directory", place));
        p.folay(&["pull"]);
        for name in [&b"back\\slash"[..], b"new\nline", b"caf\xE9", b"x.folay~", b"plain"] {
            fs::write(p.path().join("notes").join(std::ffi::OsStr::from_bytes(name)), "1").unwrap();
        }
        p.folay(&["push"]);
        let names = ["notes/back\\slash", "notes/caf\u{fffd}", "notes/new\nline", "notes/x.folay~"];
        assert_eq!(p.status().0["skipped"], serde_json::json!(names), "{place}");
        let shown = p.folay(&["status", "notes"]);
        assert!(
            shown.contains("  notes/new?line: not part of the overlay") && !shown.contains("plain: not"),
            "{shown}"
        );
        assert_eq!(fs::read_dir(mine.path().join("notes")).unwrap().count(), 2);
    }
}

#[cfg(unix)]
#[test]
fn repositories_and_special_files_in_a_private_folder_are_skipped() {
    let w = World::new();
    let p = w.project("app");
    let mine = w.folder("mine", &[("notes/a", "1"), ("X", "1")]);
    p.local(CONFIG);
    p.folay(&["pull"]);
    p.git(&["worktree", "add", "-q", "-b", "topic", "notes/trees/topic"]);
    p.program("mkfifo", &["notes/pipe"]);
    let _socket = std::os::unix::net::UnixListener::bind(p.path().join("notes/socket")).unwrap();
    p.write("notes/a", "2");
    p.write("X", "2");
    p.folay(&["push"]);
    assert_eq!((mine.read("notes/a").as_str(), mine.read("X").as_str()), ("2", "2"));
    assert!(!mine.exists("notes/trees"));
    assert_eq!(p.status().0["skipped"], serde_json::json!(["notes/pipe", "notes/socket", "notes/trees/topic"]));
    p.folay(&["rm", "--keep", "notes"]);
    assert!(p.exists("notes/trees/topic/main.rs") && !p.path().join("notes").is_symlink());
}

#[test]
fn many_new_files_can_replace_one_pending_file() {
    let w = World::new();
    let p = w.project("app");
    let mine = w.folder("mine", FILES);
    p.local(CONFIG);
    p.folay(&["pull"]);
    p.write("notes/sub", "pending");
    p.folay(&["status"]);
    fs::remove_file(p.path().join("notes/sub")).unwrap();
    for n in 0..32 {
        p.write(&format!("notes/sub/{n}"), "next");
    }
    p.folay(&["push"]);
    assert_eq!(p.read(".git/folay/set-aside/mine/notes/sub"), "pending");
    assert_eq!(fs::read_dir(mine.path().join("notes/sub")).unwrap().count(), 32);
    assert_eq!(mine.read("notes/sub/31"), "next");
}

#[test]
fn a_file_and_a_folder_can_take_each_others_place() {
    for place in ["directory", "backed", "sparse", "protected", "copy"] {
        let w = World::new();
        let p = w.project("app");
        let mine = w.folder("mine", &[("notes/file", "1"), ("notes/folder/in", "1"), ("notes/keep", "1")]);
        p.local(&format!(
            "stack = ['mine']\n[layer.mine]\nfrom = '../mine'\n[paths]\n'notes/' = {{ place = '{place}' }}\n"
        ));
        p.folay(&["pull"]);
        fs::remove_file(mine.path().join("notes/file")).unwrap();
        fs::remove_dir_all(mine.path().join("notes/folder")).unwrap();
        for name in ["notes/file/in", "notes/folder", "notes/keep", "notes/new"] {
            mine.write(name, "2");
        }
        p.folay(&["status"]);
        p.folay(&["pull"]);
        for name in ["notes/file/in", "notes/folder", "notes/keep", "notes/new"] {
            assert_eq!(p.read(name), "2", "{place} {name}");
        }
        assert_eq!(p.folay(&["pull"]), "");
        p.write("notes/folder", "3");
        p.folay(&["push"]);
        assert_eq!(mine.read("notes/folder"), "3");
    }
}

#[test]
fn a_folder_that_git_cannot_hide_waits_alone_until_a_local_rule_changes_it() {
    let w = World::new();
    let p = w.project("app");
    p.write(".gitignore", "!/notes\n!/more\n");
    let mine = w.folder(
        "mine",
        &[
            ("notes/a", "1"),
            ("X", "1"),
            ("folay.toml", "[paths]\n'notes/' = { place = 'directory', link = 'project' }\n"),
        ],
    );
    for args in [&["clone", "../mine", "--accept", "auto"][..], &["pull"]] {
        assert!(p.folay_fails(args).starts_with("folay: notes: Git cannot hide this link"));
    }
    assert!(p.folay(&["status"]).contains("notes: Git cannot hide this link"));
    assert!(!p.exists("notes") && p.read("X") == "1");
    p.write("X", "2");
    p.folay_fails(&["push"]);
    assert_eq!(mine.read("X"), "2");
    // A setting that brings another such folder is refused. The one that is known is no reason to refuse others.
    let set = |key, value| p.folay_fails(&["config", "--to", "local", key, value]);
    assert!(set("paths.\"more/\".place", "directory").starts_with("folay: more: Git cannot hide this link"));
    assert!(set("layer.mine.conflict", "mine").starts_with("folay: notes:"));
    let local = p.read(".git/folay/config.toml");
    assert!(!local.contains("more") && local.contains("conflict"));
    p.folay(&["config", "--to", "local", "paths.\"notes/\".place", "copy"]);
    assert_eq!(p.read("notes/a"), "1");
    p.folay(&["pull"]);
}

#[cfg(unix)]
#[test]
fn a_folder_is_not_taken_over_before_its_files_are_saved() {
    let w = World::new();
    let p = w.project("app");
    let mine = w.folder("mine", &[("X", "1")]);
    fs::create_dir(mine.path().join("notes")).unwrap();
    std::os::unix::fs::symlink("../X", mine.path().join("notes/out")).unwrap();
    p.folay(&["clone", "../mine", "--place", "copy"]);
    // Only the link stood in the way, and it leaves in the same run.
    fs::remove_file(mine.path().join("notes/out")).unwrap();
    mine.write("notes/a", "layer");
    p.write("notes/a", "here first");
    p.local(&(p.read(".git/folay/config.toml") + "[paths]\n'notes/' = { place = 'directory' }\n"));
    p.folay(&["pull"]);
    assert!(p.path().join("notes").is_symlink());
    assert_eq!(p.read("notes/a"), "here first");
    assert_eq!(p.read(".git/folay/set-aside/mine/notes/a"), "layer");
}

#[test]
fn an_atomic_undo_after_a_local_pull_does_not_publish_the_discarded_text() {
    for place in ["symlink", "hardlink"] {
        let w = World::new();
        let url = w.remote("mine", &[("app/A", "1\n2\n3\n4\n5\n")]);
        let checkout = w.checkout(&url, "mine");
        let p = w.project("app");
        p.local(&format!(
            "stack=['mine']\n[layer.mine]\nfrom='../mine'\ndir='app'\nplace='{place}'\npull=['change']\n"
        ));
        p.folay(&["pull"]);
        let keep = "one\n2\n3\n4\n5\n";
        p.write("A", keep);
        p.folay(&["sync", "--on", "change"]);
        p.write("A", "one\n2\n3\n4\ndiscard\n");
        p.replace("A", keep);
        p.folay(&["sync"]);
        assert_eq!(p.read("A"), keep, "{place}");
        assert_eq!(checkout.git(&["show", "origin/main:app/A"]), keep.trim_end());
    }
}
