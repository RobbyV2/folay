use crate::world::World;

const LAYER: &str = "stack=['mine']\n[layer.mine]\nfrom='../mine'\nplace='copy'\n";

#[test]
fn one_shared_rule_places_the_same_file_at_different_device_paths() {
    let w = World::new();
    let rules = r#"[links]
"shared.txt" = ["{{ env.DEST }}/{{ path }}", "{{ root }}/{{ folder }}.txt", "{{ 'extra' if env.DEST == 'desk' else '' }}"]
"#;
    let url = w.remote("mine", &[("shared.txt", "first"), ("folay.toml", rules)]);
    let (a, b) = (w.project("one"), w.project("elsewhere/two"));
    for (app, dest) in [(&a, "desk"), (&b, "editor files")] {
        app.local(&format!("[env]\nDEST='{dest}'\n"));
        app.folay(&["clone", &url, "--place", "copy", "--to", "local"]);
        let alias = format!("{dest}/shared.txt");
        assert!(!app.exists(&alias));
        app.folay(&["accept", "mine", "--yes"]);
        assert!(app.path().join(&alias).is_symlink());
        assert_eq!(app.read(&alias), "first");
        assert_eq!(app.exists("extra"), dest == "desk");
        assert_eq!(app.git(&["status", "--porcelain"]), "");
    }

    a.write("desk/shared.txt", "edited");
    assert_eq!(a.read("one.txt"), "edited");
    a.folay(&["push"]);
    b.folay(&["pull"]);
    assert_eq!(b.read("two.txt"), "edited");
    assert_eq!(b.read("editor files/shared.txt"), "edited");
    let remote = w.folder("mine.git", &[]);
    assert_eq!(remote.git(&["ls-tree", "-r", "--name-only", "main"]), "folay.toml\nshared.txt");

    b.folay(&["config", "--to", "local", "links.\"shared.txt\"", "alternate"]);
    assert!(b.exists("alternate") && !b.exists("two.txt") && !b.exists("editor files/shared.txt"));
    b.folay(&["config", "--to", "local", "--unset", "links.\"shared.txt\""]);
    assert!(!b.exists("alternate") && b.exists("two.txt"));
    assert_eq!(b.read("folay.toml"), rules);
}

#[test]
fn directory_links_use_the_project_root_and_keep_new_files_in_the_original_folder() {
    let w = World::new();
    let app = w.project("app");
    let source = w.folder("mine", &[("notes/a", "old")]);
    let sub = w.folder("app/sub", &[]);
    let home = w.folder("home", &[]);
    app.local(&format!(
        "{LAYER}[paths]\n'notes/' = {{ place='directory' }}\n[links]\nnotes=['views/docs', '~/other/docs']\n"
    ));
    sub.folay(&["--dry-run", "pull"]);
    assert!(!app.exists("views") && !home.exists("other"));
    sub.folay(&["pull"]);
    assert!(app.path().join("views/docs").is_symlink() && home.path().join("other/docs").is_symlink());
    assert!(!sub.exists("views"));
    home.replace("other/docs/a", "edited");
    app.write("views/docs/sub/b", "new");
    sub.folay(&["push"]);
    assert_eq!(source.read("notes/a"), "edited");
    assert_eq!(source.read("notes/sub/b"), "new");
    assert!(!source.exists("views") && !source.exists("other"));
    app.git(&["add", "-A"]);
    assert_eq!(app.git(&["diff", "--cached", "--name-only"]), "");

    app.folay(&["config", "--to", "local", "--unset", "links.notes"]);
    assert!(!app.exists("views/docs") && !home.exists("other/docs"));
    assert_eq!(app.read("notes/sub/b"), "new");
}

#[test]
fn links_never_replace_a_tracked_path_or_an_unrelated_file() {
    for (name, original) in [("main.rs", "fn main() {}\n"), ("mine.txt", "keep")] {
        let w = World::new();
        let app = w.project("app");
        w.folder("mine", &[("guide", "layer")]);
        if name == "mine.txt" {
            app.write(name, original);
        }
        app.local(&format!("{LAYER}[links]\nguide='{name}'\n"));
        app.folay_fails(&["pull"]);
        assert_eq!(app.read(name), original);
        assert!(!app.path().join(name).is_symlink());
    }
}

#[test]
fn a_replaced_link_stays_with_its_owner() {
    let w = World::new();
    let app = w.project("app");
    let mine = w.folder("mine", &[("file", "original")]);
    app.local(&format!("{LAYER}[links]\nfile='view'\n"));
    app.folay(&["pull"]);
    assert_eq!(app.folay(&["get", "view"]), "original");
    assert!(app.folay(&["status", "view"]).contains("view -> file"));
    assert_eq!(app.status().0["links"]["view"], "file");
    app.folay_fails(&["rm", "view"]);
    app.folay_fails(&["add", "view"]);
    std::fs::remove_file(app.path().join("view")).unwrap();
    app.write("view", "editor replacement");
    app.folay_fails(&["pull"]);
    assert!(app.folay(&["status"]).contains("expected a link"));
    app.folay(&["config", "--to", "local", "--unset", "links.file"]);
    assert_eq!(app.read("view"), "editor replacement");
    assert_eq!(mine.read("file"), "original");
    assert_eq!(app.git(&["status", "--porcelain"]), "?? view");
}

#[test]
fn conflicting_destinations_cannot_capture_an_overlay_or_write_into_git() {
    for links in [
        "a='b'",
        "a='a/sub'",
        "a='.'",
        "a='.git/config'",
        "a='folay.toml'",
        "a=['dup','dup/leaf']",
        "a='dup'\nb='dup'",
        "a='../other/nested'",
        "a='../mine/new'",
    ] {
        let w = World::new();
        let app = w.project("app");
        let mine = w.folder("mine", &[("a", "first"), ("b", "second")]);
        let other = w.project("other");
        app.local(&format!("{LAYER}[links]\n{links}\n"));
        app.folay_fails(&["pull"]);
        assert_eq!(mine.read("b"), "second");
        assert!(!app.exists("dup") && !other.exists("nested") && !mine.exists("new"));
        assert_eq!(app.git(&["status", "--porcelain"]), "");
    }
}

#[test]
fn a_branch_cannot_expose_an_ignored_link() {
    let w = World::new();
    let app = w.project("app");
    w.folder("mine", &[("source", "content")]);
    app.local(&format!("{LAYER}[links]\nsource='public'\n"));
    app.folay(&["pull"]);
    assert_eq!(app.read("public"), "content");
    app.write(".gitignore", "!public\n");
    app.folay_fails(&["pull"]);
    assert!(!app.exists("public"));
    assert_eq!(app.read("source"), "content");
}

#[cfg(unix)]
#[test]
fn a_link_parent_cannot_redirect_installation_or_withdrawal() {
    use std::os::unix::fs::symlink;
    let w = World::new();
    let app = w.project("app");
    w.folder("mine", &[("source", "content")]);
    let other = w.folder("other", &[]);
    let home = w.folder("home", &[]);
    symlink(other.path(), home.path().join("output")).unwrap();
    app.local(&format!("{LAYER}[links]\nsource='~/output/alias'\n"));
    app.folay_fails(&["pull"]);
    assert!(!other.exists("alias"));
    std::fs::remove_file(home.path().join("output")).unwrap();
    app.folay(&["pull"]);
    assert_eq!(home.read("output/alias"), "content");
    std::fs::rename(home.path().join("output"), home.path().join("kept")).unwrap();
    symlink(other.path(), home.path().join("output")).unwrap();
    other.write("alias", "replacement");
    app.local(LAYER);
    app.folay_fails(&["pull"]);
    assert_eq!(other.read("alias"), "replacement");
    assert_eq!(home.read("kept/alias"), "content");
}

#[test]
fn ordinary_projects_can_share_a_portable_name_without_sharing_a_home_path() {
    let w = World::new();
    let mine = w.folder("mine", &[("prefs", "x")]);
    let app = w.folder("app", &[]);
    app.folay(&["init"]);
    app.folay(&["clone", "../mine", "--place", "copy", "--relative"]);
    app.folay(&["config", "--to", "local", "links.prefs", "{{ home }}/tools/{{ path }}"]);
    assert_eq!(w.folder("home", &[]).read("tools/prefs"), "x");
    w.folder("home", &[]).write("tools/prefs", "y");
    app.folay(&["push"]);
    assert_eq!(mine.read("prefs"), "y");
    assert!(!app.exists(".git"));
}

#[test]
fn a_retired_link_cannot_be_saved_over_a_new_layer_file() {
    let w = World::new();
    let app = w.project("app");
    let mine = w.folder("mine", &[("file", "original")]);
    app.local(&format!("{LAYER}[links]\nfile='alias'\n"));
    app.folay(&["pull"]);
    app.local(LAYER);
    let name = if app.exists("ALIAS") { "ALIAS" } else { "alias" };
    mine.write(name, "new file");
    app.folay(&["sync"]);
    assert_eq!(app.read(name), "new file");
    assert_eq!(mine.read(name), "new file");
    assert!(!app.path().join(name).is_symlink() && !mine.path().join(name).is_symlink());
}

#[test]
fn a_destination_cannot_create_an_absent_layer_directory_under_a_different_spelling() {
    let w = World::new();
    let app = w.project("app");
    let data = w.folder("data", &[]);
    w.folder("source", &[("item", "value")]);
    app.local("stack=['mine','other']\n[layer.mine]\nfrom='../source'\n[layer.other]\nfrom='../data'\ndir='empty'\n[links]\nitem='../data/EMPTY/new'\n");
    assert!(app.folay_fails(&["pull"]).contains("overlaps the layer"));
    assert!(!data.exists("EMPTY"));
}

#[test]
fn status_checks_the_current_destination_before_retargeting() {
    let w = World::new();
    let app = w.project("app");
    w.folder("mine", &[("a", "first"), ("b", "second")]);
    app.local(&format!("{LAYER}[links]\na='alias'\n"));
    app.folay(&["pull"]);
    app.local(&format!("{LAYER}[links]\nb='alias'\n"));
    assert!(app.folay(&["status"]).contains("expected a link to b"));
    app.folay(&["pull"]);
    assert_eq!(app.read("alias"), "second");
    assert!(!app.folay(&["status"]).contains("expected a link"));
}

#[test]
fn an_empty_template_never_uses_the_project_as_its_own_layer() {
    let w = World::new();
    let app = w.project("app");
    for args in [vec!["clone", "{{ '' }}"], vec!["clone", "{{ '' }}", "--name", "empty"]] {
        assert!(app.folay_fails(&args).contains("empty path"));
    }
}
