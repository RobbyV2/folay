use serde_json::json;

use crate::world::{Dir, World};

/// How a device can have the overlay repository.
const KINDS: [&str; 4] = ["checkout", "clone", "copy", "inplace"];
const TEXT: &str = "1\n2\n3\n4\n5\n";

/// Devices with one project each and the same overlay.
fn devices(kind: &str, settings: &str, names: &[&str]) -> (World, Vec<Dir>) {
    let w = World::new();
    let dir = if kind == "inplace" { "" } else { "app/" };
    let url = w.remote("ov", &[(&format!("{dir}A"), TEXT), (&format!("{dir}B"), TEXT)]);
    let device = |name: &&str| {
        let p = w.project(&format!("{name}/app"));
        let from = match kind {
            "checkout" => w.checkout(&url, &format!("{name}/overlays")).path().display().to_string(),
            _ => url.clone(),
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
    };
    let devices = names.iter().map(device).collect();
    (w, devices)
}

fn remote(w: &World, kind: &str, path: &str) -> String {
    let dir = if kind == "inplace" { "" } else { "app/" };
    w.folder("ov.git", &[]).git(&["show", &format!("main:{dir}{path}")])
}

fn change(device: &Dir, path: &str, line: &str, to: &str) {
    device.write(path, &device.read(path).replace(&format!("{line}\n"), &format!("{to}\n")));
}

#[test]
fn simultaneous_pushes_build_one_line_of_commits() {
    for kind in KINDS {
        let (w, d) = devices(kind, "", &["one", "two", "three"]);
        for (device, line) in d.iter().zip(["1", "3", "5"]) {
            change(device, "A", line, &format!("changed {line}"));
        }
        for command in ["push", "pull"] {
            for device in &d {
                device.folay(&[command]);
            }
        }
        for device in &d {
            assert_eq!(device.read("A"), "changed 1\n2\nchanged 3\n4\nchanged 5\n", "{kind}");
        }
        let ov = w.folder("ov.git", &[]);
        assert_eq!(ov.git(&["rev-list", "--count", "main"]), "4", "{kind}");
        assert_eq!(ov.git(&["rev-list", "--merges", "main"]), "", "{kind}");
    }
}

#[test]
fn a_push_that_cannot_send_leaves_edits_and_no_commit() {
    for kind in KINDS {
        let (w, d) = devices(kind, "", &["one", "two"]);
        let (gone, there) = (w.path("gone.git"), w.path("ov.git"));
        std::fs::rename(&there, &gone).unwrap();
        d[0].write("A", "offline\n");
        d[0].write("N", "new\n");
        d[0].folay(&["add", "N"]);
        for _ in 0..2 {
            d[0].folay_fails(&["push"]);
            assert_eq!(d[0].status().of("A", "marks"), json!(["edited"]), "{kind}");
            assert_eq!(d[0].folay(&["git", "rev-list", "--count", "HEAD"]), "1", "{kind}");
        }
        std::fs::rename(&gone, &there).unwrap();
        change(&d[1], "B", "1", "meanwhile");
        d[1].folay(&["push"]);
        d[0].folay(&["push"]);
        assert_eq!((remote(&w, kind, "A").as_str(), remote(&w, kind, "N").as_str()), ("offline", "new"), "{kind}");
        assert!(d[0].read("B").starts_with("meanwhile"), "{kind}");
    }
}

#[test]
fn two_devices_can_fill_an_empty_repository() {
    for settings in ["dir = 'app'\n", ""] {
        let w = World::new();
        let url = w.remote("ov", &[]);
        let device = |name: &str| {
            let p = w.project(&format!("{name}/app"));
            p.local(&format!("stack = ['mine']\n[layer.mine]\nfrom = '{url}'\n{settings}"));
            p.write(name, "text\n");
            p.folay(&["add", name]);
            p
        };
        let (a, b) = (device("one"), device("two"));
        a.folay(&["push"]);
        b.folay(&["push"]);
        a.folay(&["pull"]);
        assert!(a.exists("two") && b.exists("one"), "{settings}");
    }
}

#[test]
fn rules_that_two_devices_add_come_together() {
    for kind in KINDS {
        let (_w, d) = devices(kind, "", &["one", "two"]);
        d[0].folay(&["config", "paths.\"docs/\"", "true"]);
        d[1].folay(&["config", "paths.\"notes/\"", "true"]);
        for device in [&d[0], &d[1], &d[0]] {
            device.folay(&["push"]);
            device.folay(&["pull"]);
        }
        for device in &d {
            let text = device.read("folay.toml");
            assert!(text.contains("docs/") && text.contains("notes/") && !text.contains("<<<"), "{kind} {text}");
        }
    }
}

#[test]
fn a_side_decides_only_about_the_lines_that_clash() {
    for kind in KINDS {
        for (side, line) in [("mine", "here"), ("theirs", "there")] {
            let (w, d) = devices(kind, &format!("conflict = '{side}'\n"), &["one", "two"]);
            change(&d[0], "A", "1", "there");
            change(&d[0], "A", "5", "end");
            change(&d[1], "A", "1", "here");
            change(&d[1], "A", "3", "middle");
            d[0].folay(&["push"]);
            d[1].folay(&["push"]);
            let expected = format!("{line}\n2\nmiddle\n4\nend");
            assert_eq!(remote(&w, kind, "A"), expected, "{kind} {side}");
            assert_eq!(d[1].exists(".git/folay/set-aside/mine/A"), side == "theirs", "{kind}");
        }
    }
}

#[test]
fn an_edit_merges_from_the_version_it_started_from() {
    // A copy placed long ago is edited after its layer moved on, here through another project on the same checkout.
    let (w, d) = devices("checkout", "place = 'copy'\n", &["one", "two"]);
    change(&d[1], "A", "1", "one");
    d[1].folay(&["push"]);
    w.folder("one/overlays", &[]).git(&["pull", "-q"]);
    change(&d[0], "A", "5", "five");
    d[0].folay(&["push"]);
    assert_eq!(remote(&w, "checkout", "A"), "one\n2\n3\n4\nfive");
}

#[test]
fn one_repository_gets_one_name_from_an_address_and_from_a_checkout() {
    let w = World::new();
    let url = w.remote("Notes", &[("A", "1")]);
    w.checkout(&url, "somewhere/else");
    for (name, source) in [("a", url.as_str()), ("b", "../somewhere/else")] {
        let p = w.project(name);
        p.folay(&["clone", source]);
        assert_eq!(p.status().0["layers"][0]["name"], "notes");
    }
}

#[test]
fn a_checkout_without_a_tracking_branch_still_finds_its_remote() {
    let w = World::new();
    let url = w.remote("ov", &[]);
    let c = w.project("overlays");
    c.git(&["remote", "set-url", "origin", &url]);
    c.git(&["push", "-q", "origin", "main"]);
    let p = w.project("app");
    p.folay(&["clone", "../overlays", "--name", "mine"]);
    p.write("N", "new\n");
    p.folay(&["add", "N"]);
    p.folay(&["push"]);
    assert_eq!(w.folder("ov.git", &[]).git(&["show", "main:N"]), "new");
}

#[test]
fn a_merge_of_the_user_is_concluded_and_never_undone() {
    let (w, d) = devices("checkout", "pull = ['checkout']\n", &["one", "two"]);
    let c = w.folder("one/overlays", &[]);
    c.write("app/A", "by hand\n");
    c.git(&["commit", "-qam", "by hand"]);
    d[1].write("A", "elsewhere\n");
    d[1].folay(&["push"]);
    c.git_fails(&["pull", "-q", "--no-rebase"]);
    c.write("app/A", "both\n");
    d[0].git(&["switch", "-qc", "topic"]);
    assert_eq!(c.read("app/A"), "both\n");
    c.git(&["add", "app/A"]);
    d[0].git(&["switch", "-qc", "another"]);
    assert_eq!(c.read("app/A"), "both\n");
    d[0].folay(&["push"]);
    assert_eq!(remote(&w, "checkout", "A"), "both");
}

#[test]
fn a_clash_of_commits_elsewhere_in_a_checkout_is_named_and_left_alone() {
    let (w, d) = devices("checkout", "conflict = 'mine'\npull = ['checkout']\n", &["one", "two"]);
    let (c, other) = (w.folder("one/overlays", &[]), w.folder("two/overlays", &[]));
    for (repo, text) in [(&other, "theirs\n"), (&c, "ours\n")] {
        repo.write("lib/N", text);
        repo.git(&["add", "."]);
        repo.git(&["commit", "-qm", text]);
    }
    other.git(&["push", "-q"]);
    let error = d[0].folay_fails(&["pull"]);
    assert!(error.contains("lib/N"), "{error}");
    c.git(&["merge", "--abort"]);
    d[0].git(&["switch", "-qc", "topic"]);
    assert_eq!((c.read("lib/N").as_str(), c.git(&["status", "--porcelain"]).as_str()), ("ours\n", ""));
}

#[test]
fn an_edit_that_gives_way_to_a_removal_leaves_no_file_behind() {
    for kind in KINDS {
        for hand_over in [false, true] {
            let (_w, d) = devices(kind, "conflict = 'theirs'\n", &["one", "two"]);
            d[0].folay(&["rm", "A"]);
            d[0].folay(&["push"]);
            d[1].write("A", "edit\n");
            if hand_over {
                d[1].folay(&["git", "status"]);
            }
            d[1].folay(&["pull"]);
            assert!(!d[1].exists("A"), "{kind} {hand_over}");
            assert_eq!(d[1].read(".git/folay/set-aside/mine/A"), "edit\n", "{kind} {hand_over}");
        }
    }
}

#[test]
fn settings_that_wait_for_approval_are_mentioned() {
    let w = World::new();
    let url = w.remote("ov", &[("folay.toml", "[layer.ov]\npull = ['change']\n"), ("A", "1")]);
    let p = w.project("app");
    assert!(p.folay_notes(&["clone", &url]).contains("folay accept"));
    assert!(p.folay_notes(&["pull"]).contains("folay accept"));
    p.folay(&["accept", "--yes"]);
    assert!(!p.folay_notes(&["pull"]).contains("folay accept"));
}

#[cfg(target_os = "linux")]
#[test]
fn the_service_runs_folay_by_the_name_it_was_called_by() {
    let w = World::new();
    let p = w.project("app");
    let link = w.path("bin/folay");
    std::fs::create_dir(w.path("bin")).unwrap();
    std::os::unix::fs::symlink(env!("CARGO_BIN_EXE_folay"), &link).unwrap();
    p.program(link.to_str().unwrap(), &["service", "install"]);
    let unit = std::fs::read_to_string(w.path("home/config/systemd/user/folay.service")).unwrap();
    assert!(unit.contains(&format!("\"{}\" watch", link.display())), "{unit}");
}

#[test]
fn a_device_decides_when_it_syncs() {
    let w = World::new();
    let url = w.remote(
        "ov",
        &[("folay.toml", "[layer.mine]\npull = ['1m']\npush = ['change']\nconflict = 'mine'\n"), ("A", "1")],
    );
    w.user_config("[layer.mine]\npull = ['1h']\nconflict = 'theirs'\n");
    let p = w.project("app");
    p.folay(&["clone", &url, "--name", "mine", "--accept", "auto"]);
    let value = |key: &str| p.folay(&["config", &format!("layer.mine.{key}")]);
    assert_eq!(
        (value("pull"), value("push"), value("conflict")),
        (r#"["1h"]"#.into(), r#"["change"]"#.into(), "mine".into())
    );
    p.folay(&["config", "--to", "local", "layer.mine.pull", "[]"]);
    assert_eq!(value("pull"), "[]");

    let other = w.project("other");
    other.folay(&["clone", &url, "--accept", "auto"]);
    assert!(other.folay(&["status"]).contains("mine: ov has settings for it"));
}

#[test]
fn a_file_that_became_a_folder_reaches_the_other_device() {
    for kind in KINDS {
        let (_w, d) = devices(kind, "", &["one", "two"]);
        d[0].folay(&["config", "paths.\"docs/\"", "true"]);
        d[0].write("docs/plan", "a file\n");
        d[0].folay(&["push"]);
        d[1].folay(&["pull"]);
        assert_eq!(d[1].read("docs/plan"), "a file\n", "{kind}");
        d[0].folay(&["rm", "docs/plan"]);
        d[0].write("docs/plan/part", "in a folder\n");
        for device in [&d[0], &d[1], &d[0]] {
            device.folay(&["push"]);
            device.folay(&["pull"]);
        }
        assert_eq!(d[1].read("docs/plan/part"), "in a folder\n", "{kind}");
    }
}

/// `name` with a file or a folder in the place of what was there.
fn put_anew(device: &Dir, name: &str) {
    let first = device.path().join(name.split('/').next().unwrap());
    let _ = std::fs::remove_file(&first).or_else(|_| std::fs::remove_dir_all(&first));
    device.write(name, name);
}

#[test]
fn a_file_becomes_a_folder_and_a_file_again() {
    for kind in KINDS {
        let (w, d) = devices(kind, "[paths]\nA = true\n'A/' = true\n", &["one", "two"]);
        d[1].write("A", "edited before");
        d[1].folay(&["push"]);
        d[0].folay(&["pull"]);
        for (from, name) in [(0, "A/part"), (1, "A"), (0, "A/x/y"), (1, "A/x")] {
            put_anew(&d[from], name);
            for device in [&d[from], &d[1 - from]] {
                device.folay(&["push"]);
                device.folay(&["pull"]);
                assert_eq!((device.read(name), remote(&w, kind, name)), (name.to_owned(), name.to_owned()), "{kind}");
            }
        }
        assert!(!d[0].exists(".git/folay/set-aside") && !d[1].exists(".git/folay/set-aside"), "{kind}");
    }
}

#[test]
fn a_file_and_a_folder_of_one_name_wait_for_a_decision() {
    let try_out = |kind: &str, theirs: &str, ours: &str| {
        let case = format!("{kind} {theirs} {ours}");
        let (w, d) = devices(kind, "[paths]\nA = true\n'A/' = true\nN = true\n'N/' = true\n", &["one", "two"]);
        put_anew(&d[0], theirs);
        d[0].folay(&["push"]);
        put_anew(&d[1], ours);
        d[1].write("B", "1");
        for _ in 0..2 {
            assert!(d[1].folay_fails(&["push"]).contains("It waits"), "{case}");
        }
        d[0].folay(&["pull"]);
        assert_eq!((d[0].read(theirs).as_str(), d[0].read("B").as_str()), (theirs, "1"), "{case}");
        assert_eq!((d[1].read(ours).as_str(), d[1].status().of(ours, "marks")), (ours, json!(["edited", "clash"])));

        let side = if kind == "copy" { "theirs" } else { "mine" };
        d[1].folay(&["config", "--to", "local", &format!("paths.'{ours}'.conflict"), side]);
        d[1].folay(&["push"]);
        d[0].folay(&["pull"]);
        let (left, gone) = if side == "mine" { (ours, theirs) } else { (theirs, ours) };
        for device in &d {
            assert_eq!(
                (device.read(left).as_str(), device.status().0["problems"].clone()),
                (left, json!({})),
                "{case}"
            );
        }
        assert_eq!(remote(&w, kind, left), left, "{case}");
        assert!(d[1].exists(&format!(".git/folay/set-aside/mine/{gone}")), "{case}");
    };
    std::thread::scope(|scope| {
        for kind in KINDS {
            scope.spawn(move || {
                try_out(kind, "A", "A/part");
                try_out(kind, "A/part", "A");
                try_out(kind, "N", "N/part");
                try_out(kind, "N/part", "N");
            });
        }
    });
}

#[cfg(unix)]
#[test]
fn a_save_while_a_clash_arrives_is_the_latest_edit() {
    for kind in KINDS {
        let (w, d) = devices(kind, "pull = ['1h']\n", &["one", "two"]);
        change(&d[0], "A", "1", "one");
        d[0].folay(&["push"]);
        change(&d[1], "A", "1", "two");
        // This git saves the file once the arrived commit is there.
        let path = w.path_with_git(
            "git \"$@\" || exit\n\
             case \"$*\" in *read-tree*) mkdir \"$ONCE\" 2>&- && printf 'one\\n2\\n3\\n4\\nlast\\n' > \"$FILE\";; esac; exit 0",
        );
        let (once, file) = (w.path("once"), d[1].path().join("A"));
        let env = [("PATH", path.as_os_str()), ("ONCE", once.as_os_str()), ("FILE", file.as_os_str())];
        d[1].spawn_folay(&["sync"], &env).wait().unwrap();
        assert!(once.exists(), "{kind}");
        d[1].folay(&["push"]);
        for text in [d[1].read("A").trim(), &remote(&w, kind, "A")] {
            assert_eq!(text, "one\n2\n3\n4\nlast", "{kind}");
        }
    }
}

#[test]
fn only_private_clones_have_their_stale_git_locks_removed() {
    for (kind, data) in [
        ("checkout", "../overlays/.git"),
        ("clone", ".git/folay/layers/mine/.git"),
        ("inplace", ".git/folay/layers/mine"),
    ] {
        let (_w, d) = devices(kind, "", &["one", "two"]);
        d[0].write("A", "1");
        d[0].folay(&["push"]);
        // A git in a checkout can hold its lock as long as an editor is open.
        let locks = ["index.lock", "HEAD.lock", "refs/heads/main.lock", "packed-refs.lock"];
        let old = std::time::SystemTime::now() - std::time::Duration::from_secs(60);
        for name in ["folay.lock"].into_iter().chain(locks) {
            d[1].write(&format!("{data}/{name}"), "1");
            let file = std::fs::File::options().write(true).open(d[1].path().join(data).join(name)).unwrap();
            file.set_modified(old).unwrap();
        }
        if kind == "checkout" {
            let error = d[1].folay_fails(&["pull"]);
            assert!(error.contains("index.lock"), "{error}");
            for name in locks {
                let file = d[1].path().join(data).join(name);
                assert_eq!(std::fs::read_to_string(&file).unwrap(), "1");
                std::fs::remove_file(file).unwrap();
            }
        }
        d[1].folay(&["pull"]);
        assert_eq!(d[1].read("A"), "1", "{kind}");
    }
}

#[cfg(unix)]
#[test]
fn an_atomic_save_while_news_arrive_merges_with_them() {
    for kind in ["checkout", "clone"] {
        let (w, d) = devices(kind, "pull = ['1h']\n", &["one", "two"]);
        let nine = "1\n2\n3\n4\n5\n6\n7\n8\n9\n";
        d[0].write("A", nine);
        d[0].folay(&["push"]);
        d[1].folay(&["pull"]);
        change(&d[0], "A", "9", "nine");
        d[0].folay(&["push"]);
        change(&d[1], "A", "1", "one");
        d[1].folay(&["status"]);
        let path = w.path_with_git(
            "git \"$@\" || exit\n\
             case \"$*\" in *read-tree*) mkdir \"$ONCE\" 2>&- && printf 'one\\n2\\n3\\n4\\nfive\\n6\\n7\\n8\\n9\\n' > \"$FILE.new\" \
             && mv \"$FILE.new\" \"$FILE\";; esac; exit 0",
        );
        let (once, file) = (w.path("once"), d[1].path().join("A"));
        let env = [("PATH", path.as_os_str()), ("ONCE", once.as_os_str()), ("FILE", file.as_os_str())];
        d[1].spawn_folay(&["sync"], &env).wait().unwrap();
        d[1].folay(&["push"]);
        assert_eq!(remote(&w, kind, "A"), "one\n2\n3\n4\nfive\n6\n7\n8\nnine", "{kind}");
    }
}

#[test]
fn saves_through_a_link_and_over_it_follow_each_other() {
    for kind in ["checkout", "clone"] {
        let (w, d) = devices(kind, "", &["one"]);
        for round in ["first", "second"] {
            for number in ["1", "2"] {
                d[0].write("A", &format!("{round} {number} through the link\n"));
                d[0].replace("A", &format!("{round} {number} over the link\n"));
                if number == "1" {
                    d[0].folay(&["status"]);
                }
            }
            d[0].folay(&["push"]);
            assert_eq!(remote(&w, kind, "A"), format!("{round} 2 over the link"), "{kind}");
        }
    }
}

/// A round on the first device, whose checkout is `c`. The script runs there once, when folay starts a git whose
/// arguments begin with `at`. Returns whether the round went well.
#[cfg(unix)]
fn sync_while(w: &World, device: &Dir, c: &Dir, at: &str, script: &str) -> bool {
    let path = w.path_with_git(&format!(
        "case \"$*\" in {at}*) mkdir \"$ONCE\" 2>&- && (unset GIT_INDEX_FILE; cd \"$REPO\" && {script}) >&2;; esac\n\
         exec git \"$@\""
    ));
    let once = w.path("once");
    let env = [("PATH", path.as_os_str()), ("ONCE", once.as_os_str()), ("REPO", c.path().as_os_str())];
    let status = device.spawn_folay(&["sync"], &env).wait().unwrap();
    std::fs::remove_dir(&once).unwrap_or_else(|_| panic!("no git ran with {at}"));
    status.success()
}

/// Two devices, and the checkout of the first with two more files in another folder.
#[cfg(unix)]
fn with_other_files() -> (World, Vec<Dir>, Dir) {
    let (w, d) = devices("checkout", "", &["one", "two"]);
    let c = w.folder("one/overlays", &[("other/x", "old\n"), ("other/y", "old\n")]);
    c.publish("other files");
    d[1].folay(&["pull"]);
    (w, d, c)
}

#[cfg(unix)]
const COMMIT: &str =
    "echo mine > other/mine && echo new > other/x && git add other && git commit -qm 'by the user' -- other";

/// Ends folay and its git.
#[cfg(unix)]
const KILL: &str = "kill -9 $PPID $$";

#[cfg(unix)]
#[test]
fn news_from_an_interrupted_pull_never_becomes_an_edit() {
    for kind in KINDS {
        let (w, d) = devices(kind, "[paths]\n'notes/' = true\n", &["one", "two"]);
        d[0].write("notes/mine", "mine\n");
        change(&d[1], "A", "5", "news");
        d[1].write("notes/other", "other\n");
        d[1].folay(&["push"]);
        // The files and the index have moved but the branch has not.
        assert!(!sync_while(&w, &d[0], &d[0], "*'update-ref -m folay pull --stdin'", KILL));
        d[1].write("A", TEXT);
        d[1].folay(&["rm", "notes/other"]);
        d[1].folay(&["push"]);
        d[0].folay(&["sync"]);
        assert_eq!(remote(&w, kind, "notes/mine"), "mine", "{kind}");
        assert_eq!(remote(&w, kind, "A"), TEXT.trim(), "{kind}");
        d[1].folay(&["pull"]);
        for device in &d {
            assert!(!device.exists("notes/other"), "{kind}");
            assert_eq!(device.read("A"), TEXT, "{kind}");
        }
    }
}

#[cfg(unix)]
#[test]
fn a_shorter_save_is_not_an_interrupted_git_write() {
    for (at, save_after) in
        [("'ls-files -z -o'", false), ("'read-tree -m -u'", false), ("'update-ref -m folay pull --stdin'", true)]
    {
        let (w, d) = devices("checkout", "conflict = 'mine'\n", &["one", "two"]);
        let c = w.folder("one/overlays", &[]);
        d[1].write("A", "beginning\nend\n");
        d[1].folay(&["push"]);
        let save = || c.write("app/A", "beginning\n");
        if !save_after {
            save();
        }
        assert!(!sync_while(&w, &d[0], &c, at, KILL));
        if save_after {
            save();
        }
        d[0].folay(&["sync"]);
        assert_eq!(remote(&w, "checkout", "A"), "beginning", "{at}");
    }
}

#[cfg(unix)]
#[test]
fn a_git_killed_after_truncating_a_file_does_not_publish_the_empty_file() {
    let (w, d) = devices("clone", "", &["one", "two"]);
    let c = w.folder("one/app/.git/folay/layers/mine", &[]);
    d[1].write("A", "news\n");
    d[1].folay(&["push"]);
    assert!(!sync_while(&w, &d[0], &c, "*'read-tree -m -u'", &format!(": > app/A; {KILL}")));
    assert_eq!(c.read("app/A"), "");
    d[1].write("A", TEXT);
    d[1].folay(&["push"]);
    d[0].folay(&["sync"]);
    assert_eq!(d[0].read("A"), TEXT);
    assert_eq!(remote(&w, "clone", "A"), TEXT.trim());
}

#[cfg(unix)]
#[test]
fn an_interrupted_push_preserves_the_users_staging() {
    for kind in ["clone", "copy", "inplace"] {
        let (w, d) = devices(kind, "", &["one"]);
        d[0].write("A", "selected\n");
        d[0].folay(&["git", "add", "A"]);
        d[0].write("A", "later\n");
        d[0].write("B", "unsent\n");
        assert!(!sync_while(&w, &d[0], &d[0], "*'push --porcelain'", KILL));
        d[0].folay(&["push"]);
        assert_eq!(remote(&w, kind, "A"), "selected", "{kind}");
        assert_eq!(remote(&w, kind, "B"), TEXT.trim(), "{kind}");
        assert_eq!(d[0].read("A"), "later\n", "{kind}");
        assert_eq!(d[0].read("B"), "unsent\n", "{kind}");
    }
}

#[test]
fn the_command_for_a_clash_works_from_the_layers_folder() {
    let (w, d) = devices("checkout", "", &["one", "two"]);
    let c = w.folder("one/overlays", &[]);
    c.write("app/A", "here\n");
    c.git(&["commit", "-qam", "by hand"]);
    d[1].write("A", "there\n");
    d[1].folay(&["push"]);
    let error = d[0].folay_fails(&["pull"]);
    assert!(error.contains("folay git -l mine add :/app/A"), "{error}");
    assert!(d[0].folay(&["status"]).contains("folay git -l mine add :/app/A"));
    c.write("app/A", "both\n");
    d[0].folay(&["git", "add", ":/app/A"]);
    d[0].folay(&["push"]);
    assert_eq!(remote(&w, "checkout", "A"), "both");
    assert!(!d[0].folay(&["status"]).contains("changed on both sides"));
}

#[cfg(unix)]
#[test]
fn a_commit_of_the_user_during_a_pull_stays() {
    for at in ["'ls-files -z -o'", "read-tree", "'update-ref -m folay pull --stdin'"] {
        let (w, d, c) = with_other_files();
        d[1].write("A", "news\n");
        d[1].folay(&["push"]);
        assert!(sync_while(&w, &d[0], &c, at, COMMIT), "{at}");
        assert_eq!((c.read("other/x").as_str(), c.read("other/mine").as_str()), ("new\n", "mine\n"), "{at}");
        assert_eq!(c.git(&["show", "HEAD:other/x"]), "new", "{at}");
        assert_eq!((d[0].read("A").as_str(), c.git(&["status", "--porcelain"]).as_str()), ("news\n", ""), "{at}");
        assert_eq!(c.git(&["for-each-ref", "refs/folay/recovery"]), "", "{at}");
    }
}

#[cfg(unix)]
#[test]
fn a_commit_of_the_user_during_a_push_is_not_reverted() {
    let whole_index = COMMIT.trim_end_matches(" -- other");
    let moves = "'update-ref -m folay push'";
    for (at, script) in [("add", COMMIT), ("commit", COMMIT), ("push", COMMIT), (moves, whole_index)] {
        let (w, d, c) = with_other_files();
        d[0].write("A", "edit\n");
        assert!(sync_while(&w, &d[0], &c, at, script), "{at}");
        d[0].write("A", "another\n");
        d[0].folay(&["sync"]);
        let ov = w.folder("ov.git", &[]);
        for (path, text) in [("app/A", "another"), ("other/x", "new"), ("other/mine", "mine")] {
            assert_eq!(ov.git(&["show", &format!("main:{path}")]), text, "{at}");
        }
        assert_eq!(ov.git(&["log", "--format=%s", "-n1", "main", "--", "other"]), "by the user", "{at}");
        // A commit that brought the first text back would add its lines once more.
        let changes = ov.git(&["log", "-p", "--format=", "main", "--", "app/A"]);
        assert_eq!(changes.lines().filter(|line| *line == "+1").count(), 1, "{at}");
        assert_eq!(c.git(&["status", "--porcelain"]), "", "{at}");
    }
}

#[cfg(unix)]
#[test]
fn a_push_sends_nothing_of_a_branch_that_was_switched_to() {
    for at in ["add", "commit", "push"] {
        let (w, d, c) = with_other_files();
        c.git(&["switch", "-qc", "wip"]);
        c.write("other/x", "not for others\n");
        c.git(&["commit", "-qam", "unfinished"]);
        c.git(&["switch", "-q", "main"]);
        d[0].write("A", "edit\n");
        sync_while(&w, &d[0], &c, at, "git switch -q wip");
        assert_eq!(c.git(&["log", "-n1", "--format=%s"]), "unfinished", "{at}");
        let ov = w.folder("ov.git", &[]);
        assert_eq!(ov.git(&["show", "main:other/x"]), "old", "{at}");
        assert_eq!(ov.git(&["show", "main:app/A"]) == "edit", at == "push", "{at}");
    }
}

#[cfg(unix)]
#[test]
fn a_pull_that_failed_leaves_the_next_merge_to_the_user() {
    let (w, d, c) = with_other_files();
    c.git(&["switch", "-qc", "side"]);
    c.write("other/x", "side\n");
    c.git(&["commit", "-qam", "side"]);
    c.git(&["switch", "-q", "main"]);
    c.write("other/x", "main\n");
    c.git(&["commit", "-qam", "main"]);
    d[1].write("A", "news\n");
    d[1].folay(&["push"]);
    c.write(".git/index.lock", "");
    d[0].folay_fails(&["sync"]);
    assert_eq!(c.git(&["for-each-ref", "refs/folay/recovery"]), "");
    std::fs::remove_file(c.path().join(".git/index.lock")).unwrap();
    // A run that was killed leaves its mark, and that names another commit.
    sync_while(&w, &d[0], &c, "read-tree", KILL);
    assert_ne!(c.git(&["for-each-ref", "refs/folay/recovery"]), "");
    c.git_fails(&["merge", "side"]);
    for text in ["by hand\n", "by hand and staged\n"] {
        c.write("other/x", text);
        if text.contains("staged") {
            c.git(&["add", "other/x"]);
        }
        d[0].folay_fails(&["pull"]);
        assert_eq!(c.read("other/x"), text);
        assert!(c.exists(".git/MERGE_HEAD"));
    }
    c.git(&["commit", "-qm", "merged"]);
    d[0].folay(&["sync"]);
    assert_eq!((d[0].read("A").as_str(), c.read("other/x").as_str()), ("news\n", "by hand and staged\n"));
}

#[cfg(unix)]
#[test]
fn a_push_that_was_killed_takes_back_its_own_commit_only() {
    for (at, script) in [("commit", "true"), ("push", "true"), ("push", COMMIT), ("push", "git \"$@\"")] {
        let (w, d, c) = with_other_files();
        d[0].write("A", "edit\n");
        assert!(!sync_while(&w, &d[0], &c, at, &format!("{script}; {KILL}")), "{at}");
        c.write("other/y", "new\n");
        c.git(&["commit", "-qm", "later", "--", "other/y"]);
        d[0].write("B", "edit\n");
        d[0].folay(&["sync"]);
        let ov = w.folder("ov.git", &[]);
        assert_eq!(ov.git(&["show", "main:other/y"]), "new", "{at}");
        assert_eq!(ov.git(&["show", "main:app/A"]), "edit", "{at}");
        assert_eq!(ov.git(&["log", "--format=%s", "-n1", "main", "--", "other/y"]), "later", "{at}");
        assert_eq!(c.git(&["status", "--porcelain"]), "", "{at}");
    }
}

#[test]
fn a_repository_in_the_folder_is_not_sent() {
    let (w, d) = devices("checkout", "", &["one", "two"]);
    let c = w.folder("one/overlays", &[]);
    let nested = w.checkout(&w.remote("nested", &[("file", "1")]), "one/overlays/app/nested");
    d[0].write("A", "edit\n");
    d[0].folay(&["sync"]);
    let ov = w.folder("ov.git", &[]);
    assert_eq!(ov.git(&["ls-tree", "-r", "--name-only", "main"]), "app/A\napp/B");
    // One that the user made a submodule changes without folay.
    c.git(&["submodule", "--quiet", "add", &w.url("nested"), "app/nested"]);
    c.git(&["commit", "-qm", "submodule"]);
    d[0].write("A", "2");
    d[0].folay(&["sync"]);
    let before = ov.git(&["ls-tree", "main:app", "nested"]);
    nested.write("file", "2");
    d[0].folay(&["sync"]);
    nested.git(&["commit", "-qam", "2"]);
    d[0].write("A", "3");
    d[0].folay(&["sync"]);
    d[1].folay(&["sync"]);
    assert_eq!((ov.git(&["ls-tree", "main:app", "nested"]), d[1].read("A").as_str()), (before, "3"));
}

/// Runs a script instead of `git upload-pack` for every remote called `origin`.
#[cfg(unix)]
fn serve_with(w: &World, script: &str) {
    let server = w.folder("server", &[("upload-pack", &format!("#!/bin/sh\n{script}\n"))]);
    let program = server.path().join("upload-pack");
    std::fs::set_permissions(&program, std::os::unix::fs::PermissionsExt::from_mode(0o755)).unwrap();
    server.git(&["config", "--global", "remote.origin.uploadpack", program.to_str().unwrap()]);
}

#[cfg(unix)]
#[test]
fn versions_are_merged_as_git_writes_them_to_the_disk() {
    for kind in ["checkout", "clone"] {
        let (w, d) = devices(kind, "", &["one", "two"]);
        // Attributes of a folder above the layer, and a filter that changes the size and would lead a link out of it.
        let c = w.checkout(&w.url("ov"), "first");
        c.git(&["config", "--global", "filter.slash.clean", "sed 's,^/,,'"]);
        c.git(&["config", "--global", "filter.slash.smudge", "sed 's,^,/,'"]);
        c.write(".gitattributes", "*.bat text eol=crlf\n*.sec filter=slash\n");
        for name in ["app/T.bat", "app/T.sec"] {
            c.write(name, &TEXT.replace('\n', " is a line\n"));
        }
        c.git(&["add", ".gitattributes"]);
        c.git(&["-c", "filter.slash.clean=cat", "add", "."]);
        std::os::unix::fs::symlink("T.sec", c.path().join("app/L.sec")).unwrap();
        c.publish("attributes");
        for device in &d {
            device.folay(&["sync"]);
        }
        assert!(d[1].read("T.bat").starts_with("1 is a line\r\n2"), "{kind}");
        assert!(d[1].read("T.sec").starts_with("/1 is a line\n/2"), "{kind}");
        for name in ["T.bat", "T.sec"] {
            for (device, line) in [(&d[0], "1 is"), (&d[1], "5 is")] {
                device.write(name, &device.read(name).replace(line, "a long word for this"));
            }
        }
        for device in [&d[0], &d[1], &d[0]] {
            device.folay(&["sync"]);
        }
        let merged = "a long word for this a line\n2 is a line\n3 is a line\n4 is a line\na long word for this a line";
        for name in ["T.bat", "T.sec"] {
            assert_eq!(remote(&w, kind, name), merged, "{kind} {name}");
            assert_eq!(d[0].read(name), d[1].read(name), "{kind} {name}");
        }
        d[0].write("T.sec", &d[0].read("T.sec").replace("3 is", "one"));
        d[1].write("T.sec", &d[1].read("T.sec").replace("3 is", "two"));
        d[0].folay(&["sync"]);
        d[1].folay_fails(&["sync"]);
        d[0].folay(&["sync"]);
        assert_eq!(remote(&w, kind, "T.sec"), merged.replace("3 is", "one"), "{kind}");
        assert_eq!(d[0].read("T.sec").matches("\n/").count(), 4, "{kind}");
        assert!(d[1].read("T.sec").contains("/two a line"), "{kind}");
    }
}

#[cfg(unix)]
#[test]
fn a_download_in_a_round_shows_that_it_goes_on() {
    let (w, d) = devices("checkout", "", &["one", "two"]);
    d[0].write("A", "news\n");
    d[0].folay(&["push"]);
    let path = w.path_with_git(
        "case \"$*\" in *fetch*) git \"$@\" 2>> \"$HEARD\"; code=$?; cat \"$HEARD\" >&2; exit $code;; *) exec git \"$@\";; esac",
    );
    let heard = w.path("heard");
    d[1].folay_env(&["sync"], &[("PATH", &path), ("HEARD", heard.as_os_str())]);
    let heard = std::fs::read_to_string(heard).unwrap();
    assert!(heard.contains("Receiving objects"), "{heard}");
    assert_eq!(d[1].read("A"), "news\n");
}

#[cfg(unix)]
#[test]
fn a_remote_that_fails_halfway_is_not_asked_by_anything_else() {
    for (kind, filter) in [("clone", ""), ("checkout", "blob:none"), ("checkout", "tree:0")] {
        let (w, d) = devices(kind, "", &["one", "two"]);
        if kind == "checkout" {
            std::fs::remove_dir_all(w.path("two/overlays")).unwrap();
            let c = w.folder("two/overlays", &[]);
            let filter = format!("--filter={filter}");
            c.git(&["-c", "protocol.version=2", "clone", "-q", &filter, &w.url("ov"), "."]);
            c.git(&["config", "protocol.version", "2"]);
        }
        d[0].write("A", "news\n");
        d[0].folay(&["rm", "B"]);
        d[0].folay(&["push"]);
        // The first answer names a commit, and the second should have its files.
        let calls = w.path("server/calls");
        let count = calls.display();
        serve_with(&w, &format!("echo >> {count}; [ $(wc -l < {count}) = 1 ] && exec git upload-pack \"$@\"; exit 1"));
        d[1].folay_fails(&["sync"]);
        assert_eq!(std::fs::read_to_string(&calls).unwrap(), "\n\n", "{kind} {filter}");
        assert_eq!((d[1].read("A").as_str(), d[1].read("B").as_str()), (TEXT, TEXT), "{kind}");
        d[1].git(&["config", "--global", "--unset", "remote.origin.uploadpack"]);
        d[1].folay(&["sync"]);
        assert_eq!((d[1].read("A").as_str(), d[1].exists("B")), ("news\n", false), "{kind} {filter}");
    }
}

#[test]
fn a_branch_that_is_gone_is_an_error_and_does_not_come_back() {
    for kind in KINDS {
        let (w, d) = devices(kind, "", &["one"]);
        let ov = w.folder("ov.git", &[]);
        ov.git(&["branch", "-m", "main", "trunk"]);
        d[0].write("A", "edited\n");
        if kind == "checkout" {
            w.folder("one/overlays", &[]).git(&["fetch", "--prune", "origin"]);
        }
        for command in ["push", "sync", "pull"] {
            let error = d[0].folay_fails(&[command]);
            assert!(error.contains("refs/heads/main"), "{kind} {command} {error}");
        }
        d[0].folay_fails(&["--dry-run", "pull"]);
        ov.git_fails(&["rev-parse", "--verify", "refs/heads/main"]);
        assert_eq!(d[0].status().of("A", "marks"), json!(["edited"]), "{kind}");
    }
}

#[test]
fn a_checkout_gets_the_news_of_its_branch_however_it_was_made() {
    for case in ["one branch", "an address"] {
        let w = World::new();
        let url = w.remote("ov", &[("A", TEXT)]);
        let other = w.checkout(&url, "other");
        other.git(&["switch", "-qc", "notes"]);
        other.git(&["push", "-q", "-u", "origin", "notes"]);
        let c = w.folder("overlays", &[]);
        c.git(&["clone", "-q", "--single-branch", &url, "."]);
        c.git(&["switch", "-qc", "notes"]);
        let from = if case == "an address" { url.as_str() } else { "origin" };
        c.git(&["config", "branch.notes.remote", from]);
        c.git(&["config", "branch.notes.merge", "refs/heads/notes"]);
        let p = w.project("app");
        p.folay(&["clone", "../overlays", "--name", "mine"]);
        for text in ["first", "second"] {
            other.write("N", text);
            other.publish(text);
            p.write("A", text);
            p.folay(&["sync"]);
            assert_eq!(p.read("N"), text, "{case}");
            other.git(&["pull", "-q"]);
            assert_eq!(other.read("A"), text, "{case}");
        }
    }
}

#[test]
fn an_empty_remote_decides_about_the_branch_and_the_format() {
    for format in ["sha1", "sha256"] {
        for settings in ["dir = 'app'\n", ""] {
            let w = World::new();
            let ov = w.folder("ov.git", &[]);
            if ov.git(&["--version"]).contains(" 2.27.") {
                // This one cannot be told about either.
                return;
            }
            ov.git(&["init", "-q", "--bare", "-b", "notes", "--object-format", format]);
            w.checkout(&w.url("ov"), "overlays");
            let device = |name: &str, from: &str| {
                let p = w.project(&format!("{name}/app"));
                p.local(&format!("stack = ['mine']\n[layer.mine]\nfrom = '{from}'\n{settings}"));
                p.folay(&["sync"]);
                p.write(name, name);
                p.folay(&["add", name]);
                p
            };
            let (a, b) = (device("one", "../../overlays"), device("two", &w.url("ov")));
            for device in [&a, &b, &a] {
                device.folay(&["sync"]);
            }
            assert_eq!((a.read("two").as_str(), b.read("one").as_str()), ("two", "one"), "{format} {settings}");
            assert_eq!(ov.git(&["branch", "--format=%(refname)"]), "refs/heads/notes", "{format} {settings}");
            b.folay(&["rm", "one"]);
            b.folay(&["sync"]);
            a.folay(&["sync"]);
            assert!(!a.exists("one"), "{format} {settings}");
        }
    }
}

#[test]
fn a_fork_sends_edits_whatever_its_upstream_does() {
    let w = World::new();
    let (up, own) = (w.remote("up", &[("A", TEXT)]), w.remote("ov", &[]));
    let c = w.checkout(&up, "up-work");
    c.git(&["push", "-q", &own, "main"]);
    let tag = |text: &str| {
        c.write("N", text);
        c.publish(text);
        c.git(&["tag", "-f", "latest"]);
        c.git(&["push", "-qf", "origin", "latest"]);
    };
    tag("first");
    let p = w.project("app");
    p.local(&format!(
        "stack = ['mine']\n[layer.mine]\nfrom = '{own}'\nupstream = 'up'\n[layer.up]\nfrom = '{up}'\nref = 'latest'\n"
    ));
    p.folay(&["sync"]);
    assert_eq!(p.read("N"), "first");
    tag("second");
    p.folay(&["sync"]);
    assert_eq!(p.read("N"), "second");
    std::fs::rename(w.path("up.git"), w.path("gone.git")).unwrap();
    p.write("A", "edited\n");
    p.folay_fails(&["sync"]);
    assert_eq!(w.folder("ov.git", &[]).git(&["show", "main:A"]), "edited");
}

#[cfg(unix)]
#[test]
fn a_change_of_the_folder_that_was_cut_short_is_finished() {
    let w = World::new();
    let url = w.remote("ov", &[("a/A", "in a"), ("b/B", "in b")]);
    let p = w.project("app");
    let layer = |dir: &str| p.local(&format!("stack = ['mine']\n[layer.mine]\nfrom = '{url}'\ndir = '{dir}'\n"));
    layer("a");
    p.folay(&["sync"]);
    layer("b");
    serve_with(&w, "exit 1");
    p.folay_fails(&["sync"]);
    p.git(&["config", "--global", "--unset", "remote.origin.uploadpack"]);
    p.folay(&["sync"]);
    assert_eq!((p.read("B").as_str(), p.exists("A")), ("in b", false));
}

#[cfg(unix)]
#[test]
fn a_cherry_pick_of_the_user_goes_on_after_a_push() {
    let (w, d, c) = with_other_files();
    c.git(&["switch", "-qc", "side"]);
    c.write("other/x", "side\n");
    c.git(&["commit", "-qam", "picked", "--author", "Alice <alice@example.test>"]);
    c.git(&["switch", "-q", "main"]);
    c.write("other/x", "main\n");
    c.git(&["commit", "-qam", "main"]);
    c.git_fails(&["cherry-pick", "side"]);
    c.write("other/x", "both\n");
    c.git(&["add", "other/x"]);
    d[0].write("A", "edit\n");
    d[0].folay(&["sync"]);
    assert_eq!(remote(&w, "checkout", "A"), "edit");
    c.git(&["-c", "core.editor=true", "cherry-pick", "--continue"]);
    let log = c.git(&["log", "-n2", "--format=%an %s"]);
    assert_eq!(log, "Alice picked\nTest Update A");
    assert_eq!((c.git(&["show", "HEAD:other/x"]).as_str(), c.git(&["status", "--porcelain"]).as_str()), ("both", ""));
}

#[cfg(unix)]
#[test]
fn settings_for_what_git_prints_do_not_get_into_a_commit() {
    let (w, d) = devices("checkout", "conflict = 'rebase'\n", &["one", "two"]);
    let signer = "#!/bin/sh\ncase \"$*\" in\n*--verify*) echo a good signature >&2; echo '[GNUPG:] GOODSIG 1 T';;\n\
         *) cat > /dev/null; printf '\\n[GNUPG:] SIG_CREATED \\n' >&2; echo '-----BEGIN PGP SIGNATURE-----'; echo; \
         echo '-----END PGP SIGNATURE-----';;\nesac\n";
    let tools = w.folder("tools", &[("signer", signer)]);
    let signer = tools.path().join("signer");
    std::fs::set_permissions(&signer, std::os::unix::fs::PermissionsExt::from_mode(0o755)).unwrap();
    for (key, value) in [
        ("log.date", "relative"),
        ("log.showSignature", "true"),
        ("commit.gpgSign", "true"),
        ("gpg.program", signer.to_str().unwrap()),
    ] {
        tools.git(&["config", "--global", key, value]);
    }
    let c = w.folder("two/overlays", &[]);
    c.write("app/N", "by hand\n");
    c.git(&["add", "."]);
    c.git(&["commit", "-qm", "By hand", "--author=Somebody <s@example.test>", "--date=1700000000 +0300"]);
    d[0].write("A", "elsewhere\n");
    d[0].folay(&["push"]);
    d[1].folay(&["sync"]);
    let ov = w.folder("ov.git", &[]);
    assert_eq!(ov.git(&["log", "--no-show-signature", "--format=%s", "main", "--"]), "By hand\nUpdate A\nfirst");
    let raw = ov.git(&["cat-file", "commit", "main"]);
    assert!(raw.contains("\nauthor Somebody <s@example.test> 1700000000 +0300\n"), "{raw}");
}

#[cfg(unix)]
#[test]
fn interrupted_work_stays_with_the_branch_and_worktree_that_started_it() {
    for linked in [false, true] {
        let (w, d) = devices("checkout", "", &["one", "two"]);
        let c = w.folder("one/overlays", &[]);
        let second = w.remote("shared", &[]);
        c.git(&["remote", "add", "shared", &second]);
        c.git(&["push", "-q", "shared", "main"]);
        c.git(&["branch", "--track", "other", "shared/main"]);
        d[1].write("A", "private");
        d[1].folay(&["push"]);
        assert!(!sync_while(&w, &d[0], &c, "'ls-files -z -o'", KILL));
        if linked {
            c.git(&["worktree", "add", "-q", "../linked", "other"]);
            let p = w.project("one/fresh");
            p.local("stack=['mine']\n[layer.mine]\nfrom='../linked'\ndir='app'\n");
            p.folay(&["sync"]);
            assert_eq!(p.read("A"), TEXT);
        } else {
            c.git(&["switch", "-q", "other"]);
            d[0].folay(&["sync"]);
            assert_eq!(d[0].read("A"), TEXT);
            c.git(&["switch", "-q", "main"]);
        }
        assert_eq!(w.folder("shared.git", &[]).git(&["show", "main:app/A"]), TEXT.trim());
        d[0].folay(&["sync"]);
        assert_eq!(d[0].read("A"), "private");
    }
}

#[test]
fn a_pull_in_another_project_cannot_rebase_an_atomic_save_onto_unseen_text() {
    let (w, d) = devices("checkout", "", &["one", "two"]);
    let other = w.project("one/other");
    other.local("stack=['mine']\n[layer.mine]\nfrom='../overlays'\ndir='other'\n");
    other.folay(&["pull"]);
    d[0].replace("A", "one\n2\n3\n4\n5\n");
    d[0].folay(&["pull"]);
    assert!(d[0].path().join("A").is_symlink());
    d[0].replace("A", "next\n2\n3\n4\n5\n");
    change(&d[1], "A", "5", "five");
    d[1].folay(&["push"]);
    other.folay(&["pull"]);
    assert_eq!(w.folder("one/overlays", &[]).read("app/A"), "one\n2\n3\n4\nfive\n");
    d[0].folay(&["sync"]);
    assert_eq!(remote(&w, "checkout", "A"), "next\n2\n3\n4\nfive");
}

#[test]
fn an_editor_keeps_its_copy_until_the_shared_checkout_commits_the_merge() {
    let (w, d) = devices("checkout", "pull = ['change']\n", &["one", "two"]);
    let other = w.project("one/other");
    other.local("stack=['mine']\n[layer.mine]\nfrom='../overlays'\ndir='other'\n");
    other.folay(&["pull"]);
    d[0].replace("A", "one\n2\n3\n4\n5\n");
    change(&d[1], "A", "5", "five");
    d[1].folay(&["push"]);
    d[0].folay(&["sync", "--on", "change"]);
    assert_eq!(d[0].read("A"), "one\n2\n3\n4\nfive\n");
    assert!(!d[0].path().join("A").is_symlink());
    d[0].replace("A", "next\n2\n3\n4\nfive\n");
    change(&d[1], "A", "five", "last");
    d[1].folay(&["push"]);
    other.folay(&["sync"]);
    d[0].folay(&["sync"]);
    assert!(d[0].path().join("A").is_symlink());
    assert_eq!(remote(&w, "checkout", "A"), "next\n2\n3\n4\nlast");
}
