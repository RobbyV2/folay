//! What must not happen to somebody's files, whatever goes wrong or comes in between.

use std::fs;

use serde_json::json;

use crate::world::{Dir, World};

const FOLDER: &str = "{{ owner }}/{{ project }}";

fn text(dir: &Dir) -> &str {
    dir.path().to_str().unwrap()
}

/// A project with one folder layer, `mine`.
fn one(files: &[(&str, &str)], place: &str) -> (World, Dir, Dir) {
    let w = World::new();
    let (p, mine) = (w.project("app"), w.folder("mine", files));
    p.folay(&["clone", text(&mine), "--place", place]);
    (w, p, mine)
}

#[test]
fn one_path_that_cannot_be_written_does_not_hide_later_edits() {
    let w = World::new();
    let p = w.project("app");
    p.write("docs", "a file where the layer has a folder");
    p.write("list/own", "a folder where the layer has a file");
    let mine = w.folder("mine", &[("A", "v1"), ("docs/a", "1"), ("list", "1"), ("z", "1")]);
    assert!(p.folay_fails(&["clone", text(&mine), "--place", "copy"]).contains("docs/a"));
    assert_eq!((p.read("A").as_str(), p.read("z").as_str()), ("v1", "1"));
    p.write("A", "my edit");
    p.folay_fails(&["pull"]);
    assert_eq!(p.read("A"), "my edit");
    mine.write("z", "2");
    p.folay_fails(&["pull"]);
    assert_eq!(p.read("z"), "2");
    for path in ["docs/a", "list"] {
        assert_eq!(p.status().of(path, "marks"), json!(["missing"]), "{path}");
    }
}

#[cfg(unix)]
#[test]
fn directory_links_never_redirect_edits_or_placement() {
    use std::os::unix::fs::{PermissionsExt, symlink};

    for target in [".git", "ordinary"] {
        let w = World::new();
        let p = w.project("app");
        let mine = w.folder("mine", &[("notes/file", "layer"), ("notes/new/doc", "new"), ("other", "ok")]);
        let file = format!("{target}/file");
        p.write(&file, "original");
        let before = fs::metadata(p.path().join(&file)).unwrap().permissions().mode();
        symlink(target, p.path().join("notes")).unwrap();
        p.local("stack = ['mine']\n[layer.mine]\nfrom = '../mine'\nplace = 'copy'\naccess = 'private'\n");
        assert!(p.folay_fails(&["pull"]).contains("notes/file"));
        p.folay_fails(&["push"]);
        assert_eq!(p.read("other"), "ok");
        assert_eq!(mine.read("notes/file"), "layer");
        assert_eq!(p.read(&file), "original");
        assert_eq!(fs::metadata(p.path().join(&file)).unwrap().permissions().mode(), before);
        assert!(!p.exists(&format!("{target}/new")));
    }
}

#[cfg(unix)]
#[test]
fn a_link_replacing_a_directory_cannot_redirect_removals() {
    let (_w, p, mine) = one(&[("notes/file", "same")], "copy");
    p.write(".git/file", "same");
    fs::rename(p.path().join("notes"), p.path().join("kept")).unwrap();
    std::os::unix::fs::symlink(".git", p.path().join("notes")).unwrap();
    fs::remove_file(mine.path().join("notes/file")).unwrap();
    p.folay(&["pull"]);
    assert_eq!(p.read(".git/file"), "same");
    assert_eq!(p.read("kept/file"), "same");
}

#[test]
fn a_generated_private_file_is_separate_from_existing_hard_links() {
    let w = World::new();
    let p = w.project("app");
    p.write("ordinary", "original");
    fs::hard_link(p.path().join("ordinary"), p.path().join("generated")).unwrap();
    p.local("[paths]\ngenerated = { text = 'private' }\n");
    p.folay(&["pull"]);
    assert_eq!(p.read("generated"), "private");
    assert_eq!(p.read("ordinary"), "original");
    assert!(!same_file::is_same_file(p.path().join("ordinary"), p.path().join("generated")).unwrap());
}

#[cfg(unix)]
#[test]
fn dry_runs_preserve_saved_links_and_protect_preexisting_state() {
    use std::os::unix::fs::{PermissionsExt, symlink};

    let w = World::new();
    let p = w.project("app");
    w.folder("mine", &[("note", "before")]);
    p.local("stack = ['mine']\n[layer.mine]\nfrom = '../mine'\nplace = 'copy'\n");
    let state = p.path().join(".git/folay");
    fs::set_permissions(&state, PermissionsExt::from_mode(0o755)).unwrap();
    p.folay(&["pull"]);
    assert_eq!(state.metadata().unwrap().permissions().mode() & 0o777, 0o700);
    fs::remove_file(p.path().join("note")).unwrap();
    symlink("missing", p.path().join("note")).unwrap();
    let saved = p.folay(&["status", "--json"]);
    assert_eq!(p.status().of("note", "marks"), json!(["edited"]));
    assert_eq!(p.folay(&["--dry-run", "status", "--json"]), saved);
}

#[cfg(unix)]
#[test]
fn folder_layers_do_not_import_external_files_or_follow_directory_links() {
    use std::os::unix::fs::symlink;

    let w = World::new();
    let p = w.project("app");
    let mine = w.folder("mine", &[("ok", "inside")]);
    let outside = w.folder("outside", &[("doc", "outside")]);
    symlink("../outside", mine.path().join("folder")).unwrap();
    symlink(outside.path().join("doc"), mine.path().join("file")).unwrap();
    let error = p.folay_fails(&["clone", text(&mine)]);
    assert!(error.contains("outside the layer"), "{error}");
    assert!(!p.exists("file") && !p.exists("folder"));
    assert_eq!(p.read("ok"), "inside");
    let other = w.project("other");
    let error = other.folay_fails(&["clone", text(&mine), "--dir", "folder"]);
    assert!(error.contains("directory link"), "{error}");
    assert!(!other.exists("doc"));
}

#[test]
fn a_file_that_a_rule_takes_out_stays_here_and_is_not_sent() {
    let w = World::new();
    let url = w.remote("mine", &[(".claude/a", "1")]);
    let p = w.project("app");
    p.folay(&["clone", &url]);
    p.folay(&["config", "paths.\".claude/\"", "true"]);
    p.write(".claude/local.json", "private");
    p.folay(&["status"]);
    p.folay(&["config", "paths.\".claude/local.json\"", "false"]);
    assert_eq!(p.read(".claude/local.json"), "private");
    p.folay(&["push"]);
    assert_eq!(p.read(".claude/local.json"), "private");
    let c = w.checkout(&url, "c");
    assert!(c.exists(".claude/a") && !c.exists(".claude/local.json"));
}

#[test]
fn adding_a_folder_to_another_layer_moves_its_files() {
    let w = World::new();
    let (p, corp, mine) = (w.project("app"), w.folder("corp", &[]), w.folder("mine", &[("notes/old", "1")]));
    p.folay(&["clone", text(&mine)]);
    p.folay(&["clone", text(&corp)]);
    p.write("notes/new", "2");
    p.folay(&["add", "notes"]);
    p.folay(&["add", "notes", "--to", "corp"]);
    p.folay(&["push"]);
    assert_eq!((p.read("notes/old").as_str(), p.read("notes/new").as_str()), ("1", "2"));
    assert_eq!((corp.read("notes/old").as_str(), corp.read("notes/new").as_str()), ("1", "2"));
    assert!(!mine.exists("notes"));
}

#[test]
fn a_lost_saved_copy_is_not_a_removal() {
    for place in ["copy", "symlink"] {
        let (_w, p, mine) = one(&[("A", "1")], place);
        p.folay(&["config", "--to", "local", "layer.mine.conflict", "mine"]);
        p.write("N", "new");
        p.folay(&["add", "N"]);
        p.folay(&["push"]);
        let state = p.read(".git/folay/state.json");
        p.replace("N", "newer");
        p.write("M", "another");
        p.folay(&["add", "M"]);
        let before_push = p.read(".git/folay/state.json");
        p.folay(&["push"]);
        // As if folay had been stopped after the files were handed over and before it noted that.
        p.write(".git/folay/state.json", &before_push);
        p.folay(&["push"]);
        assert_eq!((mine.read("M").as_str(), p.read("M").as_str()), ("another", "another"), "{place}");
        p.write(".git/folay/state.json", &state);
        p.folay(&["push"]);
        assert_eq!((mine.read("N").as_str(), mine.read("A").as_str()), ("newer", "1"), "{place}");
    }
}

#[test]
fn rm_leaves_text_that_was_never_pushed() {
    let w = World::new();
    let p = w.project("app");
    p.folay(&["clone", &w.remote("mine", &[("x", "1")]), "--dir", FOLDER, "--place", "symlink"]);
    p.write("main.rs", "my version");
    p.folay(&["add", "main.rs"]);
    p.folay(&["rm", "main.rs"]);
    assert_eq!(p.read("main.rs"), "my version");

    p.write("N", "note");
    p.folay(&["add", "N"]);
    p.folay(&["pull"]);
    p.folay(&["rm", "N"]);
    p.folay(&["push"]);
    assert_eq!(p.read("N"), "note");

    p.write("M", "1");
    p.folay(&["add", "M"]);
    p.folay(&["push"]);
    p.write("M", "2, not pushed");
    p.folay(&["rm", "M"]);
    p.folay(&["push"]);
    assert_eq!(p.read("M"), "2, not pushed");
}

#[test]
fn an_unreachable_layer_keeps_its_edits_and_its_files_hidden() {
    let w = World::new();
    let (p, corp) = (w.project("app"), w.folder("corp", &[("CLAUDE.md", "corp\n")]));
    p.folay(&["clone", &w.remote("mine", &[("SECRET", "s")]), "--dir", "", "--place", "copy"]);
    p.folay(&["clone", text(&corp), "--to", "local"]);
    fs::rename(w.path("mine.git"), w.path("gone.git")).unwrap();
    fs::remove_dir_all(p.path().join(".git/folay/layers")).unwrap();

    p.write("CLAUDE.md", "corp\nprivate remark\n");
    p.folay_fails(&["push"]);
    assert_eq!((corp.read("CLAUDE.md").as_str(), p.read("SECRET").as_str()), ("corp\n", "s"));
    assert_eq!(p.git(&["status", "--porcelain"]), "");
    fs::rename(w.path("gone.git"), w.path("mine.git")).unwrap();
    p.folay(&["push"]);
    assert_eq!(w.checkout(&w.url("mine"), "c").read("CLAUDE.md"), "corp\nprivate remark\n");
}

#[test]
fn a_file_that_an_ignore_rule_matches_is_kept_and_sent() {
    let w = World::new();
    w.folder("home/config/git", &[("ignore", ".env\n")]);
    let url = w.remote("mine", &[("me/app/A", "1")]);
    let checkout = w.checkout(&url, "overlays");
    for (name, from) in [("app", url.as_str()), ("second/app", text(&checkout))] {
        let p = w.project(name);
        p.folay(&["clone", from, "--name", "mine", "--dir", FOLDER]);
        p.write(".env", name);
        p.folay(&["add", ".env"]);
        p.folay(&["pull"]);
        p.folay(&["push"]);
        assert_eq!(p.read(".env"), name);
        assert_eq!(w.checkout(&url, &format!("after-{}", name.len())).read("me/app/.env"), name);
        p.folay(&["rm", ".env"]);
        p.folay(&["push"]);
        checkout.git(&["pull", "-q"]);
    }
}

#[test]
fn a_hard_link_is_cut_when_its_layer_no_longer_gets_the_edits() {
    let w = World::new();
    let (p, corp) = (w.project("app"), w.folder("corp", &[("X", "corp"), ("Y", "corp")]));
    let mine = w.folder("mine", &[("X", "mine")]);
    p.folay(&["clone", text(&corp), "--place", "hardlink"]);
    p.folay(&["clone", text(&mine), "--top", "--place", "copy"]);
    assert_eq!((p.read("X").as_str(), corp.read("X").as_str()), ("mine", "corp"));
    p.write("Y", "edit");
    p.folay(&["push"]);
    assert_eq!((corp.read("Y").as_str(), mine.read("Y").as_str()), ("corp", "edit"));
}

#[test]
fn a_replaced_link_does_not_overwrite_a_newer_version() {
    let (_w, p, mine) = one(&[("A", "1")], "symlink");
    p.replace("A", "edit");
    mine.write("A", "newer");
    p.folay(&["status"]);
    assert_eq!((mine.read("A").as_str(), p.read("A").as_str()), ("newer", "edit"));
}

#[test]
fn a_moved_link_becomes_a_file_with_the_same_content() {
    let (_w, p, mine) = one(&[("notes/a", "text")], "symlink");
    p.folay(&["add", "notes"]);
    fs::rename(p.path().join("notes/a"), p.path().join("notes/b")).unwrap();
    fs::create_dir_all(p.path().join("notes/deep")).unwrap();
    p.folay(&["push"]);
    fs::rename(p.path().join("notes/a"), p.path().join("notes/deep/c")).unwrap();
    p.folay(&["push"]);
    p.folay(&["rm", "notes/a"]);
    p.folay(&["push"]);
    assert_eq!((mine.read("notes/b").as_str(), mine.read("notes/deep/c").as_str()), ("text", "text"));
    assert!(!mine.exists("notes/a"));
}

#[test]
fn a_link_replaced_before_the_order_changes_does_not_reach_the_other_layer() {
    let w = World::new();
    let p = w.project("app");
    let (a, b) = (w.folder("a", &[("X", "a")]), w.folder("b", &[("X", "b")]));
    p.folay(&["clone", text(&a)]);
    p.folay(&["clone", text(&b), "--top", "--to", "local"]);
    p.replace("X", "for b");
    p.local(&p.read(".git/folay/config.toml").replace("stack = [\"a\", \"b\"]", "stack = [\"b\", \"a\"]"));
    p.folay(&["pull"]);
    p.folay(&["push"]);
    assert_eq!((a.read("X").as_str(), p.read("X").as_str()), ("a", "a"));
}

#[test]
fn a_file_written_again_after_rm_is_a_new_edit() {
    let (_w, p, mine) = one(&[("notes/a", "old")], "copy");
    p.folay(&["add", "notes"]);
    p.folay(&["rm", "notes/a"]);
    p.write("notes/a", "written again");
    p.folay(&["add", "notes"]);
    p.folay(&["push"]);
    assert_eq!((mine.read("notes/a").as_str(), p.read("notes/a").as_str()), ("written again", "written again"));
}

#[test]
fn a_removal_does_not_take_a_version_nobody_here_saw() {
    let (_w, p, mine) = one(&[("A", "1")], "copy");
    p.folay(&["rm", "A"]);
    mine.write("A", "rewritten");
    p.folay(&["push"]);
    assert_eq!((mine.read("A").as_str(), p.read("A").as_str()), ("rewritten", "rewritten"));
}

#[test]
fn an_edit_that_gives_way_is_kept_aside() {
    let (_w, p, mine) = one(&[("A", "1")], "copy");
    p.write("A", "edit");
    p.folay(&["status"]);
    mine.write("A", "newer");
    p.folay(&["status"]);
    assert_eq!(p.read("A"), "edit");
    let printed = p.folay_notes(&["pull"]).replace('\\', "/");
    assert_eq!(p.read("A"), "newer");
    assert!(printed.contains(".git/folay/set-aside/mine/A"), "{printed}");
    assert_eq!(p.read(".git/folay/set-aside/mine/A"), "edit");
}

/// Two projects with copies from the same folder of one checkout.
fn shared_checkout(content: &str) -> (World, Dir, Dir, Dir) {
    let w = World::new();
    let c = w.checkout(&w.remote("o", &[("both/A", content)]), "overlays");
    let project = |name: &str| {
        let p = w.project(name);
        p.folay(&["clone", c.path().to_str().unwrap(), "--name", "mine", "--dir", "both", "--place", "copy"]);
        p
    };
    let (p, q) = (project("p"), project("q"));
    (w, p, q, c)
}

#[test]
fn edits_merge_with_a_checkout_that_changed_meanwhile() {
    let (_w, p, q, c) = shared_checkout("1\n2\n3\n4\n5\n");
    p.write("A", "one\n2\n3\n4\n5\n");
    p.folay(&["status"]);
    q.write("A", "1\n2\n3\n4\nfive\n");
    q.folay(&["push"]);
    p.folay(&["push"]);
    assert_eq!(c.read("both/A"), "one\n2\n3\n4\nfive\n");
    assert_eq!(p.read("A"), "one\n2\n3\n4\nfive\n");

    p.folay(&["config", "paths.B", "true"]);
    q.folay(&["config", "paths.C", "true"]);
    p.folay(&["push"]);
    q.folay(&["push"]);
    for text in [c.read("both/folay.toml"), q.read("folay.toml")] {
        assert!(text.contains("B = true") && text.contains("C = true"), "{text}");
    }
}

#[test]
fn a_clash_with_a_checkout_is_marked_and_not_sent() {
    let (_w, p, _q, c) = shared_checkout("1\n");
    p.write("A", "here\n");
    p.folay(&["status"]);
    c.write("both/A", "there, not committed\n");
    assert!(p.folay_fails(&["push"]).contains('A'));
    assert_eq!(c.read("both/A"), "there, not committed\n");
    assert!(p.read("A").contains("here") && p.read("A").contains("there, not committed"), "{}", p.read("A"));
    assert_eq!(p.status().of("A", "marks"), json!(["edited", "clash"]));
    p.folay_fails(&["push"]);
    p.write("A", "both\n");
    p.folay(&["push"]);
    assert_eq!(c.read("both/A"), "both\n");
}

#[test]
fn rm_layer_leaves_unpushed_files_and_says_so() {
    let (_w, p, _mine) = one(&[("A", "1")], "copy");
    p.write("N", "new");
    p.folay(&["add", "N"]);
    let printed = p.folay(&["rm", "--layer", "mine"]);
    assert!(printed.contains("not pushed") && printed.contains('N'), "{printed}");
    assert_eq!((p.read("N").as_str(), p.exists("A")), ("new", false));
}

#[test]
fn a_clone_with_work_that_is_nowhere_else_is_kept() {
    let w = World::new();
    for (index, work) in [&["stash"][..], &["commit", "-qam", "topic"]].into_iter().enumerate() {
        let p = w.project(&format!("app{index}"));
        let name = format!("mine{index}");
        p.folay(&["clone", &w.remote(&name, &[("A", "1")]), "--place", "copy"]);
        p.folay(&["git", "checkout", "-q", "-b", "topic"]);
        p.write("A", "2");
        p.folay(&[&["git"], work].concat());
        p.folay(&["git", "checkout", "-q", "main"]);
        assert!(p.folay(&["rm", "--layer", &name]).contains("not pushed"));
        assert!(p.exists(&format!(".git/folay/layers/{name}")));
    }
}

#[test]
fn a_stash_of_the_user_survives_pulls_and_pushes() {
    let w = World::new();
    let url = w.remote("mine", &[("A", "1\n"), ("B", "1\n")]);
    let p = w.project("app");
    p.folay(&["clone", &url]);
    p.write("A", "eins\n");
    p.folay(&["git", "stash"]);
    let c = w.checkout(&url, "c");
    c.write("B", "one\n");
    c.publish("one");
    p.write("B", "eins\n");
    p.folay_fails(&["pull"]);
    p.write("B", "2\n");
    p.folay(&["push"]);
    assert!(p.folay(&["git", "stash", "show", "-p"]).contains("eins"));
}

#[test]
fn a_layer_in_place_leaves_the_projects_files_alone() {
    let w = World::new();
    let url = w.remote("mine", &[("N", "1\n")]);
    let p = w.project("app");
    p.folay(&["clone", &url]);
    p.write("N", "committed, not sent\n");
    p.folay(&["git", "commit", "-qam", "N"]);
    p.git(&["switch", "-qc", "theirs"]);
    p.write("N", "project\n");
    p.git(&["add", "-f", "N"]);
    p.git(&["commit", "-qm", "N"]);
    p.write("N", "project, unfinished\n");
    p.write(".env", "the project's");
    p.write(".gitignore", ".env\n");
    let c = w.checkout(&url, "c");
    c.write("N", "sent by others\n");
    c.write(".env", "layer");
    c.publish("others");

    assert!(p.folay_fails(&["pull"]).contains('N'));
    assert_eq!(p.read("N"), "project, unfinished\n");
    p.folay_fails(&["git", "pull", "--no-rebase"]);
    assert_eq!((p.read("N").as_str(), p.read(".env").as_str()), ("project, unfinished\n", "the project's"));
    p.folay(&["git", "merge", "--abort"]);
    assert_eq!((p.read("N").as_str(), p.read(".env").as_str()), ("project, unfinished\n", "the project's"));
    p.git(&["checkout", "-q", "--", "N"]);
    p.git(&["switch", "-q", "main"]);
    p.folay_fails(&["pull"]);
    assert!(p.read("N").contains("committed, not sent") && p.read("N").contains("sent by others"));
}

#[test]
fn git_add_in_a_layer_in_place_takes_no_project_files() {
    let w = World::new();
    let url = w.remote("mine", &[("A", "1")]);
    let p = w.project("app");
    p.folay(&["clone", &url]);
    p.write("README", "project");
    p.write("A", "2");
    p.folay(&["git", "add", "-A"]);
    p.folay(&["push"]);
    let c = w.checkout(&url, "c");
    assert_eq!((c.read("A").as_str(), c.exists("main.rs"), c.exists("README")), ("2", false, false));
}

#[test]
fn an_edit_belongs_to_the_place_it_was_made_for() {
    let w = World::new();
    let (p, mine) = (w.project("app"), w.folder("mine", &[("main/A", "main"), ("dev/A", "dev")]));
    p.folay(&["clone", text(&mine), "--dir", "{{ branch }}", "--place", "copy"]);
    p.write("A", "edit for main");
    p.git(&["switch", "-qc", "dev"]);
    p.folay(&["push"]);
    assert_eq!((p.read("A").as_str(), mine.read("dev/A").as_str()), ("dev", "dev"));
    p.git(&["switch", "-q", "main"]);
    p.folay(&["push"]);
    assert_eq!((p.read("A").as_str(), mine.read("main/A").as_str()), ("edit for main", "edit for main"));
}

#[test]
fn switching_a_lower_layers_branch_keeps_overrides_personal() {
    let w = World::new();
    let p = w.project("app");
    let corp = w.folder("corp", &[("main/A", "shared main"), ("dev/A", "shared dev")]);
    let mine = w.folder("mine", &[]);
    p.folay(&["clone", "../mine", "--place", "copy"]);
    p.folay(&["clone", "../corp", "--dir", "{{ branch }}", "--to", "local"]);
    assert_eq!(p.status().of("A", "edits"), "mine");
    p.write("A", "personal");
    p.git(&["switch", "-qc", "dev"]);
    p.folay(&["push"]);
    p.git(&["switch", "-q", "main"]);
    p.folay(&["push"]);
    assert_eq!(corp.read("main/A"), "shared main");
    assert_eq!(corp.read("dev/A"), "shared dev");
    assert_eq!(mine.read("A"), "personal");
}

#[test]
fn switching_the_edit_destination_keeps_new_files_and_overrides_on_the_original_branch() {
    let w = World::new();
    let p = w.project("app");
    let corp = w.folder("corp", &[("A", "shared")]);
    let mine = w.folder("mine", &[]);
    p.folay(&["clone", "../mine", "--dir", "{{ branch }}", "--place", "copy"]);
    p.folay(&["clone", "../corp", "--to", "local"]);
    p.write("B", "first");
    p.folay(&["add", "B"]);
    p.write("A", "personal");
    p.write("B", "latest");
    p.git(&["switch", "-qc", "dev"]);
    p.folay(&["push"]);
    assert!(!mine.exists("dev/A") && !mine.exists("dev/B"));
    assert_eq!(p.read("A"), "shared");
    assert!(!p.exists("B"));
    p.git(&["switch", "-q", "main"]);
    p.folay(&["push"]);
    assert_eq!(mine.read("main/A"), "personal");
    assert_eq!(mine.read("main/B"), "latest");
    assert_eq!(corp.read("A"), "shared");
}

#[test]
fn a_source_that_is_not_there_is_not_an_empty_one() {
    let w = World::new();
    let p = w.project("app");
    fs::create_dir(w.path("disk")).unwrap();
    let mine = w.folder("disk/mine", &[("A", "1")]);
    p.folay(&["clone", w.path("disk").to_str().unwrap(), "--name", "mine", "--dir", "mine", "--place", "copy"]);
    fs::rename(w.path("disk"), w.path("unplugged")).unwrap();
    for mounted_over in [false, true] {
        if mounted_over {
            fs::create_dir(w.path("disk")).unwrap();
        }
        p.write("B", "2");
        p.folay_fails(&["add", "B"]);
        p.folay_fails(&["push"]);
        assert_eq!((p.read("A").as_str(), mine.exists("A")), ("1", false));
    }
    fs::remove_dir(w.path("disk")).unwrap();
    fs::rename(w.path("unplugged"), w.path("disk")).unwrap();
    p.folay(&["add", "B"]);
    p.folay(&["push"]);
    assert_eq!(mine.read("B"), "2");

    let q = w.project("other");
    assert!(q.folay_fails(&["clone", "../mispelt"]).contains("mispelt"));
    assert!(q.folay_fails(&["clone", &w.url("mispelt")]).contains("mispelt"));
    assert_eq!(q.status().0["layers"], json!([]));
}

#[test]
fn a_layer_on_top_does_not_tell_the_one_below_about_itself() {
    let w = World::new();
    let p = w.project("app");
    let corp = w.remote("corp", &[("A", "1")]);
    p.folay(&["clone", &corp]);
    p.folay(&["clone", &w.remote("private", &[("B", "1")]), "--top"]);
    p.folay(&["push"]);
    assert!(p.exists("B") && !w.checkout(&corp, "c").exists("folay.toml"));
}

#[test]
fn nothing_but_accept_accepts_an_offer() {
    let (_w, p, mine) = one(&[("A", "1"), ("B", "1"), ("folay.toml", "")], "copy");
    mine.write("folay.toml", "[paths]\nB = false\n");
    p.write("n", "1");
    p.folay(&["add", "n"]);
    p.folay(&["config", "paths.\"x/\"", "true"]);
    assert!(p.exists("B"));
    assert_eq!(p.status().0["offers"], json!(["mine"]));
    p.write("folay.toml", &(p.read("folay.toml") + "# seen\n"));
    p.folay(&["pull"]);
    assert!(p.exists("B"));
    p.folay(&["accept", "--yes"]);
    assert!(!p.exists("B"));
}

#[test]
fn a_setting_that_does_not_work_is_not_kept() {
    let (_w, p, _mine) = one(&[("A", "1")], "copy");
    let before = p.read(".git/folay/config.toml");
    p.folay_fails(&["config", "paths.\"./notes/\"", "true"]);
    p.folay_fails(&["config", "--to", "local", "layer.mine.place", "inplace"]);
    assert_eq!((p.read(".git/folay/config.toml"), p.exists("folay.toml")), (before, false));
    p.folay(&["status"]);
}

#[test]
fn settings_that_arrive_broken_stay_an_offer() {
    let w = World::new();
    let (p, mine) = (w.project("app"), w.folder("mine", &[("A", "1")]));
    p.folay(&["clone", text(&mine), "--accept", "auto"]);
    mine.write("folay.toml", "stack = [\n");
    p.write("A", "2");
    p.folay_fails(&["pull"]);
    assert_eq!(p.status().0["offers"], json!(["mine"]));
    mine.write("folay.toml", "stack = [\"nobody\", \"mine\"]\n");
    assert!(p.folay_fails(&["pull"]).contains("nobody"));
    p.folay(&["rm", "--layer", "nobody"]);
    p.folay(&["push"]);
}

#[test]
fn a_rule_whose_file_left_its_layer_stops_nothing_else() {
    let w = World::new();
    let url =
        w.remote("mine", &[("X", "{{ project }}"), ("folay.toml", "[paths]\nX = { template = true }\n"), ("A", "1")]);
    let (p, other) = (w.project("app"), w.checkout(&url, "other"));
    p.folay(&["clone", &url, "--accept", "auto"]);
    other.git(&["rm", "-q", "X"]);
    other.publish("without X");
    p.write("A", "2");
    for args in [&["pull"][..], &["push"], &["pull"]] {
        assert!(p.folay_fails(args).starts_with("folay: X: `template = true` requires a layer"), "{args:?}");
    }
    other.git(&["pull", "-q"]);
    assert_eq!(other.read("A"), "2");
    other.write("B", "1");
    other.publish("B");
    assert!(p.folay_fails(&["pull"]).contains("X:"));
    assert_eq!((p.read("B").as_str(), p.read("X").as_str()), ("1", "app"));
    assert_eq!(p.git(&["status", "--porcelain"]), "");
    assert!(p.folay(&["status"]).contains("X: `template = true` requires a layer"));
    assert!(p.folay(&["status", "X"]).contains("X: `template = true` requires a layer"));
    // The file can come back, or the rule can go.
    other.write("X", "again {{ project }}");
    other.publish("X");
    p.folay(&["pull"]);
    assert_eq!(p.read("X"), "again app");
    other.git(&["rm", "-q", "X"]);
    other.publish("without X");
    p.folay_fails(&["pull"]);
    p.folay(&["config", "--to", "local", "paths.X", "false"]);
    p.folay(&["pull"]);
}

#[test]
fn a_clone_follows_a_changed_folder_and_placement() {
    let w = World::new();
    let url = w.remote("mine", &[("a/X", "a"), ("b/X", "b")]);
    let p = w.project("app");
    p.folay(&["clone", &url, "--dir", "a"]);
    assert_eq!(p.read("X"), "a");
    p.folay(&["config", "--to", "local", "layer.mine.dir", "b"]);
    assert_eq!(p.read("X"), "b");
    p.folay(&["config", "--to", "local", "layer.mine.dir", ""]);
    assert_eq!(p.read("a/X"), "a");
    p.folay(&["config", "--to", "local", "layer.mine.place", "inplace"]);
    assert_eq!((p.read("b/X").as_str(), p.status().of("b/X", "place")), ("b", json!("inplace")));
}

#[test]
fn a_folder_where_a_layer_has_a_file_is_only_a_problem_of_that_path() {
    let (_w, p, mine) = one(&[("A", "1"), ("B", "1")], "copy");
    fs::remove_file(p.path().join("A")).unwrap();
    p.write("A/inside", "mine");
    mine.write("B", "2");
    assert!(p.folay_fails(&["pull"]).contains('A'));
    assert_eq!((p.read("A/inside").as_str(), p.read("B").as_str()), ("mine", "2"));
}

#[cfg(target_os = "linux")]
#[test]
fn names_git_cannot_hide_are_left_out() {
    use std::os::unix::ffi::OsStrExt;
    let w = World::new();
    let url = w.remote("mine", &[("A", "1"), ("note\nmain.c", "1")]);
    let c = w.checkout(&url, "c");
    fs::write(c.path().join(std::ffi::OsStr::from_bytes(b"\xff")), "1").unwrap();
    c.publish("names");
    let p = w.project("app");
    p.write("main.c", "the project's");
    p.folay(&["clone", &url]);
    assert_eq!((p.read("A").as_str(), p.git(&["status", "--porcelain"]).as_str()), ("1", "?? main.c"));
}

#[test]
fn a_file_in_no_layer_is_visible_to_the_project() {
    let (_w, p, _mine) = one(&[("notes/deep/a", "1"), ("notes/b", "1")], "copy");
    p.folay(&["add", "notes"]);
    p.write("notes/deep/x", "1");
    p.write("notes/y", "1");
    p.folay(&["status"]);
    p.folay(&["rm", "--keep", "notes/deep/x", "notes/y", "notes/b"]);
    assert_eq!(p.git(&["status", "--porcelain", "-uall"]), "?? notes/b\n?? notes/deep/x\n?? notes/y");
}

#[test]
fn an_edited_file_stays_when_its_layer_drops_it() {
    let (_w, p, mine) = one(&[("A", "1")], "copy");
    p.write("A", "edit");
    fs::remove_file(mine.path().join("A")).unwrap();
    p.folay(&["pull"]);
    assert_eq!((p.read("A").as_str(), p.git(&["status", "--porcelain"]).as_str()), ("edit", ""));
    p.folay(&["push"]);
    assert_eq!(mine.read("A"), "edit");
}

#[test]
fn a_submodule_and_a_nested_repository_are_named_and_disturb_nothing() {
    let (w, p, _mine) = one(&[("notes/a", "1")], "copy");
    p.git(&["submodule", "-q", "add", &w.remote("sub", &[("s", "1")]), "sub"]);
    p.folay(&["add", "notes"]);
    p.write("notes/repo/x", "1");
    p.at("notes/repo").git(&["init", "-q"]);
    let status = p.status().0;
    assert_eq!((&status["unignored"], &status["skipped"]), (&json!([]), &json!(["notes/repo"])));
}

#[test]
fn folay_works_inside_a_commit_and_git_finds_it() {
    let (_w, p, _mine) = one(&[("main.rs", "mine"), ("A", "1")], "copy");
    p.folay(&["config", "paths.\"main.rs\"", "true"]);
    p.write(".git/hooks/pre-commit", "#!/bin/sh\nfolay status\n");
    #[cfg(unix)]
    fs::set_permissions(p.path().join(".git/hooks/pre-commit"), std::os::unix::fs::PermissionsExt::from_mode(0o755))
        .unwrap();
    p.write("main.rs", "mine, edited");
    p.write("x", "1");
    p.git(&["add", "x"]);
    p.git(&["commit", "-qam", "x"]);
    assert_eq!(p.git(&["show", "HEAD:main.rs"]), "fn main() {}");
    let filter = p.git(&["config", "filter.folay.clean"]);
    assert!(!filter.starts_with("folay"), "{filter}");
}

#[cfg(unix)]
#[test]
fn a_private_file_stays_private() {
    use std::os::unix::fs::PermissionsExt;
    let (_w, p, mine) = one(&[], "symlink");
    p.write(".env", "secret");
    fs::set_permissions(p.path().join(".env"), PermissionsExt::from_mode(0o600)).unwrap();
    p.folay(&["add", ".env"]);
    let mode = |path: std::path::PathBuf| fs::metadata(path).unwrap().permissions().mode() & 0o777;
    assert_eq!(mode(p.path().join(".git/folay")), 0o700);
    p.folay(&["push"]);
    assert_eq!((mode(mine.path().join(".env")), mode(p.path().join(".env"))), (0o600, 0o600));
}

#[test]
fn a_push_without_edits_sends_nothing_of_a_shared_checkout() {
    let w = World::new();
    let url = w.remote("o", &[("me/app/A", "1"), ("other", "1")]);
    let c = w.checkout(&url, "overlays");
    let p = w.project("app");
    p.folay(&["clone", text(&c), "--name", "mine", "--dir", FOLDER]);
    c.write("other", "2");
    c.git(&["commit", "-qam", "not ready"]);
    p.folay(&["push"]);
    assert_eq!(w.checkout(&url, "after").read("other"), "1");
}

#[test]
fn a_version_nobody_here_saw_is_kept_aside_when_an_existing_file_replaces_it() {
    let w = World::new();
    let (p, mine) = (w.project("app"), w.folder("mine", &[("A", "layer")]));
    p.write("A", "already here");
    let printed = p.folay_notes(&["clone", text(&mine)]).replace('\\', "/");
    assert!(printed.contains(".git/folay/set-aside/mine/A"), "{printed}");
    p.folay(&["push"]);
    assert_eq!((mine.read("A").as_str(), p.read("A").as_str()), ("already here", "already here"));
    assert_eq!(p.read(".git/folay/set-aside/mine/A"), "layer");
}

#[test]
fn a_path_that_is_not_placed_yet_is_not_called_unignored() {
    let (_w, p, mine) = one(&[("A", "1")], "copy");
    mine.write("B", "1");
    p.write("B", "2");
    assert_eq!(p.status().0["unignored"], json!([]));
}

#[test]
fn versions_kept_aside_do_not_replace_each_other() {
    let (_w, p, mine) = one(&[("A", "0")], "copy");
    for round in ["1", "2"] {
        p.write("A", &format!("edit {round}"));
        p.folay(&["status"]);
        mine.write("A", &format!("newer {round}"));
        p.folay(&["pull"]);
    }
    let kept = [p.read(".git/folay/set-aside/mine/A"), p.read(".git/folay/set-aside/mine/A.1")];
    assert_eq!(kept, ["edit 1", "edit 2"]);
}

#[test]
fn an_edit_of_a_lower_version_does_not_replace_one_that_came_above_it() {
    let w = World::new();
    let (p, corp, mine) = (w.project("app"), w.folder("corp", &[("A", "corp")]), w.folder("mine", &[]));
    p.folay(&["clone", text(&mine), "--place", "copy"]);
    p.folay(&["clone", text(&corp), "--place", "copy"]);
    p.write("A", "my edit");
    mine.write("A", "from my other machine");
    p.folay(&["push"]);
    assert_eq!(mine.read("A"), "from my other machine");
    assert_eq!(p.read(".git/folay/set-aside/mine/A"), "my edit");
}

#[test]
fn rm_takes_out_only_the_version_that_was_shown() {
    let (_w, p, mine) = one(&[("A", "1")], "copy");
    p.write("A", "edit");
    p.folay(&["status"]);
    mine.write("A", "newer");
    p.folay(&["rm", "A"]);
    p.folay(&["push"]);
    assert_eq!((mine.read("A").as_str(), p.read("A").as_str()), ("newer", "edit"));
}

#[test]
fn adding_to_a_layer_leaves_a_hidden_version_of_another_alone() {
    let w = World::new();
    let (p, corp, mine) =
        (w.project("app"), w.folder("corp", &[("d/A", "corp")]), w.folder("mine", &[("d/A", "mine")]));
    p.folay(&["clone", text(&mine)]);
    p.folay(&["clone", text(&corp)]);
    p.folay(&["config", "paths.\"d/A\"", "[\"corp\"]"]);
    p.folay(&["add", "d", "--to", "corp"]);
    p.folay(&["push"]);
    assert_eq!((corp.read("d/A").as_str(), mine.read("d/A").as_str()), ("corp", "mine"));
}

#[test]
fn a_moved_hard_link_does_not_tie_two_files_together() {
    let (w, p, mine) = one(&[("B", "b")], "hardlink");
    p.folay(&["clone", text(&w.folder("corp", &[("A", "a")]))]);
    fs::rename(p.path().join("B"), p.path().join("A")).unwrap();
    p.replace("B", "new b");
    p.folay(&["pull"]);
    p.folay(&["push"]);
    assert_eq!((mine.read("A").as_str(), mine.read("B").as_str()), ("b", "new b"));
    assert_eq!((p.read("A").as_str(), p.read("B").as_str()), ("b", "new b"));
}

#[test]
fn a_file_removed_here_and_changed_elsewhere_stays_in_the_layer() {
    for (place, dir) in [("inplace", ""), ("copy", "")] {
        let w = World::new();
        let url = w.remote("mine", &[("B", "1\n"), ("C", "1\n")]);
        let p = w.project("app");
        p.folay(&["clone", &url, "--place", place, "--dir", dir]);
        p.folay(&["rm", "--keep", "B"]);
        p.write("B", "ordinary now");
        let c = w.checkout(&url, "c");
        c.write("B", "changed elsewhere\n");
        c.publish("B");
        p.folay(&["push"]);
        p.folay(&["pull"]);
        assert_eq!(p.read("B"), "ordinary now", "{place}");
        c.git(&["pull", "-q"]);
        assert_eq!(c.read("B"), "changed elsewhere\n", "{place}");

        p.write("C", "edited here\n");
        c.git(&["rm", "-q", "C"]);
        c.publish("no C");
        p.folay(&["pull"]);
        assert_eq!(p.read("C"), "edited here\n", "{place}");
        p.folay(&["push"]);
        c.git(&["pull", "-q"]);
        assert_eq!(c.read("C"), "edited here\n", "{place}");
    }
}

#[test]
fn an_edit_that_a_rule_sends_elsewhere_does_not_replace_the_version_there() {
    let w = World::new();
    let (p, corp, mine) = (w.project("app"), w.folder("corp", &[("A", "corp")]), w.folder("mine", &[("A", "mine")]));
    p.folay(&["clone", text(&mine), "--place", "copy"]);
    p.folay(&["clone", text(&corp), "--place", "copy"]);
    p.write("A", "edit of mine");
    p.folay(&["config", "paths.A", "[\"corp\"]"]);
    p.folay(&["push"]);
    assert_eq!((corp.read("A").as_str(), mine.read("A").as_str()), ("corp", "mine"));
    assert_eq!(p.read(".git/folay/set-aside/corp/A"), "edit of mine");
}

#[test]
fn an_edit_does_not_move_onto_another_edit() {
    let w = World::new();
    let (p, corp, mine) = (w.project("app"), w.folder("corp", &[]), w.folder("mine", &[("d/A", "1")]));
    p.folay(&["clone", text(&mine), "--place", "copy"]);
    p.folay(&["clone", text(&corp), "--place", "copy"]);
    p.folay(&["add", "d", "--to", "corp"]);
    p.folay(&["add", "d"]);
    p.write("d/A", "latest");
    p.folay(&["status"]);
    p.folay(&["config", "paths.\"d/A\"", "[\"mine\"]"]);
    assert_eq!(p.read("d/A"), "latest");
}

/// As a run that is killed leaves them, together with what the test does to them.
fn change_state(p: &Dir, change: impl FnOnce(&mut serde_json::Value)) {
    let mut state = serde_json::from_str(&p.read(".git/folay/state.json")).unwrap();
    change(&mut state);
    p.write(".git/folay/state.json", &state.to_string());
}

#[test]
fn no_save_is_lost_while_folay_works() {
    for place in ["symlink", "hardlink", "copy"] {
        let (_w, p, mine) = one(&[("notes/log", "")], place);
        let mut text = String::new();
        std::thread::scope(|scope| {
            let saves = scope.spawn(|| {
                for number in 0..120 {
                    let there = std::iter::repeat_with(|| fs::read_to_string(p.path().join("notes/log")));
                    text = format!("{}{number}\n", there.flatten().next().unwrap());
                    p.replace("notes/log", &text);
                    std::thread::sleep(std::time::Duration::from_millis(10));
                }
            });
            while !saves.is_finished() {
                p.spawn_folay(&["push"], &[]).wait().unwrap();
            }
        });
        p.folay(&["push"]);
        assert_eq!(text.lines().count(), 120, "{place}");
        assert_eq!((mine.read("notes/log"), p.read("notes/log")), (text.clone(), text), "{place}");
        assert!(!p.exists(".git/folay/set-aside"), "{place}");
    }
}

#[cfg(unix)]
#[test]
fn a_program_that_keeps_its_file_open_writes_on_in_the_layer() {
    use std::io::Write;
    for place in ["symlink", "hardlink"] {
        let (_w, p, mine) = one(&[("notes/A", "1")], place);
        p.folay(&["add", "notes"]);
        let mut log = fs::File::create(p.path().join("notes/log")).unwrap();
        writeln!(log, "first").unwrap();
        p.folay(&["push"]);
        writeln!(log, "second").unwrap();
        assert_eq!((mine.read("notes/log"), p.read("notes/log")), ("first\nsecond\n".into(), "first\nsecond\n".into()));
    }
}

#[cfg(unix)]
#[test]
fn a_command_with_nothing_to_do_does_not_write_the_record() {
    let (_w, p, _) = one(&[("A", "1")], "copy");
    std::thread::sleep(std::time::Duration::from_millis(3100));
    p.folay(&["pull"]);
    let record = || std::os::unix::fs::MetadataExt::ino(&fs::metadata(p.path().join(".git/folay/state.json")).unwrap());
    let before = record();
    p.folay(&["pull"]);
    p.folay(&["status"]);
    assert_eq!(record(), before);
}

#[test]
fn an_edit_cut_off_in_its_layer_is_not_a_version() {
    let (_w, p, mine) = one(&[("A", "1\n2\n3\n")], "copy");
    p.write("A", "1\nedit\n3\n");
    p.folay(&["status"]);
    change_state(&p, |state| {
        let holder = state["saved"].as_object().unwrap().keys().next().unwrap().clone();
        state["giving"] = json!({ holder: { "A": [] } });
    });
    mine.write("A", "1\ned");
    p.write("A", "1\nedit again\n3\n");
    p.folay(&["push"]);
    assert_eq!((mine.read("A").as_str(), p.read("A").as_str()), ("1\nedit again\n3\n", "1\nedit again\n3\n"));
    assert!(!p.exists(".git/folay/set-aside"));
}

#[test]
fn an_edit_that_arrived_before_a_kill_is_not_the_work_of_others() {
    let (_w, p, mine) = one(&[("A", "1\n")], "copy");
    p.write("A", "1\n2\n");
    p.folay(&["status"]);
    let state = p.read(".git/folay/state.json");
    let saved: serde_json::Value = serde_json::from_str(&state).unwrap();
    let saved = format!(".git/folay/saved/{}/A", saved["saved"].as_object().unwrap().keys().next().unwrap());
    p.folay(&["push"]);
    p.write(".git/folay/state.json", &state);
    p.write(&saved, "1\n2\n");
    p.write("A", "1\n2\n3\n");
    p.folay(&["push"]);
    assert_eq!((mine.read("A").as_str(), p.read("A").as_str()), ("1\n2\n3\n", "1\n2\n3\n"));
    assert!(!p.exists(".git/folay/set-aside"));
}

#[test]
fn what_a_killed_run_took_away_comes_back() {
    let (_w, p, mine) = one(&[("notes/A", "1")], "copy");
    p.folay(&["add", "notes"]);
    change_state(&p, |state| state["placed"]["notes/A"]["writing"] = json!(true));
    p.write("notes/A", "saved a moment before");
    fs::rename(p.path().join("notes/A"), p.path().join("notes/.A.folay~")).unwrap();
    p.folay(&["push"]);
    assert_eq!(
        (mine.read("notes/A").as_str(), p.read("notes/A").as_str()),
        ("saved a moment before", "saved a moment before")
    );
    assert!(!p.exists("notes/.A.folay~") && !mine.exists("notes/.A.folay~"));

    fs::remove_file(p.path().join("notes/A")).unwrap();
    p.write("notes/..A.folay~.folay~", "the beginning of");
    p.folay(&["pull"]);
    assert_eq!(p.read("notes/A"), "saved a moment before");
}

#[cfg(unix)]
#[test]
fn a_file_in_the_place_of_a_link_is_a_file_where_git_has_no_links() {
    let w = World::new();
    let url = w.remote("mine", &[("app/CLAUDE.md", "rules")]);
    let first = w.checkout(&url, "first");
    for link in ["AGENTS.md", "OTHER.md"] {
        std::os::unix::fs::symlink("CLAUDE.md", first.path().join("app").join(link)).unwrap();
    }
    first.publish("links");
    w.folder("home", &[]).git(&["config", "--global", "core.symlinks", "false"]);
    for (number, from) in [url.as_str(), text(&w.checkout(&url, "overlays"))].iter().enumerate() {
        let p = w.project(&format!("{number}/app"));
        p.folay(&["clone", from, "--name", "mine", "--dir", "{{ project }}"]);
        assert_eq!(fs::read_link(p.path().join("AGENTS.md")).unwrap().to_str(), Some("CLAUDE.md"));
        assert_eq!(p.status().of("AGENTS.md", "marks"), json!([]));
        p.replace("AGENTS.md", &format!("text {number}"));
        p.folay(&["push"]);
        let tree = w.checkout(&url, &format!("after-{number}")).git(&["ls-tree", "HEAD:app"]);
        let mode = |name| tree.lines().find(|line| line.ends_with(name)).unwrap().split(' ').next().unwrap();
        assert_eq!((mode("AGENTS.md"), mode("OTHER.md")), ("100644", "120000"));
        first.git(&["pull", "-q"]);
        fs::remove_file(first.path().join("app/AGENTS.md")).unwrap();
        std::os::unix::fs::symlink("CLAUDE.md", first.path().join("app/AGENTS.md")).unwrap();
        first.git(&["-c", "core.symlinks=true", "commit", "-qam", "a link again"]);
        first.git(&["push", "-q"]);
    }
}

#[cfg(unix)]
#[test]
fn a_file_that_git_writes_during_a_run_is_not_an_edit() {
    let (w, p, mine) = one(&[("NOTES", "layer")], "copy");
    p.git(&["switch", "-qc", "theirs"]);
    for (name, text) in [("NOTES", "teammate"), ("new/file", "teammate")] {
        p.write(name, text);
        p.git(&["add", "-f", name]);
    }
    p.git(&["commit", "-qm", "theirs"]);
    p.git(&["switch", "-q", "main"]);
    p.folay(&["config", "paths.\"new/\"", "true"]);
    p.folay(&["pull"]);
    p.write("NOTES", "edited");
    p.folay(&["status"]);

    // This git switches the branch once it has listed what the project tracks.
    let path = w.path_with_git(
        "git \"$@\" || exit\n\
         case \"$*\" in *--stage*) mkdir \"$ONCE\" 2>&- && exec git switch -q theirs;; esac; exit 0",
    );
    p.folay_env(&["push"], &[("PATH", &path), ("ONCE", w.path("once").as_os_str())]);
    assert!(w.path("once").exists());
    assert_eq!((p.read("NOTES").as_str(), mine.exists("new/file")), ("teammate", false));
    p.git(&["switch", "-q", "main"]);
    p.folay(&["pull"]);
    assert_eq!(p.read("NOTES"), "edited");
}

#[cfg(unix)]
#[test]
fn a_write_that_never_began_does_not_hide_the_next_edit() {
    use std::os::unix::fs::PermissionsExt;
    let (_w, p, mine) = one(&[("A", "one\ntwo\nthree\n")], "copy");
    let file = p.path().join("A");
    fs::set_permissions(&file, PermissionsExt::from_mode(0o444)).unwrap();
    mine.write("A", "one\ntwo\nthree\nfour\n");
    assert!(p.folay_fails(&["pull"]).contains('A'));
    fs::set_permissions(&file, PermissionsExt::from_mode(0o644)).unwrap();
    p.write("A", "one\ntwo\n");
    p.folay(&["push"]);
    assert_eq!(p.read(".git/folay/set-aside/mine/A"), "one\ntwo\n");
}
