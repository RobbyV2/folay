use std::fs;

use crate::world::World;

#[test]
fn explicit_registration_keeps_all_metadata_outside_the_folder() {
    let w = World::new();
    let a = w.folder("one/prefs", &[("private/account", "untouched")]);
    let b = w.folder("two/prefs", &[]);
    let source = w.folder("shared", &[("guide", "v1")]);
    a.folay(&["--dry-run", "init"]);
    assert!(!w.path("home/config/folay/folders").exists());
    assert!(a.folay_fails(&["status"]).contains("folay init"));
    for folder in [&a, &b] {
        folder.folay(&["init"]);
        folder.folay(&["clone", "../../shared", "--place", "copy", "--to", "local"]);
        folder.folay(&["init"]);
        assert_eq!(folder.read("guide"), "v1");
        assert!(!folder.exists(".git") && !folder.exists(".folay"));
        folder.git_fails(&["rev-parse", "--git-dir"]);
    }
    a.write("guide", "saved");
    a.at("private").folay(&["sync"]);
    assert_eq!(source.read("guide"), "saved");
    b.folay(&["sync"]);
    assert_eq!(b.read("guide"), "saved");
    assert_eq!(a.read("private/account"), "untouched");
    assert!(!source.exists("private/account") && !b.exists("private/account"));
    assert!(a.folay(&["--dry-run", "watch", "."]).contains("Would watch"));
}

#[test]
fn an_existing_worktree_or_a_replacement_cannot_inherit_a_folders_settings() {
    let w = World::new();
    let app = w.project("app");
    app.write("sub/file", "");
    app.folay_fails(&["init"]);
    app.at("sub").folay_fails(&["init"]);
    assert_eq!(app.git(&["status", "--porcelain"]), "?? sub/");
    let a = w.folder("prefs", &[("guide", "old")]);
    a.folay(&["init"]);
    fs::rename(a.path(), w.path("moved")).unwrap();
    let replacement = w.folder("prefs", &[("guide", "other")]);
    assert!(replacement.folay_fails(&["sync"]).contains("replaced"));
    assert_eq!(replacement.read("guide"), "other");
}

#[test]
fn a_remote_layer_can_sync_between_ordinary_folders() {
    let w = World::new();
    let url = w.remote("mine", &[("prefs/guide", "v1"), ("elsewhere", "private")]);
    let a = w.folder("a", &[]);
    let b = w.folder("b", &[]);
    for folder in [&a, &b] {
        folder.folay(&["init"]);
        folder.folay(&["clone", &url, "--dir", "prefs", "--place", "copy", "--to", "local"]);
        assert_eq!(folder.read("guide"), "v1");
        assert!(!folder.exists("elsewhere"));
    }
    a.write("guide", "edited");
    a.folay(&["sync"]);
    b.folay(&["sync"]);
    assert_eq!(b.read("guide"), "edited");
}

#[cfg(unix)]
#[test]
fn inside_a_directory_link_finds_the_correct_registered_folder() {
    let w = World::new();
    // A physical working directory can differ from the user's path (e.g. /var on macOS).
    let settings = w.folder("settings", &[]);
    std::os::unix::fs::symlink(settings.path(), w.path("home/config")).unwrap();
    let a = w.folder("target", &[]);
    let source = w.folder("source", &[("notes/n", "old")]);
    a.folay(&["init"]);
    a.folay(&["config", "--to", "local", "paths.\"notes/\".place", "directory"]);
    a.folay(&["clone", "../source", "--place", "copy", "--to", "local"]);
    assert!(a.path().join("notes").is_symlink());
    a.write("notes/n", "edited");
    a.at("notes").folay(&["push"]);
    assert_eq!(source.read("notes/n"), "edited");
}

#[test]
fn registered_folders_cannot_overlap_or_cross_a_nested_checkout() {
    let w = World::new();
    let a = w.folder("parent/preferences", &[("child/notes", "")]);
    let nested = w.project("parent/preferences/checkout");
    let source = w.folder("source", &[("guide", "shared")]);
    a.folay(&["init"]);
    a.at("child").folay_fails(&["init"]);
    a.at("..").folay_fails(&["init"]);
    a.folay(&["clone", "../../source", "--place", "copy", "--to", "local"]);
    assert!(a.folay_fails(&["add", "checkout/main.rs"]).contains("separate repository"));
    source.write("checkout/main.rs", "layer");
    assert!(a.folay_fails(&["sync"]).contains("separate repository"));
    assert_eq!(nested.read("main.rs"), "fn main() {}\n");
    assert_eq!(source.read("checkout/main.rs"), "layer");
    assert_eq!(nested.git(&["status", "--porcelain"]), "");
    a.at("..").git(&["init", "-q"]);
    assert!(a.folay_fails(&["sync"]).contains("now inside"));
    assert!(!a.at("..").exists(".git/folay"));
}
