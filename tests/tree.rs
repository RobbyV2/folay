#[cfg(unix)]
use std::fs;
#[cfg(unix)]
use std::os::unix::fs::symlink;

use serde_json::json;

use crate::world::{Dir, World};

/// A project whose layer `mine` is its folder in a repository.
fn mono(w: &World, name: &str, from: &str) -> Dir {
    let p = w.project(name);
    p.folay(&["clone", from, "--name", "mine", "--dir", "{{ owner }}/{{ project }}"]);
    p
}

/// Two machines with the same project, one line apart from a clash.
fn both_edit(first: (&str, &str), second: (&str, &str), conflict: &str) -> (World, Dir, Dir) {
    let w = World::new();
    let url = w.remote("o", &[("me/app/A", "1\n2\n3\n4\n5\n")]);
    let (a, b) = (mono(&w, "app", &url), mono(&w, "second/app", &url));
    b.folay(&["config", "--to", "local", "layer.mine.conflict", conflict]);
    for (machine, (line, new)) in [(&a, first), (&b, second)] {
        machine.write("A", &machine.read("A").replace(line, new));
    }
    a.folay(&["push"]);
    (w, a, b)
}

#[test]
fn only_the_projects_folder_is_checked_out() {
    let w = World::new();
    let url = w.remote("o", &[("me/app/A", "1"), ("me/other/B", "2")]);
    let p = mono(&w, "app", &url);
    assert_eq!(p.read("A"), "1");
    assert!(p.exists(".git/folay/layers/mine/me/app/A") && !p.exists(".git/folay/layers/mine/me/other"));
    assert_eq!(p.status().of("A", "place"), "symlink");
}

#[cfg(unix)]
#[test]
fn a_fresh_restore_resolves_directory_links_to_project_files() {
    let w = World::new();
    let url = w.remote(
        "notes",
        &[
            ("factorio-web/CLAUDE.md", "root guide\n"),
            (
                "factorio-web/folay.toml",
                "[paths]\n\".project-notes/\" = { place = \"directory\", link = \"project\" }\n\"CLAUDE.md\" = { place = \"copy\" }\n",
            ),
        ],
    );
    let source = w.checkout(&url, "notes-work");
    fs::create_dir_all(source.path().join("factorio-web/.project-notes")).unwrap();
    symlink("../CLAUDE.md", source.path().join("factorio-web/.project-notes/CURRENT.md")).unwrap();
    source.publish("directory link");

    let first = w.project("first");
    let second = w.project("second");
    for (project, auto) in [(&first, true), (&second, false)] {
        let mut args = vec!["clone", &url, "--dir", "factorio-web", "--name", "notes", "--top"];
        if auto {
            args.extend(["--accept", "auto"]);
        }
        project.folay(&args);
        if !auto {
            project.folay(&["accept", "notes", "--yes"]);
        }
        assert_eq!(project.read(".project-notes/CURRENT.md"), "root guide\n");
        project.folay(&["pull"]);
        assert_eq!(project.read(".project-notes/CURRENT.md"), "root guide\n");
        assert!(project.path().join(".project-notes").is_symlink());
        assert_eq!(project.git(&["status", "--porcelain"]), "");
    }
}

#[cfg(unix)]
#[test]
fn a_project_directory_link_still_rejects_an_escape() {
    let w = World::new();
    let layer = w.folder("layer", &[("CLAUDE.md", "root guide\n")]);
    fs::create_dir_all(layer.path().join(".project-notes")).unwrap();
    symlink("../../OUTSIDE", layer.path().join(".project-notes/CURRENT.md")).unwrap();
    let project = w.project("app");
    project.local(&format!(
        "stack = [\"layer\"]\n[layer.layer]\nfrom = '{}'\nplace = \"copy\"\n[paths]\n\".project-notes/\" = {{ place = \"directory\", link = \"project\" }}\n\"CLAUDE.md\" = {{ place = \"copy\" }}\n",
        layer.path().display()
    ));
    let error = project.folay_fails(&["pull"]);
    assert!(error.contains("outside"), "{error}");
    assert!(!project.exists(".project-notes/CURRENT.md"));
}

#[cfg(unix)]
#[test]
fn a_link_that_stays_in_a_project_directory_link_keeps_its_text() {
    let w = World::new();
    let layer = w.folder("layer", &[("notes/2026", "december"), ("notes/old/plan", "old")]);
    let links = [("notes/latest", "2026"), ("notes/CURRENT", "latest"), ("notes/l", "../notes/2026")];
    for (link, target) in links.into_iter().chain([("notes/old/current", "plan")]) {
        symlink(target, layer.path().join(link)).unwrap();
    }
    let p = w.project("app");
    p.local(
        "stack = ['layer']\n[layer.layer]\nfrom = '../layer'\n[paths]\n\
         'notes/' = { place = 'directory', link = 'project' }\n",
    );
    p.folay(&["pull"]);
    assert_eq!(p.folay(&["pull"]), "");
    p.program("cp", &["-RP", "notes/old", "notes/new"]);
    p.write("notes/new/plan", "new");
    p.folay(&["push"]);
    assert_eq!((layer.read("notes/new/current"), layer.read("notes/old/current")), ("new".into(), "old".into()));
    for dir in [&p, &layer] {
        for (link, target) in links.into_iter().chain([("notes/new/current", "plan")]) {
            assert_eq!(fs::read_link(dir.path().join(link)).unwrap().to_str(), Some(target), "{link}");
        }
    }
}

#[test]
fn later_placements_use_native_relative_link_targets() {
    let w = World::new();
    let url = w.remote("o", &[("me/app/first", "one")]);
    let p = mono(&w, "app", &url);
    let other = w.checkout(&url, "other");
    other.write("me/app/docs/second", "two");
    other.publish("second");
    p.folay(&["pull"]);
    let link = std::fs::read_link(p.path().join("docs/second")).unwrap();
    let expected: std::path::PathBuf =
        ["..", ".git", "folay", "layers", "mine", "me", "app", "docs", "second"].into_iter().collect();
    assert_eq!(link.as_os_str(), expected.as_os_str());
    assert_eq!(p.read("docs/second"), "two");
}

#[test]
fn an_edit_is_committed_and_sent_by_push_only() {
    let w = World::new();
    let url = w.remote("o", &[("me/app/A", "1"), ("me/app/B", "1")]);
    let p = mono(&w, "app", &url);
    p.write("A", "2");
    p.write("d/C", "1");
    p.folay(&["add", "d/C"]);
    p.folay(&["rm", "B"]);
    p.folay(&["pull"]);
    assert_eq!(p.status().of("A", "marks"), json!(["edited"]));
    assert_eq!(w.checkout(&url, "before").read("me/app/A"), "1");

    p.folay(&["push", "-m", "three changes"]);
    let c = w.checkout(&url, "after");
    assert_eq!((c.read("me/app/A").as_str(), c.read("me/app/d/C").as_str(), c.exists("me/app/B")), ("2", "1", false));
    assert_eq!(c.git(&["log", "-1", "--format=%s"]), "three changes");
    assert_eq!(p.status().of("A", "marks"), json!([]));

    p.write("A", "3");
    p.folay(&["push"]);
    c.git(&["pull", "-q"]);
    assert_eq!(c.git(&["log", "-1", "--format=%s"]), "Update A");
    p.folay(&["push"]);
    c.git(&["pull", "-q"]);
    assert_eq!(c.git(&["rev-list", "--count", "HEAD"]), "3");
}

#[test]
fn two_projects_share_one_repository() {
    let w = World::new();
    let url = w.remote("o", &[("me/app/A", "1"), ("me/web/A", "1")]);
    let (app, web) = (mono(&w, "app", &url), mono(&w, "web", &url));
    app.write("A", "app");
    web.write("A", "web");
    app.folay(&["push"]);
    web.folay(&["push"]);
    let c = w.checkout(&url, "c");
    assert_eq!((c.read("me/app/A").as_str(), c.read("me/web/A").as_str()), ("app", "web"));
}

#[test]
fn edits_on_two_machines_merge() {
    for conflict in ["merge", "rebase"] {
        let (_w, _a, b) = both_edit(("1", "one"), ("5", "five"), conflict);
        b.folay(&["pull"]);
        assert_eq!(b.read("A"), "one\n2\n3\n4\nfive\n", "{conflict}");
        assert_eq!(b.status().of("A", "marks"), json!(["edited"]), "{conflict}");
    }
}

#[cfg(unix)]
fn with_filter() -> World {
    let w = World::new();
    let home = w.folder("home", &[]);
    for key in ["filter.rot.clean", "filter.rot.smudge"] {
        home.git(&["config", "--global", key, "tr 'a-z' 'n-za-m'"]);
    }
    w
}

#[cfg(unix)]
fn incoming_filter(existing: bool) -> (World, Dir, Dir) {
    let w = with_filter();
    let url = w.remote("o", &[("me/app/A", "one\ntwo\nthree\nfour\nfive\n")]);
    let from = if existing { w.checkout(&url, "mine").path().display().to_string() } else { url.clone() };
    let p = mono(&w, "app", &from);
    let peer = w.checkout(&url, "peer");
    p.write("A", "here\ntwo\nthree\nfour\nfive\n");
    peer.write(".gitattributes", "A filter=rot\n");
    peer.write("me/app/A", "one\ntwo\nthree\nfour\nthere\n");
    peer.publish("enable filter");
    (w, p, peer)
}

#[cfg(unix)]
#[test]
fn each_commit_uses_its_own_filter_when_merging_edits() {
    for existing in [false, true] {
        let (w, p, peer) = incoming_filter(existing);
        let remote = w.folder("o.git", &[]);
        p.folay(&["sync"]);
        assert_eq!(remote.git(&["show", "main:me/app/A"]), "urer\ngjb\nguerr\nsbhe\ngurer");
        assert_eq!(p.read("A"), "here\ntwo\nthree\nfour\nthere\n");

        peer.git(&["pull", "-q"]);
        p.write("A", "local\ntwo\nthree\nfour\nthere\n");
        peer.git(&["rm", ".gitattributes"]);
        peer.write("me/app/A", "here\ntwo\nthree\nfour\nremote\n");
        peer.publish("disable filter");
        p.folay(&["sync"]);
        assert_eq!(remote.git(&["show", "main:me/app/A"]), "local\ntwo\nthree\nfour\nremote");
        assert_eq!(p.read("A"), "local\ntwo\nthree\nfour\nremote\n");
    }
}

#[cfg(unix)]
#[test]
fn a_filter_matches_a_name_starting_with_a_space() {
    let w = with_filter();
    let url = w.remote("o", &[(".gitattributes", "\" A\" filter=rot\n"), (" A", "one\ntwo\nthree\nfour\nfive\n")]);
    let p = w.project("app");
    p.folay(&["clone", &url, "--place", "symlink"]);
    let peer = w.checkout(&url, "peer");
    p.write(" A", "here\ntwo\nthree\nfour\nfive\n");
    peer.write(" A", "one\ntwo\nthree\nfour\nthere\n");
    peer.publish("another edit");
    p.folay(&["sync"]);
    assert_eq!(w.folder("o.git", &[]).git(&["show", "main: A"]), "urer\ngjb\nguerr\nsbhe\ngurer");
    assert_eq!(p.read(" A"), "here\ntwo\nthree\nfour\nthere\n");
}

#[cfg(unix)]
#[test]
fn a_failed_smudge_does_not_publish_an_unconverted_file() {
    let (w, p, _) = incoming_filter(false);
    let remote = w.folder("o.git", &[]);
    let before = remote.git(&["rev-parse", "main"]);
    let error = p.folay_fails(&["-c", "layer.mine.git.\"filter.rot.smudge\"=false", "sync"]);
    assert!(error.contains("rot"), "{error}");
    assert_eq!(remote.git(&["rev-parse", "main"]), before);
    assert_eq!(p.read("A"), "here\ntwo\nthree\nfour\nfive\n");
    p.folay(&["sync"]);
    assert_eq!(remote.git(&["show", "main:me/app/A"]), "urer\ngjb\nguerr\nsbhe\ngurer");
}

#[test]
fn a_clash_is_left_to_git() {
    let (w, _a, b) = both_edit(("1", "one"), ("1", "eins"), "merge");
    let error = b.folay_fails(&["pull"]);
    assert!(error.contains("mine") && error.contains('A'), "{error}");
    assert!(b.read("A").contains("<<<<<<<") && b.read("A").contains("eins") && b.read("A").contains("one"));
    assert!(b.status().of("A", "marks").as_array().unwrap().contains(&json!("clash")));
    assert!(b.folay_fails(&["push"]).contains('A'));

    b.write("A", "both\n");
    b.at(".git/folay/layers/mine/me/app").git(&["add", "A"]);
    b.folay(&["push"]);
    assert_eq!(w.checkout(&w.url("o"), "c").read("me/app/A"), "both\n");
}

#[test]
fn a_clash_of_commits_is_left_to_git_too() {
    let (w, _a, b) = both_edit(("1", "one"), ("1", "eins"), "merge");
    assert!(b.folay_fails(&["push"]).contains('A'));
    b.write("A", "both\n");
    b.at(".git/folay/layers/mine/me/app").git(&["add", "A"]);
    b.folay(&["push"]);
    assert_eq!(w.checkout(&w.url("o"), "c").read("me/app/A"), "both\n");
}

#[test]
fn a_side_can_be_chosen_beforehand() {
    for (conflict, line) in [("mine", "eins"), ("theirs", "one")] {
        for command in ["pull", "push"] {
            let (w, _a, b) = both_edit(("1", "one"), ("1", "eins"), conflict);
            b.folay(&[command]);
            assert_eq!(b.read("A"), format!("{line}\n2\n3\n4\n5\n"), "{conflict} {command}");
            assert!(!b.status().of("A", "marks").to_string().contains("clash"));
            b.folay(&["push"]);
            assert!(w.checkout(&w.url("o"), "c").read("me/app/A").starts_with(line), "{conflict} {command}");
        }
    }
}

#[test]
fn two_machines_add_the_same_file() {
    let w = World::new();
    let url = w.remote("o", &[("me/app/A", "1")]);
    let (a, b) = (mono(&w, "app", &url), mono(&w, "second/app", &url));
    for (machine, text) in [(&a, "from a\n"), (&b, "from b\n")] {
        machine.write("N", text);
        machine.folay(&["add", "N"]);
    }
    a.folay(&["push"]);
    b.folay_fails(&["pull"]);
    assert!(b.read("N").contains("from a") && b.read("N").contains("from b"), "{}", b.read("N"));
}

#[test]
fn an_unreachable_layer_does_not_stop_the_others() {
    let w = World::new();
    let p = mono(&w, "app", &w.remote("o", &[("me/app/A", "1")]));
    let other = w.folder("f", &[("B", "1")]);
    p.folay(&["clone", other.path().to_str().unwrap(), "--place", "copy"]);
    std::fs::rename(w.path("o.git"), w.path("gone.git")).unwrap();
    other.write("B", "2");
    assert!(p.folay_fails(&["pull"]).contains("mine"));
    assert_eq!((p.read("A").as_str(), p.read("B").as_str()), ("1", "2"));

    std::fs::remove_dir_all(p.path().join(".git/folay/layers")).unwrap();
    assert!(p.folay_fails(&["pull"]).contains("mine"));
    assert!(p.exists("B"));
    std::fs::rename(w.path("gone.git"), w.path("o.git")).unwrap();
    p.folay(&["pull"]);
    assert_eq!(p.read("A"), "1");
}

#[test]
fn a_checkout_you_have_is_used_where_it_is() {
    let w = World::new();
    let url = w.remote("o", &[("me/app/A", "1"), ("K", "k")]);
    let c = w.checkout(&url, "overlays");
    c.write("K", "unfinished");
    c.write("L", "unfinished");
    c.git(&["add", "L"]);
    let p = mono(&w, "app", c.path().to_str().unwrap());
    assert!(!p.exists(".git/folay/layers/mine"));
    p.write("A", "2");
    p.write("N", "new");
    p.folay(&["add", "N"]);
    p.folay(&["push", "-m", "note"]);
    assert_eq!(c.git(&["log", "-1", "--format=%s"]), "note");
    assert_eq!(c.git(&["show", "--format=", "--name-only", "HEAD"]), "me/app/A\nme/app/N");
    assert_eq!(c.git(&["status", "--porcelain"]), "M K\nA  L");
    assert_eq!(w.checkout(&url, "after").read("me/app/N"), "new");
}

#[test]
fn edits_follow_the_branch_of_an_existing_checkout() {
    let w = World::new();
    let c = w.checkout(&w.remote("o", &[("A", "one"), ("B", "two")]), "mine");
    let p = w.project("app");
    p.folay(&["clone", "../mine", "--place", "copy"]);
    p.write("A", "saved on main");
    p.folay(&["status"]);
    p.write("B", "typed on main");

    c.git(&["switch", "-qc", "dev"]);
    p.folay(&["push"]);
    assert_eq!(c.git(&["diff", "main", "dev"]), "");
    assert_eq!((p.read("A").as_str(), p.read("B").as_str()), ("one", "two"));

    c.git(&["switch", "-q", "main"]);
    c.git(&["commit", "--allow-empty", "-qm", "advance main"]);
    p.folay(&["push"]);
    assert_eq!(c.git(&["show", "main:A"]), "saved on main");
    assert_eq!(c.git(&["show", "main:B"]), "typed on main");
}

#[test]
fn an_unavailable_checkout_keeps_its_branch_and_edits() {
    let w = World::new();
    let c = w.checkout(&w.remote("o", &[("A", "one")]), "mine");
    let p = w.project("app");
    p.folay(&["clone", "../mine", "--place", "copy"]);
    std::fs::rename(c.path(), w.path("gone")).unwrap();
    p.write("A", "edited offline");
    p.folay_fails(&["push"]);
    assert_eq!(p.read("A"), "edited offline");
    std::fs::rename(w.path("gone"), c.path()).unwrap();
    p.folay(&["push"]);
    assert_eq!(c.git(&["show", "main:A"]), "edited offline");
}

#[test]
fn an_empty_repository_and_a_new_branch_are_filled() {
    let w = World::new();
    let (empty, full) = (w.remote("empty", &[]), w.remote("full", &[("other", "1")]));
    for (url, name, branch) in [(&empty, "app", "main"), (&full, "web", "folay/web")] {
        let p = w.project(name);
        p.folay(&["clone", url, "--name", "mine", "--place", "copy", "--ref", branch]);
        assert!(!p.exists("other"));
        p.write("A", "1");
        p.folay(&["add", "A"]);
        p.folay(&["push"]);
        let c = w.checkout(url, &format!("{name}-after"));
        c.git(&["checkout", "-q", branch]);
        assert_eq!((c.read("A").as_str(), c.exists("other")), ("1", false));
    }
}

#[test]
fn a_tag_can_be_read_and_not_written() {
    let w = World::new();
    let url = w.remote("o", &[("A", "1")]);
    let c = w.checkout(&url, "c");
    c.git(&["tag", "v1"]);
    c.git(&["push", "-q", "origin", "v1"]);
    c.write("A", "2");
    c.publish("2");
    let p = w.project("app");
    p.folay(&["clone", &url, "--place", "copy", "--ref", "v1"]);
    p.folay(&["pull"]);
    assert_eq!(p.read("A"), "1");
    p.write("A", "3");
    assert!(p.folay_fails(&["push"]).contains("v1"));
    assert_eq!(p.read("A"), "3");
}

#[cfg(unix)]
#[test]
fn a_staged_link_is_checked_relative_to_the_layer_before_push() {
    let w = World::new();
    let url = w.remote("mine", &[("me/app/A", "base")]);
    let p = mono(&w, "app", &url);
    let repo = p.at(".git/folay/layers/mine/me/app");
    std::os::unix::fs::symlink("../outside", repo.path().join("B")).unwrap();
    repo.git(&["add", "B"]);
    let error = p.folay_fails(&["push"]);
    assert!(error.contains('B') && error.contains("outside"), "{error}");
    assert!(!w.checkout(&url, "other").exists("me/app/B"));
    assert_eq!(repo.git(&["diff", "--cached", "--name-only"]), "me/app/B");
    repo.git(&["commit", "-qm", "local"]);
    assert!(p.folay_fails(&["push"]).contains("outside"));
    assert!(!w.checkout(&url, "after-commit").exists("me/app/B"));
}

#[cfg(unix)]
#[test]
fn a_file_link_clash_is_resolved_at_its_original_path() {
    for side in ["merge", "mine", "theirs"] {
        let w = World::new();
        let url = w.remote("o", &[("me/app/A", "base"), ("me/app/B", "target")]);
        let p = mono(&w, "app", &url);
        p.folay(&["config", "--to", "local", "layer.mine.conflict", side]);
        p.write("A", "local");
        let other = w.checkout(&url, "other");
        other.git(&["rm", "me/app/A"]);
        std::os::unix::fs::symlink("B", other.path().join("me/app/A")).unwrap();
        other.publish("link A");
        if side == "merge" {
            assert!(p.folay_fails(&["pull"]).contains('A'));
            assert!(p.folay_fails(&["push"]).contains('A'));
        } else {
            p.folay(&["pull"]);
            p.folay(&["push"]);
            other.git(&["pull", "-q"]);
            let expected = if side == "mine" { "local" } else { "target" };
            assert_eq!(p.read("A"), expected);
            assert_eq!(other.read("me/app/A"), expected);
        }
        assert_eq!(other.git(&["ls-files"]), "me/app/A\nme/app/B", "{side}");
        assert!(!p.exists("A~Stashed changes"));
    }
}

#[test]
fn dry_run_compares_the_upstream_and_fork_directories() {
    let w = World::new();
    let up = w.remote("up", &[("base/A", "old"), ("other", "outside")]);
    let fork = w.remote("fork", &[("copy/A", "old")]);
    let p = w.project("app");
    p.local(&format!(
        "stack = [\"fork\"]\n[layer.corp]\nfrom = '{up}'\ndir = 'base'\n\
         [layer.fork]\nfrom = '{fork}'\ndir = 'copy'\nupstream = 'corp'\n"
    ));
    p.folay(&["pull"]);
    let c = w.checkout(&up, "peer");
    c.write("base/A", "new");
    c.write("other", "changed outside");
    c.publish("update");
    let preview = p.folay(&["--dry-run", "pull"]);
    assert!(preview.contains("newer versions of A"), "{preview}");
    assert!(!preview.contains("other"), "{preview}");
    assert_eq!(p.read("A"), "old");
    p.folay(&["pull"]);
    assert_eq!(p.read("A"), "new");
}

#[test]
fn a_pull_preview_leaves_the_checkouts_refs_and_object_store_untouched() {
    let w = World::new();
    let url = w.remote("o", &[("me/app/A", "initial")]);
    let peer = w.checkout(&url, "peer");
    peer.write("me/app/A", "old");
    peer.publish("shallow boundary");
    peer.git(&["clone", "-q", "--depth=1", &url, "../checkout"]);
    let checkout = peer.at("../checkout");
    checkout.git(&["remote", "set-url", "origin", "../o.git"]);
    let p = mono(&w, "app", checkout.path().to_str().unwrap());
    peer.write("me/app/A", "new");
    peer.write("me/other/B", "outside");
    peer.publish("update");
    let incoming = peer.git(&["rev-parse", "HEAD"]);
    let refs = checkout.git(&["show-ref"]);
    checkout.write(".git/FETCH_HEAD", "prior fetch\n");
    let preview = p.folay(&["-n", "pull"]);
    assert!(preview.contains("newer versions of A") && !preview.contains('B'), "{preview}");
    assert_eq!(checkout.read(".git/FETCH_HEAD"), "prior fetch\n");
    assert_eq!(checkout.git(&["show-ref"]), refs);
    checkout.git_fails(&["cat-file", "-e", &incoming]);
    assert_eq!(checkout.read("me/app/A"), "old");
    p.folay(&["pull"]);
    assert_eq!(p.read("A"), "new");
}

#[test]
fn a_layer_can_move_to_another_address() {
    let w = World::new();
    let p = mono(&w, "app", &w.remote("o", &[("me/app/A", "1")]));
    let new = w.remote("n", &[("me/app/A", "2")]);
    p.write("A", "edit");
    assert!(p.folay_fails(&["config", "--to", "local", "layer.mine.from", &new]).contains("not pushed"));
    p.write("A", "1");
    p.folay(&["config", "--to", "local", "layer.mine.from", &new]);
    assert_eq!(p.read("A"), "2");
}

#[test]
fn settings_and_environment_of_a_layer_reach_git() {
    let w = World::new();
    let url = w.remote("o", &[("me/app/A", "1")]);
    let p = mono(&w, "app", &url);
    p.folay(&["config", "--to", "local", "layer.mine.git.\"user.email\"", "me@corp.example"]);
    p.folay(&["config", "--to", "local", "layer.mine.env.GIT_COMMITTER_NAME", "Corp"]);
    p.write("A", "2");
    p.folay(&["push"]);
    assert_eq!(w.checkout(&url, "c").git(&["log", "-1", "--format=%ae %cn"]), "me@corp.example Corp");
}

#[test]
fn rm_layer_keeps_what_was_not_pushed() {
    let w = World::new();
    let url = w.remote("o", &[("me/app/A", "1")]);
    let (p, q) = (mono(&w, "app", &url), mono(&w, "second/app", &url));
    p.folay(&["rm", "--layer", "mine"]);
    assert!(!p.exists("A") && !p.exists(".git/folay/layers/mine"));
    q.write("A", "2");
    assert!(q.folay(&["rm", "--layer", "mine"]).contains("not pushed"));
    assert_eq!(q.read(".git/folay/layers/mine/me/app/A"), "2");
}

/// Programs that add transports to git, such as the one of Radicle, can refuse repositories with files left out.
#[cfg(unix)]
#[test]
fn a_transport_that_is_not_gits_own_gets_a_complete_repository() {
    let w = World::new();
    w.remote("o", &[("me/app/A", "1")]);
    let own = mono(&w, "app", &w.url("o"));
    assert!(own.read(".git/folay/layers/mine/.git/config").contains("partial"));

    let p = w.project("second/app");
    let address = format!("ext::git %s {}", w.path("o.git").display());
    let allow = ["-c", "layer.mine.git.\"protocol.ext.allow\"=always"];
    p.folay(&[&allow, &["clone", &address, "--name", "mine", "--dir", "me/app"][..]].concat());
    assert_eq!(p.read("A"), "1");
    assert!(!p.read(".git/folay/layers/mine/.git/config").contains("partial"));
}

#[test]
fn one_layer_can_be_pulled_alone() {
    let w = World::new();
    let p = w.project("app");
    for (name, file) in [("one", "A"), ("two", "B")] {
        p.folay(&["clone", &w.remote(name, &[(file, "1")])]);
        let c = w.checkout(&w.url(name), &format!("{name}-c"));
        c.write(file, "2");
        c.publish("2");
    }
    p.folay(&["pull", "two"]);
    assert_eq!((p.read("A").as_str(), p.read("B").as_str()), ("1", "2"));
    assert!(p.folay_fails(&["pull", "three"]).contains("three"));
}

#[test]
fn using_an_existing_checkout_fetches_new_commits_before_placing_files() {
    let w = World::new();
    let url = w.remote("mine", &[("me/app/file", "before")]);
    let old = w.checkout(&url, "old");
    let other = w.checkout(&url, "other");
    other.write("me/app/file", "after");
    other.publish("newer");
    let p = mono(&w, "app", old.path().to_str().unwrap());
    assert_eq!(p.read("file"), "after");
    assert_eq!(p.git(&["status", "--porcelain"]), "");
}

/// A fork in a folder whose A has other changes than its upstream's.
fn forked(fork: &str, upstream: &str) -> (World, Dir) {
    let w = World::new();
    let text = "1\n2\n3\n4\n5\n";
    let (up, own) = (w.remote("up", &[("A", text)]), w.remote("own", &[("fork/A", text), ("other/N", "1\n")]));
    let p = w.project("app");
    p.local(&format!("stack = ['mine']\n[layer.mine]\nfrom = '{own}'\ndir = 'fork'\nupstream = '{up}'\n"));
    p.folay(&["sync"]);
    let c = w.checkout(&up, "c");
    c.write("A", upstream);
    c.write("New", "new\n");
    c.publish("upstream");
    p.write("A", fork);
    (w, p)
}

#[test]
fn a_fork_in_a_folder_merges_whatever_git_is_told_about_fast_forwards() {
    let (w, p) = forked("mine\n2\n3\n4\n5\n", "1\n2\n3\n4\ntheirs\n");
    for ff in ["only", "false"] {
        p.git(&["config", "--global", "merge.ff", ff]);
        p.folay(&["push"]);
        p.folay(&["sync"]);
        assert_eq!((p.read("A").as_str(), p.read("New").as_str()), ("mine\n2\n3\n4\ntheirs\n", "new\n"));
    }
    assert_eq!(w.folder("own.git", &[]).git(&["ls-tree", "-r", "--name-only", "main"]), "fork/A\nfork/New\nother/N");
}

#[cfg(unix)]
#[test]
fn a_round_never_marks_a_clash_of_commits_in_a_file() {
    let (w, p) = forked("mine\n2\n3\n4\n5\n", "theirs\n2\n3\n4\n5\n");
    let rebased = both_edit(("1", "theirs"), ("5", "5"), "rebase");
    let commit = |p: &Dir| {
        p.write("A", "mine\n2\n3\n4\n5\n");
        p.folay(&["git", "commit", "-qam", "by the user"]);
    };
    commit(&p);
    commit(&rebased.2);
    for (w, p) in [(&w, &p), (&rebased.0, &rebased.2)] {
        let path = w.path_with_git("git \"$@\"; code=$?; grep -qs '<<<<' \"$FILE\" && touch \"$SEEN\"; exit $code");
        let (file, seen) = (p.path().join("A"), w.path("seen"));
        let env = [("PATH", path.as_os_str()), ("FILE", file.as_os_str()), ("SEEN", seen.as_os_str())];
        assert!(!p.spawn_folay(&["sync"], &env).wait().unwrap().success());
        assert!(!seen.exists());
        assert_eq!(p.read("A"), "mine\n2\n3\n4\n5\n");
    }
}
