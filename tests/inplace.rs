use serde_json::json;

use crate::world::{Dir, World};

/// A project with the repository `mine` above the repository `corp`, both in place.
fn two(corp: &[(&str, &str)], mine: &[(&str, &str)]) -> (World, Dir) {
    let w = World::new();
    let p = w.project("app");
    p.folay(&["clone", &w.remote("mine", mine)]);
    p.folay(&["clone", &w.remote("corp", corp), "--to", "local"]);
    (w, p)
}

/// Commits and pushes a change to a remote, as somebody else.
fn elsewhere(w: &World, remote: &str, files: &[(&str, &str)]) {
    let c = w.checkout(&w.url(remote), &format!("{remote}-{}", files[0].1.len()));
    for (path, text) in files {
        c.write(path, text);
    }
    c.publish("elsewhere");
}

#[test]
fn files_are_ordinary_ones_without_a_second_copy() {
    let w = World::new();
    let p = w.project("app");
    p.folay(&["clone", &w.remote("mine", &[("CLAUDE.md", "1"), ("d/x", "2")])]);
    assert!(!p.path().join("CLAUDE.md").is_symlink());
    assert_eq!(
        (p.status().of("CLAUDE.md", "place"), p.status().of("CLAUDE.md", "marks")),
        (json!("inplace"), json!([]))
    );
    assert_eq!(p.git(&["status", "--porcelain"]), "");
    p.write("CLAUDE.md", "2");
    p.folay(&["push"]);
    assert_eq!(w.checkout(&w.url("mine"), "c").read("CLAUDE.md"), "2");
    assert_eq!(p.status().of("CLAUDE.md", "marks"), json!([]));
}

#[cfg(unix)]
#[test]
fn a_branch_switch_and_an_inplace_pull_keep_unseen_edits_in_private_working_files() {
    let w = World::new();
    let p = w.project("app");
    p.git(&["switch", "-qc", "project"]);
    for path in ["notes/a.md", "NOTES.md"] {
        p.write(path, "project");
    }
    p.git(&["add", "."]);
    p.git(&["commit", "-qm", "project notes"]);
    p.git(&["switch", "-q", "main"]);

    let base = "one\ntwo\nthree\nfour\nfive\n";
    let url = w.remote("mine", &[("notes/a.md", base), ("NOTES.md", base), ("visible", "ordinary")]);
    p.local("[paths]\n'notes/' = { place = 'directory' }\n'NOTES.md' = { place = 'backed' }\n");
    p.folay(&["clone", &url]);
    assert!(p.path().join("notes").is_symlink() && p.path().join("NOTES.md").is_symlink());
    assert_eq!(p.status().of("visible", "place"), "inplace");
    let working = p.at(".git/folay/working");
    p.replace("notes/a.md", &base.replace("five", "local"));
    working.replace("NOTES.md", &base.replace("five", "personal"));
    p.write("notes/new.md", "created here");
    p.git(&["switch", "-q", "project"]);
    assert_eq!(p.read("notes/a.md"), "project");
    assert_eq!(p.read("NOTES.md"), "project");
    assert_eq!(working.read("notes/a.md"), base.replace("five", "local"));
    assert_eq!(working.read("NOTES.md"), base.replace("five", "personal"));
    p.git(&["switch", "-q", "main"]);

    let peer = w.checkout(&url, "peer");
    let remote = base.replace("one", "remote");
    peer.write("notes/a.md", &remote);
    peer.write("NOTES.md", &remote);
    peer.write("notes/incoming.md", "created there");
    peer.publish("update first lines");
    p.folay(&["pull"]);
    assert_eq!(p.read("notes/a.md"), remote.replace("five", "local"));
    assert_eq!(p.read("NOTES.md"), remote.replace("five", "personal"));
    assert_eq!(p.read("notes/incoming.md"), "created there");
    assert_eq!(p.read("notes/new.md"), "created here");
    assert_eq!(p.git(&["status", "--porcelain"]), "");

    p.write("visible", "staged");
    p.folay(&["git", "add", "visible"]);
    p.folay(&["push"]);
    peer.git(&["pull", "-q"]);
    assert_eq!(peer.read("visible"), "staged");
    assert_eq!(peer.read("notes/a.md"), remote);
    assert!(!peer.exists("notes/new.md"));
    p.folay(&["push"]);
    peer.git(&["pull", "-q"]);
    assert_eq!(peer.read("notes/a.md"), remote.replace("five", "local"));
    assert_eq!(peer.read("NOTES.md"), remote.replace("five", "personal"));
    assert_eq!(peer.read("notes/new.md"), "created here");
    assert!(p.path().join("notes").is_symlink() && p.path().join("NOTES.md").is_symlink());
}

#[test]
fn two_layers_hold_the_same_path() {
    let (w, p) = two(&[("A", "corp"), ("C", "1")], &[("A", "mine")]);
    assert_eq!((p.read("A").as_str(), p.read("C").as_str()), ("mine", "1"));
    elsewhere(&w, "corp", &[("A", "corp 2"), ("C", "2")]);
    p.folay(&["pull"]);
    assert_eq!((p.read("A").as_str(), p.read("C").as_str()), ("mine", "2"));
    assert_eq!(p.status().of("A", "marks"), json!([]));
    p.folay(&["rm", "A"]);
    assert_eq!(p.read("A"), "corp 2");
    p.folay(&["push"]);
    assert!(!w.checkout(&w.url("mine"), "c").exists("A"));
}

#[test]
fn a_push_racing_the_lower_layer_never_gives_it_the_personal_config() {
    let personal = "[env]\nPERSONAL = \"personal\"\n";
    let base = "[env]\nA = \"a\"\nB = \"b\"\nC = \"c\"\nD = \"d\"\n";
    let (w, p) = two(&[("folay.toml", base)], &[("folay.toml", personal)]);
    p.folay(&["config", "--to", "corp", "env.A", "mine"]);
    let other = w.checkout(&w.url("corp"), "other");
    other.write("folay.toml", &base.replace("\"d\"", "\"theirs\""));
    other.publish("update D");
    p.folay(&["push"]);
    p.folay(&["push"]);
    assert_eq!(p.read("folay.toml"), personal);
    assert_eq!(w.checkout(&w.url("mine"), "my-copy").read("folay.toml"), personal);
    other.git(&["pull", "-q"]);
    assert_eq!(other.read("folay.toml"), base.replace("\"d\"", "\"theirs\"").replace("\"a\"", "\"mine\""));
}

#[cfg(unix)]
#[test]
fn a_refused_local_link_does_not_enter_the_index_during_pull() {
    let w = World::new();
    let p = w.project("app");
    p.folay(&["clone", &w.remote("mine", &[("note", "base")])]);
    std::fs::remove_file(p.path().join("note")).unwrap();
    std::os::unix::fs::symlink("../outside", p.path().join("note")).unwrap();
    elsewhere(&w, "mine", &[("note", "new")]);
    assert!(p.folay_fails(&["pull"]).contains("outside"));
    assert!(p.folay_fails(&["push"]).contains("outside"));
    assert_eq!(std::fs::read_link(p.path().join("note")).unwrap().to_str(), Some("../outside"));
    let other = w.checkout(&w.url("mine"), "verify");
    assert_eq!(other.git(&["ls-files"]), "note");
    assert_eq!(other.read("note"), "new");
    assert_eq!(p.git(&["--git-dir=.git/folay/layers/mine", "--work-tree=.", "diff", "--cached", "--name-only"]), "");
}

#[cfg(unix)]
#[test]
fn an_edit_below_a_refused_directory_link_survives_its_repair() {
    let w = World::new();
    let p = w.project("app");
    let base = "one\ntwo\nthree\nfour\nfive\n";
    let url = w.remote("mine", &[("docs/a", base)]);
    p.folay(&["clone", &url]);
    p.write("docs/a", &base.replace("five", "local"));
    let other = w.checkout(&url, "other");
    other.git(&["rm", "-r", "docs"]);
    std::os::unix::fs::symlink("../outside", other.path().join("docs")).unwrap();
    other.publish("replace docs");
    assert!(p.folay_fails(&["pull"]).contains("docs"));
    assert_eq!(p.read("docs/a"), base.replace("five", "local"));
    assert!(!p.exists("docs~Updated upstream"));
    other.git(&["rm", "docs"]);
    other.write("docs/a", &base.replace("one", "remote"));
    other.publish("restore docs");
    p.folay(&["pull"]);
    p.folay(&["push"]);
    other.git(&["pull", "-q"]);
    let expected = base.replace("five", "local").replace("one", "remote");
    assert_eq!(p.read("docs/a"), expected);
    assert_eq!(other.read("docs/a"), expected);
    assert_eq!(other.git(&["ls-files"]), "docs/a");
}

#[test]
fn an_edit_moves_from_one_repository_to_the_other() {
    let (w, p) = two(&[("A", "corp")], &[("M", "m")]);
    p.write("A", "tweak");
    p.folay(&["pull"]);
    assert_eq!(p.read("A"), "tweak");
    p.folay(&["push"]);
    assert_eq!(w.checkout(&w.url("mine"), "m").read("A"), "tweak");
    let c = w.checkout(&w.url("corp"), "c");
    assert_eq!((c.read("A").as_str(), c.git(&["rev-list", "--count", "HEAD"]).as_str()), ("corp", "1"));
}

#[test]
fn a_file_that_was_already_there_is_kept() {
    let w = World::new();
    let p = w.project("app");
    p.write("CLAUDE.md", "here");
    p.folay(&["clone", &w.remote("mine", &[("CLAUDE.md", "layer"), ("B", "1")])]);
    assert_eq!((p.read("CLAUDE.md").as_str(), p.read("B").as_str()), ("here", "1"));
    assert_eq!(p.status().of("CLAUDE.md", "marks"), json!(["edited"]));
}

#[test]
fn a_file_that_comes_later_does_not_replace_yours() {
    let (w, p) = two(&[("C", "1")], &[("A", "mine")]);
    p.write("own", "the project's");
    elsewhere(&w, "corp", &[("A", "corp"), ("own", "corp"), ("new", "corp"), ("main.rs", "corp")]);
    p.folay(&["pull"]);
    assert_eq!(
        (p.read("A").as_str(), p.read("own").as_str(), p.read("new").as_str()),
        ("mine", "the project's", "corp")
    );
    assert_eq!(p.read("main.rs"), "fn main() {}\n");
    assert_eq!(p.status().0["left"], json!(["main.rs"]));
    assert_eq!(p.git(&["status", "--porcelain"]), "");
}

#[test]
fn an_edit_that_is_not_committed_survives_a_pull() {
    let w = World::new();
    let p = w.project("app");
    p.folay(&["clone", &w.remote("mine", &[("A", "1\n2\n3\n4\n5\n")])]);
    p.write("A", "1\n2\n3\n4\nfive\n");
    p.write("N", "new");
    p.folay(&["add", "N"]);
    elsewhere(&w, "mine", &[("A", "one\n2\n3\n4\n5\n")]);
    p.folay(&["pull"]);
    assert_eq!((p.read("A").as_str(), p.read("N").as_str()), ("one\n2\n3\n4\nfive\n", "new"));
    assert_eq!((p.status().of("A", "marks"), p.status().of("N", "marks")), (json!(["edited"]), json!(["edited"])));
    p.folay(&["push"]);
    let c = w.checkout(&w.url("mine"), "c");
    assert_eq!((c.read("A").as_str(), c.read("N").as_str()), ("one\n2\n3\n4\nfive\n", "new"));
}

#[test]
fn clean_is_not_a_deletion() {
    let w = World::new();
    let p = w.project("app");
    p.folay(&["clone", &w.remote("mine", &[("A", "1\n"), ("B", "1")])]);
    p.write("B", "edit");
    p.folay(&["status"]);
    p.git(&["clean", "-fdxq"]);
    elsewhere(&w, "mine", &[("A", "1\n2\n")]);
    p.folay(&["pull"]);
    assert_eq!((p.read("A").as_str(), p.read("B").as_str()), ("1\n2\n", "edit"));
    p.git(&["clean", "-fdxq"]);
    p.folay(&["push"]);
    let c = w.checkout(&w.url("mine"), "c");
    assert_eq!((c.read("A").as_str(), c.read("B").as_str()), ("1\n2\n", "edit"));
}

#[test]
fn a_clash_is_marked_in_the_file() {
    let w = World::new();
    let p = w.project("app");
    p.folay(&["clone", &w.remote("mine", &[("A", "1\n")])]);
    p.write("A", "eins\n");
    elsewhere(&w, "mine", &[("A", "one\n")]);
    assert!(p.folay_fails(&["pull"]).contains('A'));
    assert!(p.read("A").contains("<<<<<<<") && p.read("A").contains("eins") && p.read("A").contains("one"));
    p.write("A", "both\n");
    p.git(&["--git-dir=.git/folay/layers/mine", "--work-tree=.", "add", "-f", "A"]);
    p.folay(&["push"]);
    assert_eq!(w.checkout(&w.url("mine"), "c").read("A"), "both\n");
    assert_eq!(p.status().of("A", "marks"), json!([]));
}

#[test]
fn staging_an_edit_does_not_lose_it() {
    let w = World::new();
    let p = w.project("app");
    p.folay(&["clone", &w.remote("mine", &[("A", "1"), ("B", "1")])]);
    p.write("A", "2");
    p.write("B", "2");
    let git = |args: &[&str]| p.git(&[&["--git-dir=.git/folay/layers/mine", "--work-tree=."], args].concat());
    git(&["add", "-f", "A"]);
    p.folay(&["status"]);
    git(&["reset", "-q"]);
    p.folay(&["pull"]);
    assert_eq!(p.read("A"), "2");
    git(&["add", "-f", "A"]);
    p.folay(&["push"]);
    let c = w.checkout(&w.url("mine"), "c");
    assert_eq!((c.read("A").as_str(), c.read("B").as_str(), p.read("B").as_str()), ("2", "1", "2"));
    assert_eq!(p.status().of("B", "marks"), json!(["edited"]));
}

#[test]
fn a_branch_that_tracks_the_path_keeps_its_file() {
    let w = World::new();
    let p = w.project("app");
    p.folay(&["clone", &w.remote("mine", &[("A", "1")])]);
    p.write("A", "edit");
    p.folay(&["status"]);
    p.git(&["switch", "-qc", "theirs"]);
    p.write("A", "project");
    p.git(&["add", "-f", "A"]);
    p.git(&["commit", "-qm", "A"]);
    elsewhere(&w, "mine", &[("A", "newer")]);
    p.folay(&["pull"]);
    assert_eq!((p.read("A").as_str(), p.git(&["status", "--porcelain"]).as_str()), ("project", ""));
    p.folay(&["push"]);
    assert_eq!((p.read("A").as_str(), p.git(&["status", "--porcelain"]).as_str()), ("project", ""));
}

#[cfg(unix)]
#[test]
fn links_and_modes_are_kept() {
    let w = World::new();
    let url = w.remote("mine", &[("run", "1")]);
    let c = w.checkout(&url, "c");
    std::os::unix::fs::symlink("run", c.path().join("link")).unwrap();
    std::fs::set_permissions(c.path().join("run"), std::os::unix::fs::PermissionsExt::from_mode(0o755)).unwrap();
    c.publish("2");
    let p = w.project("app");
    p.folay(&["clone", &url]);
    assert_eq!(std::fs::read_link(p.path().join("link")).unwrap().to_str(), Some("run"));
    assert_eq!((p.status().of("run", "marks"), p.status().of("link", "marks")), (json!([]), json!([])));
    p.write("run", "2");
    p.folay(&["push"]);
    assert!(w.checkout(&url, "after").git(&["ls-files", "-s", "run"]).starts_with("100755"));
}
