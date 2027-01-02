use std::fs;

use crate::world::World;

#[test]
fn a_relative_layer_moves_with_its_project() {
    let w = World::new();
    let app = w.project("workspace/app");
    app.write("sub/deep/file", "");
    w.folder("workspace/shared", &[("note", "before")]);
    app.at("sub/deep").folay(&["clone", "../../../shared", "--relative", "--place", "copy"]);
    assert_eq!(app.folay(&["config", "layer.shared.from"]), "../shared");
    assert_eq!(app.read("note"), "before");

    fs::rename(w.path("workspace"), w.path("moved")).unwrap();
    let moved = w.folder("moved/app", &[]);
    let shared = w.folder("moved/shared", &[]);
    shared.write("note", "after");
    moved.folay(&["pull"]);
    assert_eq!(moved.read("note"), "after");
    moved.write("note", "edited");
    moved.at("sub").folay(&["push"]);
    assert_eq!(shared.read("note"), "edited");
}

#[test]
fn relative_is_opt_in_and_works_for_ordinary_folders() {
    let w = World::new();
    w.folder("home/assets", &[("item", "data")]);
    for (name, relative, stored) in [("first", false, "~/assets"), ("second", true, "../assets")] {
        let app = w.folder(&format!("home/{name}"), &[("sub/file", "")]);
        app.folay(&["init"]);
        let mut args = vec!["-C", "sub", "clone", "~/assets", "--place", "copy"];
        if relative {
            args.push("--relative");
        }
        app.folay(&args);
        assert_eq!(app.folay(&["config", "layer.assets.from"]), stored);
        assert_eq!(app.read("item"), "data");
    }
}

#[test]
fn a_shared_template_resolves_against_each_project_even_from_a_subfolder() {
    let w = World::new();
    let first = w.project("desktop/editor");
    let second = w.project("laptop/work/app");
    first.git(&["remote", "set-url", "origin", "https://example.test/team/suite.git"]);
    first.write("nested/item", "");
    w.folder("desktop/editor-assets", &[("note", "first")]);
    w.folder("laptop/work/app-assets", &[("note", "second")]);
    let source = "{{ root }}/../{{ folder }}-assets";
    first.at("nested").folay(&["clone", source, "--place", "copy"]);
    assert_eq!(first.folay(&["config", "layer.editor-assets.from"]), source);
    assert_eq!(first.read("note"), "first");
    second.local(&first.read(".git/folay/config.toml"));
    second.folay(&["pull"]);
    assert_eq!(second.read("note"), "second");
}

#[test]
fn a_template_can_select_a_checkout_by_its_origin_or_an_explicit_name() {
    let w = World::new();
    let url = w.remote("shared", &[("note", "data")]);
    w.checkout(&url, "work/source");
    for (name, explicit) in [("shared", false), ("custom", true)] {
        let app = w.project(&format!("work/{name}"));
        app.local("[env]\nBASE='../source'\n");
        app.write("sub/file", "");
        let mut args = vec!["clone", "{{ env.BASE }}", "--relative", "--place", "copy"];
        if explicit {
            args.extend(["--name", name]);
        }
        app.at("sub").folay(&args);
        assert_eq!(app.folay(&["config", &format!("layer.{name}.from")]), "{{ env.BASE }}");
        assert_eq!(app.read("note"), "data");
    }
}

#[test]
fn local_mirrors_use_relative_paths_while_urls_and_templates_keep_their_spelling() {
    let w = World::new();
    let origin = w.remote("primary", &[("note", "start")]);
    let seed = w.checkout(&origin, "seed");
    for name in ["left", "right"] {
        seed.git(&["push", "-q", &w.remote(name, &[]), "HEAD"]);
    }
    let app = w.project("app");
    app.write("sub/file", "");
    app.at("sub").folay(&[
        "clone",
        &origin,
        "--relative",
        "--remote",
        "left=../../left.git",
        "--remote",
        "right={{ root }}/../right.git",
    ]);
    assert_eq!(app.folay(&["config", "layer.primary.from"]), origin);
    assert_eq!(app.folay(&["config", "layer.primary.remotes.left.from"]), "../left.git");
    assert_eq!(app.folay(&["config", "layer.primary.remotes.right.from"]), "{{ root }}/../right.git");
    app.write("note", "sent");
    app.folay(&["push"]);
    for name in ["primary.git", "left.git", "right.git"] {
        assert_eq!(w.folder(name, &[]).git(&["show", "main:note"]), "sent");
    }
}
