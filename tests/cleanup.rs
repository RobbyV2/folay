use std::fmt::Write as _;
use std::fs;
use std::process::Child;
use std::time::{Duration, Instant, SystemTime};

use crate::world::{Dir, World};

#[test]
fn manual_events_conditions_and_previews_do_only_the_selected_work() {
    let w = World::new();
    let app = w.project("app");
    app.folay(&[
        "config",
        "--to",
        "local",
        "cleanup.temp",
        "{remove='scratch', on=['event:done'], present='ok', absent='hold'}",
    ]);
    app.folay(&["config", "--to", "local", "cleanup.other", "{remove='other'}"]);
    app.write("scratch/work", "work");
    app.write("other", "other");
    let fire = ["clean", "--on", "event:done"];
    assert!(app.folay(&["clean"]).contains("clean temp on event:done"));
    app.folay(&fire);
    assert!(app.exists("scratch/work"));
    app.write("ok", "");
    app.write("hold", "");
    app.folay(&fire);
    assert!(app.exists("scratch/work"));
    fs::remove_file(app.path().join("hold")).unwrap();
    assert!(app.folay(&["-n", "clean", "temp"]).contains("Would remove scratch"));
    app.folay_fails(&["clean", "temp", "typo"]);
    assert!(app.exists("scratch/work"));
    app.folay(&fire);
    assert!(!app.exists("scratch") && app.exists("other"));
    app.folay(&["clean", "other"]);
    assert!(!app.exists("other"));
}

#[test]
fn idle_means_the_last_change_anywhere_under_the_target() {
    let w = World::new();
    let app = w.project("app");
    app.local("[cleanup.old]\nremove='scratch'\nidle='2h30m'\non=['idle']");
    app.write("scratch/tmp/a", "recent");
    let old = SystemTime::now() - Duration::from_hours(3);
    let age = |name| fs::File::options().write(true).open(app.path().join(name)).unwrap().set_modified(old).unwrap();
    for name in ["scratch", "scratch/tmp"] {
        let path = app.path().join(name);
        #[cfg(windows)]
        let dir = {
            use std::os::windows::fs::OpenOptionsExt;
            fs::OpenOptions::new().access_mode(0x100).custom_flags(0x0200_0000).open(&path).unwrap()
        };
        #[cfg(not(windows))]
        let dir = fs::File::open(path).unwrap();
        dir.set_modified(old).unwrap();
    }
    app.folay(&["clean", "old"]);
    assert!(app.exists("scratch/tmp/a"));
    age("scratch/tmp/a");
    app.folay(&["clean", "old"]);
    assert!(!app.exists("scratch"));
}

#[test]
fn reject_malformed_jobs_and_protect_source_data() {
    let w = World::new();
    let app = w.project("app");
    for job in [
        "remove='../outside'",
        "remove='.git/HEAD'",
        "remove='main.rs'",
        "remove='folay.toml'",
        "remove='tmp'\nrun=['git']",
        "remove='tmp'\non=['idle']",
        "remove='tmp'\non=['0s']",
        "run=[]",
        "run=['git']\non=['bad']",
        "history={project=true, keep=0}",
        "history={gc=true}",
        "history={project=true, layer='mine', keep=0, branch='main'}",
    ] {
        app.local(&format!("[cleanup.bad]\n{job}"));
        app.folay_fails(&["clean", "bad"]);
    }
    assert!(app.exists("main.rs") && app.exists(".git/HEAD"));
    app.local("[cleanup.bad]\nremove='notes'");
    w.folder("source", &[("notes/n", "precious")]);
    app.folay(&["clone", "../source", "--place", "copy", "--to", "local"]);
    app.folay_fails(&["clean", "bad"]);
    assert_eq!(app.read("notes/n"), "precious");
}

#[test]
fn a_command_and_its_check_get_separate_arguments_and_no_implicit_shell() {
    let w = World::new();
    let app = w.project("app");
    app.local(
        r#"
[cleanup.save]
check = ["git", "config", "--get", "test.ready"]
run = ["git", "config", "test.result", "one $two *"]
on = ["event:external"]
"#,
    );
    app.folay(&["clean", "save"]);
    app.git_fails(&["config", "--get", "test.result"]);
    app.git(&["config", "test.ready", "true"]);
    app.folay(&["--dry-run", "clean", "save"]);
    app.git_fails(&["config", "--get", "test.result"]);
    app.folay(&["clean", "--on", "event:external"]);
    assert_eq!(app.git(&["config", "--get", "test.result"]), "one $two *");
}

struct Watcher(Child, std::path::PathBuf);

impl Watcher {
    fn start(app: &Dir, w: &World) -> Self {
        Self(app.spawn_folay(&["watch", ".", "--debounce-ms", "30"], &[]), w.path("home/log"))
    }

    #[track_caller]
    fn until(&mut self, condition: impl Fn() -> bool) {
        let start = Instant::now();
        while !condition() {
            assert!(
                self.0.try_wait().unwrap().is_none() && start.elapsed() < Duration::from_secs(25),
                "{}",
                fs::read_to_string(&self.1).unwrap_or_default()
            );
            std::thread::sleep(Duration::from_millis(25));
        }
    }
}

impl Drop for Watcher {
    fn drop(&mut self) {
        let _ = self.0.kill();
        let _ = self.0.wait();
    }
}

#[test]
fn the_watcher_wakes_for_files_idle_time_git_and_intervals() {
    let w = World::new();
    let app = w.project("app");
    let jobs = [
        ("start", "startup"),
        ("created", "present:ready"),
        ("gone", "absent:busy"),
        ("edited", "change:sub"),
        ("timer", "1s"),
        ("commit", "commit"),
        ("checkout", "checkout"),
    ];
    let mut config = String::from("[cleanup.scratch]\nremove='scratch'\nidle='1s'\non=['idle']\n");
    app.write("busy", "");
    app.write("sub/a", "old");
    for (name, trigger) in jobs {
        app.write(name, "discard");
        writeln!(config, "[cleanup.{name}]\nremove='{name}'\non=['{trigger}']").unwrap();
    }
    app.local(&config);
    let preview = app.folay(&["--dry-run", "watch", "."]);
    assert!(preview.contains("clean scratch on idle") && app.exists("start"));
    let mut watch = Watcher::start(&app, &w);
    watch.until(|| !app.exists("start"));
    assert!(app.exists("created") && app.exists("gone") && app.exists("edited"));
    app.write("ready", "");
    fs::remove_file(app.path().join("busy")).unwrap();
    app.write("sub/a", "new");
    app.write("scratch/deep/file", "recent");
    watch.until(|| !app.exists("created") && !app.exists("gone") && !app.exists("edited"));
    app.git(&["commit", "--allow-empty", "-qm", "another"]);
    watch.until(|| !app.exists("commit"));
    app.git(&["switch", "-qc", "new"]);
    watch.until(|| !app.exists("checkout"));
    watch.until(|| !app.exists("scratch"));
    watch.until(|| !app.exists("timer"));
    assert_eq!(app.read("sub/a"), "new");
    app.write("created", "should wait for reentry");
    app.write("ready", "still present");
    app.write("timer", "second");
    watch.until(|| !app.exists("timer"));
    assert!(app.exists("created"));
}

#[cfg(unix)]
#[test]
fn user_signals_wake_only_the_selected_jobs() {
    let w = World::new();
    let app = w.project("app");
    app.local("[cleanup.ready]\nremove='ready'\non=['startup']\n[cleanup.first]\nremove='a'\non=['signal:usr1']\n[cleanup.second]\nremove='b'\non=['signal:usr2']");
    for name in ["ready", "a", "b"] {
        app.write(name, "");
    }
    let mut watch = Watcher::start(&app, &w);
    watch.until(|| !app.exists("ready"));
    for (signal, path) in [("-USR1", "a"), ("-USR2", "b")] {
        assert!(app.exists(path));
        app.program("kill", &[signal, &watch.0.id().to_string()]);
        watch.until(|| !app.exists(path));
    }
}

#[test]
fn conditions_and_protected_paths_are_rechecked_after_external_checks() {
    let w = World::new();
    let app = w.project("app");
    app.write("scratch", "keep");
    app.local(
        "[cleanup.save]\nremove='scratch'\nabsent='hold'\ncheck=['git','config','--file','hold','check.done','true']",
    );
    app.folay(&["clean", "save"]);
    assert!(app.exists("hold") && app.exists("scratch"));
    app.local("[cleanup.save]\nremove='scratch'\ncheck=['folay','config','--to','local','paths.scratch','true']");
    app.folay_fails(&["clean", "save"]);
    assert!(app.exists("scratch"));
}

#[test]
fn an_idle_condition_can_gate_any_action() {
    let w = World::new();
    let app = w.project("app");
    app.local("[cleanup.save]\nwatch='input'\nidle='1h'\nrun=['git','config','test.idle','true']");
    app.write("input", "in use");
    app.folay(&["clean", "save"]);
    app.git_fails(&["config", "--get", "test.idle"]);
    fs::File::options()
        .write(true)
        .open(app.path().join("input"))
        .unwrap()
        .set_modified(SystemTime::now() - Duration::from_hours(2))
        .unwrap();
    app.folay(&["clean", "save"]);
    assert_eq!(app.git(&["config", "--get", "test.idle"]), "true");
}

#[test]
fn a_short_git_write_cannot_consume_a_one_time_event() {
    let w = World::new();
    let app = w.project("app");
    app.local("[cleanup.clear]\nremove='item'\non=['event:once']");
    app.write("item", "ready");
    app.write(".git/index.lock", "");
    let mut clean = app.spawn_folay(&["clean", "--on", "event:once"], &[]);
    std::thread::sleep(Duration::from_millis(350));
    assert!(app.exists("item"));
    fs::remove_file(app.path().join(".git/index.lock")).unwrap();
    assert!(clean.wait().unwrap().success());
    assert!(!app.exists("item"));
}
