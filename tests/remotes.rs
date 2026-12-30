use serde_json::json;

use crate::world::{Dir, World};

const KINDS: [&str; 4] = ["checkout", "clone", "copy", "inplace"];
const TEXT: &str = "1\n2\n3\n4\n5\n";

/// Two remotes with the same history, `a` and `b`, and devices that have `a` as the source and `b` beside it.
fn devices(kind: &str, layer: &str, remote: &str, names: &[&str]) -> (World, Vec<Dir>) {
    let w = World::new();
    let dir = folder(kind);
    let a = w.remote("a", &[(&format!("{dir}A"), TEXT), (&format!("{dir}B"), TEXT)]);
    copy(&w, "a", "b");
    let settings = format!("{layer}{}{remote}", beside(&w, "b"));
    let devices = names.iter().map(|name| device(&w, kind, name, &a, &settings)).collect();
    (w, devices)
}

fn folder(kind: &str) -> &'static str {
    if kind == "inplace" { "" } else { "app/" }
}

fn beside(w: &World, name: &str) -> String {
    format!("[layer.mine.remotes.{name}]\nfrom = '{}'\n", w.url(name))
}

fn device(w: &World, kind: &str, name: &str, url: &str, settings: &str) -> Dir {
    let p = w.project(&format!("{name}/app"));
    let from = match kind {
        "checkout" => w.checkout(url, &format!("{name}/overlays")).path().display().to_string(),
        _ => url.to_owned(),
    };
    let mut layer = format!("stack = ['mine']\n[layer.mine]\nfrom = '{from}'\naccept = 'auto'\n");
    if kind != "inplace" {
        layer += "dir = 'app'\n";
    }
    if kind == "copy" {
        layer += "place = 'copy'\n";
    }
    p.local(&(layer + settings));
    p.folay(&["pull"]);
    p
}

fn copy(w: &World, from: &str, to: &str) {
    let to = w.folder(&format!("{to}.git"), &[]);
    to.git(&["clone", "-q", "--bare", &w.url(from), "."]);
}

fn bare(w: &World, name: &str) -> Dir {
    w.folder(&format!("{name}.git"), &[])
}

fn tip(w: &World, name: &str) -> String {
    bare(w, name).git(&["rev-parse", "main"])
}

fn text(w: &World, name: &str, kind: &str, path: &str) -> String {
    bare(w, name).git(&["show", &format!("main:{}{path}", folder(kind))])
}

/// Does something while a remote is gone.
fn without<T>(w: &World, name: &str, work: impl FnOnce() -> T) -> T {
    let (there, gone) = (w.path(&format!("{name}.git")), w.path(&format!("{name}.gone")));
    std::fs::rename(&there, &gone).unwrap();
    let result = work();
    std::fs::rename(gone, there).unwrap();
    result
}

fn change(device: &Dir, path: &str, line: &str, to: &str) {
    device.write(path, &device.read(path).replace(&format!("{line}\n"), &format!("{to}\n")));
}

fn head(device: &Dir) -> String {
    device.folay(&["git", "rev-parse", "HEAD"])
}

#[test]
fn every_remote_gets_an_edit_and_brings_news() {
    for kind in KINDS {
        let (w, d) = devices(kind, "", "", &["one"]);
        change(&d[0], "A", "1", "one");
        let said = d[0].folay(&["push"]);
        assert!(said.contains("mine: sent\n") && said.contains("mine: sent to b"), "{kind} {said}");
        assert_eq!((tip(&w, "a"), text(&w, "b", kind, "A")), (tip(&w, "b"), "one\n2\n3\n4\n5".into()), "{kind}");

        let other = w.checkout(&w.url("b"), "other");
        other.write(&format!("{}B", folder(kind)), "from b\n");
        other.publish("from b");
        d[0].folay(&["sync"]);
        assert_eq!((d[0].read("B").as_str(), tip(&w, "a")), ("from b\n", tip(&w, "b")), "{kind}");
        assert_eq!(bare(&w, "a").git(&["rev-list", "--merges", "main"]), "", "{kind}");
    }
}

#[test]
fn a_remote_that_is_down_stops_nothing_and_catches_up() {
    for kind in KINDS {
        for (down, up, whom) in [("a", "b", "mine"), ("b", "a", "mine, push to b")] {
            let (w, d) = devices(kind, "", "", &["one", "two"]);
            without(&w, down, || {
                change(&d[0], "A", "1", "one");
                let error = d[0].folay_fails(&["push"]);
                assert!(error.contains(whom), "{kind} {down} {error}");
                assert_eq!(text(&w, up, kind, "A"), "one\n2\n3\n4\n5", "{kind} {down}");
                assert_eq!(d[0].status().of("A", "marks"), json!([]), "{kind} {down}");
                d[1].folay_fails(&["pull"]);
                assert!(d[1].read("A").starts_with("one"), "{kind} {down}");
            });
            // Whoever comes first brings it up to date.
            d[1].folay(&["push"]);
            assert_eq!(tip(&w, "a"), tip(&w, "b"), "{kind} {down}");
            d[0].folay(&["sync"]);
            assert_eq!(d[0].folay(&["git", "status", "--porcelain"]), "", "{kind} {down}");
        }
    }
}

#[test]
fn an_edit_that_no_remote_took_stays_one() {
    for kind in KINDS {
        let (w, d) = devices(kind, "", "", &["one"]);
        let before = head(&d[0]);
        without(&w, "a", || {
            without(&w, "b", || {
                d[0].write("A", "offline\n");
                d[0].folay_fails(&["push"]);
                assert_eq!(d[0].status().of("A", "marks"), json!(["edited"]), "{kind}");
                assert_eq!(head(&d[0]), before, "{kind}");
            });
        });
        d[0].folay(&["push"]);
        assert_eq!((text(&w, "a", kind, "A").as_str(), tip(&w, "a")), ("offline", tip(&w, "b")), "{kind}");
    }
}

/// Leaves both remotes with commits of their own, each from another device.
fn diverge(w: &World, d: &[Dir], first: impl Fn(&Dir), second: impl Fn(&Dir)) {
    first(&d[0]);
    without(w, "b", || d[0].folay_fails(&["push"]));
    second(&d[1]);
    without(w, "a", || d[1].folay_fails(&["push"]));
}

#[test]
fn every_device_makes_the_same_merge_of_two_remotes() {
    for kind in KINDS {
        for conflict in ["merge", "rebase", "mine", "theirs"] {
            let (w, d) = devices(kind, &format!("conflict = '{conflict}'\n"), "", &["one", "two"]);
            diverge(&w, &d, |d| change(d, "A", "1", "one"), |d| change(d, "A", "5", "five"));
            for device in &d {
                device.folay(&["pull"]);
                assert_eq!(device.read("A"), "one\n2\n3\n4\nfive\n", "{kind} {conflict}");
            }
            assert_eq!(head(&d[0]), head(&d[1]), "{kind} {conflict}");
            d[0].folay(&["push"]);
            assert_eq!((tip(&w, "a"), tip(&w, "b")), (head(&d[0]), head(&d[0])), "{kind} {conflict}");
            let count = || bare(&w, "a").git(&["rev-list", "--count", "main"]);
            let before = count();
            for device in d.iter().chain(&d) {
                device.folay(&["sync"]);
            }
            assert_eq!(count(), before, "{kind} {conflict}");
        }
    }
}

#[test]
fn a_clash_of_two_remotes_holds_back_its_file_only() {
    for kind in KINDS {
        let (w, d) = devices(kind, "", "", &["one", "two"]);
        let first = |d: &Dir| {
            change(d, "A", "1", "from one");
            change(d, "B", "1", "more from one");
        };
        diverge(&w, &d, first, |d| change(d, "A", "1", "from two"));
        assert!(d[0].folay_fails(&["sync"]).contains("changed here and in mine"), "{kind}");
        assert_eq!(tip(&w, "a"), tip(&w, "b"), "{kind}");
        d[1].folay(&["sync"]);
        assert!(d[1].read("B").starts_with("more from one"), "{kind}");
        // Both texts are still there, one of them as an edit that waits.
        assert_eq!(d[0].status().of("A", "marks"), json!(["edited", "clash"]), "{kind}");
        let mut both = [d[0].read("A"), d[1].read("A")];
        both.sort();
        assert_eq!(both, ["from one\n2\n3\n4\n5\n", "from two\n2\n3\n4\n5\n"], "{kind}");

        d[0].folay_fails(&["pull"]);
        assert!(d[0].read("A").contains("<<<<<<<"), "{kind}");
        d[0].write("A", "from both\n");
        d[0].folay(&["push"]);
        d[1].folay(&["sync"]);
        assert_eq!((d[1].read("A").as_str(), tip(&w, "a")), ("from both\n", tip(&w, "b")), "{kind}");
        assert_eq!(d[0].status().0["problems"], json!({}), "{kind}");
    }
}

#[test]
fn a_file_and_a_folder_of_one_name_on_two_remotes_hold_back_nothing_else() {
    for kind in KINDS {
        for (first, second) in [("N", "N/part"), ("N/part", "N")] {
            let case = format!("{kind} {first}");
            let (w, d) = devices(kind, "", "[paths]\nN = true\n'N/' = true\n", &["one", "two"]);
            let write = |name: &'static str| {
                move |d: &Dir| {
                    d.write(name, name);
                    d.write(&format!("B{}", name.len()), name);
                    d.folay(&["add", &format!("B{}", name.len())]);
                }
            };
            diverge(&w, &d, write(first), write(second));
            assert!(d[0].folay_fails(&["sync"]).contains("It waits"), "{case}");
            d[1].folay(&["sync"]);
            assert_eq!(tip(&w, "a"), tip(&w, "b"), "{case}");
            for device in &d {
                assert_eq!((device.read("B1").as_str(), device.read("B6").as_str()), ("N", "N/part"), "{case}");
            }
            assert_eq!((d[0].read("N"), text(&w, "a", kind, "N/part")), ("N".into(), "N/part".into()), "{case}");
            assert_eq!(d[0].status().of("N", "marks"), json!(["edited", "clash"]), "{case}");

            d[0].folay(&["config", "--to", "local", "paths.N.conflict", "mine"]);
            d[0].folay(&["push"]);
            d[1].folay(&["sync"]);
            assert_eq!((d[1].read("N").as_str(), tip(&w, "a")), ("N", tip(&w, "b")), "{case}");
        }
    }
}

#[test]
fn a_rule_decides_between_two_remotes() {
    for kind in KINDS {
        for conflict in ["mine", "theirs"] {
            let (w, d) = devices(kind, &format!("conflict = '{conflict}'\n"), "", &["one", "two"]);
            diverge(&w, &d, |d| change(d, "A", "1", "from one"), |d| change(d, "A", "1", "from two"));
            for device in [&d[0], &d[1], &d[0]] {
                device.folay(&["sync"]);
            }
            assert_eq!((d[0].read("A"), tip(&w, "a")), (d[1].read("A"), tip(&w, "b")), "{kind} {conflict}");
            assert!(!d[0].read("A").contains("<<<"), "{kind} {conflict}");
        }
    }
}

#[test]
fn settings_that_two_remotes_changed_go_together_and_wait_for_a_review() {
    for kind in KINDS {
        let (w, d) = devices(kind, "", "", &["one", "two"]);
        let config = |key: &'static str, value: &'static str| move |d: &Dir| drop(d.folay(&["config", key, value]));
        diverge(&w, &d, config("paths.\"docs/\"", "true"), config("paths.\"notes/\"", "true"));
        for device in [&d[0], &d[1]] {
            device.folay(&["sync"]);
            let text = device.read("folay.toml");
            assert!(text.contains("docs/") && text.contains("notes/") && !text.contains("<<<"), "{kind} {text}");
        }
        // What does not go together is nobody's edit, and an edit would be in effect at once.
        for device in &d {
            device
                .write(".git/folay/config.toml", &device.read(".git/folay/config.toml").replace("accept", "# accept"));
        }
        diverge(&w, &d, config("env.MODE", "one"), config("env.MODE", "two"));
        let third = d[0].folay_fails(&["sync"]);
        assert!(third.contains("settings that do not go together"), "{kind} {third}");
        let own = d[0].folay(&["config", "env.MODE"]);
        assert_eq!(own, "one", "{kind}");
        assert_eq!(tip(&w, "a"), tip(&w, "b"), "{kind}");
        assert!(d[0].exists(".git/folay/set-aside/mine/folay.toml"), "{kind}");
    }
}

#[test]
fn a_rebase_leaves_the_commits_that_a_remote_has() {
    let (w, d) = devices("checkout", "conflict = 'rebase'\n", "", &["one", "two"]);
    let c = w.folder("one/overlays", &[]);
    diverge(&w, &d, |d| change(d, "A", "1", "one"), |d| change(d, "A", "5", "five"));
    let sent = tip(&w, "a");
    c.write("app/N", "by hand\n");
    c.git(&["add", "app/N"]);
    c.git(&["commit", "-qm", "by hand"]);
    d[0].folay(&["sync"]);
    assert_eq!(tip(&w, "a"), tip(&w, "b"));
    c.git(&["merge-base", "--is-ancestor", &sent, "HEAD"]);
    assert_eq!(text(&w, "b", "checkout", "N"), "by hand");
}

#[test]
fn a_merge_that_somebody_made_by_hand_is_not_left_behind() {
    let (w, d) = devices("checkout", "", "", &["one", "two"]);
    let c = w.folder("one/overlays", &[]);
    diverge(&w, &d, |d| change(d, "A", "1", "one"), |d| change(d, "A", "5", "five"));
    // Folay would come to a merge of its own here, without what the user put into this one.
    c.git(&["fetch", "-q", &w.url("b"), "main"]);
    c.git(&["merge", "-q", "--no-commit", "FETCH_HEAD"]);
    c.write("app/note", "added in the merge\n");
    c.git(&["add", "app/note"]);
    c.git(&["commit", "-qm", "by hand"]);
    let made = c.git(&["rev-parse", "HEAD"]);
    // The other remote goes on in the meantime.
    d[1].write("B", "from two\n");
    without(&w, "a", || d[1].folay_fails(&["push"]));
    d[0].folay(&["sync"]);
    assert_eq!(tip(&w, "a"), tip(&w, "b"));
    assert_eq!(text(&w, "b", "checkout", "note"), "added in the merge");
    c.git(&["merge-base", "--is-ancestor", &made, "HEAD"]);
    d[1].folay(&["sync"]);
    assert_eq!((d[1].read("note").as_str(), d[0].read("B").as_str()), ("added in the merge\n", "from two\n"));
}

#[test]
fn what_the_user_adds_to_a_merge_of_folay_is_not_left_behind() {
    let (w, d) = devices("checkout", "", "", &["one", "two"]);
    let c = w.folder("one/overlays", &[]);
    diverge(&w, &d, |d| change(d, "A", "1", "one"), |d| change(d, "A", "5", "five"));
    d[0].folay(&["pull"]);
    c.write("app/note", "amended\n");
    c.git(&["add", "."]);
    c.git(&["commit", "-q", "--amend", "--no-edit"]);
    for _ in 0..2 {
        d[0].folay(&["sync"]);
    }
    assert_eq!((c.read("app/note").as_str(), text(&w, "b", "checkout", "note").as_str()), ("amended\n", "amended"));
    assert_eq!(tip(&w, "a"), tip(&w, "b"));
}

#[test]
fn a_text_about_marks_is_not_a_file_with_marks() {
    let example = |line: &str| format!("<<<<<<< HEAD\none\n=======\ntwo\n>>>>>>> topic\n1\n2\n{line}\n4\n5\n");
    let (w, d) = devices("checkout", "", "", &["one", "two"]);
    let c = w.folder("one/overlays", &[("app/doc", &example("3"))]);
    c.publish("a text about git");
    for device in [&d[0], &d[1]] {
        device.folay(&["sync"]);
    }
    let commit = |c: &Dir, doc: &str, b: &str| {
        c.write("app/doc", doc);
        c.write("app/B", b);
        c.git(&["commit", "-qam", b]);
    };
    commit(&c, &example("3").replace("5\n", "five\n"), "here\n");
    commit(&w.folder("two/overlays", &[]), &example("3").replace("two\n", "second\n"), "there\n");
    d[1].folay(&["push"]);
    // Both remotes have the commit that clashes, and the merge with the first of them is what the user works on.
    let error = d[0].folay_fails(&["pull"]);
    assert_eq!(error.matches("changed on both sides").count(), 1, "{error}");
    assert!(c.read("app/B").contains("<<<<<<< HEAD\nhere"));
    d[0].folay(&["git", "add", ":/app/B"]);
    let error = d[0].folay_fails(&["push"]);
    assert!(error.contains("app/B still has the marks of a clash"), "{error} {}", c.read("app/B"));
    c.write("app/B", "both\n");
    d[0].folay(&["git", "add", ":/app/B"]);
    d[0].folay(&["push"]);
    assert_eq!((text(&w, "b", "checkout", "B").as_str(), tip(&w, "a")), ("both", tip(&w, "b")));
    assert!(text(&w, "a", "checkout", "doc").ends_with("five"));
}

#[test]
fn a_clash_in_a_layer_that_gets_no_edits_waits_for_a_person() {
    let w = World::new();
    let a = w.remote("a", &[("A", TEXT), ("B", TEXT)]);
    copy(&w, "a", "b");
    let p = w.project("app");
    let mine = w.folder("mine", &[("mine", "1")]);
    p.local(&format!(
        "stack = ['team', 'mine']\n[layer.mine]\nfrom = '{}'\n[layer.team]\nfrom = '{a}'\nplace = 'copy'\n\
         [layer.team.remotes.b]\nfrom = '{}'\n",
        mine.path().display(),
        w.url("b")
    ));
    p.folay(&["pull"]);
    for name in ["a", "b"] {
        let c = w.checkout(&w.url(name), &format!("{name}-work"));
        c.write("A", &TEXT.replace('1', name));
        c.write(&format!("from-{name}"), name);
        c.publish(name);
    }
    assert!(p.folay_fails(&["sync"]).contains("Merge them with: folay pull team"));
    assert_eq!((p.read("A"), p.read("from-a").as_str()), (TEXT.replace('1', "a"), "a"));
    assert!(!p.exists(".git/folay/saved"));
    let error = p.folay_fails(&["pull", "team"]);
    assert!(error.contains("team, then mark it with: folay git -l team add :/A"), "{error}");
    // The project's file is another one, and an edit there goes to the other layer.
    p.folay(&["git", "-l", "team", "add", ":/A"]);
    assert!(p.folay_fails(&["push", "team"]).contains("A still has the marks of a clash"));
    assert!(!text(&w, "a", "inplace", "A").contains("<<<") && !text(&w, "b", "inplace", "A").contains("<<<"));
    p.at(".git/folay/layers/team").write("A", "both\n");
    p.folay(&["git", "-l", "team", "add", ":/A"]);
    p.folay(&["push", "team"]);
    assert_eq!((p.read("A").as_str(), p.read("from-b").as_str(), tip(&w, "a")), ("both\n", "b", tip(&w, "b")));
    assert_eq!(mine.path().read_dir().unwrap().count(), 1);
}

#[test]
fn a_submodule_that_two_remotes_changed_waits_for_a_person() {
    let (w, d) = devices("checkout", "", "", &["one", "two"]);
    let modules = ["first", "second"].map(|name| w.remote(name, &[("file", name)]));
    for ((name, url), to) in ["one", "two"].iter().zip(&modules).zip(["a", "b"]) {
        let repo = w.folder(&format!("{name}/overlays"), &[]);
        repo.git(&["submodule", "--quiet", "add", url, "app/module"]);
        repo.git(&["commit", "-qm", name]);
        repo.git(&["push", "-q", &w.url(to), "main"]);
    }
    let error = d[0].folay_fails(&["sync"]);
    assert!(error.contains("commits on both sides changed"), "{error}");
}

#[test]
fn a_clash_outside_the_layers_folder_waits_for_a_person() {
    let (w, d) = devices("checkout", "", "", &["one", "two"]);
    let c = w.folder("one/overlays", &[]);
    for (name, to) in [("one", "a"), ("two", "b")] {
        let repo = w.folder(&format!("{name}/overlays"), &[("other/x", name)]);
        repo.git(&["add", "."]);
        repo.git(&["commit", "-qm", name]);
        repo.git(&["push", "-q", &w.url(to), "main"]);
    }
    assert!(d[0].folay_fails(&["sync"]).contains("changed other/x"));
    assert!(d[0].folay(&["status"]).contains("b: diverged, 1 commit ahead and 1 behind"));
    // The remote that it can agree with gets edits all the same.
    d[0].write("A", "edit\n");
    d[0].folay_fails(&["sync"]);
    assert_eq!(text(&w, "a", "checkout", "A"), "edit");
    d[0].folay_fails(&["pull"]);
    c.write("other/x", "decided");
    c.git(&["commit", "-qam", "both"]);
    d[0].folay(&["sync"]);
    assert_eq!((tip(&w, "a"), bare(&w, "b").git(&["show", "main:other/x"]).as_str()), (tip(&w, "b"), "decided"));
}

#[test]
fn a_commit_that_only_a_written_remote_has_stays() {
    for kind in KINDS {
        let (w, d) = devices(kind, "", "pull = false\n", &["one", "two"]);
        d[0].write("A", "one\n");
        without(&w, "a", || d[0].folay_fails(&["push"]));
        d[1].write("B", "two\n");
        without(&w, "b", || d[1].folay_fails(&["push"]));
        d[0].folay(&["sync"]);
        assert_eq!((d[0].read("A").as_str(), d[0].read("B").as_str()), ("one\n", "two\n"), "{kind}");
        assert_eq!((tip(&w, "a"), text(&w, "a", kind, "A").as_str()), (tip(&w, "b"), "one"), "{kind}");
    }
}

#[test]
fn an_empty_remote_that_comes_later_gets_the_whole_history() {
    for kind in KINDS {
        let w = World::new();
        let dir = folder(kind);
        let a = w.remote("a", &[(&format!("{dir}A"), TEXT), ("elsewhere/B", "other")]);
        w.remote("b", &[]);
        let p = device(&w, kind, "one", &a, "");
        p.folay(&["config", "--to", "local", "layer.mine.remotes.b.from", &w.url("b")]);
        assert!(p.folay(&["status"]).contains("b: no commits known yet"), "{kind}");
        assert!(p.folay(&["--dry-run", "push"]).contains("b would get the whole history"), "{kind}");
        p.folay(&["push"]);
        assert_eq!(tip(&w, "a"), tip(&w, "b"), "{kind}");
        // A clone without the other folders still sends them.
        assert_eq!(bare(&w, "b").git(&["show", "main:elsewhere/B"]), "other", "{kind}");
        bare(&w, "b").git(&["fsck", "--full", "--strict"]);
        assert!(p.folay(&["status"]).contains("b: equal"), "{kind}");
    }
}

#[test]
fn a_branch_can_have_another_name_there() {
    for kind in KINDS {
        let (w, d) = devices(kind, "", "ref = 'backup'\n", &["one"]);
        d[0].folay(&["push"]);
        d[0].write("A", "new\n");
        d[0].folay(&["push"]);
        let b = bare(&w, "b");
        assert_eq!(b.git(&["rev-parse", "backup"]), tip(&w, "a"), "{kind}");
        assert_ne!(tip(&w, "b"), tip(&w, "a"), "{kind}");
    }
}

#[test]
fn a_history_of_its_own_is_left_alone_until_somebody_joins_it() {
    for kind in ["checkout", "clone"] {
        let w = World::new();
        let a = w.remote("a", &[("app/A", TEXT)]);
        w.remote("b", &[("README", "another repository")]);
        let before = tip(&w, "b");
        let p = w.project("app");
        let from = if kind == "checkout" { w.checkout(&a, "overlays").path().display().to_string() } else { a };
        p.local(&format!("stack = ['mine']\n[layer.mine]\nfrom = '{from}'\ndir = 'app'\n{}", beside(&w, "b")));
        p.folay_fails(&["pull"]);
        p.write("A", "edit\n");
        let error = p.folay_fails(&["sync"]);
        assert!(error.contains("a history of its own"), "{kind} {error}");
        assert_eq!((text(&w, "a", kind, "A").as_str(), tip(&w, "b")), ("edit", before.clone()), "{kind}");

        let command = error.split("join them once with: folay ").nth(1).unwrap().lines().next().unwrap();
        p.folay(&command.split(' ').collect::<Vec<_>>());
        p.folay(&["sync"]);
        assert_eq!(tip(&w, "a"), tip(&w, "b"), "{kind}");
        assert_eq!(bare(&w, "a").git(&["show", "main:README"]), "another repository", "{kind}");
    }
}

#[test]
fn the_source_of_a_layer_is_merged_whatever_its_history_is() {
    let w = World::new();
    let a = w.remote("a", &[("README", "a new repository")]);
    let b = w.remote("b", &[("app/A", TEXT)]);
    w.checkout(&b, "overlays").git(&["remote", "set-url", "origin", &a]);
    let p = w.project("app");
    p.local(&format!("stack = ['mine']\n[layer.mine]\nfrom = '../overlays'\ndir = 'app'\n{}", beside(&w, "b")));
    p.write("A", "edit\n");
    for _ in 0..2 {
        p.folay(&["sync"]);
    }
    assert_eq!((tip(&w, "a"), text(&w, "a", "clone", "A").as_str()), (tip(&w, "b"), "edit"));
    assert_eq!(bare(&w, "b").git(&["show", "main:README"]), "a new repository");
}

#[test]
fn a_history_of_its_own_does_not_get_into_an_empty_remote() {
    let w = World::new();
    w.remote("b", &[("README", "another repository")]);
    w.remote("d", &[]);
    let c = w.project("overlays");
    c.git(&["push", "-q", &w.remote("c", &[]), "main"]);
    c.git(&["remote", "remove", "origin"]);
    let p = w.project("app");
    let remotes = ["b", "c", "d"].map(|name| beside(&w, name)).concat();
    p.local(&format!("stack = ['mine']\n[layer.mine]\nfrom = '../overlays'\ndir = 'app'\n{remotes}"));
    p.write("A", "edit\n");
    p.folay_fails(&["sync"]);
    p.folay(&["add", "A"]);
    p.folay_fails(&["sync"]);
    assert_eq!((tip(&w, "d"), text(&w, "c", "clone", "A").as_str()), (tip(&w, "c"), "edit"));
    bare(&w, "d").git_fails(&["show", "main:README"]);
}

#[test]
fn a_layer_goes_on_without_the_disk_that_it_is_from() {
    for settings in ["dir = 'app'\n", ""] {
        let w = World::new();
        let dir = if settings.is_empty() { "" } else { "app/" };
        w.remote("a", &[(&format!("{dir}A"), TEXT)]);
        copy(&w, "a", "b");
        let p = w.project("app");
        let disk = w.path("a.git").display().to_string();
        p.local(&format!("stack = ['mine']\n[layer.mine]\nfrom = '{disk}'\n{settings}{}", beside(&w, "b")));
        without(&w, "a", || assert!(p.folay_fails(&["pull"]).contains("a.git is not there")));
        p.folay(&["pull"]);
        without(&w, "a", || {
            p.write("A", "without the disk\n");
            p.folay_fails(&["push"]);
        });
        assert_eq!(bare(&w, "b").git(&["show", &format!("main:{dir}A")]), "without the disk");
        p.folay(&["sync"]);
        assert_eq!(tip(&w, "a"), tip(&w, "b"));
    }
}

#[test]
fn an_older_clone_does_not_stand_in_for_a_checkout_that_is_away() {
    let w = World::new();
    let a = w.remote("a", &[("app/A", TEXT)]);
    copy(&w, "a", "b");
    let p = device(&w, "copy", "one", &a, &beside(&w, "b"));
    let checkout = w.checkout(&a, "overlays").path().display().to_string();
    p.local(&p.read(".git/folay/config.toml").replacen(&a, &checkout, 1));
    p.folay(&["pull"]);
    std::fs::rename(w.path("overlays"), w.path("away")).unwrap();
    p.write("A", "edit\n");
    assert!(p.folay_fails(&["sync"]).contains("overlays is not there"));
    std::fs::rename(w.path("away"), w.path("overlays")).unwrap();
    p.folay(&["sync"]);
    assert_eq!((tip(&w, "a"), text(&w, "a", "clone", "A").as_str()), (tip(&w, "b"), "edit"));
}

#[test]
fn a_first_clone_tries_a_fallback_last_and_guesses_no_branch() {
    let w = World::new();
    let a = w.remote("a", &[("app/A", TEXT), ("elsewhere/B", "other")]);
    for name in ["b", "c", "e"] {
        copy(&w, "a", name);
    }
    w.remote("d", &[]);
    let p = w.project("app");
    let start = format!("stack = ['mine']\n[layer.mine]\nfrom = '{a}'\ndir = 'app'\n");
    let others = beside(&w, "b") + "fallback = true\n" + &beside(&w, "c");
    p.local(&format!("{start}{others}{}ref = 'main'\n", beside(&w, "a2").replace("a2.git", "e.git")));
    without(&w, "a", || {
        let error = p.folay_fails(&["pull"]);
        assert!(error.contains("takes a `ref` for the layer as well"), "{error}");
        assert_eq!(p.folay(&["git", "config", "remote.c.url"]), w.url("c"));
    });
    // What was left out can come from any of them, also when the one it was cloned from is gone.
    p.folay(&["config", "--to", "local", "layer.mine.remotes.d.from", &w.url("d")]);
    without(&w, "c", || p.folay(&["push"]));
    assert_eq!(bare(&w, "d").git(&["show", "main:elsewhere/B"]), "other");
}

#[test]
fn a_clone_becomes_complete_for_a_remote_that_only_another_program_reaches() {
    let w = World::new();
    let a = w.remote("a", &[("app/A", TEXT), ("elsewhere/B", "other")]);
    copy(&w, "a", "b");
    let p = device(&w, "clone", "one", &a, "");
    p.git(&["config", "--global", "protocol.ext.allow", "always"]);
    let c = p.at(".git/folay/layers/mine");
    let missing = || c.git(&["rev-list", "--objects", "--missing=print", "--all"]).matches('?').count();
    assert_eq!(missing(), 1);
    let address = format!("ext::git %s {}", w.path("b.git").display());
    p.folay(&["config", "--to", "local", "layer.mine.remotes.b.from", &address]);
    without(&w, "a", || p.folay(&["status"]));
    assert_eq!(p.read("A"), TEXT);
    p.write("A", "edit\n");
    p.folay(&["sync"]);
    assert_eq!((missing(), tip(&w, "a")), (0, tip(&w, "b")));

    // The one that it was cloned from can be gone by then.
    copy(&w, "a", "c");
    let other = w.project("two/app");
    let start = format!("stack = ['mine']\n[layer.mine]\nfrom = '{a}'\ndir = 'app'\n");
    other.local(&format!("{start}{}", beside(&w, "c")));
    without(&w, "a", || other.folay_fails(&["pull"]));
    other.local(&format!("{start}[layer.mine.remotes.b]\nfrom = '{address}'\n"));
    without(&w, "c", || other.folay(&["sync"]));
    let clone = other.at(".git/folay/layers/mine");
    assert_eq!(clone.git(&["rev-list", "--objects", "--missing=print", "--all"]).matches('?').count(), 0);
}

#[test]
fn a_project_is_restored_from_any_remote() {
    for settings in ["dir = 'app'\n", "dir = 'app'\nplace = 'copy'\n", "", "ref = 'main'\n", "ref = 'v1'\n"] {
        let w = World::new();
        let dir = if settings.contains("dir") { "app/" } else { "" };
        let a = w.remote("a", &[(&format!("{dir}A"), TEXT)]);
        bare(&w, "a").git(&["tag", "v1", "main"]);
        copy(&w, "a", "b");
        let p = w.project("app");
        p.local(&format!("stack = ['mine']\n[layer.mine]\nfrom = '{a}'\n{settings}{}", beside(&w, "b")));
        without(&w, "a", || {
            if settings.contains("v1") {
                p.folay(&["pull"]);
            } else {
                assert!(p.folay_fails(&["pull"]).contains("a.git"), "{settings}");
            }
        });
        assert_eq!(p.read("A"), TEXT, "{settings}");
        if settings.contains("v1") {
            continue;
        }
        p.write("A", "restored\n");
        p.folay(&["push"]);
        assert_eq!(tip(&w, "a"), tip(&w, "b"), "{settings}");
        assert_eq!(bare(&w, "a").git(&["show", &format!("main:{dir}A")]), "restored", "{settings}");
        // The source of the settings is still the one that everything is filed under.
        assert_eq!(p.folay(&["git", "config", "branch.main.remote"]), "origin", "{settings}");
    }
}

#[test]
fn a_clone_can_name_its_remotes() {
    let w = World::new();
    let a = w.remote("a", &[("A", TEXT)]);
    copy(&w, "a", "b");
    let p = w.project("app");
    p.folay(&["clone", &a, "--name", "mine", "--remote", &format!("b={}", w.url("b"))]);
    assert_eq!(p.folay(&["config", "layer.mine.remotes.b.from"]), w.url("b"));
    p.write("A", "new\n");
    p.folay(&["push"]);
    assert_eq!(tip(&w, "a"), tip(&w, "b"));

    let overlays = w.checkout(&a, "overlays");
    overlays.git(&["remote", "add", "b", &w.url("b")]);
    let q = w.project("other");
    q.folay(&["clone", "../overlays", "--name", "mine", "--remote", "b"]);
    q.write("A", "newer\n");
    q.folay(&["push"]);
    assert_eq!((tip(&w, "b"), text(&w, "b", "inplace", "A")), (tip(&w, "a"), "newer".into()));
    assert!(q.folay_fails(&["clone", "../overlays", "--name", "x", "--remote", "no good=x"]).contains("not a name"));
}

#[test]
fn a_remote_of_the_users_own_is_used_only_if_the_settings_name_it() {
    let w = World::new();
    let a = w.remote("a", &[("app/A", TEXT)]);
    copy(&w, "a", "b");
    let p = device(&w, "checkout", "one", &a, "");
    let c = w.folder("one/overlays", &[]);
    c.git(&["remote", "add", "colleague", &w.url("b")]);
    p.write("A", "secret\n");
    p.folay(&["push"]);
    assert_ne!(tip(&w, "a"), tip(&w, "b"));
    assert_eq!(p.status().0["layers"][0].get("remotes"), None);

    // Nor is it if it is the only one that git knows and the settings name another.
    let other = w.project("other");
    let own = w.project("notes");
    own.git(&["remote", "rename", "origin", "colleague"]);
    own.git(&["remote", "set-url", "colleague", &w.url("b")]);
    let before = tip(&w, "b");
    w.remote("own", &[]);
    other.local(&format!("stack = ['mine']\n[layer.mine]\nfrom = '../notes'\ndir = 'app'\n{}", beside(&w, "own")));
    other.write("A", "secret\n");
    other.folay(&["add", "A"]);
    assert!(other.folay_notes(&["push"]).contains("mine: git's colleague is not used"));
    assert_eq!((tip(&w, "b"), text(&w, "own", "clone", "A").as_str()), (before, "secret"));

    p.folay(&["config", "--to", "local", "layer.mine.remotes.colleague", "{}"]);
    assert!(p.folay(&["config", "--origin"]).contains("layer.mine.remotes.colleague = {}  # a config file"));
    p.folay(&["push"]);
    assert_eq!(tip(&w, "a"), tip(&w, "b"));

    // One that nobody has is a matter of its own.
    p.folay(&["config", "--to", "local", "layer.mine.remotes.nobody", "{}"]);
    p.write("A", "public\n");
    let error = p.folay_fails(&["sync"]);
    assert!(error.contains("mine, pull from nobody"), "{error}");
    assert_eq!((text(&w, "b", "checkout", "A").as_str(), tip(&w, "a")), ("public", tip(&w, "b")));
}

#[test]
fn git_settings_of_a_remote_apply_and_its_address_is_the_one_in_the_settings() {
    for kind in ["checkout", "clone"] {
        let w = World::new();
        let a = w.remote("a", &[("app/A", TEXT)]);
        for name in ["b", "c", "d"] {
            copy(&w, "a", name);
        }
        let git = format!("git = {{ 'remote.b.pushurl' = '{}' }}\n", w.url("c"));
        let p = device(&w, kind, "one", &a, &(git + &beside(&w, "b") + &beside(&w, "d")));
        let c = if kind == "checkout" { w.folder("one/overlays", &[]) } else { p.at(".git/folay/layers/mine") };
        // Somebody else has this name in git's config.
        let before = tip(&w, "a");
        c.git(&["remote", "add", "d", &w.url("nowhere")]);
        p.write("A", "edit\n");
        p.folay(&["push"]);
        assert_eq!((tip(&w, "c"), tip(&w, "d")), (tip(&w, "a"), tip(&w, "a")), "{kind}");
        assert_eq!(tip(&w, "b"), before, "{kind}");
    }
}

#[test]
fn a_remote_with_two_names_counts_once() {
    for kind in ["checkout", "clone"] {
        let w = World::new();
        let a = w.remote("a", &[("app/A", TEXT)]);
        copy(&w, "a", "b");
        // Every device can have the same list, whichever of the two it started from.
        let settings = beside(&w, "a") + &beside(&w, "b");
        let d = [device(&w, kind, "one", &a, &settings), device(&w, kind, "two", &w.url("b"), &settings)];
        for (device, line) in d.iter().zip(["1", "5"]) {
            change(device, "A", line, "new");
            let said = device.folay(&["push"]);
            assert_eq!(said.matches("sent to").count(), 2, "{kind} {said}");
            assert_eq!(tip(&w, "a"), tip(&w, "b"), "{kind}");
            let status = device.status().0["layers"][0]["remotes"].clone();
            assert_eq!((status.as_array().unwrap().len(), &status[0]["behind"]), (2, &json!(0)), "{kind} {status}");
        }
    }
}

#[test]
fn a_remote_can_be_for_reading_or_for_writing_only() {
    for kind in KINDS {
        let (w, d) = devices(kind, "", "push = false\n", &["one"]);
        d[0].write("A", "edit\n");
        d[0].folay(&["push"]);
        assert_eq!((text(&w, "a", kind, "A").as_str(), text(&w, "b", kind, "A").as_str()), ("edit", TEXT.trim()));
        assert!(d[0].folay_fails(&["push", "--remote", "b"]).contains("no layer has a remote to push to b"), "{kind}");
        d[0].folay(&["sync", "--remote", "b"]);

        d[0].folay(&["config", "--to", "local", "layer.mine.remotes.b.push", "[]"]);
        d[0].folay(&["config", "--to", "local", "layer.mine.remotes.b.pull", "false"]);
        d[0].write("A", "for both\n");
        d[0].folay(&["push"]);
        assert_eq!((tip(&w, "a"), text(&w, "b", kind, "A").as_str()), (tip(&w, "b"), "for both"), "{kind}");
        let other = w.checkout(&w.url("b"), "other");
        other.write(&format!("{}B", folder(kind)), "never read\n");
        other.publish("never read");
        for _ in 0..2 {
            d[0].folay(&["sync"]);
        }
        assert!(d[0].folay(&["status"]).contains("b: 1 commit ahead"), "{kind}");
        d[0].write("A", "more\n");
        for _ in 0..2 {
            let error = d[0].folay_fails(&["sync"]);
            assert!(error.contains("mine, push to b") && error.contains("`pull = false`"), "{kind} {error}");
        }
        assert_eq!(text(&w, "a", kind, "A"), "more", "{kind}");
        // Nor does it come in through the other one.
        assert_eq!((d[0].read("B").as_str(), text(&w, "a", kind, "B").as_str()), (TEXT, TEXT.trim()), "{kind}");

        for key in ["layer.mine.push", "layer.mine.remotes.b.push"] {
            d[0].folay(&["config", "--to", "local", key, "false"]);
        }
        let sent = tip(&w, "a");
        d[0].write("A", "for nobody\n");
        d[0].folay(&["push"]);
        assert!(d[0].folay_fails(&["push", "mine"]).contains("`push = false`"), "{kind}");
        assert_eq!((tip(&w, "a"), d[0].status().of("A", "marks")), (sent, json!(["edited"])), "{kind}");
    }
}

#[test]
fn a_fallback_is_used_only_while_no_other_remote_can_be() {
    for kind in KINDS {
        let (w, d) = devices(kind, "", "fallback = true\n", &["one", "two"]);
        d[0].write("A", "first\n");
        d[0].folay(&["push"]);
        assert_eq!(text(&w, "b", kind, "A"), TEXT.trim(), "{kind}");
        assert!(d[0].folay(&["status"]).contains("b: no commits known yet (fallback)"), "{kind}");
        without(&w, "a", || {
            d[0].write("A", "second\n");
            for args in [&["push"][..], &["sync", "--on", "change"]] {
                d[0].folay(&["config", "--to", "local", "layer.mine.push", "[\"change\"]"]);
                d[0].folay_fails(args);
            }
            assert_eq!(text(&w, "b", kind, "A"), "second", "{kind}");
            d[1].folay_fails(&["pull"]);
            assert_eq!(d[1].read("A"), "second\n", "{kind}");
        });
        d[1].folay(&["push"]);
        assert_eq!(text(&w, "a", kind, "A"), "second", "{kind}");
        d[1].write("A", "third\n");
        d[1].folay(&["push"]);
        assert_eq!(text(&w, "b", kind, "A"), "second", "{kind}");
        d[1].folay(&["push", "--remote", "b"]);
        assert_eq!(tip(&w, "a"), tip(&w, "b"), "{kind}");
    }
}

#[test]
fn a_remote_has_the_triggers_of_its_layer_or_its_own() {
    for kind in KINDS {
        let (w, d) = devices(kind, "pull = ['change']\npush = ['change']\n", "push = ['1h']\n", &["one"]);
        d[0].write("A", "edit\n");
        d[0].folay(&["sync", "--on", "change", "--remote", "b"]);
        assert_eq!(text(&w, "a", kind, "A"), TEXT.trim(), "{kind}");
        d[0].folay(&["sync", "--on", "change"]);
        assert_eq!((text(&w, "a", kind, "A").as_str(), text(&w, "b", kind, "A").as_str()), ("edit", TEXT.trim()));
        d[0].folay(&["sync", "--on", "1h"]);
        assert_eq!(tip(&w, "a"), tip(&w, "b"), "{kind}");

        let watch = d[0].folay(&["--dry-run", "watch"]);
        for line in [
            "pull mine on change",
            "push mine on change",
            "pull from b for mine on change",
            "push to b for mine on 3600s",
        ] {
            assert!(watch.contains(&format!("  {line}")), "{watch}");
        }
        // When to sync is a matter of the device.
        w.user_config("[layer.mine.remotes.b]\npush = ['30m']\n");
        d[0].local(&d[0].read(".git/folay/config.toml").replace("push = ['1h']\n", ""));
        assert_eq!(d[0].folay(&["config", "layer.mine.remotes.b.push"]), "[\"30m\"]", "{kind}");
    }
}

#[test]
fn a_command_can_be_for_one_remote() {
    for kind in KINDS {
        let (w, d) = devices(kind, "", "", &["one"]);
        d[0].write("A", "edit\n");
        d[0].folay(&["push", "--remote", "b"]);
        assert_eq!((text(&w, "b", kind, "A").as_str(), text(&w, "a", kind, "A").as_str()), ("edit", TEXT.trim()));
        d[0].folay(&["push", "--remote", "origin"]);
        assert_eq!(tip(&w, "a"), tip(&w, "b"), "{kind}");
        without(&w, "a", || d[0].folay(&["pull", "--remote", "b"]));
        assert!(
            d[0].folay_fails(&["pull", "--remote", "c"]).contains("no layer has a remote to pull from c"),
            "{kind}"
        );
        d[0].folay(&["git", "ls-remote", "b"]);

        // A name in the settings comes before the one that git has for the source.
        copy(&w, "a", "c");
        let key = "layer.mine.remotes.origin.from";
        d[0].folay(&["config", "--to", "local", key, &w.url("c")]);
        d[0].write("A", "for c\n");
        d[0].folay(&["push", "--remote", "origin"]);
        assert_eq!((text(&w, "c", kind, "A").as_str(), text(&w, "a", kind, "A").as_str()), ("for c", "edit"), "{kind}");
    }
}

#[test]
fn a_new_address_waits_for_a_review() {
    for kind in KINDS {
        let w = World::new();
        let (path, dir) = (format!("{}folay.toml", folder(kind)), folder(kind));
        let a = w.remote("a", &[(&format!("{dir}A"), TEXT), (&path, "")]);
        w.remote("b", &[]);
        let p = device(&w, kind, "one", &a, "");
        p.local(&p.read(".git/folay/config.toml").replace("accept = 'auto'\n", ""));
        let other = w.checkout(&a, "other");
        other.write(&path, &beside(&w, "b"));
        other.publish("a new place");
        p.write("A", "private\n");
        p.folay(&["sync"]);
        assert_eq!((text(&w, "a", kind, "A").as_str(), p.status().0["offers"].clone()), ("private", json!(["mine"])));
        assert_eq!(bare(&w, "b").git(&["for-each-ref"]), "", "{kind}");
        assert!(p.folay(&["accept", "--yes"]).contains("[layer.mine.remotes.b]"), "{kind}");
        p.folay(&["sync"]);
        assert_eq!(tip(&w, "a"), tip(&w, "b"), "{kind}");
    }
}

#[test]
fn status_compares_the_remotes() {
    let (w, d) = devices("checkout", "", "", &["one", "two"]);
    let status = || d[0].folay(&["status"]);
    assert!(status().contains("  origin: equal\n  b: equal\n"), "{}", status());
    d[0].write("A", "one\n");
    without(&w, "b", || d[0].folay_fails(&["sync"]));
    let said = status();
    assert!(said.contains("  origin: equal\n  b: 1 commit behind\n    unreachable for "), "{said}");
    let b = d[0].status().0["layers"][0]["remotes"][1].clone();
    assert_eq!((&b["name"], &b["behind"], &b["ahead"]), (&json!("b"), &json!(1), &json!(0)));
    let since = b["unreachable_since"].clone();
    without(&w, "b", || d[0].folay_fails(&["sync"]));
    assert_eq!(
        (d[0].status().0["layers"][0]["remotes"][1]["unreachable_since"].clone(), since.is_null()),
        (since, false)
    );

    d[1].write("B", "two\n");
    without(&w, "a", || d[1].folay_fails(&["push"]));
    w.folder("one/overlays", &[]).git(&["fetch", "-q", &w.url("b"), "main"]);
    without(&w, "a", || d[1].folay_fails(&["pull"]));
    d[0].folay(&["sync"]);
    assert!(status().contains("  origin: equal\n  b: equal\n"), "{}", status());
    assert_eq!(d[0].status().0["layers"][0]["remotes"][1]["unreachable_since"], json!(null));
}

#[test]
fn a_preview_names_what_each_remote_has_and_lacks() {
    for kind in KINDS {
        let (w, d) = devices(kind, "", "", &["one", "two"]);
        d[1].write("A", "news\n");
        without(&w, "a", || d[1].folay_fails(&["push"]));
        let before = d[0].folay(&["git", "for-each-ref"]);
        assert!(d[0].folay(&["--dry-run", "pull"]).contains("newer versions of A"), "{kind}");
        let error = without(&w, "a", || d[0].folay_fails(&["--dry-run", "pull"]));
        assert!(error.contains("mine: "), "{kind} {error}");
        assert_eq!(d[0].folay(&["git", "for-each-ref"]), before, "{kind}");
        d[0].folay(&["pull"]);
        assert!(d[0].folay(&["--dry-run", "push"]).contains("mine: origin would get 1 commit"));
        assert_eq!(d[0].folay(&["--dry-run", "push"]).lines().count(), 1, "{kind}");
    }
}

#[test]
fn unfinished_work_of_the_user_is_not_sent_to_a_remote_that_lags() {
    let (w, d) = devices("checkout", "", "", &["one"]);
    let c = w.folder("one/overlays", &[]);
    d[0].write("A", "edit\n");
    without(&w, "b", || d[0].folay_fails(&["push"]));
    c.write("draft", "private\n");
    c.git(&["add", "draft"]);
    c.git(&["commit", "-qm", "draft"]);
    d[0].folay(&["sync"]);
    assert_eq!((tip(&w, "a"), text(&w, "b", "checkout", "A").as_str()), (tip(&w, "b"), "edit"));
    bare(&w, "b").git_fails(&["show", "main:draft"]);
}

#[test]
fn a_layer_of_a_fork_and_layers_that_share_a_checkout_keep_their_remotes() {
    let w = World::new();
    let up = w.remote("up", &[("A", TEXT)]);
    copy(&w, "up", "a");
    copy(&w, "up", "b");
    let p = w.project("fork");
    p.local(&format!(
        "stack = ['mine']\n[layer.mine]\nfrom = '{}'\nupstream = '{up}'\n{}",
        w.url("a"),
        beside(&w, "b")
    ));
    p.folay(&["pull"]);
    let other = w.checkout(&up, "up-work");
    other.write("A", "from upstream\n");
    other.publish("news");
    p.folay(&["sync"]);
    assert_eq!((text(&w, "b", "inplace", "A").as_str(), tip(&w, "a")), ("from upstream", tip(&w, "b")));

    let a = w.remote("shared", &[("x/A", TEXT), ("y/A", TEXT)]);
    copy(&w, "shared", "second");
    w.checkout(&a, "overlays");
    let projects = ["x", "y"].map(|name| {
        let p = w.project(name);
        let from = "stack = ['mine']\n[layer.mine]\nfrom = '../overlays'\n";
        p.local(&format!("{from}dir = '{name}'\n{}", beside(&w, "second")));
        p.folay(&["pull"]);
        p.write("A", name);
        p
    });
    std::thread::scope(|scope| {
        for p in &projects {
            scope.spawn(|| p.folay(&["sync"]));
        }
    });
    projects[0].folay(&["sync"]);
    assert_eq!(tip(&w, "shared"), tip(&w, "second"));
    for name in ["x", "y"] {
        assert_eq!(bare(&w, "second").git(&["show", &format!("main:{name}/A")]), name);
    }
}

#[test]
fn a_plain_folder_has_no_remotes() {
    let w = World::new();
    let p = w.project("app");
    let mine = w.folder("mine", &[("A", "1")]);
    p.local(&format!("stack = ['mine']\n[layer.mine]\nfrom = '{}'\n{}", mine.path().display(), beside(&w, "b")));
    assert!(p.folay_fails(&["pull"]).contains("`remotes` applies only to git layers"));
}

#[test]
fn a_repository_without_a_remote_can_get_its_first_from_the_settings() {
    let w = World::new();
    w.remote("b", &[]);
    let c = w.project("overlays");
    c.git(&["remote", "remove", "origin"]);
    let p = w.project("app");
    p.local(&format!("stack = ['mine']\n[layer.mine]\nfrom = '../overlays'\ndir = 'app'\n{}", beside(&w, "b")));
    p.write("A", "edit\n");
    p.folay(&["add", "A"]);
    p.folay(&["push"]);
    assert_eq!(text(&w, "b", "clone", "A"), "edit");
    let q = device(&w, "clone", "two", &w.url("b"), "");
    q.write("A", "from elsewhere\n");
    q.folay(&["push"]);
    p.folay(&["pull"]);
    assert_eq!(p.read("A"), "from elsewhere\n");
}

#[cfg(unix)]
mod unix {
    use std::ffi::OsStr;
    use std::os::unix::fs::PermissionsExt;
    use std::time::{Duration, Instant};

    use super::*;

    fn wait_until(mut check: impl FnMut() -> bool) -> bool {
        let start = Instant::now();
        while !check() {
            if start.elapsed() > Duration::from_secs(30) {
                return false;
            }
            std::thread::sleep(Duration::from_millis(50));
        }
        true
    }

    struct Watcher(std::process::Child);

    impl Drop for Watcher {
        fn drop(&mut self) {
            for signal in ["-TERM", "-KILL"] {
                let _ = std::process::Command::new("kill").args([signal, &self.0.id().to_string()]).status();
                if wait_until(|| self.0.try_wait().is_ok_and(|status| status.is_some())) {
                    return;
                }
            }
        }
    }

    #[test]
    fn a_remote_that_hangs_keeps_nobody_waiting() {
        for (hanging, up) in [("a", "b"), ("b", "a")] {
            for isolate in [false, true] {
                let on = "pull = ['1s']\npush = ['change']\n";
                let (w, d) = devices("copy", on, "", &["one", "two"]);
                w.user_config(&format!("isolate = {isolate}\n"));
                // This git never hears from one of them while the file is there.
                let hang = w.path("hang");
                let name = if hanging == "a" { "origin" } else { "b" };
                let path = w.path_with_git(&format!(
                    "case \"$*\" in *fetch*'-- {name}'*|*push*'-- {name}'*|*ls-remote*'-- {name}'*) \
                     test -f \"$HANG\" && exec sleep 99;; esac\nexec git \"$@\"",
                ));
                std::fs::write(&hang, "").unwrap();
                let env = [("PATH", path.as_os_str()), ("HANG", hang.as_os_str())];
                let args = ["watch", "--debounce-ms", "50"];
                let watchers: Vec<_> = d.iter().map(|d| Watcher(d.spawn_folay(&args, &env))).collect();
                let case = format!("{hanging} {isolate}");
                for (from, to, text) in [(0, 1, "from one\n"), (1, 0, "from two\n")] {
                    d[from].write("A", text);
                    assert!(wait_until(|| d[to].read("A") == text), "{case}: {}", w.folder("home", &[]).read("log"));
                }
                assert_ne!(tip(&w, hanging), tip(&w, up), "{case}");
                drop(watchers);
            }
        }
    }

    #[test]
    fn a_push_never_replaces_a_commit_that_somebody_fetched_meanwhile() {
        for beside in [false, true] {
            let w = World::new();
            let a = w.remote("a", &[("app/A", TEXT), ("app/B", TEXT)]);
            copy(&w, "a", "b");
            let p = device(&w, "checkout", "one", &a, &if beside { super::beside(&w, "b") } else { String::new() });
            let other = w.checkout(&a, "other");
            other.write("app/B", "theirs\n");
            other.git(&["commit", "-qam", "theirs"]);
            // Between the look at what the remote has and the push, it gets a commit and another folay hears of it.
            let path = w.path_with_git(
                "case \"$*\" in *'rev-list -n 1 '*' --not '*) mkdir \"$ONCE\" 2>&- && (unset GIT_INDEX_FILE GIT_ALLOW_PROTOCOL\n\
                 git -C \"$OTHER\" push -q origin HEAD:main && git -C \"$REPO\" fetch -q origin) >&2;; esac\n\
                 exec git \"$@\"",
            );
            let (once, repo) = (w.path("once"), w.path("one/overlays"));
            let env: [(&str, &OsStr); 4] =
                [("PATH", &path), ("ONCE", once.as_ref()), ("OTHER", other.path().as_ref()), ("REPO", repo.as_ref())];
            p.write("A", "ours\n");
            p.folay_env(&["push"], &env);
            assert!(once.exists());
            let theirs = other.git(&["rev-parse", "HEAD"]);
            bare(&w, "a").git(&["merge-base", "--is-ancestor", &theirs, "main"]);
            assert_eq!((p.read("B").as_str(), text(&w, "a", "checkout", "A").as_str()), ("theirs\n", "ours"));
            assert!(!beside || tip(&w, "a") == tip(&w, "b"));
        }
    }

    #[test]
    fn a_remote_that_cannot_take_a_push_keeps_none_from_the_others() {
        for kind in KINDS {
            let (w, d) = devices(kind, "", "", &["one"]);
            bare(&w, "a").write("refs/heads/main.lock", "");
            d[0].write("A", "edit\n");
            let error = d[0].folay_fails(&["sync"]);
            assert!(error.contains("mine: others keep pushing to it"), "{kind} {error}");
            assert_eq!(text(&w, "b", kind, "A"), "edit", "{kind}");
            std::fs::remove_file(w.path("a.git/refs/heads/main.lock")).unwrap();
            d[0].folay(&["sync"]);
            assert_eq!(tip(&w, "a"), tip(&w, "b"), "{kind}");
        }
    }

    #[test]
    fn a_remote_that_takes_its_time_keeps_an_edit_from_none() {
        let (w, d) = devices("copy", "", "", &["one"]);
        let a = bare(&w, "a");
        a.write("hooks/pre-receive", "#!/bin/sh\nwhile test -f pause; do sleep 0.05; done\n");
        std::fs::set_permissions(a.path().join("hooks/pre-receive"), std::fs::Permissions::from_mode(0o755)).unwrap();
        a.write("pause", "");
        d[0].write("A", "edit\n");
        let mut sync = d[0].spawn_folay(&["sync"], &[]);
        assert!(wait_until(|| text(&w, "b", "copy", "A") == "edit"));
        assert_eq!(text(&w, "a", "copy", "A"), TEXT.trim());
        std::fs::remove_file(a.path().join("pause")).unwrap();
        assert!(sync.wait().unwrap().success());
        assert_eq!(tip(&w, "a"), tip(&w, "b"));
    }

    /// `script` runs a command in a terminal of its own.
    #[cfg(target_os = "linux")]
    #[test]
    fn somebody_at_a_terminal_is_asked_for_each_login() {
        let (w, d) = devices("copy", "", "", &["one"]);
        let ssh = "#!/bin/sh\nfor last; do :; done\ncase \"$*\" in *BatchMode=yes*) exit 255;; esac\n\
                   printf 'Passphrase: ' > /dev/tty\nread -r word < /dev/tty\n\
                   echo asked >> \"$HOME/asked\"\ntest \"$word\" = open && exec sh -c \"$last\"\n";
        let tools = w.folder("tools", &[("ssh", ssh)]);
        let ssh = tools.path().join("ssh");
        std::fs::set_permissions(&ssh, std::fs::Permissions::from_mode(0o755)).unwrap();
        d[0].git(&["config", "--global", "core.sshCommand", ssh.to_str().unwrap()]);
        let settings = d[0].read(".git/folay/config.toml");
        d[0].local(&settings.replace(&w.url("b"), &format!("ssh://host{}", w.path("b.git").display())));
        d[0].write("A", "edit\n");
        let start = Instant::now();
        d[0].program("sh", &["-c", "yes open | head -9 | script -qec 'folay pull && folay push' /dev/null"]);
        assert!(start.elapsed() < Duration::from_secs(30));
        assert_eq!(tip(&w, "a"), tip(&w, "b"));
        assert!(w.folder("home", &[]).read("asked").lines().count() >= 2);
    }

    #[test]
    fn a_repository_is_packed_anew_only_while_nobody_fetches() {
        let (w, d) = devices("clone", "", "", &["one", "two"]);
        // Two fetches of one commit bring a pack of one name, and git would remove it with those it listed before.
        let path = w.path_with_git(
            "case \"$*\" in *maintenance.auto=false*' fetch '*) what=fetch;; *' run --auto'*|*'gc --auto'*) what=pack;;\n\
             *' fetch '*) what=wrong;; *) exec git \"$@\";; esac\n\
             echo \"begin $what\" >> \"$LOG\"; git \"$@\"; code=$?; sleep 0.1; echo \"end $what\" >> \"$LOG\"; exit $code",
        );
        let log = w.path("log");
        for number in 0..4 {
            d[1].write("A", &number.to_string());
            d[1].folay(&["push"]);
            for args in [&["sync"][..], &["pull"]] {
                d[0].folay_env(args, &[("PATH", &path), ("LOG", log.as_os_str())]);
            }
        }
        let (mut fetches, mut packs, mut packed) = (0, 0, 0);
        for line in std::fs::read_to_string(&log).unwrap().lines() {
            match line {
                "begin fetch" => fetches += 1,
                "end fetch" => fetches -= 1,
                "begin pack" => (packs, packed) = (packs + 1, packed + 1),
                "end pack" => packs -= 1,
                other => panic!("{other}"),
            }
            assert!(packs == 0 || packs == 1 && fetches == 0, "{line}");
        }
        assert!(packed > 0);
        d[0].folay(&["git", "fsck", "--connectivity-only"]);
    }

    #[test]
    fn a_watcher_brings_a_remote_that_is_back_up_to_date() {
        let on = "pull = ['1s']\npush = ['1s']\n";
        let (w, d) = devices("copy", on, "", &["one"]);
        let args = ["watch", "--debounce-ms", "50"];
        let _watcher = Watcher(d[0].spawn_folay(&args, &[]));
        for name in ["a", "b"] {
            let up = if name == "a" { "b" } else { "a" };
            without(&w, name, || {
                d[0].write("A", &format!("without {name}\n"));
                assert!(wait_until(|| text(&w, up, "copy", "A") == format!("without {name}")), "{name}");
            });
            assert!(wait_until(|| tip(&w, "a") == tip(&w, "b")), "{name}: {}", w.folder("home", &[]).read("log"));
        }
    }

    #[test]
    fn a_push_that_was_cut_short_after_one_remote_took_it_is_sent() {
        for kind in KINDS {
            let (w, d) = devices(kind, "", "", &["one"]);
            // The second of the two pushes ends folay.
            let path = w.path_with_git(
                "case \"$*\" in *'push --porcelain'*'-- b'*) while ! test -f \"$DONE\"; do sleep 0.05; done; kill -9 $PPID;;\n\
                 *'push --porcelain'*) git \"$@\"; code=$?; : > \"$DONE\"; exit $code;; *) exec git \"$@\";; esac",
            );
            let done = w.path("done");
            let env: [(&str, &OsStr); 2] = [("PATH", &path), ("DONE", done.as_os_str())];
            d[0].write("A", "edit\n");
            assert!(!d[0].spawn_folay(&["push"], &env).wait().unwrap().success(), "{kind}");
            assert_eq!((text(&w, "a", kind, "A").as_str(), text(&w, "b", kind, "A").as_str()), ("edit", TEXT.trim()));
            let sent = tip(&w, "a");
            d[0].folay(&["sync"]);
            assert_eq!((tip(&w, "a"), tip(&w, "b"), head(&d[0])), (sent.clone(), sent.clone(), sent), "{kind}");
            assert_eq!(d[0].status().of("A", "marks"), json!([]), "{kind}");
        }
    }

    #[test]
    fn a_remote_that_refuses_a_push_does_not_keep_it_from_the_other() {
        for kind in KINDS {
            let (w, d) = devices(kind, "", "", &["one"]);
            let b = bare(&w, "b");
            b.write("hooks/pre-receive", "#!/bin/sh\necho 'read only' >&2\nexit 1\n");
            let hook = b.path().join("hooks/pre-receive");
            std::fs::set_permissions(&hook, std::fs::Permissions::from_mode(0o755)).unwrap();
            d[0].write("A", "edit\n");
            for _ in 0..2 {
                let error = d[0].folay_fails(&["sync"]);
                assert!(error.contains("mine, push to b") && error.contains("read only"), "{kind} {error}");
            }
            assert_eq!((text(&w, "a", kind, "A").as_str(), text(&w, "b", kind, "A").as_str()), ("edit", TEXT.trim()));
            assert!(d[0].folay(&["status"]).contains("push fails for"), "{kind}");
            std::fs::remove_file(hook).unwrap();
            d[0].folay(&["sync"]);
            assert_eq!(tip(&w, "a"), tip(&w, "b"), "{kind}");
            assert!(!d[0].folay(&["status"]).contains("fails"), "{kind}");
        }
    }
}
