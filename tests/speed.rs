//! A file that has not changed is not read again. These are the changes that are hard to see from outside.
use std::fs::{self, File};
use std::path::Path;
use std::thread::sleep;
use std::time::{Duration, SystemTime};

use serde_json::{Value, json};

use crate::world::{Dir, World};

const FILE: &str = "notes/a";

/// A project with one file of a layer.
struct Known {
    place: &'static str,
    p: Dir,
    o: Dir,
    time: SystemTime,
    _w: World,
}

/// Only files that have been left alone for a while are known by their times.
fn settle() {
    sleep(Duration::from_millis(if cfg!(debug_assertions) { 3100 } else { 61_100 }));
}

fn known(places: &[&'static str]) -> Vec<Known> {
    let start = |place: &&'static str| {
        let w = World::new();
        let (p, o) = (w.project("app"), w.folder("layer", &[(FILE, "text 0")]));
        p.local(&format!("stack = [\"mine\"]\n[layer.mine]\nfrom = '{}'\nplace = \"{place}\"\n", o.path().display()));
        p.folay(&["pull"]);
        (*place, w, p, o)
    };
    let started: Vec<_> = places.iter().map(start).collect();
    settle();
    let learn = |(place, w, p, o): (_, _, Dir, Dir)| {
        p.folay(&["pull"]);
        Known { place, time: modified(&p.path().join(FILE)), p, o, _w: w }
    };
    started.into_iter().map(learn).collect()
}

fn placed(p: &Dir, path: &str) -> Value {
    serde_json::from_str::<Value>(&p.read(".git/folay/state.json")).unwrap()["placed"][path].clone()
}

fn is_known(hash: &Value) -> bool {
    hash.as_str().unwrap().contains('@')
}

fn modified(file: &Path) -> SystemTime {
    file.metadata().unwrap().modified().unwrap()
}

/// What `touch -d` does.
fn set_modified(dir: &Dir, path: &str, time: SystemTime) {
    File::options().write(true).open(dir.path().join(path)).unwrap().set_modified(time).unwrap();
}

fn edit(dir: &Dir, text: &str, replace: bool) {
    if replace { dir.replace(FILE, text) } else { dir.write(FILE, text) }
}

fn sends(Known { place, p, o, .. }: &Known, text: &str) {
    p.folay(&["push"]);
    assert_eq!((o.read(FILE).as_str(), p.read(FILE).as_str()), (text, text), "{place}");
}

#[test]
fn both_sides_are_known_by_their_times() {
    let all = known(&["copy", "directory", "symlink", "hardlink"]);
    // A link is known by where it leads.
    let own = |place: &str| cfg!(unix) && !place.ends_with("link");
    let before: Vec<_> = all.iter().map(|k| placed(&k.p, FILE)).collect();
    for (k, before) in all.iter().zip(&before) {
        assert_eq!(is_known(&before["hash"]), own(k.place), "{}", k.place);
        assert_eq!(is_known(&before["version"][1]), cfg!(unix), "{}", k.place);
        set_modified(&k.p, FILE, k.time - Duration::from_secs(60));
        set_modified(&k.o, FILE, k.time - Duration::from_secs(60));
    }
    settle();
    // New times with the content of before are learned, by a status too.
    for (Known { place, p, .. }, before) in all.iter().zip(&before) {
        assert_eq!(p.status().of(FILE, "marks"), json!([]), "{place}");
        assert_eq!(placed(p, FILE)["hash"] != before["hash"], own(place), "{place}");
        p.folay(&["pull"]);
        assert_eq!(placed(p, FILE)["version"] != before["version"], cfg!(unix), "{place}");
    }
}

#[test]
fn edits_of_the_same_size_within_a_second_are_found() {
    for k in known(&["copy", "directory", "symlink", "hardlink"]) {
        for number in 1..9 {
            let text = format!("text {number}");
            edit(&k.p, &text, number % 2 == 0);
            sends(&k, &text);
        }
    }
}

#[test]
fn an_edit_with_the_size_and_time_of_before_is_found() {
    for replace in [false, true] {
        let all = known(&["copy", "directory", "hardlink"]);
        for k in &all {
            edit(&k.p, "text 1", replace);
            set_modified(&k.p, FILE, k.time);
            assert_eq!(modified(&k.p.path().join(FILE)), k.time);
        }
        settle();
        for k in &all {
            sends(k, "text 1");
        }
    }
}

#[test]
fn a_new_version_with_the_size_and_time_of_before_is_placed() {
    for replace in [false, true] {
        let all = known(&["copy", "directory", "symlink", "hardlink"]);
        for k in &all {
            let time = modified(&k.o.path().join(FILE));
            edit(&k.o, "text 1", replace);
            set_modified(&k.o, FILE, time);
        }
        settle();
        for Known { place, p, o, .. } in &all {
            p.folay(&["pull"]);
            assert_eq!((p.read(FILE).as_str(), o.read(FILE).as_str()), ("text 1", "text 1"), "{place}");
        }
    }
}

#[test]
fn a_folder_that_takes_the_place_of_another_is_found() {
    let all = known(&["copy"]);
    let Known { p, time, .. } = &all[0];
    let swap = |from: &str, to: &str| fs::rename(p.path().join(from), p.path().join(to)).unwrap();
    swap("notes", "old");
    p.write(FILE, "text 1");
    set_modified(p, FILE, *time);
    settle();
    assert_eq!(p.status().of(FILE, "marks"), json!(["edited"]));
    // The file of before comes back with all its times.
    swap("notes", "new");
    swap("old", "notes");
    sends(&all[0], "text 0");
}

#[cfg(unix)]
#[test]
fn an_executable_bit_is_an_edit() {
    use std::os::unix::fs::PermissionsExt;
    let all = known(&["copy", "directory"]);
    for mode in [0o755, 0o644] {
        for k in &all {
            fs::set_permissions(k.p.path().join(FILE), fs::Permissions::from_mode(mode)).unwrap();
            set_modified(&k.p, FILE, k.time);
        }
        settle();
        for k in &all {
            sends(k, "text 0");
            let there = k.o.path().join(FILE).metadata().unwrap().permissions().mode();
            assert_eq!(there & 0o100, mode & 0o100, "{}", k.place);
        }
    }
}

#[cfg(unix)]
#[test]
fn an_edit_through_another_name_is_found() {
    let all = known(&["copy", "directory"]);
    for k in &all {
        fs::hard_link(k.p.path().join(FILE), k.p.path().join("other")).unwrap();
    }
    settle();
    for k in &all {
        k.p.folay(&["pull"]);
        assert!(is_known(&placed(&k.p, FILE)["hash"]));
        k.p.write("other", "text 1");
        set_modified(&k.p, "other", k.time);
    }
    settle();
    for k in &all {
        sends(k, "text 1");
    }
}

#[cfg(unix)]
#[test]
fn a_link_in_place_of_a_file_is_an_edit() {
    let all = known(&["copy", "symlink"]);
    let [Known { p, .. }, Known { p: linked, o, .. }] = all.as_slice() else { unreachable!() };
    // The link leads to the very file that was there.
    fs::rename(p.path().join(FILE), p.path().join("notes/b")).unwrap();
    std::os::unix::fs::symlink("b", p.path().join(FILE)).unwrap();
    // A write through a link that folay made changes the layer's file.
    linked.write(FILE, "text 1");
    settle();
    assert_eq!(p.status().of(FILE, "marks"), json!(["edited"]));
    linked.folay(&["pull"]);
    assert_eq!((linked.read(FILE).as_str(), o.read(FILE).as_str()), ("text 1", "text 1"));
    assert_eq!(linked.status().of(FILE, "marks"), json!([]));
}

#[cfg(unix)]
#[test]
fn an_edit_in_the_folder_of_a_provider_is_found() {
    let w = World::new();
    let p = w.project("app");
    p.local(
        r#"[provider.files]
get = ["sh", "-c", "mkdir -p out/in && echo one >out/a && echo two >out/in/b"]
output = "path"
[paths]
out = {from = "files"}
"#,
    );
    p.folay(&["pull"]);
    settle();
    let marks = || p.status().of("out", "marks");
    assert_eq!(marks(), json!([]));
    assert!(is_known(&placed(&p, "out")["hash"]));
    let time = modified(&p.path().join("out/in/b"));
    p.write("out/in/b", "TWO\n");
    set_modified(&p, "out/in/b", time);
    settle();
    assert_eq!(marks(), json!(["edited"]));
    p.write("out/in/b", "two\n");
    assert_eq!(marks(), json!([]));
    p.write("out/new", "");
    assert_eq!(marks(), json!(["edited"]));
}
