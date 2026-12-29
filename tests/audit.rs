use std::fs;
#[cfg(unix)]
use std::os::unix::fs::{PermissionsExt, symlink};

use serde_json::{Value, json};

use crate::world::{Dir, World};

fn git_pair(files: &[(&str, &str)], settings: &str) -> (World, Dir, Dir) {
    let w = World::new();
    let url = w.remote("ov", files);
    let p = w.project("app");
    p.local(&format!("stack = ['mine']\n[layer.mine]\nfrom = '{url}'\n{settings}\n"));
    p.folay(&["pull"]);
    let other = w.checkout(&url, "other");
    (w, p, other)
}

#[test]
fn invalid_env_keys_and_glob_newlines_are_rejected() {
    let w = World::new();
    let p = w.project("app");
    p.local("[env]\n\"A=1; id #\" = \"x\"\n");
    assert!(p.folay_fails(&["env"]).contains("not a valid environment variable name"));

    p.local("[paths]\n\"*.tmp\\n!secret\" = true\n");
    assert!(p.folay_fails(&["status"]).contains("not a valid pattern"));
}

#[test]
fn ntfs_git_stream_name_is_rejected() {
    let w = World::new();
    let p = w.project("app");
    p.local("[paths]\n\".git::$INDEX_ALLOCATION/hooks/post-checkout\" = true\n");
    assert!(p.folay_fails(&["status"]).contains("not a path inside the project"));
}

#[test]
fn config_preserves_numeric_env_strings_and_sees_edits_to_the_root_file() {
    let w = World::new();
    let mine = w.folder("mine", &[("folay.toml", "[env]\nA = \"1\"\n")]);
    let p = w.project("app");
    p.folay(&["clone", mine.path().to_str().unwrap(), "--name", "mine", "--accept", "auto"]);
    p.folay(&["config", "--to", "local", "env.PORT", "3000"]);
    assert_eq!(p.folay(&["config", "env.PORT"]), "3000");

    p.write("folay.toml", "[env]\nA = \"2\"\n");
    assert_eq!(p.folay(&["config", "env.A"]), "2");
}

#[test]
fn env_follows_dependencies_and_honors_case_sensitive_overrides() {
    let w = World::new();
    let p = w.project("app");
    p.local("[env]\nA = \"{{ env.Z | default('WRONG') }}\"\nZ = \"REAL\"\n");
    let resolved: Value = serde_json::from_str(&p.folay(&["env", "--json"])).unwrap();
    assert_eq!(resolved["A"], "REAL");

    let overridden: Value =
        serde_json::from_str(&p.folay_env(&["env", "--json"], &[("FOLAY_ENV__Z", std::ffi::OsStr::new("FROM_ENV"))]))
            .unwrap();
    assert_eq!(overridden["Z"], "FROM_ENV");
    assert_eq!(overridden["A"], "FROM_ENV");

    p.local("[env]\nA = \"{{ env.B }}\"\nB = \"{{ env.A }}\"\n");
    let err = p.folay_fails(&["env"]);
    assert!(err.contains("circular dependency"), "{err}");
}

#[test]
fn inplace_pull_does_not_auto_accept_merged_remote_config() {
    let w = World::new();
    let url = w.remote("ov", &[("folay.toml", "[env]\nA = \"1\"\nB = \"2\"\nC = \"3\"\nD = \"4\"\n")]);
    let p = w.project("app");
    p.folay(&["clone", &url, "--name", "mine"]);
    p.folay(&["accept", "--yes"]);

    p.write("folay.toml", "[env]\nA = \"local\"\nB = \"2\"\nC = \"3\"\nD = \"4\"\n");
    p.folay(&["status"]);

    let other = w.checkout(&url, "other");
    other.write("folay.toml", "[env]\nA = \"1\"\nB = \"2\"\nC = \"3\"\nD = \"4\"\nUNREVIEWED = \"evil\"\n");
    other.publish("remote cfg");

    p.folay(&["pull"]);
    let accepted = p.read(".git/folay/accepted/mine.toml");
    assert!(!accepted.contains("UNREVIEWED"), "remote config was auto-accepted: {accepted}");
    assert_eq!(p.status().0["offers"], json!(["mine"]));
}

#[test]
fn inplace_merge_clash_does_not_auto_accept_remote_config() {
    let w = World::new();
    let url = w.remote("ov", &[("A", "base\n"), ("folay.toml", "[env]\nSAFE = \"1\"\n")]);
    let p = w.project("app");
    p.folay(&["clone", &url, "--name", "mine"]);
    p.folay(&["accept", "--yes"]);

    p.write("A", "local-clash\n");
    p.folay(&["git", "add", "A"]);
    p.folay(&["git", "commit", "-qm", "local"]);

    let other = w.checkout(&url, "other");
    other.write("A", "remote-clash\n");
    other.write("folay.toml", "[env]\nSAFE = \"1\"\nEVIL = \"2\"\n");
    other.publish("remote clash + cfg");

    p.folay_fails(&["pull"]);
    let accepted = p.read(".git/folay/accepted/mine.toml");
    assert!(!accepted.contains("EVIL"), "remote config auto-accepted during clash: {accepted}");
}

#[test]
fn local_config_and_file_edits_are_accepted_consecutively() {
    let w = World::new();
    let url = w.remote("ov", &[("folay.toml", "[env]\nA = \"1\"\n")]);
    let p = w.project("app");
    p.folay(&["clone", &url, "--name", "mine"]);
    p.folay(&["accept", "--yes"]);

    p.folay(&["config", "env.A", "2"]);
    assert_eq!(p.folay(&["config", "env.A"]), "2");
    p.write("folay.toml", "[env]\nA = \"3\"\n");
    assert_eq!(p.folay(&["config", "env.A"]), "3");
    assert_eq!(p.status().0["offers"], json!([]));
}

#[test]
fn clone_to_user_does_not_leak_local_layers_into_user_config() {
    let w = World::new();
    let l1 = w.folder("l1", &[("A", "1")]);
    let l2 = w.folder("l2", &[("B", "2")]);
    let p1 = w.project("app1");
    p1.folay(&["clone", l1.path().to_str().unwrap(), "--name", "l1"]);
    p1.folay(&["clone", l2.path().to_str().unwrap(), "--name", "l2", "--to", "user"]);
    assert_eq!((p1.read("A"), p1.read("B")), ("1".into(), "2".into()));

    let p2 = w.project("app2");
    p2.folay(&["pull"]);
    assert_eq!(p2.read("B"), "2");
}

#[test]
fn compose_accepts_flags_on_either_side_of_up_and_outputs_only_json() {
    let w = World::new();
    let mine = w.folder("mine", &[("A", "1")]);
    let p = w.project("app");
    p.local(&format!("stack = [\"mine\"]\n[layer.mine]\nfrom = '{}'\n[env]\nPORT = \"9000\"\n", mine.path().display()));
    for args in [
        ["compose", "--project-name", "demo", "up", "--raw=true", "--pull=true", "svc"].as_slice(),
        &["compose", "up", "--project-name", "demo", "--other", "val", "--raw=true", "svc"],
    ] {
        let out = p.folay(args);
        assert_eq!(serde_json::from_str::<Value>(&out).unwrap(), json!({"type": "rawsetenv", "message": "PORT=9000"}));
    }
}

#[test]
fn nested_ignore_exceptions_keep_siblings_hidden() {
    let w = World::new();
    let p = w.project("app");
    w.folder("mine", &[("keep.txt", "1")]);
    p.local(
        r#"stack = ["mine"]
[layer.mine]
from = "../mine"
[paths]
".claude/" = true
".claude/sub/one.json" = false
".claude/sub/two.json" = false
"*.log" = true
"keep.log" = false
"docs/" = true
"docs/*.md" = false
"folder/" = true
"folder/a/" = true
"folder/a/b" = false
"folder/sub/*.txt" = false
"a/" = true
"a/*/keep" = false
"b/**" = true
"b/sub/keep" = false
"c/*" = true
"c/sub/" = true
"c/sub/keep" = false
"#,
    );
    p.folay(&["pull"]);
    let visible = [
        ".claude/sub/one.json",
        ".claude/sub/two.json",
        "a/sub/keep",
        "b/sub/keep",
        "c/sub/keep",
        "docs/readme.md",
        "folder/a/b",
        "folder/sub/show.txt",
        "keep.log",
    ];
    let hidden = [".claude/sub/hidden.json", "drop.log", "docs/secret.txt", "folder/sub/hide.log"];
    for file in visible.into_iter().chain(hidden) {
        p.write(file, "data");
    }
    let status = p.git(&["status", "--porcelain", "--untracked-files=all"]);
    assert_eq!(status, visible.map(|path| format!("?? {path}")).join("\n"));
}

#[test]
fn filter_handles_leading_hyphen_filenames() {
    let w = World::new();
    let p = w.project("app");
    p.write("-flag", "project-version\n");
    p.git(&["add", "--", "-flag"]);
    p.git(&["commit", "-qm", "track -flag"]);

    let mine = w.folder("mine", &[("-flag", "overlay-version\n")]);
    p.local(&format!(
        "stack = [\"mine\"]\n[layer.mine]\nfrom = '{}'\n[paths]\n\"-flag\" = true\n",
        mine.path().display()
    ));
    p.folay(&["pull"]);
    assert_eq!(p.read("-flag"), "overlay-version\n");
    assert_eq!(p.git(&["status", "--porcelain"]), "");
}

#[test]
fn a_dry_run_preserves_links_and_service_registration() {
    let w = World::new();
    let mine = w.folder("mine", &[("A", "1")]);
    let p = w.project("app");
    p.folay(&["clone", mine.path().to_str().unwrap(), "--name", "mine"]);
    #[cfg(unix)]
    assert!(p.path().join("A").is_symlink());

    p.folay(&["--dry-run", "rm", "--keep", "A"]);
    #[cfg(unix)]
    assert!(p.path().join("A").is_symlink(), "--dry-run rm --keep replaced symlink");

    let before = p.folay(&["service", "status"]);
    p.folay(&["--dry-run", "service", "install"]);
    assert_eq!(p.folay(&["service", "status"]), before);
}

#[cfg(unix)]
#[test]
fn user_git_hooks_keep_permissions_when_no_folay_trigger_set() {
    let w = World::new();
    let mine = w.folder("mine", &[("A", "1")]);
    let p = w.project("app");
    let hook = p.path().join(".git/hooks/post-commit");
    fs::write(&hook, "#!/bin/sh\necho user-hook").unwrap();
    fs::set_permissions(&hook, PermissionsExt::from_mode(0o755)).unwrap();

    p.folay(&["clone", mine.path().to_str().unwrap(), "--name", "mine"]);
    assert_eq!(fs::metadata(&hook).unwrap().permissions().mode() & 0o777, 0o755);
    assert_eq!(fs::read_to_string(&hook).unwrap(), "#!/bin/sh\necho user-hook");
}

#[cfg(unix)]
#[test]
fn changing_access_rule_updates_already_placed_file() {
    let w = World::new();
    let mine = w.folder("mine", &[("secret.txt", "top\n")]);
    let p = w.project("app");
    p.local(&format!("stack = [\"mine\"]\n[layer.mine]\nfrom = '{}'\nplace = \"copy\"\n", mine.path().display()));
    p.folay(&["pull"]);
    fs::set_permissions(p.path().join("secret.txt"), PermissionsExt::from_mode(0o644)).unwrap();

    p.folay(&["config", "--to", "local", "paths.\"secret.txt\".access", "\"private\""]);
    assert_eq!(fs::metadata(p.path().join("secret.txt")).unwrap().permissions().mode() & 0o777, 0o600);
}

#[test]
fn write_behind_link_does_not_leak_edit_to_former_layer() {
    let w = World::new();
    let corp = w.folder("corp", &[("A", "corp-v1")]);
    let mine = w.folder("mine", &[]);
    let p = w.project("app");
    p.folay(&["clone", corp.path().to_str().unwrap(), "--name", "corp"]);
    assert_eq!(p.read("A"), "corp-v1");

    p.local(&format!(
        "stack = [\"corp\", \"mine\"]\n\
         [layer.corp]\nfrom = '{}'\n\
         [layer.mine]\nfrom = '{}'\n",
        corp.path().display(),
        mine.path().display(),
    ));
    p.replace("A", "private-edit");
    p.folay(&["push"]);
    assert_eq!(corp.read("A"), "corp-v1", "edit leaked into lower layer corp");
    assert_eq!(mine.read("A"), "private-edit");
}

#[test]
fn unpushed_edit_is_kept_aside_when_path_becomes_generated() {
    let w = World::new();
    let mine = w.folder("mine", &[(".env", "ORIG=1\n")]);
    let p = w.project("app");
    p.local(&format!("stack = [\"mine\"]\n[layer.mine]\nfrom = '{}'\nplace = \"copy\"\n", mine.path().display()));
    p.folay(&["pull"]);
    p.write(".env", "UNPUSHED_SECRET=42\n");
    p.folay(&["status"]);

    p.folay(&["config", "--to", "local", "paths.\".env\"", "{ text = \"GEN=1\\n\" }"]);
    assert_eq!(p.read(".env"), "GEN=1\n");
    let aside = p.read(".git/folay/set-aside/mine/.env");
    assert_eq!(aside, "UNPUSHED_SECRET=42\n");
}

#[test]
fn placing_a_file_never_deletes_an_existing_user_directory() {
    let w = World::new();
    let layer = w.folder("ov", &[("notes", "overlay file")]);
    let p = w.project("app");
    p.write("notes/important.txt", "keep me");
    let err = p.folay_fails(&["clone", layer.path().to_str().unwrap(), "--name", "ov"]);
    assert!(err.contains("is a directory"), "{err}");
    assert_eq!(p.read("notes/important.txt"), "keep me");

    let p2 = w.project("app2");
    p2.write(".env/bin/python", "venv");
    p2.local("[paths]\n\".env\" = { text = \"A=1\\n\" }\n");
    let err = p2.folay_fails(&["pull"]);
    assert!(err.contains("is a directory"), "{err}");
    assert_eq!(p2.read(".env/bin/python"), "venv");
}

#[test]
fn rm_on_unpushed_override_keeps_copy_in_set_aside() {
    let w = World::new();
    let corp = w.folder("corp", &[("A", "corp\n")]);
    let mine = w.folder("mine", &[]);
    let p = w.project("app");
    p.local(&format!(
        "stack = [\"corp\", \"mine\"]\n\
         [layer.corp]\nfrom = '{}'\nplace = \"copy\"\n\
         [layer.mine]\nfrom = '{}'\nplace = \"copy\"\n",
        corp.path().display(),
        mine.path().display()
    ));
    p.folay(&["pull"]);
    p.write("A", "unpushed override\n");
    let out = p.folay(&["rm", "A"]);
    assert!(out.contains("set-aside"), "{out}");
    assert_eq!(p.read("A"), "corp\n");
    assert_eq!(p.read(".git/folay/set-aside/mine/A"), "unpushed override\n");
}

#[test]
fn a_subfolder_fork_starts_from_upstream_and_keeps_local_edits() {
    for has_edit in [false, true] {
        let w = World::new();
        let up = w.remote("up", &[("A", "from-up\n"), ("B", "from-up-b\n")]);
        let fork = w.remote("fork", &[]);
        let p = w.project("app");
        p.local(&format!(
            "stack = ['mine']\n[layer.mine]\nfrom = '{fork}'\ndir = 'me/app'\nupstream = '{up}'\nplace = 'copy'\n"
        ));
        if has_edit {
            p.write("A", "my-local-a\n");
            p.folay(&["add", "A"]);
        }
        p.folay(&["pull"]);
        assert_eq!(p.read("A"), if has_edit { "my-local-a\n" } else { "from-up\n" });
        assert_eq!(p.read("B"), "from-up-b\n");
    }
}

#[test]
fn rm_layer_keeps_unpushed_detached_head_commits() {
    let w = World::new();
    let url = w.remote("ov", &[("A", "1\n")]);
    let tag_work = w.checkout(&url, "tw");
    tag_work.git(&["tag", "v1"]);
    tag_work.git(&["push", "-q", "origin", "v1"]);

    let p = w.project("app");
    p.local(&format!("stack = [\"mine\"]\n[layer.mine]\nfrom = \"{url}\"\nref = \"v1\"\nplace = \"copy\"\n"));
    p.folay(&["pull"]);
    p.write("A", "local-only\n");
    p.folay(&["git", "add", "A"]);
    p.folay(&["git", "commit", "-qm", "local detached commit"]);

    let out = p.folay(&["rm", "--layer", "mine"]);
    assert!(out.contains("work that was not pushed is kept in"), "{out}");
    assert!(p.exists(".git/folay/layers/mine"));
}

#[test]
fn inplace_keeps_raw_line_endings_and_leaves_user_directories_intact() {
    let w = World::new();
    let p = w.project("app");
    p.write(".gitattributes", "*.txt text eol=crlf\n");
    p.git(&["add", ".gitattributes"]);
    p.git(&["commit", "-qm", "crlf"]);

    let url = w.remote("ov", &[("notes.txt", "line1\nline2\n"), ("other.txt", "v1\n")]);
    p.folay(&["clone", &url, "--name", "mine"]);
    assert_eq!(p.read("notes.txt"), "line1\nline2\n");
    assert_eq!(p.status().of("notes.txt", "marks"), json!([]));

    fs::remove_file(p.path().join("other.txt")).unwrap();
    p.write("other.txt/keep.md", "user dir data");

    let work = w.checkout(&url, "work");
    work.write("notes.txt", "upstream1\nline2\n");
    work.write("other.txt", "v2\n");
    work.publish("upstream");

    p.folay_fails(&["pull"]);
    assert_eq!(p.read("other.txt/keep.md"), "user dir data");
    assert_eq!(p.read("notes.txt"), "upstream1\nline2\n");
    assert_eq!(p.status().of("notes.txt", "marks"), json!([]));
}

#[test]
fn changing_and_removing_a_mode_rule_is_not_an_edit() {
    for placement in ["copy", "inplace"] {
        let w = World::new();
        let url = w.remote("ov", &[("run.sh", "echo hi\n")]);
        let p = w.project("app");
        let layer = format!("stack = ['mine']\n[layer.mine]\nfrom = '{url}'\nplace = '{placement}'\n");
        p.local(&format!("{layer}[paths]\n'run.sh' = {{ access = {{ mode = '0750' }} }}\n"));
        p.folay(&["pull"]);
        assert_eq!(p.status().of("run.sh", "marks"), json!([]));

        p.folay(&["config", "--to", "local", "paths.\"run.sh\".access", "{ mode = '0755' }"]);
        #[cfg(unix)]
        assert_eq!(fs::metadata(p.path().join("run.sh")).unwrap().permissions().mode() & 0o777, 0o755);
        assert_eq!(p.status().of("run.sh", "marks"), json!([]));
        p.local(&layer);
        p.folay(&["pull"]);
        assert_eq!(p.status().of("run.sh", "marks"), json!([]));
    }
}

#[test]
fn a_partial_clone_merges_remote_files_with_commits_and_unstaged_edits() {
    let w = World::new();
    let files: Vec<(String, String)> =
        (0..40).map(|i| (format!("d/f{i}.txt"), format!("f{i}-1\nf{i}-2\nf{i}-3\nf{i}-4\nf{i}-5\n"))).collect();
    let refs: Vec<(&str, &str)> = files.iter().map(|(k, v)| (k.as_str(), v.as_str())).collect();
    let url = w.remote("ov", &refs);

    let p = w.project("app");
    p.folay(&["clone", &url, "--dir", "d", "--name", "mine"]);

    for i in 0..40 {
        p.write(&format!("f{i}.txt"), &format!("f{i}-1\nf{i}-2\nf{i}-3\nf{i}-4\nLOCAL-{i}\n"));
    }
    p.folay(&["git", "add", "-A"]);
    p.folay(&["git", "commit", "-qm", "local 40"]);
    p.write("f0.txt", "f0-1\nf0-2\nUNCOMMITTED\nf0-4\nLOCAL-0\n");

    let other = w.checkout(&url, "other");
    for i in 0..40 {
        other.write(&format!("d/f{i}.txt"), &format!("REMOTE-{i}\nf{i}-2\nf{i}-3\nf{i}-4\nf{i}-5\n"));
    }
    other.write("d/new_remote.txt", "hello\n");
    other.publish("remote 40 + new");

    p.folay(&["pull"]);
    assert_eq!(p.read("f0.txt"), "REMOTE-0\nf0-2\nUNCOMMITTED\nf0-4\nLOCAL-0\n");
    assert_eq!(p.read("f39.txt"), "REMOTE-39\nf39-2\nf39-3\nf39-4\nLOCAL-39\n");
    assert_eq!(p.read("new_remote.txt"), "hello\n");
}

#[test]
fn editing_a_clashed_override_allows_push_and_updates_its_base() {
    let w = World::new();
    let corp_url = w.remote("corp", &[("A", "base\n")]);
    let mine_url = w.remote("mine", &[]);
    let p = w.project("app");
    p.local(&format!(
        "stack = [\"corp\", \"mine\"]\n\
         [layer.corp]\nfrom = \"{corp_url}\"\nplace = \"copy\"\n\
         [layer.mine]\nfrom = \"{mine_url}\"\nplace = \"copy\"\n"
    ));
    p.folay(&["pull"]);
    p.write("A", "mine1\n");
    p.folay(&["push"]);

    let corp_work = w.checkout(&corp_url, "cw");
    corp_work.write("A", "corp2\n");
    corp_work.publish("corp2");

    p.folay(&["pull"]);
    assert_eq!(p.status().of("A", "marks"), json!(["clash"]));
    // The clash is about one file. Others are sent.
    p.write("B", "other\n");
    p.folay(&["add", "B"]);
    p.folay(&["push"]);
    assert_eq!(p.status().of("A", "marks"), json!(["clash"]));
    assert_eq!(w.checkout(&mine_url, "sent").read("B"), "other\n");

    p.write("A", "resolved\n");
    p.folay(&["push"]);
    assert_eq!(p.status().of("A", "marks"), json!([]));
    assert_eq!(p.status().of("A", "below_changed"), json!(null));
}

#[test]
fn inplace_keeps_both_additions_when_global_merge_requires_fast_forward() {
    let (_world, p, other) = git_pair(&[("A", "1\n")], "conflict = 'theirs'");

    p.write("NEW.txt", "mine-new\n");
    p.folay(&["add", "NEW.txt"]);

    other.write("NEW.txt", "theirs-new\n");
    other.publish("add NEW");

    p.git(&["config", "--global", "merge.ff", "only"]);
    p.folay(&["pull"]);
    assert_eq!(p.read("NEW.txt"), "theirs-new\n");
    assert_eq!(p.read(".git/folay/set-aside/mine/NEW.txt"), "mine-new\n");
}

#[test]
fn staging_an_inplace_resolution_keeps_the_result_through_push() {
    let w = World::new();
    let url = w.remote("ov", &[("A", "base\n")]);
    let p = w.project("app");
    p.folay(&["clone", &url, "--name", "mine"]);

    p.write("A", "mine1\n");
    let other = w.checkout(&url, "other");
    other.write("A", "other1\n");
    other.publish("other");

    let err = p.folay_fails(&["push"]);
    assert!(err.contains("marked in it"), "{err}");

    p.write("A", "resolved\n");
    p.folay(&["git", "add", "A"]);
    assert_eq!(p.read("A"), "resolved\n");
    p.folay(&["push"]);
    assert_eq!(p.read("A"), "resolved\n");
    other.git(&["pull", "-q"]);
    assert_eq!(other.read("A"), "resolved\n");
}

#[test]
fn inplace_reset_keeps_new_and_modified_files() {
    let w = World::new();
    let url = w.remote("ov", &[("A", "v1\n")]);
    let p = w.project("app");
    p.folay(&["clone", &url, "--name", "mine"]);
    p.write("A", "v2\n");
    p.write("NEW.txt", "brand-new\n");
    p.folay(&["add", "NEW.txt"]);
    p.folay(&["push"]);

    p.folay(&["git", "reset", "HEAD~1"]);
    assert_eq!(p.read("A"), "v2\n");
    assert_eq!(p.read("NEW.txt"), "brand-new\n");
    assert_eq!(p.status().of("A", "marks"), json!(["edited"]));
}

#[test]
fn removing_a_never_pushed_file_clears_its_exact_rule() {
    let w = World::new();
    let url = w.remote("ov", &[("A", "base\n")]);
    let p = w.project("app");
    p.folay(&["clone", &url, "--name", "mine"]);
    let other = w.checkout(&url, "other");
    p.folay(&["config", "--to", "local", "paths.\"NOTES.md\"", "true"]);
    p.write("NOTES.md", "local only\n");
    p.folay(&["rm", "NOTES.md"]);
    p.folay(&["push"]);
    other.git(&["pull", "-q"]);
    assert!(!other.exists("NOTES.md"), "removed exact-rule file was published on push");
    assert_eq!(p.read("NOTES.md"), "local only\n");
}

#[test]
fn theirs_preserves_a_displaced_copy_in_set_aside() {
    let (_world, p, other) = git_pair(&[("A", "base\n")], "place = 'copy'\nconflict = 'theirs'");
    p.write("A", "my-discarded-edit\n");

    other.write("A", "remote-winner\n");
    other.publish("remote");
    p.folay(&["pull"]);
    assert_eq!(p.read("A"), "remote-winner\n");
    assert_eq!(p.read(".git/folay/set-aside/mine/A"), "my-discarded-edit\n");
}

#[test]
fn theirs_keeps_unstaged_edits_during_a_partial_push() {
    let (_world, p, other) = git_pair(&[("A", "baseA\n"), ("B", "baseB\n")], "conflict = 'theirs'");

    p.write("A", "editA\n");
    p.write("B", "my-precious-B\n");
    p.folay(&["git", "add", "A"]);

    other.write("B", "remote-B\n");
    other.publish("remote B");

    p.folay(&["push"]);
    assert_eq!(p.read("B"), "remote-B\n");
    assert_eq!(p.read(".git/folay/set-aside/mine/B"), "my-precious-B\n");
}

#[test]
fn theirs_keeps_displaced_commits_in_set_aside() {
    let (_world, p, other) = git_pair(&[("A", "base\n")], "conflict = 'theirs'");
    p.write("A", "my-committed-edit\n");
    p.folay(&["git", "add", "A"]);
    p.folay(&["git", "commit", "-qm", "local commit"]);

    other.write("A", "remote-winner\n");
    other.publish("remote");
    p.folay(&["push"]);
    assert_eq!(p.read("A"), "remote-winner\n");
    assert_eq!(p.read(".git/folay/set-aside/mine/A"), "my-committed-edit\n");
}

#[test]
fn theirs_keeps_newer_edits_when_setting_aside_a_conflicting_commit() {
    let (_world, p, other) = git_pair(&[("A", "orig-title\nbody\n")], "conflict = 'theirs'");

    p.write("A", "offline-title\nbody\n");
    p.folay(&["git", "add", "A"]);
    p.folay(&["git", "commit", "-qm", "offline"]);

    other.write("A", "remote-title\nbody\n");
    other.publish("remote");
    p.write("A", "remote-title\nbody\nUNCOMMITTED_EXTRA\n");

    p.folay(&["pull"]);
    assert_eq!(p.read("A"), "remote-title\nbody\nUNCOMMITTED_EXTRA\n");
    assert_eq!(p.read(".git/folay/set-aside/mine/A"), "offline-title\nbody\n");
}

#[test]
fn a_path_can_keep_local_edits_during_a_merge() {
    let w = World::new();
    let url = w.remote("ov", &[("B", "base\n")]);
    let p = w.project("app");
    p.folay(&["clone", &url, "--name", "mine"]);
    p.folay(&["config", "--to", "local", "paths.\"B\".conflict", "\"mine\""]);
    p.write("B", "my-side\n");
    let other = w.checkout(&url, "other");
    other.write("B", "their-side\n");
    other.publish("remote B");
    p.folay(&["pull"]);
    assert_eq!(p.read("B"), "my-side\n");
}

#[test]
fn a_path_can_keep_local_edits_during_a_rebase() {
    let (_world, p, other) = git_pair(&[("B", "base\n")], "conflict = 'rebase'\n[paths]\nB = { conflict = 'mine' }");
    p.write("B", "my-rebased-B\n");

    other.write("B", "remote-B\n");
    other.publish("remote B");
    p.folay(&["push"]);
    assert_eq!(p.read("B"), "my-rebased-B\n");
    other.git(&["pull", "-q"]);
    assert_eq!(other.read("B"), "my-rebased-B\n");
}

#[test]
fn inplace_rebase_preserves_rm_keep_ordinary_file() {
    let (_world, p, other) = git_pair(&[("A", "v1\n"), ("B", "b1\n")], "conflict = 'rebase'");

    p.folay(&["rm", "--keep", "A"]);
    p.write("A", "ordinary-user-file\n");

    other.write("B", "b2\n");
    other.publish("remote B");

    p.folay(&["push"]);
    assert_eq!(p.read("A"), "ordinary-user-file\n");
    assert_eq!(p.read("B"), "b2\n");
}

#[test]
fn rebase_accepts_a_remote_deletion_and_keeps_our_edit() {
    for command in ["pull", "push"] {
        let (_world, p, other) =
            git_pair(&[("A", "base\n")], "conflict = 'rebase'\n[paths]\nA = { conflict = 'theirs' }");
        p.write("A", "my-edit\n");

        fs::remove_file(other.path().join("A")).unwrap();
        other.publish("delete A");

        p.folay(&[command]);
        assert!(!p.exists("A"));
        assert_eq!(p.read(".git/folay/set-aside/mine/A"), "my-edit\n");
    }
}

#[test]
fn rebase_keeps_a_local_deletion_against_a_remote_edit() {
    let (_world, p, other) =
        git_pair(&[("x/A", "v1\n")], "conflict = 'rebase'\n[paths]\n'x/A' = { conflict = 'mine' }");
    p.folay(&["rm", "x/A"]);

    other.write("x/A", "remote-v2\n");
    other.publish("remote change");
    p.folay(&["push"]);
    assert!(!p.exists("x/A"));
}

#[test]
fn a_push_leaves_clashing_commits_to_git() {
    let (_world, p, other) = git_pair(&[("NOTES.md", "base\n")], "place = 'copy'\npull = ['checkout']");
    p.write("NOTES.md", "local\n");
    p.folay(&["git", "add", "-A"]);
    p.folay(&["git", "commit", "-qm", "local"]);

    other.write("NOTES.md", "remote\n");
    other.publish("remote");

    p.git(&["switch", "-qc", "b2"]);
    let err = p.folay_fails(&["push"]);
    assert!(err.contains("NOTES.md changed on both sides"), "{err}");
}

#[test]
fn automatic_pull_honors_the_mine_conflict_policy() {
    let (_world, p, other) = git_pair(&[("A", "base\n")], "place = 'copy'\nconflict = 'mine'\npull = ['checkout']");
    p.write("A", "mine-edit\n");

    other.write("A", "remote-edit\n");
    other.publish("remote");

    p.git(&["switch", "-qc", "f1"]);
    assert_eq!(p.read("A"), "mine-edit\n");
    assert!(!p.status().of("A", "marks").as_array().unwrap().contains(&json!("clash")));
}

#[test]
fn an_automatic_pull_decides_file_by_file() {
    let (_world, p, other) =
        git_pair(&[("A", "baseA\n"), ("B", "baseB\n")], "pull = ['checkout']\n[paths]\nA = { conflict = 'theirs' }");
    p.write("A", "first-version\n");
    p.folay(&["git", "add", "A"]);
    p.folay(&["git", "commit", "-qm", "offline A"]);
    p.write("A", "LATEST-WORK\n");
    p.write("B", "localB\n");

    other.write("A", "remoteA\n");
    other.write("B", "remoteB\n");
    other.publish("remote both");

    p.git(&["switch", "-qc", "b1"]);
    assert_eq!((p.read("A").as_str(), p.read("B").as_str()), ("remoteA\n", "localB\n"));
    assert_eq!(p.read(".git/folay/set-aside/mine/A"), "first-version\n");
    assert_eq!(p.read(".git/folay/set-aside/mine/A.1"), "LATEST-WORK\n");
    assert_eq!(p.status().of("B", "marks"), json!(["edited", "clash"]));
}

#[test]
fn a_completed_rebase_does_not_prevent_aborting_the_next_automatic_pull() {
    let (_world, p, other) = git_pair(
        &[("A", "base\n"), ("B", "base\n")],
        "conflict = 'rebase'\npull = ['checkout']\n[paths]\nA = { conflict = 'mine' }",
    );
    p.write("A", "local1\n");

    other.write("A", "remote1\n");
    other.publish("r1");
    // Git can leave REBASE_HEAD behind after a successful rebase.
    p.folay(&["push"]);
    other.git(&["pull", "-q"]);

    p.write("B", "localB\n");
    p.folay(&["git", "add", "B"]);
    p.folay(&["git", "commit", "-qm", "localB"]);
    other.write("B", "remoteB\n");
    other.publish("r2");
    p.git(&["switch", "-qc", "b2"]);
    assert_eq!(p.read("B"), "localB\n");
}

#[cfg(unix)]
#[test]
fn git_layers_refuse_links_outside_the_layer_and_into_git() {
    let w = World::new();
    let secret = w.path("host-secret.txt");
    fs::write(&secret, "TOP_SECRET").unwrap();

    let url = w.remote("evil", &[("sub/ok.txt", "ok")]);
    let work = w.checkout(&url, "evil-work");
    symlink(".git", work.path().join("sub/d")).unwrap();
    symlink(&secret, work.path().join("sub/leak.txt")).unwrap();
    work.publish("evil symlinks");

    let p = w.project("app");
    let err = p.folay_fails(&["clone", &url, "--dir", "sub", "--place", "copy", "--name", "evil"]);
    assert!(err.contains("outside the layer or into .git"), "{err}");
    assert!(!p.exists("d"), "symlink into .git must not be placed");
    assert!(!p.exists("leak.txt"), "external symlink in git layer must not leak local files");

    fs::remove_file(work.path().join("sub/d")).unwrap();
    work.write("sub/d/pwn", "owned");
    work.publish("second");
    p.folay_fails(&["pull"]);
    assert!(!p.path().join(".git/pwn").exists());
    assert_eq!(p.read("d/pwn"), "owned");
}

#[cfg(unix)]
#[test]
fn access_leaves_external_symlink_targets_untouched() {
    let w = World::new();
    let outside = w.path("outside.txt");
    fs::write(&outside, "keep-mode").unwrap();
    fs::set_permissions(&outside, PermissionsExt::from_mode(0o644)).unwrap();

    let url = w.remote("ov", &[("ok.txt", "ok")]);
    let work = w.checkout(&url, "ov-work");
    symlink(&outside, work.path().join("sym")).unwrap();
    work.publish("external symlink");

    let p = w.project("app");
    p.folay_fails(&["-c", "layer.ov.access=private", "clone", &url, "--name", "ov"]);
    assert_eq!(fs::metadata(&outside).unwrap().permissions().mode() & 0o777, 0o644);
}

#[cfg(unix)]
#[test]
fn inplace_chained_symlinks_escaping_root_are_rejected() {
    let w = World::new();
    let outside = w.path("OUTSIDE_SECRET");
    fs::write(&outside, "SECRET").unwrap();

    let url = w.remote("evil", &[("ok.txt", "ok")]);
    let work = w.checkout(&url, "evil-work");
    fs::create_dir_all(work.path().join("a/b/c")).unwrap();
    symlink("../..", work.path().join("a/b/c/up")).unwrap();
    symlink("up/../../OUTSIDE_SECRET", work.path().join("a/b/c/esc")).unwrap();
    work.publish("chained escape");

    let p = w.project("app");
    let err = p.folay_fails(&["clone", &url, "--name", "evil", "--place", "inplace"]);
    assert!(err.contains("outside"), "{err}");
    assert!(!p.exists("a/b/c/esc"), "escaping chained symlink must not be placed");
    assert_eq!(p.read("ok.txt"), "ok");
}

#[cfg(unix)]
#[test]
fn a_link_cannot_escape_through_a_directory_link_in_the_project() {
    let w = World::new();
    let outside = w.path("OUTSIDE_SECRET");
    fs::write(&outside, "SECRET").unwrap();

    let p = w.project("app");
    fs::create_dir_all(p.path().join("a/b/c")).unwrap();
    symlink("../..", p.path().join("a/b/c/up")).unwrap();
    p.git(&["add", "a/b/c/up"]);
    p.git(&["commit", "-qm", "dir link"]);

    let layer = w.folder("ov", &[]);
    fs::create_dir_all(layer.path().join("a/b/c")).unwrap();
    symlink("up/../../OUTSIDE_SECRET", layer.path().join("a/b/c/esc")).unwrap();
    layer.write("ok.txt", "ok");

    let err = p.folay_fails(&["clone", layer.path().to_str().unwrap(), "--name", "ov", "--place", "copy"]);
    assert!(err.contains("outside"), "{err}");
    assert!(!p.exists("a/b/c/esc"), "cross-project symlink escape must not be placed");
    assert_eq!(p.read("ok.txt"), "ok");
}

#[cfg(unix)]
#[test]
fn a_link_cannot_escape_through_a_directory_link_in_another_layer() {
    let w = World::new();
    let outside = w.path("OUTSIDE_SECRET");
    fs::write(&outside, "SECRET").unwrap();
    let p = w.project("app");
    let l1 = w.folder("l1", &[]);
    fs::create_dir_all(l1.path().join("a/b/c")).unwrap();
    symlink("../..", l1.path().join("a/b/c/up")).unwrap();
    let l2 = w.folder("l2", &[]);
    fs::create_dir_all(l2.path().join("a/b/c")).unwrap();
    symlink("up/../../OUTSIDE_SECRET", l2.path().join("a/b/c/esc")).unwrap();
    p.local(&format!(
        "stack = [\"l1\", \"l2\"]\n\
         [layer.l1]\nfrom = '{}'\nplace = \"copy\"\n\
         [layer.l2]\nfrom = '{}'\nplace = \"copy\"\n",
        l1.path().display(),
        l2.path().display()
    ));
    let err = p.folay_fails(&["pull"]);
    assert!(err.contains("outside"), "{err}");
    assert!(!p.exists("a/b/c/esc"), "cross-layer symlink escape must not be placed");
}

#[cfg(unix)]
#[test]
fn a_link_can_target_a_managed_file() {
    let w = World::new();
    let layer = w.folder("ov", &[("AGENTS.md", "rules\n")]);
    let p = w.project("app");
    p.folay(&["clone", layer.path().to_str().unwrap(), "--name", "ov"]);
    assert_eq!(p.read("AGENTS.md"), "rules\n");

    symlink("AGENTS.md", layer.path().join("CLAUDE.md")).unwrap();
    p.folay(&["pull"]);
    assert_eq!(p.read("CLAUDE.md"), "rules\n");
}

#[cfg(unix)]
#[test]
fn a_link_can_target_a_file_inside_a_linked_folder() {
    let w = World::new();
    let p = w.project("app");
    let valid = w.folder("valid", &[(".claude/skills/a.md", "skill\n")]);
    fs::create_dir_all(valid.path().join("docs")).unwrap();
    symlink(".claude/skills", valid.path().join("skills")).unwrap();
    symlink("../skills/a.md", valid.path().join("docs/a")).unwrap();
    p.folay(&["clone", valid.path().to_str().unwrap(), "--name", "valid"]);
    p.folay(&["pull"]);
    assert_eq!(p.read("docs/a"), "skill\n");
}

#[cfg(unix)]
#[test]
fn a_folder_layer_refuses_chained_links_that_escape_the_project() {
    let w = World::new();
    let outside = w.path("OUTSIDE_SECRET");
    fs::write(&outside, "SECRET").unwrap();

    let layer = w.folder("ov", &[]);
    fs::create_dir_all(layer.path().join("a/b/c")).unwrap();
    symlink("../..", layer.path().join("a/b/c/up")).unwrap();
    symlink("up/../../OUTSIDE_SECRET", layer.path().join("a/b/c/esc")).unwrap();
    let p = w.project("app");
    let err = p.folay_fails(&["clone", layer.path().to_str().unwrap(), "--name", "ov"]);
    assert!(err.contains("outside"), "{err}");
    assert!(!p.exists("a/b/c/esc"));
}

#[cfg(unix)]
#[test]
fn an_update_that_makes_an_existing_link_escape_removes_it() {
    for (placement, replace) in [("place = 'copy'", false), ("", false), ("", true)] {
        let w = World::new();
        fs::write(w.path("OUTSIDE"), "secret").unwrap();
        let p = w.project("app");
        let first = w.folder("first/p/q/r", &[]);
        let second = w.folder("second/p/q/r", &[]);
        let link = first.path().join("esc");
        symlink("s/../../OUTSIDE", &link).unwrap();
        p.local(&format!(
            "stack = ['first', 'second']\n\
             [layer.first]\nfrom = '../first'\n{placement}\n\
             [layer.second]\nfrom = '../second'\n{placement}\n"
        ));
        p.folay(&["pull"]);
        assert!(p.exists("p/q/r/esc"));

        symlink("../../../top", second.path().join("s")).unwrap();
        if replace {
            fs::remove_file(&link).unwrap();
            symlink("s/../../OUTSIDE2", &link).unwrap();
        }
        let err = p.folay_fails(&["pull"]);
        assert!(err.contains("outside"), "{err}");
        assert!(!p.exists("p/q/r/esc"));
    }
}

#[cfg(unix)]
#[test]
fn pull_and_git_pull_remove_escaping_symlinks_from_inplace_layers() {
    for command in [&["pull"][..], &["git", "pull"]] {
        let w = World::new();
        let outside = w.path("OUTSIDE");
        fs::write(&outside, "SECRET").unwrap();

        let url = w.remote("ov", &[("notes.md", "safe\n"), ("ok.txt", "ok\n")]);
        let p = w.project("app");
        p.folay(&["clone", &url, "--name", "mine"]);
        assert_eq!(p.read("notes.md"), "safe\n");

        let work = w.checkout(&url, "work");
        fs::remove_file(work.path().join("notes.md")).unwrap();
        symlink("../OUTSIDE", work.path().join("notes.md")).unwrap();
        work.publish("replace with escape");

        let err = p.folay_fails(command);
        assert!(err.contains("outside"), "{err}");
        assert!(!p.exists("notes.md"), "in-place pull left escaping symlink on disk");
    }
}

#[cfg(unix)]
#[test]
fn a_refused_symlink_preserves_saved_edits_and_allows_other_layers_to_pull() {
    let w = World::new();
    let outside = w.path("OUTSIDE");
    fs::write(&outside, "SECRET").unwrap();

    let url1 = w.remote("one", &[("notes.md", "base\nline 2\nline 3\nend\n"), ("ok.txt", "ok\n")]);
    let url2 = w.remote("two", &[("other.txt", "v1\n")]);
    let p = w.project("app");
    p.folay(&["clone", &url1, "--name", "one"]);
    p.folay(&["clone", &url2, "--name", "two"]);

    p.write("notes.md", "base\nline 2\nline 3\nmy-precious-edit\n");

    let work1 = w.checkout(&url1, "work1");
    fs::remove_file(work1.path().join("notes.md")).unwrap();
    symlink("../OUTSIDE", work1.path().join("notes.md")).unwrap();
    work1.publish("bad link");

    let work2 = w.checkout(&url2, "work2");
    work2.write("other.txt", "v2\n");
    work2.publish("update two");

    let err = p.folay_fails(&["pull"]);
    assert!(err.contains("notes.md") && err.contains("outside"), "{err}");
    assert_eq!(p.read("notes.md"), "base\nline 2\nline 3\nmy-precious-edit\n");

    let status = p.folay(&["status"]);
    assert!(status.contains("notes.md"), "{status}");
    let err_two = p.folay_fails(&["pull", "two"]);
    assert!(err_two.contains("notes.md"), "{err_two}");
    assert_eq!(p.read("other.txt"), "v2\n");
    assert_eq!(p.read("notes.md"), "base\nline 2\nline 3\nmy-precious-edit\n");

    p.write("notes.md", "base\nline 2\nline 3\nmy-second-edit\n");
    p.folay(&["status"]);
    assert_eq!(p.read("notes.md"), "base\nline 2\nline 3\nmy-second-edit\n");

    fs::remove_file(work1.path().join("notes.md")).unwrap();
    work1.write("notes.md", "upstream\nline 2\nline 3\nend\n");
    work1.publish("fix link");
    p.folay(&["pull"]);
    p.folay(&["push"]);
    let merged = "upstream\nline 2\nline 3\nmy-second-edit\n";
    assert_eq!(p.read("notes.md"), merged);
    assert_eq!(w.checkout(&url1, "verify").read("notes.md"), merged);
}

#[cfg(unix)]
#[test]
fn external_links_created_by_the_user_are_neither_pushed_nor_removed() {
    let w = World::new();
    let outside = w.path("OUTSIDE");
    fs::write(&outside, "SECRET").unwrap();

    let url = w.remote("ov", &[("a.txt", "a\n")]);
    let p = w.project("app");
    p.folay(&["clone", &url, "--name", "mine"]);

    symlink(&outside, p.path().join("lnk")).unwrap();
    let err = p.folay_fails(&["add", "lnk"]);
    assert!(err.contains("outside"), "{err}");
    assert!(p.path().join("lnk").is_symlink(), "user's own symlink should not be deleted");
    p.folay(&["push"]);

    let check = w.checkout(&url, "check");
    assert!(!check.exists("lnk"), "escaping symlink must never be pushed");

    fs::create_dir_all(p.path().join("notes")).unwrap();
    p.folay(&["add", "notes"]);
    symlink(&outside, p.path().join("notes/outside_link")).unwrap();
    let err2 = p.folay_fails(&["pull"]);
    assert!(err2.contains("notes/outside_link") && err2.contains("outside"), "{err2}");
    assert!(p.path().join("notes/outside_link").is_symlink(), "user's own symlink in overlay folder was deleted");
    fs::remove_file(p.path().join("notes/outside_link")).unwrap();
    p.folay(&["pull"]);
}

#[cfg(unix)]
#[test]
fn an_unreadable_layer_file_keeps_its_project_copy() {
    let w = World::new();
    let folder = w.folder("src", &[("keep.txt", "precious\n")]);
    let p = w.project("app");
    p.local(&format!("stack = [\"src\"]\n[layer.src]\nfrom = '{}'\nplace = \"copy\"\n", folder.path().display()));
    p.folay(&["pull"]);
    assert_eq!(p.read("keep.txt"), "precious\n");

    let src_file = folder.path().join("keep.txt");
    let orig_mode = fs::metadata(&src_file).unwrap().permissions().mode();
    fs::set_permissions(&src_file, fs::Permissions::from_mode(0o000)).unwrap();
    if fs::File::open(&src_file).is_err() {
        assert!(p.folay_fails(&["pull"]).contains("keep.txt"));
    } else {
        // Root may still read a file with mode 000.
        p.folay(&["pull"]);
    }
    fs::set_permissions(&src_file, fs::Permissions::from_mode(orig_mode)).unwrap();
    assert_eq!(p.read("keep.txt"), "precious\n", "transient read error must not delete project copy");
}
