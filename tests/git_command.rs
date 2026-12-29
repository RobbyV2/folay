use serde_json::json;

use crate::world::World;

#[test]
fn sync_stages_and_merges_without_downloading_other_folders() {
    let w = World::new();
    let url = w.remote("mine", &[("app/A", "1\n2\n3\n4\n5\n"), ("other/B", "outside")]);
    let p = w.project("app");
    p.folay(&["clone", &url, "--dir", "app"]);
    p.write("A", "one\n2\n3\n4\n5\n");
    p.folay(&["sync"]);
    let peer = w.checkout(&url, "peer");
    assert_eq!(peer.read("app/A"), p.read("A"));
    peer.write("app/A", "one\n2\n3\n4\nfive\n");
    peer.publish("last line");
    p.write("A", "first\n2\n3\n4\n5\n");
    p.folay(&["sync"]);
    peer.git(&["pull", "-q"]);
    assert_eq!(peer.read("app/A"), "first\n2\n3\n4\nfive\n");
    assert_eq!(peer.read("other/B"), "outside");
    let outside = peer.git(&["rev-parse", "HEAD:other/B"]);
    let layer = p.at(".git/folay/layers/mine");
    let objects = layer.git(&["rev-list", "--objects", "--no-object-names", "--missing=print", "HEAD"]);
    assert!(objects.contains(&format!("?{outside}")), "{objects}");
}

#[test]
fn a_pull_preview_uses_the_layers_object_format() {
    let w = World::new();
    let remote = w.folder("mine.git", &[]);
    if remote.git(&["--version"]).contains(" 2.27.") {
        return;
    }
    remote.git(&["init", "-q", "--bare", "--object-format=sha256"]);
    let url = w.url("mine");
    let peer = w.checkout(&url, "peer");
    peer.write("A", "before");
    peer.publish("first");
    let p = w.project("app");
    p.folay(&["clone", &url]);
    peer.write("A", "after");
    peer.publish("update");
    let preview = p.folay(&["--dry-run", "pull"]);
    assert!(preview.contains("newer versions of A"), "{preview}");
    assert_eq!(p.read("A"), "before");
}

#[test]
fn one_edit_is_staged_and_pushed_alone() {
    for place in ["inplace", "copy"] {
        let w = World::new();
        let url = w.remote("mine", &[("A", "1"), ("B", "1")]);
        let p = w.project("app");
        p.folay(&["clone", &url, "--place", place]);
        p.write("A", "2");
        p.write("B", "2");
        assert_eq!(p.folay(&["git", "status", "-s"]), "M A\n M B", "{place}");
        p.folay(&["git", "add", "A"]);
        p.folay(&["push"]);
        let c = w.checkout(&url, "c");
        assert_eq!((c.read("A").as_str(), c.read("B").as_str(), p.read("B").as_str()), ("2", "1", "2"), "{place}");
        assert_eq!(p.status().of("B", "marks"), json!(["edited"]), "{place}");
    }
}

#[test]
fn an_edit_can_be_discarded_and_committed_with_git() {
    let w = World::new();
    let url = w.remote("mine", &[("d/A", "1"), ("d/B", "1")]);
    let p = w.project("app");
    p.folay(&["clone", &url]);
    p.write("d/A", "2");
    p.write("d/B", "2");
    p.at("d").folay(&["git", "checkout", "--", "A"]);
    assert_eq!((p.read("d/A").as_str(), p.status().of("d/A", "marks")), ("1", json!([])));
    p.at("d").folay(&["git", "commit", "-qm", "by hand", "B"]);
    p.folay(&["push"]);
    let c = w.checkout(&url, "c");
    assert_eq!((c.git(&["log", "-1", "--format=%s"]).as_str(), c.read("d/B").as_str()), ("by hand", "2"));
}

#[test]
fn a_layer_can_be_named_and_the_exit_code_is_gits() {
    let w = World::new();
    let p = w.project("app");
    p.folay(&["clone", &w.remote("mine", &[("A", "1")])]);
    p.folay(&["clone", &w.remote("corp", &[("me/app/C", "1")]), "--dir", "me/app"]);
    p.folay(&["clone", w.folder("plain", &[]).path().to_str().unwrap()]);
    assert_eq!(p.folay(&["git", "-l", "corp", "rev-parse", "--show-prefix"]), "me/app/");
    p.folay(&["git", "diff", "--quiet"]);
    p.write("A", "2");
    p.folay_fails(&["git", "diff", "--quiet"]);
    assert!(p.folay_fails(&["git", "-l", "plain", "status"]).contains("is not a git repository"));
}

#[test]
fn a_clash_is_resolved_with_it() {
    let w = World::new();
    let url = w.remote("mine", &[("A", "1\n")]);
    let p = w.project("app");
    p.folay(&["clone", &url]);
    let c = w.checkout(&url, "c");
    c.write("A", "one\n");
    c.publish("one");
    p.write("A", "eins\n");
    p.folay_fails(&["pull"]);
    p.write("A", "both\n");
    p.folay(&["git", "add", "A"]);
    p.folay(&["push"]);
    c.git(&["pull", "-q"]);
    assert_eq!(c.read("A"), "both\n");
}

#[cfg(unix)]
#[test]
fn an_autostash_clash_with_an_outside_link_leaves_the_edit_visible() {
    let w = World::new();
    let url = w.remote("mine", &[("A", "base")]);
    let p = w.project("app");
    p.folay(&["clone", &url]);
    p.write("A", "mine");
    let other = w.checkout(&url, "other");
    other.git(&["rm", "A"]);
    std::os::unix::fs::symlink("../outside", other.path().join("A")).unwrap();
    other.publish("replace A");
    assert!(p.folay_fails(&["git", "pull", "--autostash"]).contains("outside"));
    assert_eq!(p.read("A"), "mine");
    assert!(!p.exists("A~Stashed changes"));
    assert!(p.folay_fails(&["push"]).contains('A'));
    assert_eq!(p.read("A"), "mine");
}
