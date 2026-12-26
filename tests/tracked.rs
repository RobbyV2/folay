use serde_json::json;

use crate::world::{Dir, World};

/// The project tracks `README`, and the folder `mine` has one too.
fn layered(rule: &str) -> (World, Dir) {
    let w = World::new();
    let p = w.project("app");
    p.write("README", "project\n");
    p.git(&["add", "README"]);
    p.git(&["commit", "-qm", "readme"]);
    w.folder("mine", &[("README", "mine\n"), ("N", "note")]);
    p.local(&format!("stack = [\"mine\"]\n[layer.mine]\nfrom = \"../mine\"\nplace = \"symlink\"\n[paths]\n{rule}\n"));
    p.folay(&["pull"]);
    (w, p)
}

#[test]
fn a_named_path_is_replaced_and_commits_keep_the_projects() {
    let (_w, p) = layered("README = true");
    assert_eq!((p.read("README").as_str(), p.git(&["status", "--porcelain"]).as_str()), ("mine\n", ""));
    assert_eq!((p.status().of("README", "place"), p.status().of("README", "marks")), (json!("copy"), json!([])));
    p.write("other", "x");
    p.git(&["add", "-A"]);
    p.git(&["commit", "-qm", "other"]);
    assert_eq!(p.git(&["show", "HEAD:README"]), "project");
    assert_eq!(p.git(&["show", "--format=", "--name-only", "HEAD"]), "other");
}

#[test]
fn it_stays_replaced_across_branches() {
    let (w, p) = layered("README = true");
    let c = w.checkout(p.path().to_str().unwrap(), "c");
    c.git(&["switch", "-qc", "next"]);
    c.write("README", "project 2\n");
    c.publish("next");
    p.git(&["switch", "-q", "next"]);
    assert_eq!((p.read("README").as_str(), p.git(&["show", "HEAD:README"]).as_str()), ("mine\n", "project 2"));
    assert_eq!(p.git(&["status", "--porcelain"]), "");

    p.write("README", "mine, edited\n");
    assert_eq!(p.status().of("README", "marks"), json!(["edited"]));
    assert_eq!(p.git(&["status", "--porcelain"]), "");
    p.git(&["switch", "-q", "main"]);
    assert_eq!(p.read("README"), "mine, edited\n");
    p.folay(&["push"]);
    assert_eq!(w.folder("mine", &[]).read("README"), "mine, edited\n");
}

#[test]
fn without_a_rule_it_stays_the_projects() {
    let (_w, p) = layered("");
    assert_eq!((p.read("README").as_str(), p.status().0["left"].clone()), ("project\n", json!(["README"])));
    p.folay(&["add", "README"]);
    assert_eq!(p.read("README"), "project\n");
    p.write("README", "for me only\n");
    p.folay(&["push"]);
    assert_eq!(p.git(&["status", "--porcelain"]), "");
}

#[test]
fn giving_it_back_restores_the_projects_and_leaves_no_filter() {
    let (_w, p) = layered("README = true");
    assert!(p.read(".git/config").contains("[filter \"folay\"]"));
    p.folay(&["config", "--to", "local", "paths.README", "false"]);
    assert_eq!((p.read("README").as_str(), p.git(&["status", "--porcelain"]).as_str()), ("project\n", ""));
    assert!(!p.read(".git/config").contains("folay") && !p.read(".git/info/attributes").contains("folay"));
}

#[test]
fn an_unignored_path_is_reported_and_held_back_and_can_be_forced() {
    let (_w, p) = layered("");
    p.write(".gitignore", "!/N\n");
    p.git(&["add", ".gitignore"]);
    p.git(&["commit", "-qm", "ignore"]);
    p.folay(&["pull"]);
    assert_eq!(p.status().0["unignored"], json!(["N"]));
    p.write("other", "x");
    assert!(p.git_fails(&["add", "-A"]).contains("belongs to an overlay"));
    assert_eq!(p.git(&["diff", "--cached", "--name-only"]), "");
    p.git(&["-c", "filter.folay.required=false", "add", "N"]);
    assert_eq!(p.git(&["show", ":N"]), "note");
}

#[test]
fn an_ordinary_path_can_be_forced() {
    let (_w, p) = layered("N = { place = \"copy\" }");
    p.git(&["add", "-A"]);
    assert_eq!(p.git(&["diff", "--cached", "--name-only"]), "");
    p.git(&["add", "-f", "N"]);
    assert_eq!(p.git(&["show", ":N"]), "note");
}

#[test]
fn status_never_stages_a_missing_replacement() {
    let (_w, p) = layered("README = true");
    std::fs::remove_file(p.path().join("README")).unwrap();
    assert_eq!(p.status().of("README", "marks"), json!(["missing"]));
    assert_eq!(p.git(&["diff", "--cached", "--name-only"]), "");
    p.folay(&["pull"]);
    assert_eq!(p.read("README"), "mine\n");
    assert_eq!(p.git(&["status", "--porcelain"]), "");
}

#[cfg(unix)]
#[test]
fn filters_preserve_the_project_mode_and_reject_links() {
    use std::os::unix::fs::{PermissionsExt, symlink};

    let (w, p) = layered("README = true");
    let layer = w.path("mine/README");
    std::fs::set_permissions(&layer, std::fs::Permissions::from_mode(0o755)).unwrap();
    p.folay(&["pull"]);
    assert_eq!(p.git(&["status", "--porcelain"]), "");
    p.git(&["add", "-A"]);
    assert_eq!(p.git(&["diff", "--cached", "--name-only"]), "");
    p.write("README", "edited");
    p.folay(&["push"]);
    assert_ne!(std::fs::metadata(&layer).unwrap().permissions().mode() & 0o100, 0);
    std::fs::remove_file(&layer).unwrap();
    symlink("N", &layer).unwrap();
    assert!(p.folay_fails(&["pull"]).contains("symlink"));
    assert!(!p.path().join("README").is_symlink());
    p.git(&["add", "-A"]);
    assert_eq!(p.git(&["diff", "--cached", "--name-only"]), "");
}

#[cfg(unix)]
#[test]
fn git_cannot_be_given_an_unignored_symlink() {
    let (w, p) = layered("");
    p.write(".gitignore", "!/alias\n");
    p.git(&["add", ".gitignore"]);
    p.git(&["commit", "-qm", "unignore the alias"]);
    std::os::unix::fs::symlink("N", w.path("mine/alias")).unwrap();
    assert!(p.folay_fails(&["pull"]).contains("symlink"));
    assert!(!p.exists("alias"));
    p.git(&["add", "-A"]);
    assert_eq!(p.git(&["diff", "--cached", "--name-only"]), "");
}

#[test]
fn a_temporary_rule_or_local_config_edit_cannot_expose_the_overlay_to_git() {
    let (_w, p) = layered("README = true");
    p.folay(&["-c", "paths.README=false", "env", "--json"]);
    p.git(&["add", "-A"]);
    assert_eq!(p.git(&["show", ":README"]), "project");
    assert_eq!(p.git(&["diff", "--cached", "--name-only"]), "");
    p.local("stack = ['mine']\n[layer.mine]\nfrom = '../mine'\n[paths]\nREADME = false\n");
    p.folay(&["status"]);
    p.git(&["add", "-A"]);
    assert_eq!(p.git(&["show", ":README"]), "project");
    p.folay(&["pull"]);
    assert_eq!(p.read("README"), "project\n");
    assert!(!p.read(".git/info/attributes").contains("README"));
}

#[test]
fn status_detaches_a_placement_git_can_no_longer_ignore() {
    let (_w, p) = layered("");
    p.write(".gitignore", "!/N\n");
    p.git(&["add", ".gitignore"]);
    p.git(&["commit", "-qm", "unignore N"]);
    assert_eq!(p.status().of("N", "place"), "copy");
    assert!(!p.path().join("N").is_symlink());
    assert_eq!(p.read("N"), "note");
    p.git(&["config", "--unset", "filter.folay.required"]);
    p.git(&["config", "--unset", "filter.folay.smudge"]);
    p.folay(&["status"]);
    assert_eq!(p.git(&["config", "--get", "filter.folay.required"]), "true");
    assert!(p.git(&["config", "--get", "filter.folay.smudge"]).contains("filter smudge"));
    assert!(p.git_fails(&["add", "-A"]).contains("belongs to an overlay"));
    assert_eq!(p.git(&["diff", "--cached", "--name-only"]), "");
}

#[test]
fn retiring_a_tracked_override_preserves_a_saved_edit() {
    let (_w, p) = layered("README = true");
    p.write("README", "unsent\n");
    p.folay(&["status"]);
    p.folay(&["config", "--to", "local", "paths.README", "false"]);
    assert_eq!(p.read("README"), "project\n");
    assert_eq!(p.read(".git/folay/set-aside/mine/README"), "unsent\n");
    assert_eq!(p.git(&["status", "--porcelain"]), "");
}

#[test]
fn a_clean_filter_preserves_the_projects_worktree_encoding() {
    let w = World::new();
    let p = w.project("app");
    p.write(".gitattributes", "doc text working-tree-encoding=UTF-16LE\n");
    let encoded: Vec<u8> = "abcdefgh".encode_utf16().flat_map(u16::to_le_bytes).collect();
    std::fs::write(p.path().join("doc"), &encoded).unwrap();
    p.git(&["add", ".gitattributes", "doc"]);
    p.git(&["commit", "-qm", "UTF-16LE file"]);
    w.folder("mine", &[("doc", "overlay content")]);
    p.local("stack = ['mine']\n[layer.mine]\nfrom = '../mine'\n[paths]\ndoc = true\n");
    p.folay(&["pull"]);
    assert_eq!(p.read("doc"), "overlay content");
    p.git(&["add", "-A"]);
    assert_eq!(p.git(&["diff", "--cached", "--name-only"]), "");
    p.folay(&["config", "--to", "local", "paths.doc", "false"]);
    assert_eq!(std::fs::read(p.path().join("doc")).unwrap(), encoded);
}
