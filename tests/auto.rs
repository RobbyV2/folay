use std::ffi::OsStr;
use std::fs;
use std::path::PathBuf;
#[cfg(unix)]
use std::process::Command;
use std::thread;
use std::time::{Duration, Instant};

use crate::world::{Dir, World};

fn wait_until(mut check: impl FnMut() -> bool) -> bool {
    let start = Instant::now();
    while start.elapsed() < Duration::from_secs(30) {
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

    /// Returns after the first round, which starts once the watcher sees file events.
    fn start(p: &Dir, args: &[&str]) -> Self {
        Self::start_with(p, args, &[])
    }

    fn start_with(p: &Dir, args: &[&str], env: &[(&str, &OsStr)]) -> Self {
        let mut watcher = Self(p.spawn_folay(&[&["watch", "--debounce-ms", "100"][..], args].concat(), env));
        let ready = wait_until(|| {
            if let Some(status) = watcher.0.try_wait().unwrap() {
                panic!("folay watch exited during startup with {status}");
            }
            Self::is_locked(p, "watched") && Self::idle(p)
        });
        assert!(ready, "watch timed out before it began");
        watcher
    }

    #[cfg(unix)]
    fn signal(&self) {
        assert!(Command::new("kill").args(["-TERM", &self.0.id().to_string()]).status().unwrap().success());
    }

    fn idle(p: &Dir) -> bool {
        !Self::is_locked(p, "lock")
    }

    fn is_locked(p: &Dir, name: &str) -> bool {
        fs::File::options().write(true).open(Self::records(p).join(name)).is_ok_and(|file| file.try_lock().is_err())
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

#[cfg(unix)]
#[test]
fn git_works_after_a_hook_was_set_up_only_in_part_and_after_folay_went_away() {
    let w = World::new();
    w.folder("src", &[("A", "one")]);
    let p = w.project("app");
    let settings = "stack = ['mine']\n[layer.mine]\nfrom = '../src'\nplace = 'copy'\n";
    p.local(&format!("{settings}pull = ['checkout', 'commit']\n"));
    let program = w.path("folay");
    fs::copy(env!("CARGO_BIN_EXE_folay"), &program).unwrap();

    let path = w.path_with_git(
        "case \"$*\" in *'--local hook.'*) test -e \"$ONCE\" && exit 1; : > \"$ONCE\";; esac; exec git \"$@\"",
    );
    let once = w.path("once");
    p.spawn_folay(&["pull"], &[("PATH", &path), ("ONCE", once.as_os_str())]).wait().unwrap();
    p.git(&["status", "--porcelain"]);
    p.git(&["switch", "-qc", "first"]);
    p.local(settings);
    p.folay(&["pull"]);
    assert!(!p.read(".git/config").contains("[hook"));

    p.local(&format!("{settings}pull = ['checkout', 'commit']\n"));
    p.program(program.to_str().unwrap(), &["pull"]);
    fs::remove_file(program).unwrap();
    p.git(&["switch", "-qc", "second"]);
    p.git(&["worktree", "add", "-q", "../linked"]);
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

    p.git(&["switch", "-q", "theirs"]);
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

#[test]
fn watch_pushes_directory_edits_to_both_remotes_after_git_status() {
    let w = World::new();
    let origin = w.remote("origin", &[("app/notes/A", "original\n")]);
    let shared = w.checkout(&origin, "shared");
    shared.git(&["remote", "add", "mirror", &w.remote("mirror", &[])]);
    shared.git(&["push", "-q", "mirror", "HEAD"]);
    let remotes = ["origin.git", "mirror.git"].map(|name| w.folder(name, &[]));
    let p = w.project("app");
    p.local(
        "stack = ['mine']\n[layer.mine]\nfrom = '../shared'\ndir = 'app'\nplace = 'copy'\n\
         pull = ['change']\npush = ['change']\n[layer.mine.remotes.mirror]\n\
         [paths]\n'notes/' = { place = 'directory' }\n\
         [cleanup.pack]\non = ['startup', '1d']\nhistory = { layer = 'mine', gc = true }\n",
    );
    p.folay(&["pull"]);
    let initial = shared.git(&["rev-parse", "HEAD"]);
    let tip = |remote: &Dir| fs::read_to_string(remote.path().join("refs/heads/main")).unwrap_or_default();
    let sent = |previous: &str| {
        remotes.iter().all(|remote| {
            let current = tip(remote);
            !current.trim().is_empty() && current.trim() != previous
        })
    };
    p.write("notes/A", "startup\n");
    let _watcher = Watcher::start(&p, &[]);
    let home = w.folder("home", &[]);
    let log = || home.read("log");
    assert!(wait_until(|| log().contains("Ran git gc") && sent(&initial)), "{}", log());
    let before = shared.git(&["rev-parse", "HEAD"]);

    p.write("notes/A", "original\nedited\n");
    p.folay(&["git", "status", "-sb"]);
    assert_eq!(shared.read("app/notes/A"), "original\nedited\n");
    assert!(wait_until(|| sent(&before)), "{}", log());
    for remote in &remotes {
        assert_eq!(remote.git(&["show", "main:app/notes/A"]), "original\nedited");
    }
    assert_eq!(log().matches("Ran git gc").count(), 1);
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

    // The trigger was added by hand, so git has no checkout hook yet.
    p.local(&format!("{settings}pull = ['checkout']\n"));
    let _watcher = Watcher::start(&p, &[]);
    assert_eq!(p.read("A"), "one");
    p.git(&["switch", "-qc", "feature"]);
    assert!(wait_until(|| p.read("A") == "two" && Watcher::idle(&p)), "watch missed the checkout");
    p.local(&format!("{settings}pull = ['change']\n"));
    src.write("A", "three");
    assert!(wait_until(|| p.read("A") == "three"), "watch missed a new trigger");
    src.write("A", "four");
    assert!(wait_until(|| p.read("A") == "four"), "watch missed an edit in a relative source");
    #[cfg(target_os = "linux")]
    {
        w.folder("new", &[("A", "five")]);
        fs::rename(src.path(), w.path("old")).unwrap();
        fs::rename(w.path("new"), src.path()).unwrap();
        assert!(wait_until(|| p.read("A") == "five"), "watch missed a source that was replaced");
        src.write("A", "six");
        assert!(wait_until(|| p.read("A") == "six"), "watch missed an edit in a source that was replaced");
    }
}

#[test]
fn watch_defaults_to_the_current_project_and_searches_only_explicit_parents() {
    let w = World::new();
    let parent = w.folder("work", &[]);
    w.project("work/app");
    w.project("work/other");
    w.project("work/group/nested");

    assert_eq!(parent.folay(&["--dry-run", "watch", "."]), "Would watch no projects");
    for name in ["app", "other", "group/nested"] {
        parent.at(name).local("");
    }
    let out = parent.folay(&["-C", "app", "--dry-run", "watch"]);
    assert!(out.contains("app (debounce") && !out.contains("other"), "{out}");
    for args in [&["--dry-run", "watch"][..], &["--dry-run", "service", "install"]] {
        let error = parent.folay_fails(args);
        assert!(error.contains("projects"), "{error}");
    }
    let out = parent.folay(&["--dry-run", "watch", "."]);
    assert!(["app", "other", "nested"].iter().all(|name| out.contains(&format!("{name} (debounce"))), "{out}");
    let out = parent.folay(&["--dry-run", "watch", "*"]);
    assert!(out.contains("app (debounce") && out.contains("other (debounce") && !out.contains("nested"), "{out}");
    let out = parent.folay(&["--dry-run", "watch", "g*/**"]);
    assert!(out.contains("nested (debounce") && !out.contains("app (debounce"), "{out}");
    let dry = parent.folay(&["--dry-run", "service", "install", "app", "other"]);
    assert!(dry.contains("app") && dry.contains("other"), "{dry}");
    parent.folay_fails(&["service", "remove", "app"]);
}

#[test]
fn watch_projects_follow_config_environment_flags_and_explicit_paths() {
    let w = World::new();
    let p = w.project("base");
    p.local("");
    for name in ["user", "env", "flag", "explicit"] {
        w.project(name).local("");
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
    assert!(dry.contains("Would add") && dry.contains("Would install"), "{dry}");
    // The service reads the user config that it was installed with.
    #[cfg(unix)]
    assert!(dry.contains("XDG_CONFIG_HOME") && dry.contains(w.path("home/config").to_str().unwrap()), "{dry}");

    // On Linux, World isolates XDG_CONFIG_HOME and unsets DBUS/XDG_RUNTIME_DIR, so live unit creation is sandboxed.
    #[cfg(target_os = "linux")]
    {
        assert_eq!(p.folay(&["service", "status"]), "not installed");
        let installed = p.folay(&["service", "install"]);
        assert!(installed.contains("Installed"), "{installed}");
        let unit = w.path("home/config/systemd/user/folay.service");
        let text = fs::read_to_string(&unit).unwrap();
        for line in ["KillMode=mixed", "Environment=\"PATH="] {
            assert!(text.contains(line), "{text}");
        }
        assert!(text.lines().any(|line| line.starts_with("ExecStart=:\"/") && line.ends_with("\" watch")), "{text}");
        let status = p.folay(&["service", "status"]);
        assert!(status.starts_with("installed") && status.ends_with("/app"), "{status}");
        let removed = p.folay(&["service", "remove"]);
        assert!(removed.contains("Removed"), "{removed}");
        assert!(p.folay(&["service", "status"]).starts_with("not installed"));
    }
}

#[cfg(target_os = "linux")]
#[test]
fn projects_can_be_registered_one_after_the_other_while_the_watcher_runs() {
    let w = World::new();
    let layer = |p: &Dir| {
        p.local("stack = ['mine']\n[layer.mine]\nfrom = '../../mine'\nplace = 'copy'\npush = ['change']\n");
        p.folay(&["pull"]);
    };
    let mine = w.folder("mine", &[("A", "original"), ("B", "original")]);
    let (first, second) = (w.project("home/first"), w.project("home/second"));
    layer(&first);
    layer(&second);
    let config = w.folder("home/config/folay", &[("config.toml", "# mine\nprojects = [\n  '~/absent', # later\n]\n")]);
    first.folay(&["service", "install", "."]);
    let _watcher = Watcher::start(&first, &[]);
    second.folay(&["service", "install", ".", "../first", "~/second"]);
    assert_eq!(
        config.read("config.toml"),
        "# mine\nprojects = [\n  '~/absent', # later\n  \"~/first\",\n  \"~/second\",\n]\n"
    );
    let status = first.folay(&["service", "status"]);
    assert!(["~/absent: no project", "/first", "/second"].iter().all(|text| status.contains(text)), "{status}");
    for (p, path) in [(&first, "A"), (&second, "B")] {
        p.write(path, "edited");
        assert!(wait_until(|| mine.read(path) == "edited"), "watch did not send {path}");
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

#[cfg(unix)]
fn hook(remote: &Dir, body: &str) {
    use std::os::unix::fs::PermissionsExt;

    remote.replace("hooks/pre-receive", &format!("#!/bin/sh\n: > received\n{body}\n"));
    fs::set_permissions(remote.path().join("hooks/pre-receive"), fs::Permissions::from_mode(0o755)).unwrap();
}

/// A project that sends each edit of `A` to a bare repository, which is returned as well.
#[cfg(unix)]
fn sending(w: &World, place: &str) -> (Dir, Dir) {
    let url = w.remote("ov", &[("A", "initial\n")]);
    let p = w.project("app");
    p.local(&format!("stack = ['mine']\n[layer.mine]\nfrom = '{url}'\nplace = '{place}'\npush = ['change']\n"));
    p.folay(&["pull"]);
    (p, w.folder("ov.git", &[]))
}

#[cfg(unix)]
#[test]
fn watch_sends_an_edit_made_before_it_started_and_repeats_a_failed_push() {
    for place in ["copy", "symlink", "hardlink"] {
        let w = World::new();
        let (p, remote) = sending(&w, place);
        let is_sent = |text: &str| wait_until(|| remote.git(&["show", "HEAD:A"]) == text);
        p.write("A", "before\n");
        let _watcher = Watcher::start(&p, &[]);
        assert!(is_sent("before"), "{place}: an earlier edit was not sent");
        p.write("A", "after\n");
        assert!(is_sent("after"), "{place}: an edit was not sent");

        hook(&remote, "exit 1");
        p.write("A", "refused\n");
        assert!(wait_until(|| remote.exists("received")), "{place}: the push never reached the remote");
        fs::remove_file(remote.path().join("hooks/pre-receive")).unwrap();
        assert!(is_sent("refused"), "{place}: the failed push was not repeated");
    }
}

#[cfg(unix)]
#[test]
fn a_signal_lets_the_running_push_end_and_a_second_one_does_not() {
    let w = World::new();
    let (p, remote) = sending(&w, "copy");
    w.user_config("isolate = true\n");
    for (edit, is_patient) in [("first", true), ("second", false)] {
        let mut watcher = Watcher::start(&p, &[]);
        remote.write("pause", "");
        let _ = fs::remove_file(remote.path().join("received"));
        hook(&remote, "while test -f pause; do sleep 0.05; done");
        p.write("A", edit);
        assert!(wait_until(|| remote.exists("received")), "the push never reached the remote");
        let processes = Command::new("ps").args(["-A", "-o", "args"]).output().unwrap();
        let round = format!("-C {} sync --on change", p.path().canonicalize().unwrap().display());
        assert!(String::from_utf8_lossy(&processes.stdout).contains(&round), "the round has no process of its own");

        watcher.signal();
        if is_patient {
            assert!(watcher.0.try_wait().unwrap().is_none(), "the watcher left its round behind");
            fs::remove_file(remote.path().join("pause")).unwrap();
        }
        let mut status = None;
        let ended = wait_until(|| {
            // Two signals that arrive together count as one.
            if !is_patient {
                watcher.signal();
            }
            status = watcher.0.try_wait().unwrap();
            status.is_some()
        });
        assert!(ended, "the watcher did not end after the {edit} push");
        assert_eq!(status.unwrap().success(), is_patient);
        let _ = fs::remove_file(remote.path().join("pause"));
        assert!(wait_until(|| remote.git(&["show", "HEAD:A"]) == edit && Watcher::idle(&p)));
    }
}

#[cfg(unix)]
#[test]
fn a_signal_ends_a_round_that_waits_for_a_remote() {
    let w = World::new();
    let (p, _) = sending(&w, "copy");
    let (path, asked) = (
        w.path_with_git("case \"$*\" in *fetch*) : > \"$ASKED\"; exec sleep 99;; esac; exec git \"$@\""),
        w.path("asked"),
    );
    let env = [("PATH", path.as_os_str()), ("ASKED", asked.as_os_str())];
    for isolate in [false, true] {
        w.user_config(&format!("isolate = {isolate}\n"));
        let mut watcher = Watcher::start_with(&p, &[], &env);
        assert!(wait_until(|| asked.exists()));
        watcher.signal();
        assert!(wait_until(|| watcher.0.try_wait().unwrap().is_some_and(|status| status.success())), "{isolate}");
        fs::remove_file(&asked).unwrap();
    }
}

#[cfg(unix)]
#[test]
fn a_signal_lets_sync_finish_its_project_and_start_no_other() {
    let w = World::new();
    let (p, remote) = sending(&w, "copy");
    let other = w.project("other");
    let mine = w.folder("mine", &[("B", "new")]);
    other.local(&format!("stack = ['mine']\n[layer.mine]\nfrom = '{}'\n", mine.path().display()));
    remote.write("pause", "");
    hook(&remote, "while test -f pause; do sleep 0.05; done");
    p.write("A", "edit");
    let mut sync = Watcher(p.spawn_folay(&["sync", ".", "../other"], &[]));
    assert!(wait_until(|| remote.exists("received")));
    sync.signal();
    thread::sleep(Duration::from_millis(300));
    assert!(sync.0.try_wait().unwrap().is_none(), "the push was left behind");
    fs::remove_file(remote.path().join("pause")).unwrap();
    assert!(wait_until(|| sync.0.try_wait().unwrap().is_some()));
    assert_eq!(remote.git(&["show", "HEAD:A"]), "edit");
    assert!(w.folder("home", &[]).read("log").contains("other: folay was told to end"));
    assert!(!other.exists("B"));
}

#[test]
fn every_line_of_a_watcher_names_its_project() {
    for isolate in [false, true] {
        let w = World::new();
        w.folder("mine", &[("NOTES", "text")]);
        let projects = ["one", "two"].map(|name| w.project(name));
        for p in &projects {
            p.local("stack = ['mine', 'gone']\n[layer.mine]\nfrom = '../mine'\nplace = 'copy'\npull = ['change']\n");
        }
        w.user_config(&format!("isolate = {isolate}\nprojects = ['../one', '../two']\n"));
        let _watcher = Watcher(projects[0].spawn_folay(&["watch"], &[]));
        let log = || w.folder("home", &[]).read("log").replace('\\', "/");
        let roots = projects.each_ref().map(|p| p.git(&["rev-parse", "--show-toplevel"]));
        let is_said = |text: &str| roots.iter().all(|root| log().lines().any(|line| line == format!("{root}: {text}")));
        assert!(wait_until(|| is_said("write NOTES")), "{}", log());
        assert!(wait_until(|| roots.iter().all(|root| log().contains(&format!("{root}: gone:")))), "{}", log());
        let is_named = |line: &str| roots.iter().any(|root| line.starts_with(&format!("{root}: ")));
        assert!(log().lines().all(is_named), "{}", log());
    }
    let w = World::new();
    w.folder("mine", &[("NOTES", "text")]);
    let p = w.project("app");
    p.local("stack = ['mine']\n[layer.mine]\nfrom = '../mine'\nplace = 'copy'\n");
    assert_eq!(p.folay(&["sync"]), "write NOTES");
}

#[test]
fn watch_finds_an_overlay_that_comes_later_or_is_made_anew() {
    let w = World::new();
    w.folder("mine", &[("A", "one")]);
    let (p, later) = (w.project("app"), w.project("later"));
    let settings = "stack = ['mine']\n[layer.mine]\nfrom = '../mine'\nplace = 'copy'\npull = ['change']\n";
    let config = w.folder("home/config/folay", &[]);
    // A change of the list lets the watcher look at once.
    let look = || config.replace("user.toml", "projects = ['../app', '../later']\n");
    look();
    p.local(settings);
    let _watcher = Watcher::start(&p, &[]);
    let is_found = |p: &Dir| {
        wait_until(|| {
            look();
            Watcher::is_locked(p, "watched")
        })
    };
    later.local(settings);
    assert!(is_found(&later), "the watcher does not see an overlay that came later");
    assert!(wait_until(|| later.exists("A")));
    // Windows does not remove a folder with an open file.
    #[cfg(unix)]
    {
        fs::remove_dir_all(p.path().join(".git/folay")).unwrap();
        p.local(settings);
        assert!(is_found(&p), "the watcher holds a lock that nobody sees");
    }
}

#[test]
fn watch_places_the_layers_of_the_user_config_in_a_project_that_is_new() {
    let w = World::new();
    w.folder("mine", &[("A", "one")]);
    let p = w.project("app");
    w.user_config("stack = ['mine']\n[layer.mine]\nfrom = '../mine'\nplace = 'copy'\npull = ['change']\n");
    let _watcher = Watcher(p.spawn_folay(&["watch"], &[]));
    assert!(wait_until(|| p.exists("A")));
}

#[test]
fn watch_releases_the_last_project_when_the_list_is_emptied() {
    let w = World::new();
    let home = w.folder("home", &[]);
    let p = w.project("app");
    p.local("");
    w.user_config("projects = ['../app']\n");
    let _watcher = Watcher(home.spawn_folay(&["watch"], &[]));
    assert!(wait_until(|| Watcher::is_locked(&p, "watched")));
    home.replace("config/folay/user.toml", "projects = []\n");
    assert!(wait_until(|| !Watcher::is_locked(&p, "watched")));
}

#[cfg(unix)]
#[test]
fn the_commit_hook_tells_the_watcher_about_a_detached_commit() {
    let w = World::new();
    let mine = w.folder("mine", &[("A", "one")]);
    let p = w.project("app");
    p.local("stack = ['mine']\n[layer.mine]\nfrom = '../mine'\nplace = 'copy'\npush = ['commit']\n");
    p.folay(&["pull"]);
    p.git(&["switch", "-q", "--detach"]);
    let _watcher = Watcher::start(&p, &[]);
    p.write("A", "edited");
    assert!(wait_until(|| Watcher::saved(&p, "A", "edited")));
    assert_eq!(mine.read("A"), "one");
    p.git(&["commit", "--allow-empty", "-qm", "detached"]);
    assert!(wait_until(|| mine.read("A") == "edited"));
}

#[cfg(unix)]
#[test]
fn a_commit_counts_although_the_branch_changed_before_the_watcher_looked() {
    let w = World::new();
    let mine = w.folder("mine", &[("A", "one")]);
    let p = w.project("app");
    p.local("stack = ['mine']\n[layer.mine]\nfrom = '../mine'\nplace = 'copy'\npush = ['commit']\n");
    p.folay(&["pull"]);
    let path = w.path_with_git(
        "case \"$*\" in 'symbolic-ref -q HEAD') while test -e \"$PAUSE\"; do sleep 0.02; done;; esac; exec git \"$@\"",
    );
    let pause = w.path("pause");
    let _watcher = Watcher::start_with(&p, &[], &[("PATH", &path), ("PAUSE", pause.as_os_str())]);
    p.write("A", "edited");
    assert!(wait_until(|| Watcher::saved(&p, "A", "edited")));
    fs::write(&pause, "").unwrap();
    p.git(&["commit", "--allow-empty", "-qm", "project"]);
    p.git(&["switch", "-qc", "other"]);
    fs::remove_file(&pause).unwrap();
    assert!(wait_until(|| mine.read("A") == "edited"), "the commit was lost");
}

#[cfg(unix)]
#[test]
fn watch_ignores_files_outside_the_overlay_and_finds_new_folders_of_it() {
    let w = World::new();
    w.folder("mine", &[("A", "original"), ("B", "original")]);
    let p = w.project("app");
    p.local("stack = ['mine']\n[layer.mine]\nfrom = '../mine'\nplace = 'copy'\n[paths]\n'**/NOTES' = true\n");
    p.folay(&["pull"]);
    fs::remove_file(p.path().join("B")).unwrap();
    // Every round lists what the project tracks, and this git counts that.
    let log = w.path("count");
    let path = w.path_with_git("case \"$*\" in *--stage*) echo >> \"$COUNT\";; esac; exec git \"$@\"");
    let _watcher = Watcher::start_with(&p, &[], &[("PATH", &path), ("COUNT", log.as_os_str())]);
    let count = || fs::metadata(&log).map_or(0, |meta| meta.len());
    let mut before = 0;
    assert!(wait_until(|| {
        thread::sleep(Duration::from_millis(400));
        before == std::mem::replace(&mut before, count()) && before > 0
    }));
    let start = Instant::now();
    // A round would start every half second, and one on another occasion does not count.
    for number in 0.. {
        p.write(&format!("target/{}/{number}", number % 50), "object");
        if start.elapsed() > Duration::from_secs(2) {
            break;
        }
    }
    assert!(count() <= before + 1, "build output started rounds");

    p.write("A", "edited");
    assert!(wait_until(|| Watcher::saved(&p, "A", "edited")));
    assert!(!p.exists("B"), "saving put back a file that was deleted");
    let away = w.folder("away", &[("deep/NOTES", "moved")]);
    fs::rename(away.path(), p.path().join("target/away")).unwrap();
    assert!(wait_until(|| Watcher::saved(&p, "target/away/deep/NOTES", "moved")), "a moved folder was not seen");
    p.write(".gitignore", "!/A\n");
    assert!(wait_until(|| p.exists(".git/info/attributes")), "a file that .gitignore shows to git has no filter");
}

#[test]
fn sync_runs_the_layers_of_a_trigger_or_all_and_goes_on_after_a_failure() {
    let w = World::new();
    let mine = w.folder("mine", &[("A", "1"), ("B", "1")]);
    let (p, broken) = (w.project("work/app"), w.project("work/broken"));
    let settings = "stack = ['mine']\n[layer.mine]\nfrom = '../../mine'\nplace = 'copy'\npull = ['90m']\n";
    p.local(settings);
    p.folay(&["pull"]);
    mine.write("A", "2");
    p.write("B", "edited");
    for on in [&["--on"][..], &["--on", "change"]] {
        p.folay(&[&["sync"], on].concat());
        assert!(Watcher::saved(&p, "B", "edited"));
        assert_eq!(p.read("A"), "1", "{on:?} pulled");
    }
    let dry = p.folay(&["--dry-run", "sync"]);
    assert!(dry.contains("would get") && dry.contains('A'), "{dry}");
    p.folay(&["sync", "--on", "change", "--on", "1h30m"]);
    assert_eq!((p.read("A").as_str(), mine.read("B").as_str()), ("2", "1"));

    broken.local("stack = ['absent']\n");
    let plain = w.project("work/plain");
    w.user_config(&format!("projects = ['{}']\n", w.path("work").display()));
    let home = w.folder("home", &[]);
    let error = home.folay_fails(&["sync"]);
    assert!(error.contains("broken: absent") && !error.contains("app:"), "{error}");
    w.user_config("projects = ['../work/plain']\n");
    home.folay(&["sync"]);
    assert!(!plain.exists(".git/folay"));
    assert_eq!(mine.read("B"), "edited");
    assert!(p.folay_fails(&["sync", "--on", "never"]).contains("not a trigger"));
}

#[cfg(unix)]
#[test]
fn sync_asks_once_for_projects_sharing_a_checkout() {
    let w = World::new();
    let url = w.remote("ov", &[("a/A", "one"), ("b/B", "two")]);
    let mine = w.checkout(&url, "mine");
    for name in ["a", "b"] {
        let p = w.project(name);
        p.local(&format!("stack = ['mine']\n[layer.mine]\nfrom = '../mine'\ndir = '{name}'\n"));
        p.folay(&["pull"]);
    }
    let path = w.path_with_git("case \" $* \" in *' fetch '*) echo >> \"$COUNT\";; esac; exec git \"$@\"");
    let count = w.path("count");
    let env = [("PATH", path.as_os_str()), ("COUNT", count.as_os_str())];
    let home = w.folder("home", &[]);
    let args = ["sync", "../a", "../b"];
    home.folay_env(&args, &env);
    assert_eq!(fs::read(&count).unwrap(), b"\n");
    mine.git(&["remote", "set-url", "origin", "../missing"]);
    assert!(!home.spawn_folay(&args, &env).wait().unwrap().success());
    assert_eq!(fs::read(count).unwrap(), b"\n\n");
}
