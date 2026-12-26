use std::fs;

use serde_json::json;

use crate::world::{Dir, World};

/// A project whose only layer is its folder in `overlays`.
fn one_folder(place: &str, files: &[(&str, &str)]) -> (World, Dir, Dir) {
    let w = World::new();
    let (p, o) = (w.project("app"), w.folder("overlays/me/app", files));
    p.local(&format!(
        "stack = [\"mine\"]\n[layer.mine]\nfrom = '{}'\ndir = \"{{{{ owner }}}}/{{{{ project }}}}\"\nplace = \"{place}\"\n",
        w.path("overlays").display()
    ));
    (w, p, o)
}

#[test]
fn places_and_hides() {
    for place in ["symlink", "hardlink", "copy"] {
        let (_w, p, _) = one_folder(place, &[("CLAUDE.md", "hi"), (".claude/a", "1")]);
        p.folay(&["pull"]);
        assert_eq!((p.read("CLAUDE.md").as_str(), p.read(".claude/a").as_str()), ("hi", "1"), "{place}");
        assert_eq!(p.git(&["status", "--porcelain"]), "", "{place}");
        assert_eq!(p.status().of("CLAUDE.md", "place"), place);
        assert_eq!(p.status().of("CLAUDE.md", "marks"), json!([]), "{place}");
    }
}

#[test]
fn a_file_name_can_hold_what_git_reads_as_a_pattern() {
    let mut names = vec!["a b", "#x", "!y", "é", "[z]", "in/ner x"];
    if cfg!(unix) {
        names.extend(["s*r", "t "]);
    }
    let files: Vec<_> = names.iter().map(|name| (*name, "1")).collect();
    let (_w, p, _) = one_folder("copy", &files);
    p.write("z", "not the layer's");
    p.folay(&["pull"]);
    assert!(names.iter().all(|name| p.exists(name)));
    assert_eq!(p.git(&["status", "--porcelain"]), "?? z");
}

#[test]
fn a_file_that_was_already_there_is_kept_as_an_edit() {
    for place in ["copy", "symlink"] {
        let (_w, p, o) = one_folder(place, &[("CLAUDE.md", "layer")]);
        p.write("CLAUDE.md", "already here");
        p.folay(&["pull"]);
        assert_eq!((p.read("CLAUDE.md").as_str(), o.read("CLAUDE.md").as_str()), ("already here", "layer"), "{place}");
        assert_eq!(p.status().of("CLAUDE.md", "marks"), json!(["edited"]), "{place}");
    }
}

#[test]
fn a_file_that_left_the_layer_leaves_the_project() {
    let (_w, p, o) = one_folder("copy", &[("A", "1"), ("d/B", "2")]);
    p.folay(&["pull"]);
    fs::remove_file(o.path().join("d/B")).unwrap();
    p.folay(&["pull"]);
    assert!(p.exists("A") && !p.exists("d"));
}

#[test]
fn clean_removes_nothing_from_the_layer() {
    for place in ["symlink", "copy"] {
        let (_w, p, o) = one_folder(place, &[("A", "1")]);
        p.folay(&["pull"]);
        p.git(&["clean", "-fdxq"]);
        assert_eq!(p.status().of("A", "marks"), json!(["missing"]));
        p.folay(&["pull"]);
        assert_eq!((p.read("A").as_str(), o.read("A").as_str()), ("1", "1"));
    }
}

#[cfg(unix)]
#[test]
fn a_link_inside_the_layer_stays_a_link() {
    for place in ["symlink", "copy"] {
        let (_w, p, o) = one_folder(place, &[("AGENTS.md", "1"), ("skills/a", "2")]);
        std::os::unix::fs::symlink("AGENTS.md", o.path().join("CLAUDE.md")).unwrap();
        std::os::unix::fs::symlink("skills", o.path().join("linked")).unwrap();
        p.folay(&["pull"]);
        assert_eq!(fs::read_link(p.path().join("CLAUDE.md")).unwrap().to_str(), Some("AGENTS.md"), "{place}");
        assert_eq!(fs::read_link(p.path().join("linked")).unwrap().to_str(), Some("skills"), "{place}");
        assert_eq!(p.git(&["status", "--porcelain"]), "", "{place}");
        assert_eq!(p.status().of("CLAUDE.md", "marks"), json!([]), "{place}");
    }
}

#[cfg(unix)]
#[test]
fn updating_keeps_the_file_and_its_permissions() {
    use std::os::unix::fs::{MetadataExt, PermissionsExt};

    let (_w, p, o) = one_folder("copy", &[("notes", "1"), ("run", "1")]);
    fs::set_permissions(o.path().join("run"), PermissionsExt::from_mode(0o755)).unwrap();
    p.folay(&["pull"]);
    let look = |name: &str| fs::metadata(p.path().join(name)).unwrap();
    assert_eq!((look("notes").mode() & 0o111, look("run").mode() & 0o100), (0, 0o100));

    fs::set_permissions(p.path().join("notes"), PermissionsExt::from_mode(0o640)).unwrap();
    let inode = look("notes").ino();
    o.write("notes", "2");
    p.folay(&["pull"]);
    assert_eq!((p.read("notes").as_str(), look("notes").ino(), look("notes").mode() & 0o777), ("2", inode, 0o640));
}

#[test]
fn edits_wait_for_the_writable_layer_when_its_source_is_unavailable() {
    let w = World::new();
    let p = w.project("app");
    let corp = w.folder("corp", &[("note", "original")]);
    let mine = w.folder("mine", &[]);
    let config = r#"stack = ["corp", "mine"]
[layer.corp]
from = "../corp"
write = true
place = "copy"
[layer.mine]
from = "../mine"
"#;
    p.local(config);
    p.folay(&["pull"]);
    fs::rename(corp.path(), w.path("offline")).unwrap();
    p.write("note", "pending");
    assert_eq!(p.status().of("note", "edits"), "corp");
    assert!(p.folay_fails(&["push", "mine"]).contains("corp"));
    assert!(!mine.exists("note"));

    p.local(&config.replace("../corp", "{{ missing }}"));
    p.write("note", "latest");
    assert_eq!(p.status().of("note", "edits"), "corp");
    fs::rename(w.path("offline"), corp.path()).unwrap();
    p.local(config);
    p.folay(&["push"]);
    assert_eq!(corp.read("note"), "latest");
    assert!(!mine.exists("note"));
}

#[test]
fn a_layer_that_is_not_defined_or_not_there() {
    let w = World::new();
    let p = w.project("app");
    p.local("stack = [\"mine\"]\n");
    assert!(p.folay_fails(&["pull"]).contains("no config defines the layer mine"));
    p.local("stack = [\"mine\"]\n[layer.mine]\nfrom = \"../nowhere\"\n");
    assert!(p.folay_fails(&["pull"]).contains("nowhere"));
    p.local("stack = [\"mine\"]\n[layer.mine]\nfrom = \"..\"\ndir = \"nowhere\"\n");
    p.folay(&["pull"]);
    assert_eq!(p.status().0["paths"], json!([]));
}
