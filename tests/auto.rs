use std::fs;
use std::path::PathBuf;
use std::thread;
use std::time::{Duration, Instant};

use crate::world::{Dir, World};

fn wait_until(mut check: impl FnMut() -> bool) -> bool {
    let start = Instant::now();
    while start.elapsed() < Duration::from_secs(15) {
        if check() {
            return true;
        }
        thread::sleep(Duration::from_millis(50));
    }
    false
}

struct Watcher(std::process::Child);

impl Watcher {
    fn records(p: &Dir) -> PathBuf {
        let git = p.path().join(".git");
        let git = if git.is_file() { PathBuf::from(p.git(&["rev-parse", "--absolute-git-dir"])) } else { git };
        git.join("folay")
    }

    fn start(p: &Dir, paths: &[&str]) -> Self {
        // Wait for the first observed edit, since Git startup time varies across systems.
        let state = Self::records(p).join("state.json");
        let modified = || fs::metadata(&state).and_then(|m| m.modified()).ok();
        let before = modified();
        let mut watcher = Self(p.spawn_folay(&[&["watch", "--debounce-ms", "100"][..], paths].concat(), &[]));
        let mut longer = false;
        let mut updated = false;
        let ready = wait_until(|| {
            if let Some(status) = watcher.0.try_wait().unwrap() {
                panic!("folay watch exited during startup with {status}");
            }
            updated |= modified().is_some_and(|t| Some(t) != before);
            if updated {
                return Self::idle(p);
            }
            // Windows can skip notifications for repeated zero-byte writes. Change the size on every attempt.
            p.write("watch-probe", if longer { "xx" } else { "x" });
            longer = !longer;
            false
        });
        assert!(
            ready,
            "watch timed out waiting for {}",
            if updated { "project lock release" } else { "a state.json update after probe writes" }
        );
        watcher
    }

    fn idle(p: &Dir) -> bool {
        fs::File::options().write(true).open(Self::records(p).join("lock")).is_ok_and(|file| file.try_lock().is_ok())
    }

    fn saved(p: &Dir, path: &str, text: &str) -> bool {
        let records = Self::records(p);
        let state: serde_json::Value = serde_json::from_slice(&fs::read(records.join("state.json")).unwrap()).unwrap();
        state["saved"].as_object().unwrap().iter().any(|(holder, edits)| {
            edits[path]["changed"].is_object()
                && fs::read_to_string(records.join("saved").join(holder).join(path)).ok().as_deref() == Some(text)
        })
    }
}

impl Drop for Watcher {
    fn drop(&mut self) {
        let _ = self.0.kill();
        let _ = self.0.wait();
    }
}

#[test]
fn checkout_and_commit_hooks_sync_and_populate_new_worktrees() {
    let w = World::new();
    let url = w.remote("ov", &[("NOTES.md", "v1\n")]);
    let p = w.project("app");
    p.local(&format!(
        "stack = [\"mine\"]\n\
         [layer.mine]\nfrom = \"{url}\"\nplace = \"copy\"\n\
         pull = [\"checkout\"]\npush = [\"commit\"]\n"
    ));
    p.folay(&["pull"]);
    assert_eq!(p.read("NOTES.md"), "v1\n");

    // Another machine updates the overlay.
    let other = w.checkout(&url, "other");
    other.write("NOTES.md", "v2\n");
    other.publish("v2");

    // Switching branches triggers `post-checkout` -> auto-pull!
    p.git(&["switch", "-qc", "feature"]);
    assert_eq!(p.read("NOTES.md"), "v2\n");

    // Editing overlay and committing in the project triggers `post-commit` -> auto-push!
    p.write("NOTES.md", "v3\n");
    p.write("code.rs", "// hi\n");
    p.git(&["add", "code.rs"]);
    p.git(&["commit", "-qm", "project commit"]);
    other.git(&["pull", "-q"]);
    assert_eq!(other.read("NOTES.md"), "v3\n");

    // Creating a linked worktree triggers `post-checkout` -> overlay placed there too!
    let wt_path = w.path("wt");
    p.git(&["worktree", "add", "-q", "-b", "wt-branch", wt_path.to_str().unwrap()]);
    let wt = p.at("../wt");
    assert_eq!(wt.read("NOTES.md"), "v3\n");
}

#[cfg(unix)]
#[test]
fn checkout_runs_alongside_a_shell_hook_that_exits_and_restores_its_body() {
    use std::os::unix::fs::PermissionsExt;

    let w = World::new();
    let p = w.project("app");
    let src = w.folder("src", &[("A", "one")]);
    let hook = p.path().join(".git/hooks/post-checkout");
    let script = "#!/bin/sh\nprintf '%s' \"$3\" > hook-ran\nexit 0";
    p.write(".git/hooks/post-checkout", script);
    fs::set_permissions(&hook, fs::Permissions::from_mode(0o755)).unwrap();
    let settings = "stack = ['mine']\n[layer.mine]\nfrom = '../src'\nplace = 'copy'\n";
    p.local(&format!("{settings}pull = ['checkout']\n"));
    p.folay(&["pull"]);
    src.write("A", "two");
    p.git(&["switch", "-qc", "other"]);
    assert_eq!(p.read("hook-ran"), "1");
    assert_eq!(p.read("A"), "two");

    p.local(settings);
    p.folay(&["pull"]);
    assert_eq!(fs::read_to_string(&hook).unwrap(), script);
    assert_eq!(fs::metadata(hook).unwrap().permissions().mode() & 0o777, 0o755);
}

#[test]
fn sparse_merge_parks_atomic_saves_without_triggering_a_push() {
    let w = World::new();
    let src = w.folder("mine", &[("A", "original")]);
    let p = w.project("app");
    p.git(&["switch", "-qc", "team"]);
    p.write("A", "project");
    p.git(&["add", "A"]);
    p.git(&["commit", "-qm", "team"]);
    p.git(&["switch", "-q", "main"]);
    p.git(&["branch", "base"]);

    p.local("stack = ['mine']\n[layer.mine]\nfrom = '../mine'\nplace = 'sparse'\npush = ['checkout', 'commit']\n");
    p.folay(&["pull"]);
    p.replace("A", "atomic");
    p.git(&["merge", "--ff-only", "team"]);
    assert_eq!(p.read("A"), "project");
    assert_eq!(src.read("A"), "original");
    assert_eq!(p.git(&["status", "--porcelain"]), "");
    p.git(&["switch", "-q", "base"]);
    assert_eq!(p.read("A"), "atomic");
    assert_eq!(src.read("A"), "atomic");
    p.replace("A", "another edit");
    p.git(&["commit", "--allow-empty", "-qm", "trigger"]);
    assert_eq!(src.read("A"), "another edit");
}

#[test]
fn sparse_keeps_file_hooks_until_the_last_worktree_stops_using_them() {
    let w = World::new();
    w.folder("mine", &[("A", "original")]);
    let p = w.project("app");
    p.local("stack = ['mine']\n[layer.mine]\nfrom = '../mine'\nplace = 'sparse'\n");
    p.folay(&["pull"]);
    p.git(&["worktree", "add", "-q", "-b", "other", "../linked"]);
    let linked = p.at("../linked");
    assert!(linked.path().join("A").is_symlink());
    let hooks = [".git/hooks/post-checkout", ".git/hooks/post-merge", ".git/hooks/post-commit"];
    // Older Git versions bundled in editors ignore config-based hooks.
    let copy = ["-c", "layer.mine.place=copy", "pull"];
    p.folay(&copy);
    for hook in hooks {
        assert!(p.read(hook).contains("# folay start"));
    }
    assert!(!p.read(".git/config").contains("[hook \"folay-"));
    linked.folay(&copy);
    for hook in hooks {
        assert!(!p.exists(hook));
    }
}

#[test]
fn sparse_refuses_custom_hook_paths_and_incompatible_hooks_before_installing_any() {
    let w = World::new();
    w.folder("mine", &[("A", "private")]);
    let p = w.project("app");
    let clone = ["clone", "../mine", "--place", "sparse"];
    p.git(&["config", "core.hooksPath", "custom"]);
    assert!(p.folay_fails(&clone).contains("core.hooksPath"));
    p.git(&["config", "--unset", "core.hooksPath"]);
    let foreign = "#!/usr/bin/python3\nprint('merged')\n";
    p.write(".git/hooks/post-merge", foreign);
    assert!(p.folay_fails(&clone).contains("post-merge"));
    assert_eq!(p.read(".git/hooks/post-merge"), foreign);
    for file in ["A", ".git/hooks/post-checkout", ".git/hooks/post-commit", ".git/info/sparse-checkout"] {
        assert!(!p.exists(file));
    }
}

#[test]
fn auto_pull_clash_is_undone_and_reported_by_status() {
    let w = World::new();
    let url = w.remote("ov", &[("NOTES.md", "base\n")]);
    let p = w.project("app");
    p.local(&format!(
        "stack = [\"mine\"]\n\
         [layer.mine]\nfrom = \"{url}\"\nplace = \"copy\"\n\
         pull = [\"checkout\"]\n"
    ));
    p.folay(&["pull"]);

    // Local edit in overlay repo (committed locally, not pushed) and conflicting remote commit.
    p.write("NOTES.md", "local\n");
    p.folay(&["git", "add", "-A"]);
    p.folay(&["git", "commit", "-qm", "local"]);

    let other = w.checkout(&url, "other");
    other.write("NOTES.md", "remote\n");
    other.publish("remote");

    // Switching branches runs auto-pull: clash is aborted, working file has NO conflict markers, status marks clash.
    p.git(&["switch", "-qc", "b2"]);
    assert_eq!(p.read("NOTES.md"), "local\n");
    assert!(!p.read("NOTES.md").contains("<<<<<<<"));
    assert_eq!(p.status().of("NOTES.md", "marks"), serde_json::json!(["edited", "clash"]));
}

#[test]
fn watch_saves_edits_separately_from_pushing_and_auto_pushes_on_change() {
    let w = World::new();
    let url = w.remote("ov", &[("NOTES.md", "v1\n")]);
    let p = w.project("app");
    p.git(&["switch", "-qc", "theirs"]);
    p.write("NOTES.md", "teammate\n");
    p.git(&["add", "-f", "NOTES.md"]);
    p.git(&["commit", "-qm", "teammate"]);
    p.git(&["switch", "-q", "main"]);

    p.local(&format!(
        "stack = ['mine']\n[layer.mine]\nfrom = '{url}'\nplace = 'copy'\n[paths]\ngenerated = {{ text = 'value' }}\n"
    ));
    p.folay(&["pull"]);
    fs::remove_file(p.path().join("generated")).unwrap();

    let watcher = Watcher::start(&p, &[]);
    p.write("NOTES.md", "typed before switch\n");
    let saved = wait_until(|| Watcher::saved(&p, "NOTES.md", "typed before switch\n"));
    assert!(saved, "watch did not save edit in time");

    // No pull or push triggers. The watcher alone restores the local edit.
    p.git(&["switch", "-q", "theirs"]);
    assert!(wait_until(|| {
        let state: serde_json::Value = serde_json::from_str(&p.read(".git/folay/state.json")).unwrap();
        state["placed"].get("NOTES.md").is_none() && Watcher::idle(&p)
    }));
    assert_eq!(p.read("NOTES.md"), "teammate\n");
    p.git(&["switch", "-q", "main"]);
    assert!(wait_until(|| {
        fs::read_to_string(p.path().join("NOTES.md")).ok().as_deref() == Some("typed before switch\n")
            && Watcher::idle(&p)
    }));
    assert!(!p.exists("generated"), "manual restoration regenerated a file");
    drop(watcher);
    let check = w.checkout(&url, "check");
    assert_eq!(check.read("NOTES.md"), "v1\n");

    // Now enable `push = ["change"]` and verify watch pushes automatically.
    p.local(&format!("stack = [\"mine\"]\n[layer.mine]\nfrom = \"{url}\"\nplace = \"copy\"\npush = [\"change\"]\n"));
    let _watcher = Watcher::start(&p, &[]);
    p.write("NOTES.md", "auto-pushed\n");
    let pushed = wait_until(|| {
        let _ = check.git(&["pull", "-q"]);
        check.read("NOTES.md") == "auto-pushed\n"
    });
    assert!(pushed, "watch did not push on change");
}

#[cfg(unix)]
#[test]
fn watch_saves_directory_edits_and_restores_them_after_checkout() {
    let w = World::new();
    let src = w.folder("mine", &[("notes/A", "original")]);
    let p = w.project("app");
    p.git(&["switch", "-qc", "theirs"]);
    p.write("notes/A", "project");
    p.git(&["add", "notes/A"]);
    p.git(&["commit", "-qm", "project notes"]);
    p.git(&["switch", "-q", "main"]);
    p.local(
        "stack = ['mine']\n[layer.mine]\nfrom = '../mine'\nplace = 'copy'\n\
         [paths]\n'notes/' = { place = 'directory' }\n",
    );
    p.folay(&["pull"]);
    let notes = p.path().join("notes");
    assert!(notes.is_symlink());
    let _watcher = Watcher::start(&p, &[]);
    p.write("notes/A", "private");
    assert!(wait_until(|| Watcher::saved(&p, "notes/A", "private") && Watcher::idle(&p)));
    assert_eq!(src.read("notes/A"), "original");

    let state = Watcher::records(&p).join("state.json");
    let modified = || fs::metadata(&state).unwrap().modified().unwrap();
    let before = modified();
    p.git(&["switch", "-q", "theirs"]);
    assert!(wait_until(|| modified() != before && Watcher::idle(&p)));
    assert!(!notes.is_symlink());
    assert_eq!(p.read("notes/A"), "project");
    p.git(&["switch", "-q", "main"]);
    assert!(wait_until(|| {
        notes.is_symlink()
            && fs::read_to_string(notes.join("A")).ok().as_deref() == Some("private")
            && Watcher::idle(&p)
    }));
    assert_eq!(src.read("notes/A"), "original");
}

#[cfg(unix)]
#[test]
fn watch_pushes_backed_files_and_new_directory_entries_from_a_linked_worktree() {
    let w = World::new();
    let src = w.folder("mine", &[("A", "original"), ("notes/B", "original")]);
    let p = w.project("app");
    p.local(
        "stack = ['mine']\n[layer.mine]\nfrom = '../mine'\nplace = 'copy'\npush = ['change']\n\
         [paths]\nA = { place = 'backed' }\n'notes/' = { place = 'directory' }\n",
    );
    p.git(&["worktree", "add", "-q", "-b", "other", "../linked"]);
    let linked = p.at("../linked");
    linked.folay(&["pull"]);
    let working = Watcher::records(&linked).join("working");
    assert!(fs::canonicalize(linked.path().join("A")).unwrap().starts_with(working.canonicalize().unwrap()));
    assert!(linked.path().join("notes").is_symlink());
    let _watcher = Watcher::start(&linked, &[]);
    for (path, edit) in [("A", "updated"), ("notes/C", "new")] {
        linked.write(path, edit);
        assert!(
            wait_until(|| {
                fs::read_to_string(src.path().join(path)).ok().as_deref() == Some(edit) && Watcher::idle(&linked)
            }),
            "watch did not push {path}"
        );
    }
    assert_eq!(src.read("notes/B"), "original");
}

#[test]
#[cfg(unix)]
fn watch_pushes_a_second_edit_made_during_a_copy_layer_push() {
    use std::os::unix::fs::PermissionsExt;

    let w = World::new();
    let url = w.remote("ov", &[("A", "initial\n")]);
    let remote = w.folder("ov.git", &[]);
    let p = w.project("app");
    p.local(&format!("stack = ['mine']\n[layer.mine]\nfrom = '{url}'\nplace = 'copy'\npush = ['change']\n"));
    p.folay(&["pull"]);
    let _watcher = Watcher::start(&p, &[]);

    // Hold the first commit at the remote until the editor has already written the second version.
    remote.write("pause", "");
    remote.write("hooks/pre-receive", "#!/bin/sh\n: > received\nwhile test -f pause; do sleep 0.05; done\n");
    fs::set_permissions(remote.path().join("hooks/pre-receive"), fs::Permissions::from_mode(0o755)).unwrap();
    p.write("A", "first\n");
    assert!(wait_until(|| remote.exists("received")), "first push never reached the remote");
    p.write("A", "second\n");
    fs::remove_file(remote.path().join("pause")).unwrap();

    let sent = wait_until(|| {
        Watcher::idle(&p) && (p.read("A").contains("<<<<<<<") || remote.git(&["show", "HEAD:A"]) == "second")
    });
    assert_eq!(p.read("A"), "second\n");
    assert!(sent, "second edit never reached the remote");
    assert_eq!(remote.git(&["show", "HEAD:A"]), "second");
}

#[test]
fn watch_pulls_on_interval_from_user_projects_glob() {
    let w = World::new();
    let url = w.remote("ov", &[("A", "1\n")]);
    let p = w.project("work/app");
    p.local(&format!("stack = [\"mine\"]\n[layer.mine]\nfrom = \"{url}\"\nplace = \"copy\"\npull = [\"1s\"]\n"));
    p.folay(&["pull"]);
    w.user_config(&format!("projects = ['{}/work/*']\n", w.path("").display()));

    let other = w.checkout(&url, "other");
    other.write("A", "2\n");
    other.publish("v2");

    let home = w.folder("home", &[]);
    let _watcher = Watcher(home.spawn_folay(&["watch"], &[]));
    let pulled = wait_until(|| p.read("A") == "2\n");
    assert!(pulled, "watch did not pull on 1s interval");
}

#[test]
fn watch_handles_sibling_sources_and_a_checkout_without_an_installed_hook() {
    let w = World::new();
    let src = w.folder("src", &[("A", "one")]);
    let p = w.project("app");
    let settings = "stack = ['mine']\n[layer.mine]\nfrom = '../src'\nplace = 'copy'\n";
    p.local(settings);
    p.folay(&["pull"]);
    src.write("A", "two");

    // The triggers were added by hand, so git has no checkout hook yet.
    p.local(&format!("{settings}pull = ['checkout', 'change']\n"));
    let _watcher = Watcher::start(&p, &[]);
    p.git(&["switch", "-qc", "feature"]);
    let switched = wait_until(|| p.read("A") == "two");
    src.write("A", "three");
    let changed = wait_until(|| p.read("A") == "three");
    assert!(switched, "watch missed the checkout");
    assert!(changed, "watch missed an edit in a relative source");
}

#[test]
fn watch_defaults_to_the_current_project_and_searches_only_explicit_parents() {
    let w = World::new();
    let parent = w.folder("work", &[]);
    w.project("work/app");
    w.project("work/other");

    let out = parent.folay(&["-C", "app", "--dry-run", "watch"]);
    assert!(out.contains("app (debounce") && !out.contains("other"), "{out}");
    for args in [&["--dry-run", "watch"][..], &["--dry-run", "service", "install"]] {
        let error = parent.folay_fails(args);
        assert!(error.contains("projects"), "{error}");
    }
    let out = parent.folay(&["--dry-run", "watch", "."]);
    assert!(out.contains("app (debounce") && out.contains("other (debounce"), "{out}");
    let dry = parent.folay(&["--dry-run", "service", "install", "app", "other"]);
    assert!(dry.contains("app") && dry.contains("other"), "{dry}");
    parent.folay_fails(&["service", "remove", "app"]);
}

#[test]
fn watch_projects_follow_config_environment_flags_and_explicit_paths() {
    let w = World::new();
    let p = w.project("base");
    for name in ["user", "env", "flag", "explicit"] {
        w.project(name);
    }
    w.user_config("projects = ['../user']\n");
    let env = [("FOLAY_PROJECTS", std::ffi::OsStr::new("../env"))];
    let flags = ["-c", "projects=['../flag']", "--dry-run", "watch"];
    let file = p.folay(&["--dry-run", "watch"]);
    assert!(file.contains("user (debounce"), "{file}");
    let from_env = p.folay_env(&["--dry-run", "watch"], &env);
    assert!(from_env.contains("env (debounce") && !from_env.contains("user (debounce"), "{from_env}");
    let from_flag = p.folay_env(&flags, &env);
    assert!(from_flag.contains("flag (debounce") && !from_flag.contains("env (debounce"), "{from_flag}");
    let explicit = p.folay_env(&[&flags[..], &["../explicit"]].concat(), &env);
    assert!(explicit.contains("explicit (debounce") && !explicit.contains("flag (debounce"), "{explicit}");
    let dry = p.folay_env(&["--dry-run", "service", "install"], &env);
    assert!(dry.contains("../env"), "{dry}");
    let clear = p.folay_env(&["-c", "projects=[]", "--dry-run", "watch"], &env);
    assert!(clear.contains("base (debounce"), "{clear}");
    w.folder("home/config/folay", &[("zz.toml", "projects = []\n")]);
    let clear = p.folay(&["--dry-run", "watch"]);
    assert!(clear.contains("base (debounce"), "{clear}");
}

#[test]
fn service_install_status_and_remove() {
    let w = World::new();
    let p = w.project("app");
    // Always verify dry-run without touching the OS service manager.
    let dry = p.folay(&["--dry-run", "service", "install"]);
    assert!(dry.contains("Would"), "{dry}");

    // On Linux, World isolates XDG_CONFIG_HOME and unsets DBUS/XDG_RUNTIME_DIR, so live unit creation is sandboxed.
    #[cfg(target_os = "linux")]
    {
        assert_eq!(p.folay(&["service", "status"]), "not installed");
        let installed = p.folay(&["service", "install"]);
        assert!(installed.contains("Installed"), "{installed}");
        let unit = w.path("home/config/systemd/user/folay.service");
        let text = fs::read_to_string(&unit).unwrap();
        let root = p.path().canonicalize().unwrap();
        assert!(text.contains(&format!(r#""-C" "{}" "watch""#, root.display())), "{text}");
        p.folay(&["service", "install", "../a b", "../c%d", "../${HOME}"]);
        let text = fs::read_to_string(&unit).unwrap();
        assert!(text.contains(r#""../a b" "../c%%d" "../${HOME}""#), "{text}");
        let status = p.folay(&["service", "status"]);
        assert!(!status.contains("not installed"), "{status}");
        let removed = p.folay(&["service", "remove"]);
        assert!(removed.contains("Removed"), "{removed}");
        assert_eq!(p.folay(&["service", "status"]), "not installed");
    }
}

#[test]
fn watch_discovers_plain_parent_folder_and_pulls_on_local_source_change() {
    let w = World::new();
    let src = w.folder("src-layer", &[("A", "v1\n")]);
    let p = w.project("workspace/app");
    p.local(&format!(
        "stack = ['src']\n[layer.src]\nfrom = '{}'\nplace = 'copy'\npull = ['change']\n",
        src.path().display()
    ));
    p.folay(&["pull"]);
    assert_eq!(p.read("A"), "v1\n");

    let ws = w.path("workspace");
    let _watcher = Watcher::start(&p, &[ws.to_str().unwrap()]);
    src.write("A", "v2\n");
    assert!(wait_until(|| p.read("A") == "v2\n"), "watch did not pull from local source on change");
}
