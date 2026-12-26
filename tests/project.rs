use crate::world::World;

const NO_LAYERS: &str = "No layers. Add one with: folay clone <source>";

#[test]
fn finds_the_project_from_a_subfolder() {
    let w = World::new();
    let p = w.project("app");
    p.write("src/deep/x", "");
    assert_eq!(p.at("src/deep").folay(&["status"]), NO_LAYERS);
}

#[test]
fn another_folder_can_be_named() {
    let w = World::new();
    w.project("app");
    assert_eq!(w.folder("plain", &[]).folay(&["-C", "../app", "status"]), NO_LAYERS);
}

#[test]
fn outside_a_repository() {
    let w = World::new();
    let error = w.folder("plain", &[]).folay_fails(&["status"]);
    assert!(error.starts_with("folay: ") && error.contains("not inside a git repository"), "{error}");
}

#[test]
fn ignores_the_git_environment_of_a_hook() {
    let w = World::new();
    let (p, other) = (w.project("app"), w.project("other"));
    let before = other.read(".git/info/exclude");
    p.local(&format!("stack = [\"mine\"]\n[layer.mine]\nfrom = '{}'\n", w.folder("o", &[("A", "1")]).path().display()));
    let (dir, index) = (other.path().join(".git"), other.path().join(".git/index"));
    p.folay_env(&["pull"], &[("GIT_DIR", dir.as_os_str()), ("GIT_INDEX_FILE", index.as_os_str())]);
    assert_eq!((p.read("A").as_str(), other.exists("A")), ("1", false));
    assert_eq!(other.read(".git/info/exclude"), before);
}
