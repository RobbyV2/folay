use std::collections::BTreeMap;
use std::path::Path;

use crate::world::World;

const FOLDER: &str = "{{ owner }}/{{ project }}";

#[test]
fn a_company_layer_my_layer_and_a_second_machine() {
    let w = World::new();
    let corp = w.remote(
        "corp",
        &[("CLAUDE.md", "corp\n"), (".claude/skills/s", "1\n"), ("folay.toml", "[paths]\n\".claude/\" = true\n")],
    );
    let mine = w.remote("mine", &[("me/other/x", "x\n")]);
    let p = w.project("app");
    p.folay(&["clone", &mine, "--dir", FOLDER, "--accept", "auto"]);
    p.folay(&["clone", &corp, "--accept", "auto"]);
    p.folay(&["config", "paths.\".claude/skills/\"", "[\"corp\"]"]);
    p.write("CLAUDE.md", "corp\nand me\n");
    p.write(".claude/skills/s", "2\n");
    p.write(".claude/new", "n\n");
    p.folay(&["push"]);

    let c = w.checkout(&corp, "c");
    assert_eq!((c.read("CLAUDE.md").as_str(), c.read(".claude/skills/s").as_str()), ("corp\n", "2\n"));
    assert!(!c.exists(".claude/new"));

    let second = w.project("second/app");
    second.folay(&["clone", &mine, "--dir", FOLDER, "--accept", "auto"]);
    second.folay(&["accept", "--yes"]);
    let read = |path: &str| second.read(path);
    assert_eq!((read("CLAUDE.md").as_str(), read(".claude/skills/s").as_str()), ("corp\nand me\n", "2\n"));
    assert_eq!(read(".claude/new"), "n\n");
    for machine in [&p, &second] {
        assert_eq!(machine.git(&["status", "--porcelain"]), "");
    }
}

/// Every file with its content, without what git may refresh or fetch at any time.
fn snapshot(root: &Path, all: &mut BTreeMap<String, Vec<u8>>) {
    for entry in std::fs::read_dir(root).unwrap() {
        let path = entry.unwrap().path();
        let name = path.to_str().unwrap().replace('\\', "/");
        let volatile = ["/objects", "/index", "/FETCH_HEAD", "/refs/remotes", "/logs", "/folay/lock"];
        if volatile.iter().any(|end| name.ends_with(end)) {
            continue;
        }
        if path.is_symlink() {
            all.insert(name, std::fs::read_link(&path).unwrap().to_str().unwrap().into());
        } else if path.is_dir() {
            snapshot(&path, all);
        } else {
            all.insert(name, std::fs::read(&path).unwrap());
        }
    }
}

#[test]
fn a_dry_run_changes_nothing_and_says_what_would_happen() {
    let w = World::new();
    let p = w.project("app");
    let url = w.remote("mine", &[("A", "1"), ("B", "1")]);
    p.folay(&["clone", &url]);
    let folder = w.folder("folder", &[("F", "1"), ("G", "1"), ("folay.toml", "[paths]\nG = false\n")]);
    p.folay(&["clone", folder.path().to_str().unwrap(), "--place", "symlink"]);
    let more = w.folder("more", &[("M", "1")]);
    let another = w.remote("another", &[("Z", "1")]);
    let c = w.checkout(&url, "c");
    c.write("B", "2");
    c.publish("B");
    p.write("A", "edit");
    p.write("N", "new");
    p.replace("F", "replaced");

    let runs: &[(&[&str], &str)] = &[
        (&["pull"], "B"),
        (&["push"], "A"),
        (&["add", "N"], "N"),
        (&["rm", "B"], "B"),
        (&["clone", more.path().to_str().unwrap()], "M"),
        (&["clone", &another], "Z"),
        (&["config", "--to", "local", "layer.mine.from", &another], ""),
        (&["accept", "--yes"], "remove G"),
        (&["config", "paths.G", "false"], "remove G"),
        (&["rm", "--layer", "folder"], "remove G"),
        (&["status"], "A"),
    ];
    for (args, expected) in runs {
        let (mut before, mut after) = (BTreeMap::new(), BTreeMap::new());
        snapshot(&w.path(""), &mut before);
        let output = p.folay(&[&["--dry-run"], *args].concat());
        snapshot(&w.path(""), &mut after);
        let changed: Vec<_> = after.iter().filter(|(path, bytes)| before.get(*path) != Some(bytes)).collect();
        assert!(changed.is_empty() && before.len() == after.len(), "{args:?} changed {changed:?}");
        assert!(output.contains(expected), "{args:?} printed {output}");
    }
    assert!(p.folay_fails(&["--dry-run", "git", "status"]).contains("git"));
}

#[test]
fn a_preview_on_a_fresh_project_leaves_no_folay_state() {
    let w = World::new();
    let p = w.project("fresh");
    p.folay(&["--dry-run", "pull"]);
    assert!(!p.exists(".git/folay"));
    let folder = w.folder("layer", &[("A", "unchanged")]);
    p.folay(&["--dry-run", "clone", folder.path().to_str().unwrap()]);
    assert!(!p.exists(".git/folay") && !p.exists("A"));
}
