use serde_json::json;

use crate::world::{Dir, World};

/// A project with the folder `mine` above the folder `corp`.
fn two(corp: &[(&str, &str)], mine: &[(&str, &str)], place: &str) -> (World, Dir, Dir, Dir) {
    let w = World::new();
    let (p, corp, mine) = (w.project("app"), w.folder("corp", corp), w.folder("mine", mine));
    p.local(&format!(
        "stack = [\"corp\", \"mine\"]\n[layer.corp]\nfrom = \"../corp\"\nplace = \"{place}\"\n[layer.mine]\nfrom = \"../mine\"\nplace = \"{place}\"\n"
    ));
    p.folay(&["pull"]);
    (w, p, corp, mine)
}

#[test]
fn an_edit_goes_to_the_top_layer() {
    for place in ["symlink", "hardlink", "copy"] {
        let (_w, p, corp, mine) = two(&[("A", "corp")], &[], place);
        p.write("A", "tweak");
        assert_eq!(p.status().of("A", "marks"), json!(["edited"]));
        assert!(!mine.exists("A"), "{place}: nothing leaves the project before a push");
        p.folay(&["push"]);
        assert_eq!((corp.read("A").as_str(), mine.read("A").as_str()), ("corp", "tweak"), "{place}");
        let status = p.status();
        assert_eq!((status.of("A", "below"), status.of("A", "marks")), (json!(["corp"]), json!([])));
        assert_eq!(status.of("A", "place"), place);
    }
}

#[test]
fn a_route_sends_an_edit_to_the_named_layer() {
    let (_w, p, corp, mine) = two(&[("A", "corp")], &[], "copy");
    p.folay(&["config", "paths.A", "[\"corp\"]"]);
    p.write("A", "for all");
    p.folay(&["push"]);
    assert_eq!((corp.read("A").as_str(), mine.exists("A")), ("for all", false));
}

#[test]
fn undoing_a_tweak_removes_the_override() {
    for place in ["copy", "symlink", "hardlink"] {
        let (_w, p, corp, mine) = two(&[("A", "corp"), ("B", "corp")], &[], place);
        p.write("A", "tweak");
        p.write("B", "tweak");
        p.folay(&["push"]);
        p.write("A", "corp");
        p.replace("B", "corp");
        p.folay(&["push"]);
        for path in ["A", "B"] {
            assert!(!mine.exists(path), "{place}: {path}");
            assert_eq!(p.status().of(path, "layer"), "corp");
            corp.write(path, "updated");
        }
        p.folay(&["pull"]);
        assert_eq!((p.read("A").as_str(), p.read("B").as_str()), ("updated", "updated"));
        p.write("A", "next tweak");
        p.folay(&["push"]);
        assert_eq!(p.status().of("A", "below_changed"), json!(null));
    }
}

#[test]
fn undoing_a_linked_override_keeps_newer_and_explicitly_routed_versions() {
    for place in ["symlink", "hardlink"] {
        let paths = ["A", "B", "C", "D"];
        let (_w, p, corp, mine) = two(&paths.map(|path| (path, "team")), &paths.map(|path| (path, "mine")), place);
        p.folay(&["config", "--to", "local", "paths.C", "['mine']"]);
        p.write("A", "team");
        p.replace("B", "team");
        p.write("C", "team");
        p.write("D", "team");
        p.folay(&["status"]);
        mine.write("A", "elsewhere");
        mine.write("B", "elsewhere");
        corp.write("D", "updated");
        p.folay(&["push"]);
        assert_eq!(mine.read("A"), "elsewhere");
        assert_eq!(mine.read("B"), "elsewhere");
        assert_eq!(mine.read("C"), "team");
        assert_eq!(p.read("D"), "updated");
        assert!(!mine.exists("D"));
    }
}

#[test]
fn a_linked_override_undo_does_not_remove_an_incoming_commit() {
    let w = World::new();
    let p = w.project("app");
    let mine = w.remote("mine", &[("A", "mine"), ("B", "mine")]);
    w.folder("corp", &[("A", "team"), ("B", "team")]);
    p.local(&format!(
        "stack = ['corp','mine']\n[layer.corp]\nfrom = '../corp'\n[layer.mine]\nfrom = '{mine}'\nplace = 'symlink'\n"
    ));
    p.folay(&["pull"]);
    let other = w.checkout(&mine, "other");
    other.write("A", "team");
    other.publish("replace A");
    p.folay(&["pull"]);
    p.write("B", "team");
    p.folay(&["push"]);
    other.git(&["pull", "-q"]);
    assert_eq!(other.read("A"), "team");
    assert!(!other.exists("B"));
}

#[test]
fn a_linked_fork_keeps_files_restored_to_the_upstream_version() {
    let w = World::new();
    let p = w.project("app");
    let corp = w.remote("corp", &[("A", "team"), ("B", "team")]);
    let mine = w.checkout(&corp, "mine");
    mine.git(&["remote", "remove", "origin"]);
    mine.write("A", "mine");
    mine.write("B", "mine");
    mine.git(&["commit", "-qam", "fork"]);
    p.local(&format!(
        "stack = ['corp','mine']\n[layer.corp]\nfrom = '{corp}'\n[layer.mine]\nfrom = '../mine'\n\
         upstream = 'corp'\nplace = 'hardlink'\n"
    ));
    p.folay(&["pull"]);
    p.write("A", "team");
    p.replace("B", "team");
    p.folay(&["push"]);
    assert_eq!(mine.git(&["show", "HEAD:A"]), "team");
    assert_eq!(mine.git(&["show", "HEAD:B"]), "team");
}

#[test]
fn undoing_a_tweak_before_a_push_leaves_nothing_behind() {
    let (_w, p, _corp, _mine) = two(&[("A", "corp")], &[], "copy");
    p.write("A", "tweak");
    p.folay(&["status"]);
    p.write("A", "corp");
    assert_eq!(p.status().of("A", "marks"), json!([]));
}

#[test]
fn rm_shows_the_version_below_and_then_hides_it() {
    let (_w, p, corp, mine) = two(&[("A", "corp")], &[("A", "mine")], "copy");
    p.folay(&["rm", "A"]);
    assert_eq!((p.read("A").as_str(), mine.exists("A")), ("corp", true));
    p.folay(&["push"]);
    assert!(!mine.exists("A"));
    p.folay(&["rm", "A"]);
    assert!(!p.exists("A") && corp.exists("A"));
}

#[test]
fn rm_keep_leaves_an_ordinary_file() {
    for place in ["symlink", "hardlink", "copy"] {
        let (_w, p, corp, mine) = two(&[("A", "corp")], &[("A", "mine"), ("B", "b")], place);
        p.folay(&["rm", "--keep", "A", "B"]);
        p.folay(&["push"]);
        p.write("A", "changed");
        p.folay(&["push"]);
        assert_eq!((corp.read("A").as_str(), mine.exists("A"), mine.exists("B")), ("corp", false, false), "{place}");
        assert_eq!(p.git(&["status", "--porcelain"]), "?? A\n?? B", "{place}");
        mine.write("B", "new on another device");
        p.write("B", "only here");
        p.folay(&["pull"]);
        p.folay(&["push"]);
        assert_eq!((mine.read("B").as_str(), p.read("B").as_str()), ("new on another device", "only here"));
    }
}

#[test]
fn removing_a_link_after_writing_through_it_does_not_send_the_edit() {
    for place in ["symlink", "hardlink"] {
        let w = World::new();
        let url = w.remote("mine", &[("A", "old"), ("B", "old")]);
        let p = w.project("app");
        p.folay(&["clone", &url, "--place", place]);
        p.write("A", "unsent");
        p.write("B", "unsent");
        p.folay(&["rm", "--keep", "A"]);
        p.folay(&["rm", "B"]);
        assert_eq!((p.read("A").as_str(), p.read("B").as_str()), ("unsent", "unsent"));
        p.write("A", "local");
        p.folay(&["push"]);
        p.folay(&["push"]);
        let peer = w.checkout(&url, "peer");
        assert!(!peer.exists("A") && !peer.exists("B"), "{place}");
        assert_eq!((p.read("A").as_str(), p.read("B").as_str()), ("local", "unsent"));
    }
}

#[test]
fn rm_keep_preserves_the_routed_version_when_another_layer_becomes_visible() {
    for rule in ["'notes/' = { place = 'directory', layers = ['corp'] }", "'notes/a' = ['corp']"] {
        let w = World::new();
        let p = w.project("app");
        let corp = w.folder("corp", &[("notes/a", "team")]);
        let mine = w.folder("mine", &[("notes/a", "personal")]);
        p.local(&format!(
            "stack = ['corp', 'mine']\n[layer.corp]\nfrom = '../corp'\n[layer.mine]\nfrom = '../mine'\n[paths]\n{rule}\n"
        ));
        p.folay(&["pull"]);
        assert_eq!(p.read("notes/a"), "team");
        p.folay(&["rm", "--keep", "notes"]);
        assert_eq!(p.read("notes/a"), "team");
        assert!(!p.path().join("notes").is_symlink() && !p.path().join("notes/a").is_symlink());
        p.write("notes/a", "ordinary");
        p.folay(&["push"]);
        assert_eq!(p.read("notes/a"), "ordinary");
        assert!(!corp.exists("notes/a"));
        assert_eq!(mine.read("notes/a"), "personal");
        assert_eq!(p.status().of("notes/a", "path"), json!(null));
    }
}

#[test]
fn rm_of_a_file_that_was_never_pushed_keeps_it() {
    let (_w, p, _corp, _mine) = two(&[], &[], "symlink");
    p.write("notes/A", "only copy");
    p.folay(&["add", "notes"]);
    assert!(p.folay(&["rm", "notes/A"]).contains("notes/A has text that was never pushed"));
    p.folay(&["pull"]);
    assert_eq!(p.read("notes/A"), "only copy");
    assert_eq!(p.status().of("notes/A", "path"), json!(null));
}

#[test]
fn rm_of_a_folder() {
    let (_w, p, _corp, mine) = two(&[], &[("d/a", "1"), ("d/e/b", "2"), ("c", "3")], "symlink");
    p.folay(&["add", "d"]);
    p.folay(&["rm", "d"]);
    p.folay(&["push"]);
    assert!(!p.exists("d") && !mine.exists("d") && mine.exists("c"));
    assert!(!p.read("folay.toml").contains("\"d/\""));
}

#[test]
fn a_file_in_a_folder_link_is_removed_like_any_other() {
    for place in ["copy", "directory"] {
        let files = [("d/a", "one"), ("d/edited", "one"), ("d/stays", "one"), ("b", "two")];
        let (_w, p, corp, mine) = two(&[("d/shared", "team")], &files, place);
        if place == "copy" {
            p.folay(&["add", "--place", "directory", "d"]);
        }
        p.write("d/new", "fresh");
        p.write("d/edited", "edited");
        p.folay(&["rm", "--keep", "b", "d/a"]);
        p.folay(&["rm", "d/shared", "d/new", "d/edited"]);
        assert!(p.path().join("d").is_symlink());
        for path in ["d/shared", "d/new", "d/edited"] {
            assert!(!p.exists(path), "{place}: {path}");
        }
        let aside = p.at(".git/folay/set-aside/mine/d");
        assert_eq!((aside.read("new").as_str(), aside.read("edited").as_str()), ("fresh", "edited"));
        p.write("d/a", "local");
        p.folay(&["push"]);
        assert_eq!((p.read("b").as_str(), p.read("d/a").as_str()), ("two", "local"));
        assert_eq!((corp.read("d/shared").as_str(), mine.read("d/stays").as_str()), ("team", "one"));
        for path in ["b", "d/a", "d/shared", "d/new", "d/edited"] {
            assert!(!mine.exists(path) && p.status().of(path, "path").is_null(), "{place}: {path}");
        }
    }
}

#[test]
fn keeping_the_last_file_in_a_linked_folder_still_excludes_it_when_the_folder_returns() {
    for user_rule in [false, true] {
        let (w, p, _corp, mine) = two(&[], &[("d/a", "one")], "directory");
        if user_rule {
            w.user_config("[paths]\n'd/a' = true\n");
        }
        p.folay(&["rm", "--keep", "d/a"]);
        p.folay(&["push"]);
        assert_eq!(p.read("d/a"), "one");
        assert_eq!(mine.exists("folay.toml"), !user_rule);
        p.write("d/a", "local");
        mine.write("d/b", "two");
        p.folay(&["pull"]);
        p.folay(&["push"]);
        assert!(p.path().join("d").is_symlink());
        assert_eq!((p.read("d/a").as_str(), p.read("d/b").as_str()), ("local", "two"));
        assert!(!mine.exists("d/a") && p.status().of("d/a", "path").is_null());
    }
}

#[test]
fn removing_a_linked_folder_and_its_child_keeps_unsent_text_in_either_order() {
    for paths in [["rm", "d", "d/new"], ["rm", "d/new", "d"]] {
        let (_w, p, _corp, mine) = two(&[], &[("d/a", "one")], "directory");
        p.write("d/new", "fresh");
        p.folay(&paths);
        p.folay(&["push"]);
        assert!(!p.path().join("d").is_symlink() && !mine.exists("d/new"));
        assert_eq!(p.read("d/new"), "fresh");
    }
}

#[test]
fn removing_a_folder_with_overrides_shows_what_is_below_them() {
    let (_w, p, corp, mine) = two(&[("d/a", "shared"), ("d/b", "other")], &[("d/a", "mine")], "directory");
    p.write("d/new", "fresh");
    p.folay(&["rm", "d"]);
    p.folay(&["push"]);
    assert_eq!((p.read("d/a").as_str(), p.exists("d/b"), p.read("d/new").as_str()), ("shared", false, "fresh"));
    assert!(p.path().join("d").is_symlink());
    assert!(!mine.exists("d/a") && !mine.exists("d/new") && corp.exists("d/b"));
    p.folay(&["rm", "--keep", "d"]);
    p.folay(&["push"]);
    assert_eq!((p.read("d/a").as_str(), p.read("d/new").as_str()), ("shared", "fresh"));
    assert!(!p.path().join("d").is_symlink() && !mine.exists("d/a") && corp.exists("d/a"));
}

#[test]
fn a_staged_removal_is_reported_even_when_the_file_remains() {
    for place in ["inplace", "copy"] {
        let w = World::new();
        let url = w.remote("mine", &[("d/a", "one"), ("d/b", "two")]);
        let p = w.project("app");
        p.folay(&["clone", &url, "--place", place]);
        p.folay(&["git", "rm", "--cached", "d/a"]);
        assert_eq!(p.read("d/a"), "one");
        let status = p.status();
        assert_eq!(status.0["removed"], json!({ "mine": ["d/a"] }), "{place}");
        assert_eq!(status.of("d/a", "marks"), json!([]));
        assert!(p.folay(&["--dry-run", "push"]).contains("mine: would lose d/a"));
        p.folay(&["push"]);
        assert!(!w.checkout(&url, "peer").exists("d/a"));
        assert_eq!(p.status().0["removed"], json!({}));
    }
}

#[test]
fn status_and_a_preview_name_removals_until_they_are_sent() {
    let w = World::new();
    let corp = w.remote("corp", &[("A", "corp")]);
    let url = w.remote("mine", &[("p/A", "mine"), ("p/notes/x", "1"), ("p/B", "1")]);
    for place in ["symlink", "directory"] {
        let p = w.project(place);
        p.local(&format!(
            "stack = ['corp', 'mine']\n[layer.corp]\nfrom = '{corp}'\n[layer.mine]\nfrom = '{url}'\ndir = 'p'\n\
             place = '{place}'\n"
        ));
        p.folay(&["pull"]);
        p.folay(&["rm", "A", "notes/x"]);
        for _ in 0..2 {
            let status = p.status();
            assert_eq!(status.0["removed"], json!({ "mine": ["A", "notes/x"] }));
            assert_eq!((status.of("A", "layer"), status.of("A", "marks")), (json!("corp"), json!([])));
            assert!(p.folay(&["status"]).contains("  notes/x (mine): removed\n"));
            assert_eq!(p.folay(&["--dry-run", "push"]).matches("mine: would lose").count(), 2);
            // A pull takes the removal into the layer's own files, and it still is not sent.
            p.folay(&["pull"]);
        }
        p.write("B", place);
        assert!(p.folay(&["--dry-run", "push"]).contains("mine: would get B"));
        p.folay(&["push"]);
        assert_eq!(p.status().0["removed"], json!({}));
        let other = w.checkout(&url, &format!("other-{place}"));
        assert!(!other.exists("p/A") && !other.exists("p/notes/x"));
        other.write("p/A", "mine");
        other.write("p/notes/x", "1");
        other.publish("again");
    }
    let p = w.project("inplace");
    p.folay(&["clone", &corp]);
    p.write("new", "1");
    p.folay(&["git", "update-index", "--add", "new"]);
    assert_eq!(p.status().0["removed"], json!({}));
    p.folay(&["rm", "A"]);
    assert_eq!(p.status().0["removed"], json!({ "corp": ["A"] }));
}

#[cfg(unix)]
#[test]
fn an_executable_bit_and_a_text_from_two_devices_merge() {
    use std::os::unix::fs::PermissionsExt;

    let w = World::new();
    let url = w.remote("mine", &[("notes/run", "one\ntwo\nthree\n"), ("notes/stop", "one\ntwo\nthree\n")]);
    let set = |dir: &Dir, path: &str, mode| {
        std::fs::set_permissions(dir.path().join(path), PermissionsExt::from_mode(mode)).unwrap();
    };
    let first = w.checkout(&url, "first");
    set(&first, "notes/stop", 0o755);
    first.publish("a mode");
    for place in ["copy", "directory"] {
        let devices = [w.project(&format!("{place}/1")), w.project(&format!("{place}/2"))];
        for device in &devices {
            device.folay(&["clone", &url, "--place", place, "--name", "mine"]);
        }
        let [text, mode] = &devices;
        set(mode, "notes/run", 0o755);
        set(mode, "notes/stop", 0o644);
        mode.folay(&["push"]);
        for path in ["notes/run", "notes/stop"] {
            text.write(path, &format!("one\n{place}\nthree\n"));
        }
        text.folay(&["push"]);
        mode.folay(&["pull"]);
        for device in &devices {
            let is_executable = |path| device.path().join(path).metadata().unwrap().permissions().mode() & 0o100 != 0;
            assert!(is_executable("notes/run") && !is_executable("notes/stop"), "{place}");
            assert!(device.read("notes/run").contains(place));
        }
        set(text, "notes/run", 0o644);
        set(text, "notes/stop", 0o755);
        text.folay(&["push"]);
    }
}

#[test]
fn removing_a_directory_link_keeps_unpushed_files_and_releases_the_folder() {
    for place in ["copy", "directory"] {
        for keep in [true, false] {
            let (_w, p, corp, mine) = two(&[("d/shared", "team")], &[("d/a", "one")], place);
            if place == "copy" {
                p.folay(&["add", "--place", "directory", "d"]);
            }
            p.write("d/new", "fresh");
            p.folay(if keep { &["rm", "--keep", "d"] } else { &["rm", "d"] });
            p.folay(&["push"]);
            assert!(!p.path().join("d").is_symlink());
            assert!(!mine.exists("d/a") && !mine.exists("d/new"));
            assert_eq!(corp.read("d/shared"), "team");
            assert_eq!(p.exists("d/shared"), keep);
            assert_eq!(p.exists("d/a"), keep);
            assert_eq!(p.read("d/new"), "fresh");
            assert_eq!(p.status().of("d/new", "path"), json!(null));
        }
    }
}

#[test]
fn saving_by_replacing_a_link_keeps_the_edit_and_the_link() {
    for place in ["symlink", "hardlink"] {
        let (_w, p, _corp, mine) = two(&[], &[("A", "1")], place);
        p.replace("A", "2");
        p.folay(&["status"]);
        assert_eq!(mine.read("A"), "2", "{place}");
        p.folay(&["pull"]);
        p.write("A", "3");
        assert_eq!(mine.read("A"), "3", "{place}: linked again");
    }
}

#[test]
fn another_save_before_relinking_starts_from_the_last_replacement() {
    for place in ["symlink", "hardlink"] {
        let (_w, p, _corp, mine) = two(&[], &[("A", "1"), ("B", "1")], place);
        p.replace("A", "2");
        p.replace("B", "2");
        p.folay(&["status"]);
        p.replace("A", "3");
        p.replace("B", "3");
        mine.write("B", "elsewhere");
        p.folay(&["push"]);
        assert_eq!(mine.read("A"), "3", "{place}");
        assert_eq!(p.read("B"), "elsewhere", "{place}");
        assert_eq!(p.read(".git/folay/set-aside/mine/B"), "3", "{place}");
    }
}

#[test]
fn unsetting_a_provider_never_imports_its_tree_into_the_enclosing_layer() {
    let w = World::new();
    let p = w.project("app");
    let mine = w.folder("mine", &[("data/out/old", "layer"), ("data/out/same", "common")]);
    p.local(
        "stack = ['mine']\n[layer.mine]\nfrom = '../mine'\nplace = 'copy'\n\
         [provider.blob]\noutput = 'path'\nget = ['git', '--version']\nput = ['git', '--version']\n\
         [paths]\n'data/' = true\n'data/out' = { from = 'blob' }\n",
    );
    p.write("data/out/new", "private");
    p.write("data/out/old", "private");
    p.write("data/out/same", "common");
    p.folay(&["push"]);
    let unset = ["config", "--to", "local", "--unset", "paths.\"data/out\""];
    p.write("data/out/new", "edited");
    assert!(p.folay_fails(&unset).contains("data/out"));
    assert_eq!(p.read("data/out/new"), "edited");
    p.folay(&["push"]);
    p.folay(&unset);
    assert_eq!(p.read("data/out/same"), "common");
    p.folay(&["push"]);
    assert!(!mine.exists("data/out/new") && !p.exists("data/out/new"));
    assert_eq!(mine.read("data/out/old"), "layer");
    assert_eq!(p.read("data/out/old"), "layer");
}

#[test]
fn new_files_in_an_added_folder_belong_to_it() {
    let (_w, p, _corp, mine) = two(&[], &[], "copy");
    p.write("notes/1", "a");
    p.folay(&["add", "notes"]);
    p.write("notes/2", "b");
    assert_eq!(p.git(&["status", "--porcelain"]), "");
    p.folay(&["push"]);
    assert_eq!((mine.read("notes/1").as_str(), mine.read("notes/2").as_str()), ("a", "b"));
    assert!(mine.read("folay.toml").contains("\"notes/\" = true"));
}

#[test]
fn a_file_someone_removed_from_the_layer_is_not_new() {
    let (_w, p, _corp, mine) = two(&[], &[("d/a", "1"), ("d/b", "1")], "copy");
    p.folay(&["add", "d"]);
    std::fs::remove_file(mine.path().join("d/a")).unwrap();
    p.folay(&["pull"]);
    p.folay(&["push"]);
    assert!(!p.exists("d/a") && !mine.exists("d/a") && p.exists("d/b"));
}

#[test]
fn paths_are_read_from_the_current_folder() {
    let (_w, p, _corp, mine) = two(&[], &[], "copy");
    p.write("sub/x", "1");
    p.write("y", "1");
    p.at("sub").folay(&["add", "x", "../y"]);
    p.folay(&["push"]);
    assert!(mine.exists("sub/x") && mine.exists("y"));
    assert!(p.folay_fails(&["add", "../outside"]).contains("outside"));
    assert!(p.folay_fails(&["add", "gone"]).contains("gone"));
}

#[test]
fn changing_placement_keeps_the_access_and_conflict_rules_of_a_folder_or_glob() {
    let w = World::new();
    let p = w.project("app");
    let corp = w.folder("corp", &[("notes/a", "team"), ("local.txt", "file")]);
    let mine = w.folder("mine", &[]);
    p.local(
        "stack = ['corp', 'mine']\n[layer.corp]\nfrom = '../corp'\n[layer.mine]\nfrom = '../mine'\n\
         [paths]\n'notes/' = { place = 'copy', layers = ['corp'], access = { mode = '700' }, conflict = 'mine' }\n\
         '*.txt' = { access = 'private', conflict = 'theirs' }\n",
    );
    p.folay(&["pull"]);
    p.folay(&["add", "--place", "backed", "notes/a", "local.txt"]);
    assert_eq!(p.folay(&["config", "paths.\"notes/a\".access.mode"]), "700");
    assert_eq!(p.folay(&["config", "paths.\"notes/a\".conflict"]), "mine");
    assert_eq!(p.folay(&["config", "paths.\"local.txt\".access"]), "private");
    assert_eq!(p.folay(&["config", "paths.\"local.txt\".conflict"]), "theirs");
    p.write("notes/a", "edit");
    corp.write("notes/a", "other");
    p.folay(&["push"]);
    assert_eq!(corp.read("notes/a"), "edit");
    assert!(!mine.exists("notes/a"));
}

#[test]
fn add_to_a_layer_moves_the_file_there() {
    let (_w, p, corp, mine) = two(&[("A", "corp")], &[("A", "mine")], "symlink");
    p.folay(&["add", "--to", "corp", "A"]);
    p.folay(&["push"]);
    assert_eq!((corp.read("A").as_str(), mine.exists("A"), p.read("A").as_str()), ("mine", false, "mine"));
}

#[test]
fn rm_layer_takes_its_files_out_and_leaves_the_source_alone() {
    let (_w, p, corp, mine) = two(&[("A", "1")], &[("B", "1")], "symlink");
    p.folay(&["rm", "--layer", "corp"]);
    assert!(!p.exists("A") && p.exists("B") && corp.exists("A") && mine.exists("B"));
    assert_eq!(p.status().0["layers"].as_array().unwrap().len(), 1);
}

#[test]
fn when_both_sides_changed_the_folder_wins_unless_told_otherwise() {
    for (conflict, expected) in [("theirs", "folder"), ("mine", "edit")] {
        let (_w, p, _corp, mine) = two(&[], &[("A", "1")], "copy");
        p.folay(&["config", "--to", "local", "layer.mine.conflict", conflict]);
        p.write("A", "edit");
        p.folay(&["status"]);
        mine.write("A", "folder");
        p.folay(&["pull"]);
        assert_eq!(p.read("A"), expected);
        p.folay(&["push"]);
        assert_eq!(mine.read("A"), expected);
    }
}

#[test]
fn an_edit_survives_a_branch_that_tracks_the_path() {
    let (_w, p, _corp, _mine) = two(&[], &[("A", "1")], "copy");
    p.git(&["switch", "-qc", "theirs"]);
    p.write("A", "project");
    p.git(&["add", "-f", "A"]);
    p.git(&["commit", "-qm", "A"]);
    p.git(&["switch", "-q", "main"]);
    p.folay(&["pull"]);
    p.write("A", "my edit");
    p.folay(&["status"]);
    p.git(&["switch", "-q", "theirs"]);
    p.folay(&["pull"]);
    assert_eq!((p.read("A").as_str(), p.status().0["left"].clone()), ("project", json!(["A"])));
    p.git(&["switch", "-q", "main"]);
    p.folay(&["pull"]);
    assert_eq!(p.read("A"), "my edit");
}

#[test]
fn a_lower_layers_hidden_settings_merge_from_the_edited_base() {
    let w = World::new();
    let p = w.project("app");
    let original = "[env]\nA = \"a\"\nB = \"b\"\nC = \"c\"\nD = \"d\"\n";
    let corp = w.remote("corp", &[("folay.toml", original)]);
    let mine = "[env]\nPERSONAL = \"mine\"\n";
    p.folay(&["clone", &w.remote("mine", &[("folay.toml", mine)])]);
    p.folay(&["clone", &corp, "--to", "local"]);
    p.folay(&["config", "--to", "corp", "env.A", "local"]);
    let other = w.checkout(&corp, "other");
    let changed = original.replace("\"d\"", "\"theirs\"");
    other.write("folay.toml", &changed);
    other.publish("edit D");
    p.folay(&["pull"]);
    p.folay(&["push"]);
    assert_eq!(p.read("folay.toml"), mine);
    other.git(&["pull", "-q"]);
    assert_eq!(other.read("folay.toml"), changed.replace("\"a\"", "\"local\""));

    p.folay(&["config", "--to", "corp", "env.A", "another"]);
    let theirs = changed.replace("\"a\"", "\"competing\"");
    other.write("folay.toml", &theirs);
    other.publish("edit A");
    assert!(p.folay_fails(&["pull"]).contains("changed here and in corp"));
    assert!(p.folay_fails(&["push"]).contains("changed here and in corp"));
    assert_eq!(p.read("folay.toml"), mine);
    assert_eq!(w.checkout(&corp, "verify").read("folay.toml"), theirs);
}

#[cfg(unix)]
#[test]
fn a_symlink_to_another_placed_file_round_trips() {
    let w = World::new();
    let layer = w.folder("mine", &[("notes", "my notes")]);
    let source = layer.path().to_str().unwrap();
    let p = w.project("p");
    p.folay(&["clone", source]);
    std::os::unix::fs::symlink("notes", p.path().join("alias")).unwrap();
    p.folay(&["add", "alias"]);
    p.folay(&["push"]);
    let second = w.project("second");
    second.folay(&["clone", source]);
    second.folay(&["pull"]);
    assert_eq!(std::fs::read_link(second.path().join("alias")).unwrap(), std::path::Path::new("notes"));
    assert_eq!(second.read("alias"), "my notes");
}

#[test]
fn inspect_a_folder_and_read_a_hidden_version_without_changing_the_stack() {
    let (_w, p, _, _) =
        two(&[("notes/a", "team"), ("notes/b", "shared")], &[("notes/a", "personal"), ("unrelated", "other")], "copy");
    let brief = p.folay(&["status"]);
    assert!(!brief.contains("notes/b"));
    let all = p.folay(&["status", "--verbose"]);
    assert!(all.contains("notes/b (corp): copy, edits go to mine"), "{all}");
    let detail = p.at("notes").folay(&["status", "a"]);
    assert!(detail.contains("hides the version of corp") && !detail.contains("notes/b"), "{detail}");
    let report: serde_json::Value = serde_json::from_str(&p.folay(&["status", "--json", "notes"])).unwrap();
    assert_eq!(report["paths"].as_array().unwrap().len(), 2);
    assert_eq!(report["paths"][1]["edits"], "mine");
    assert_eq!(p.at("notes").folay(&["get", "-l", "corp", "a"]), "team");
    let hidden: serde_json::Value =
        serde_json::from_str(&p.folay(&["get", "--layer", "corp", "notes/a", "--json"])).unwrap();
    assert_eq!(hidden, json!({"path":"notes/a", "content":"team", "layer":"corp"}));
    assert_eq!(p.read("notes/a"), "personal");
    assert_eq!(p.git(&["status", "--porcelain"]), "");
    p.folay_fails(&["get", "-l", "corp", "unrelated"]);
    p.folay_fails(&["status", "../corp"]);
    p.folay_fails(&["status", "absent"]);
}

#[test]
fn unsetting_a_value_reveals_the_inherited_setting() {
    let w = World::new();
    w.user_config("[env]\nKEY = 'base'\n");
    let p = w.project("app");
    p.local("# important\n[env]\nKEY = 'local'\nOTHER = 'still here'\n");
    p.folay(&["--dry-run", "config", "--unset", "env.KEY", "--to", "local"]);
    assert_eq!(p.folay(&["config", "env.KEY"]), "local");
    p.folay(&["config", "--unset", "env.KEY", "--to", "local"]);
    assert_eq!(p.folay(&["config", "env.KEY"]), "base");
    assert_eq!(p.read(".git/folay/config.toml"), "# important\n[env]\nOTHER = 'still here'\n");
    p.folay_fails(&["config", "--unset"]);
    p.folay_fails(&["config", "--unset", "env.KEY", "other"]);
    p.folay_fails(&["config", "--unset", "--origin", "env.KEY"]);
}

#[cfg(unix)]
#[test]
fn a_failed_upload_holds_back_its_metadata_and_nothing_else() {
    for (kind, last) in [("copy", "false"), ("symlink", "false"), ("symlink", "kill -9 $PPID"), ("inplace", "false")] {
        let w = World::new();
        let p = w.project("app");
        let url =
            w.remote("mine", &[("p/model.meta", "old"), ("p/NOTES", "old"), ("model.meta", "old"), ("NOTES", "old")]);
        let sent = |name: &str| {
            let path = if kind == "inplace" { name.to_owned() } else { format!("p/{name}") };
            w.folder("mine.git", &[]).git(&["show", &format!("main:{path}")])
        };
        let dir = if kind == "inplace" { "" } else { "dir = 'p'" };
        p.local(&format!(
            "stack = ['mine']\n[layer.mine]\nfrom = '{url}'\n{dir}\nplace = '{kind}'\n[provider.blob]\n\
             output = 'path'\nget = ['cp', 'model.meta', '{{{{ path }}}}']\ncheck = ['touch', 'ran-check']\n\
             put = [['cp', 'model', 'model.meta'], ['sh', '-c', 'test -e online || {last}']]\n\
             files = ['{{{{ path }}}}.meta']\n[paths]\nmodel = {{ from = 'blob' }}\n"
        ));
        p.folay(&["pull"]);
        p.write("model", "data");
        p.write("NOTES", "new");
        p.folay(&["--dry-run", "push"]);
        assert!(!p.exists("ran-check") && p.read("model.meta") == "old");
        let failed = p.folay_fails(&["push"]);
        let is_killed = last != "false";
        assert!(is_killed || failed.contains("model: cannot push it"), "{kind}: {failed}");
        // A round for this layer alone uploads nothing, and the metadata still waits.
        p.folay(&["push", "mine"]);
        assert_eq!((sent("NOTES").as_str(), sent("model.meta").as_str()), ("new", "old"), "{kind}");
        assert_eq!(p.read("model.meta"), "data");
        assert!(p.folay(&["status"]).contains("model: its upload is not done"));
        // Undoing the edit leaves the metadata of the version that was not uploaded.
        p.write("model", "old");
        p.folay_fails(&["push"]);
        p.write("online", "");
        p.write("model", "later");
        p.folay(&["push"]);
        assert_eq!((sent("model.meta").as_str(), p.read("model.meta").as_str()), ("later", "later"), "{kind}");
        assert!(!p.folay(&["status"]).contains("upload"));
        assert_eq!(p.path().join("model.meta").is_symlink(), kind == "symlink");
    }
}

#[cfg(unix)]
#[test]
fn a_provider_that_is_not_installed_holds_back_nothing_else() {
    let (_w, p, _corp, mine) = two(&[], &[("A", "1")], "copy");
    p.write("model", "data");
    p.local(
        &(p.read(".git/folay/config.toml")
            + "[provider.blob]\noutput = 'path'\nget = ['true']\nput = ['true']\ncheck = ['true']\n\
               [paths]\nmodel = { from = 'blob' }\n"),
    );
    p.folay(&["push"]);
    p.local(&p.read(".git/folay/config.toml").replace("check = ['true']", "check = ['not-installed']"));
    p.write("A", "2");
    assert!(p.folay_fails(&["push"]).contains("model: cannot push it: cannot run not-installed"));
    assert_eq!(mine.read("A"), "2");
}

#[test]
fn a_removal_does_not_delete_an_override_that_appeared_since_placement() {
    let (_w, p, corp, mine) = two(&[("note", "team")], &[], "copy");
    mine.write("note", "new on another machine");
    assert_eq!(p.read("note"), "team");
    p.folay(&["rm", "note"]);
    p.folay(&["push"]);
    assert_eq!(corp.read("note"), "team");
    assert_eq!(mine.read("note"), "new on another machine");
    assert_eq!(p.read("note"), "new on another machine");
}
