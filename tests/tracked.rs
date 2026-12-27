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

fn protected() -> (World, Dir, Dir) {
    let w = World::new();
    let p = w.project("app");
    let mine = w.folder("mine", &[("NOTES.md", "note")]);
    p.local("stack = ['mine']\n[layer.mine]\nfrom = '../mine'\n[paths]\n'NOTES.md' = { place = 'protected' }\n");
    (w, p, mine)
}

#[test]
fn a_protected_file_survives_an_editor_rename_and_an_immediate_switch() {
    let (_w, p, mine) = protected();
    p.git(&["switch", "-qc", "tracked"]);
    p.write("NOTES.md", "project");
    p.git(&["add", "NOTES.md"]);
    p.git(&["commit", "-qm", "project notes"]);
    p.git(&["switch", "-q", "main"]);
    p.write(".git/info/exclude", "*.md\n");
    p.folay(&["pull"]);
    assert!(!p.path().join("NOTES.md").is_symlink());
    assert_eq!(p.status().of("NOTES.md", "place"), "protected");
    p.write("other.md", "unrelated");
    assert_eq!(p.git(&["status", "--porcelain"]), "?? NOTES.md");
    p.replace("NOTES.md", "my edit");
    p.git_fails(&["switch", "tracked"]);
    assert_eq!(p.read("NOTES.md"), "my edit");
    assert!(p.git_fails(&["add", "-A"]).contains("belongs to an overlay"));
    assert_eq!(p.git(&["diff", "--cached", "--name-only"]), "");
    p.folay(&["push"]);
    assert_eq!(mine.read("NOTES.md"), "my edit");
}

#[test]
fn intent_to_add_cannot_make_a_protected_file_belong_to_the_project() {
    let (_w, p, mine) = protected();
    p.folay(&["pull"]);
    p.git(&["add", "-N", "."]);
    assert!(p.git_fails(&["add", "-A"]).contains("belongs to an overlay"));
    p.replace("NOTES.md", "private edit");
    assert_eq!(p.status().of("NOTES.md", "place"), "protected");
    assert!(p.git_fails(&["add", "NOTES.md"]).contains("belongs to an overlay"));
    assert_eq!(p.git(&["show", ":NOTES.md"]), "");
    p.folay(&["push"]);
    assert_eq!(mine.read("NOTES.md"), "private edit");
}

#[test]
fn genuinely_staged_empty_files_still_belong_to_the_project() {
    let (_w, p, _mine) = protected();
    p.write("NOTES.md", "");
    p.git(&["add", "NOTES.md"]);
    p.folay(&["pull"]);
    assert_eq!(p.read("NOTES.md"), "");
    p.write("NOTES.md", "project edit");
    p.git(&["add", "NOTES.md"]);
    assert_eq!(p.git(&["show", ":NOTES.md"]), "project edit");
}

#[test]
fn protected_files_stay_out_of_git_after_case_only_renames() {
    let w = World::new();
    let p = w.project("app");
    w.folder("mine", &[("Notes.md", "private")]);
    p.git(&["config", "core.ignoreCase", "true"]);
    p.folay(&["clone", "../mine", "--place", "protected"]);
    std::fs::rename(p.path().join("Notes.md"), p.path().join("tmp")).unwrap();
    std::fs::rename(p.path().join("tmp"), p.path().join("NOTES.md")).unwrap();
    assert!(p.git_fails(&["add", "-A"]).contains("belongs to an overlay"));
    assert_eq!(p.git(&["diff", "--cached", "--name-only"]), "");
}

#[test]
fn protected_patterns_follow_gits_case_matching_and_preserve_exceptions() {
    let w = World::new();
    let p = w.project("app");
    w.folder("mine", &[]);
    p.git(&["config", "core.ignoreCase", "true"]);
    p.write("Project.Local", "tracked");
    p.git(&["add", "Project.Local"]);
    p.git(&["commit", "-qm", "project file"]);
    p.local(
        "stack=['mine']\n[layer.mine]\nfrom='../mine'\n[paths]\n'*.Local'={place='protected'}\n'open.local'=false\n",
    );
    p.folay(&["pull"]);
    p.write("SECRET.LOCAL", "private");
    p.write("OPEN.LOCAL", "ordinary");
    p.write("Project.Local", "edited");
    p.git(&["add", "OPEN.LOCAL", "Project.Local"]);
    assert!(p.git_fails(&["add", "-A"]).contains("belongs to an overlay"));
    assert_eq!(p.git(&["diff", "--cached", "--name-only"]), "OPEN.LOCAL\nProject.Local");
}

#[test]
fn a_private_add_cannot_import_the_current_branchs_tracked_content() {
    let w = World::new();
    let p = w.project("app");
    let mine = w.folder("mine", &[]);
    p.folay(&["clone", "../mine"]);
    p.git(&["switch", "-qc", "team"]);
    p.write("notes/a", "project");
    p.git(&["add", "notes/a"]);
    p.git(&["commit", "-qm", "project notes"]);
    for (place, path) in [("directory", "notes"), ("backed", "notes/a"), ("protected", "notes/a")] {
        assert!(p.folay_fails(&["add", "--place", place, path]).contains("belongs to the project"));
    }
    assert_eq!(p.read("notes/a"), "project");
    p.git(&["switch", "-q", "main"]);
    p.folay(&["push"]);
    assert!(!mine.exists("notes") && !mine.exists("folay.toml"));
}

#[test]
fn a_branch_keeps_its_files_when_the_layer_drops_the_same_paths() {
    for (place, switch) in [("copy", "-q"), ("protected", "-qf")] {
        let w = World::new();
        let p = w.project("app");
        let mine = w.folder("mine", &[("same", "shared"), ("different", "private")]);
        p.git(&["switch", "-qc", "team"]);
        p.write("same", "shared");
        p.write("different", "project");
        p.git(&["add", "."]);
        p.git(&["commit", "-qm", "team files"]);
        p.git(&["switch", "-q", "main"]);
        p.folay(&["clone", "../mine", "--place", place]);
        for path in ["same", "different"] {
            std::fs::remove_file(mine.path().join(path)).unwrap();
        }
        p.git(&["switch", switch, "team"]);
        p.folay(&["status"]);
        p.folay(&["pull"]);
        assert_eq!(p.read("same"), "shared");
        assert_eq!(p.read("different"), "project");
        assert_eq!(p.git(&["status", "--porcelain"]), "");
        p.git(&["switch", "-q", "main"]);
        p.folay(&["push"]);
        assert!(!mine.exists("same") && !mine.exists("different"), "{place}");
    }
}

#[test]
fn a_project_ignore_rule_must_allow_a_protected_file() {
    let (_w, p, _mine) = protected();
    p.write(".gitignore", "*.md\n");
    let error = p.folay_fails(&["pull"]);
    assert!(error.contains("NOTES.md") && error.contains("check-ignore"), "{error}");
    assert!(!p.exists("NOTES.md"));
    p.write(".gitignore", "*.md\n!/NOTES.md\n");
    p.folay(&["pull"]);
    assert_eq!(p.status().0["unignored"], json!(["NOTES.md"]));
}

#[test]
fn previewing_protection_leaves_the_project_and_its_git_settings_untouched() {
    let (_w, p, _mine) = protected();
    p.write(".git/info/exclude", "*.md\n");
    let config = p.read(".git/config");
    let status: serde_json::Value = serde_json::from_str(&p.folay(&["--dry-run", "status", "--json"])).unwrap();
    assert_eq!(status["unignored"], json!(["NOTES.md"]));
    p.folay(&["--dry-run", "pull"]);
    assert!(!p.exists("NOTES.md") && !p.exists(".git/info/attributes"));
    assert_eq!(p.read(".git/info/exclude"), "*.md\n");
    assert_eq!(p.read(".git/config"), config);
}

#[test]
fn protecting_one_file_does_not_expose_its_siblings() {
    let w = World::new();
    let p = w.project("app");
    w.folder("mine", &[("notes/sub/one", "visible"), ("notes/sub/two", "hidden")]);
    p.local(
        "stack = ['mine']\n[layer.mine]\nfrom = '../mine'\nplace = 'copy'\n[paths]\n'notes/' = true\n'notes/sub/one' = { place = 'protected' }\n",
    );
    p.folay(&["pull"]);
    p.write("notes/other", "ordinary");
    assert_eq!(p.git(&["status", "--porcelain", "-uall"]), "?? notes/sub/one");
}

#[test]
fn protected_rules_cover_new_files_before_the_next_folay_command() {
    for (pattern, path) in [
        ("notes/private/", "notes/private/deep/a.md"),
        ("notes/**/*.md", "notes/private/deep/a.md"),
        ("notes/new", "notes/new"),
        ("*.md", "new.md"),
    ] {
        let w = World::new();
        let p = w.project("app");
        w.folder("mine", &[]);
        p.git(&["switch", "-qc", "team"]);
        p.write(path, "project");
        p.git(&["add", "-A"]);
        p.git(&["commit", "-qm", "notes"]);
        p.git(&["switch", "-q", "main"]);
        p.local(&format!(
            "stack = ['mine']\n[layer.mine]\nfrom = '../mine'\n[paths]\n'notes/' = true\n'{pattern}' = {{ place = 'protected' }}\n"
        ));
        p.folay(&["pull"]);
        p.write("notes/sibling", "hidden");
        p.write(path, "local");
        assert_eq!(p.git(&["status", "--porcelain", "-uall"]), format!("?? {path}"));
        assert!(p.git_fails(&["add", "-A"]).contains("belongs to an overlay"));
        assert!(p.git_fails(&["add", "-f", path]).contains("belongs to an overlay"));
        p.git_fails(&["switch", "team"]);
        assert_eq!(p.read(path), "local");

        std::fs::remove_file(p.path().join(path)).unwrap();
        p.git(&["switch", "-q", "team"]);
        p.write(path, "project edit");
        p.git(&["add", path]);
        assert_eq!(p.git(&["show", &format!(":{path}")]), "project edit");
    }
}

#[test]
fn a_protected_folder_respects_exceptions_and_keeps_new_files_visible() {
    let w = World::new();
    let p = w.project("app");
    w.folder("mine", &[("notes/sub/a", "original")]);
    p.local(
        "stack = ['mine']\n[layer.mine]\nfrom = '../mine'\n[paths]\n'notes/' = { place = 'protected' }\n\
         'notes/public/' = false\n'notes/hidden' = { place = 'copy' }\n",
    );
    p.folay(&["pull"]);
    p.write("notes/public/b", "project");
    p.write("notes/hidden", "hidden");
    p.write("notes/sub/new", "new");
    p.git(&["add", "notes/public/b"]);
    assert_eq!(p.git(&["status", "--porcelain", "-uall"]), "A  notes/public/b\n?? notes/sub/a\n?? notes/sub/new");
    assert!(p.git_fails(&["add", "notes/sub/new"]).contains("belongs to an overlay"));
}

#[test]
fn a_protected_file_stays_visible_until_its_placement_changes() {
    let (_w, p, mine) = protected();
    p.folay(&["pull"]);
    p.folay(&["-c", r#"paths."NOTES.md".place=copy"#, "status"]);
    assert_eq!(p.git(&["status", "--porcelain"]), "?? NOTES.md");
    std::fs::remove_file(mine.path().join("NOTES.md")).unwrap();
    p.folay(&["status"]);
    assert_eq!(p.git(&["status", "--porcelain"]), "?? NOTES.md");
    p.write("NOTES.md", "edit");
    p.folay(&["config", "--to", "local", r#"paths."NOTES.md".place"#, "copy"]);
    assert_eq!(p.git(&["status", "--porcelain"]), "");
    assert_eq!(p.read("NOTES.md"), "edit");
}

#[test]
fn worktrees_cannot_disagree_about_protecting_the_same_name() {
    let (w, p, _mine) = protected();
    p.folay(&["pull"]);
    p.git(&["worktree", "add", "-q", "../linked"]);
    let linked = w.folder("linked", &[]);
    let old = p.read(".git/info/exclude");
    assert!(linked.folay_fails(&["-c", r#"paths."NOTES.md".place=copy"#, "pull"]).contains("worktrees"));
    assert_eq!(p.read(".git/info/exclude"), old);
    linked.folay(&["pull"]);
    let both = p.read(".git/info/exclude");
    for project in [&p, &linked] {
        project.folay(&["status"]);
        assert_eq!(project.git(&["status", "--porcelain"]), "?? NOTES.md");
        assert!(project.git_fails(&["add", "-A"]).contains("belongs to an overlay"));
    }
    assert_eq!(p.read(".git/info/exclude"), both);
}

#[test]
fn another_worktree_cannot_hide_a_protected_folder_or_its_new_files() {
    let w = World::new();
    let p = w.project("app");
    w.folder("mine", &[]);
    p.local("stack = ['mine']\n[layer.mine]\nfrom = '../mine'\n[paths]\n'notes/' = { place = 'protected' }\n");
    p.folay(&["pull"]);
    p.write("notes/sub/new", "local");
    p.git(&["worktree", "add", "-q", "../linked"]);
    let linked = w.folder("linked", &[]);
    linked.folay(&["-c", r#"paths."other/**/*.md".place=copy"#, "-c", r#"paths."*.txt".place=copy"#, "pull"]);
    for rule in
        [r#"paths."notes/".place=copy"#, r#"paths."notes/sub/new".place=copy"#, r#"paths."notes/**/n*".place=copy"#]
    {
        assert!(linked.folay_fails(&["-c", rule, "pull"]).contains("worktrees"));
        assert_eq!(p.git(&["status", "--porcelain", "-uall"]), "?? notes/sub/new");
    }
}

#[test]
fn overlapping_globs_in_another_worktree_cannot_hide_a_protected_file() {
    let w = World::new();
    let p = w.project("app");
    p.git(&["config", "core.ignoreCase", "true"]);
    w.folder("mine", &[]);
    p.local("stack = ['mine']\n[layer.mine]\nfrom = '../mine'\n[paths]\n'notes/**/*.md' = { place = 'protected' }\n");
    p.folay(&["pull"]);
    p.write("notes/sub/new.md", "local");
    p.git(&["worktree", "add", "-q", "../linked"]);
    let linked = w.folder("linked", &[]);
    linked.folay(&["-c", r#"paths."notes/**/*.txt".place=copy"#, "pull"]);
    assert!(linked.folay_fails(&["-c", r#"paths."NOTES/sub/*.md".place=copy"#, "pull"]).contains("worktrees"));
    assert_eq!(p.git(&["status", "--porcelain", "-uall"]), "?? notes/sub/new.md");
}

#[cfg(unix)]
#[test]
fn a_project_ignore_exception_cannot_expose_a_working_link() {
    let w = World::new();
    let p = w.project("app");
    w.folder("mine", &[("notes/one", "private")]);
    p.local("stack = ['mine']\n[layer.mine]\nfrom = '../mine'\n[paths]\n'notes/' = { place = 'directory' }\n");
    p.write(".gitignore", "!/notes\n");
    let error = p.folay_fails(&["pull"]);
    assert!(error.contains("notes") && error.contains(".gitignore"), "{error}");
    assert!(!p.exists("notes"));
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
