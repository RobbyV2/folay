use serde_json::json;

use crate::world::{Dir, World};

fn text(dir: &Dir) -> &str {
    dir.path().to_str().unwrap()
}

#[cfg(unix)]
#[test]
fn the_first_clone_does_not_lock_the_project_or_outlive_its_settings() {
    use std::time::{Duration, Instant};

    let wait_for = |ready: &mut dyn FnMut() -> bool| {
        let start = Instant::now();
        while !ready() {
            if start.elapsed() > Duration::from_secs(5) {
                return false;
            }
            std::thread::sleep(Duration::from_millis(20));
        }
        true
    };
    for change in [false, true] {
        let w = World::new();
        let p = w.project("app");
        let url = w.remote("mine", &[("A", "original")]);
        p.local(&format!("stack = ['mine']\n[layer.mine]\nfrom = '{url}'\n"));
        let path = w.path_with_git(
            r#"case " $* " in *" clone "*)
                echo clone >> "$HOME/calls"
                while test -f "$HOME/pause"; do sleep 0.05; done;;
            esac
            exec git "$@""#,
        );
        let home = w.folder("home", &[("pause", "")]);
        let env = [("PATH", path.as_os_str())];
        let mut sync = p.spawn_folay(&["sync"], &env);
        assert!(wait_for(&mut || home.exists("calls")));
        let mut status = p.spawn_folay(&["status"], &env);
        let finished = wait_for(&mut || status.try_wait().unwrap().is_some());
        if change {
            w.folder("other", &[("A", "replacement")]);
            p.local("stack = ['mine']\n[layer.mine]\nfrom = '../other'\n");
        }
        std::fs::remove_file(home.path().join("pause")).unwrap();
        assert!(sync.wait().unwrap().success(), "{}", home.read("log"));
        assert!(status.wait().unwrap().success(), "{}", home.read("log"));
        assert!(finished, "status waited for the clone");
        assert_eq!(home.read("calls"), "clone\n");
        assert_eq!(p.exists(".git/folay/layers/mine"), !change);
        assert_eq!(p.read("A"), if change { "replacement" } else { "original" });
    }
}

#[test]
fn config_from_a_layer_waits_for_acceptance() {
    let w = World::new();
    let p = w.project("app");
    let o = w.folder("o", &[("A", "1"), ("B", "2"), ("folay.toml", "[paths]\n\"B\" = false\n")]);
    p.folay(&["clone", text(&o), "--name", "mine"]);
    assert!(p.exists("B"));
    assert_eq!(p.status().0["offers"], json!(["mine"]));
    assert!(p.folay(&["accept", "--yes"]).contains("+\"B\" = false"));
    assert!(p.exists("A") && !p.exists("B"));

    o.write("folay.toml", "[paths]\n\"A\" = false\n");
    p.folay(&["pull"]);
    assert!(p.exists("A") && !p.exists("B"), "the accepted copy stays in effect");
}

#[test]
fn nothing_is_accepted_without_an_answer() {
    let w = World::new();
    let p = w.project("app");
    p.folay(&["clone", text(&w.folder("o", &[("folay.toml", "[paths]\nA = true\n")]))]);
    assert!(p.folay_fails(&["accept"]).contains("--yes"));
    assert!(p.folay(&["--dry-run", "accept"]).contains("+A = true"));
    assert_eq!(p.status().0["offers"], json!(["o"]));
}

#[test]
fn all_reviewed_settings_are_checked_before_any_take_effect() {
    let w = World::new();
    let p = w.project("app");
    let a = w.folder("a", &[("folay.toml", "[env]\nVALUE = 'first'\n")]);
    let b = w.folder("b", &[("folay.toml", "[paths]\nA = { from = 'unknown' }\n")]);
    p.local(&format!("stack = ['a', 'b']\n[layer.a]\nfrom = '{}'\n[layer.b]\nfrom = '{}'\n", text(&a), text(&b)));
    assert!(p.folay_fails(&["accept", "--yes"]).contains("unknown provider"));
    assert_eq!(p.status().0["offers"], json!(["a", "b"]));
    assert!(!p.exists(".git/folay/accepted/a.toml"));
    p.folay(&["accept", "a", "--yes"]);
    assert_eq!(p.folay(&["config", "env.VALUE"]), "first");
}

#[test]
fn a_layer_cannot_accept_itself() {
    let w = World::new();
    let p = w.project("app");
    p.folay(&["clone", text(&w.folder("mine", &[("folay.toml", "[layer.mine]\naccept = \"auto\"\n")]))]);
    assert!(p.folay_fails(&["accept", "--yes"]).contains("only on this machine"));
    assert!(!p.exists(".git/folay/accepted/mine.toml"));
}

#[test]
fn config_the_project_tracks_is_an_offer_too() {
    let w = World::new();
    let p = w.project("app");
    p.write("folay.toml", "stack = [\"x\"]\n[layer.x]\nfrom = \"../x\"\n");
    p.git(&["add", "."]);
    p.git(&["commit", "-qm", "folay"]);
    w.folder("x", &[("A", "1")]);
    let status = p.status().0;
    assert_eq!((&status["offers"], &status["layers"]), (&json!(["the project"]), &json!([])));
    p.folay(&["accept", "--yes"]);
    assert_eq!(p.read("A"), "1");
}

#[test]
fn a_new_layer_goes_beneath_the_top_one_and_travels_with_it() {
    let w = World::new();
    let (p, corp) = (w.project("app"), w.folder("corp", &[("A", "corp"), ("C", "corp")]));
    let mine = w.folder("mine", &[("A", "mine")]);
    p.folay(&["clone", text(&mine), "--accept", "auto"]);
    p.folay(&["clone", text(&corp)]);
    assert_eq!((p.read("A").as_str(), p.read("C").as_str()), ("mine", "corp"));
    p.folay(&["push"]);
    assert!(mine.read("folay.toml").contains("stack = [\"corp\", \"mine\"]"), "{}", mine.read("folay.toml"));

    let second = w.project("second/app");
    second.folay(&["clone", text(&mine), "--accept", "auto"]);
    assert_eq!((second.read("A").as_str(), second.read("C").as_str()), ("mine", "corp"));
}

#[test]
fn on_top_if_asked_and_local_if_asked() {
    let w = World::new();
    let p = w.project("app");
    p.folay(&["clone", text(&w.folder("a", &[("A", "a")]))]);
    p.folay(&["clone", text(&w.folder("b", &[("A", "b")])), "--top", "--to", "local"]);
    assert_eq!(p.read("A"), "b");
    assert!(p.read(".git/folay/config.toml").contains("stack = [\"a\", \"b\"]"));
}

#[test]
fn a_name_is_used_once() {
    let w = World::new();
    let p = w.project("app");
    let o = w.folder("My Files.git", &[]);
    p.folay(&["clone", text(&o)]);
    assert_eq!(p.status().0["layers"][0]["name"], "my-files");
    assert!(p.folay_fails(&["clone", text(&o)]).contains("--name"));
}

#[test]
fn an_edit_of_the_config_in_the_project_is_accepted_as_it_is_made() {
    let w = World::new();
    let p = w.project("app");
    let mine = w.folder("mine", &[("A", "1"), ("B", "1"), ("folay.toml", "")]);
    p.folay(&["clone", text(&mine)]);
    p.write("folay.toml", "[paths]\nB = false\n");
    p.folay(&["pull"]);
    assert!(!p.exists("B"));
    assert_eq!((p.status().0["offers"].clone(), mine.read("folay.toml").as_str()), (json!([]), ""));
}

#[test]
fn settings_go_to_the_top_layer_unless_told_otherwise() {
    let w = World::new();
    let p = w.project("app");
    let mine = w.folder("mine", &[("B", "1")]);
    p.folay(&["clone", text(&mine)]);
    p.folay(&["config", "paths.B", "false"]);
    assert!(!p.exists("B"));
    assert_eq!(p.read("folay.toml"), "[paths]\nB = false\n");
    p.folay(&["push"]);
    assert_eq!(mine.read("folay.toml"), "[paths]\nB = false\n");
}

#[test]
fn accepting_a_broken_plan_keeps_the_previous_settings_and_the_offer() {
    let w = World::new();
    let p = w.project("app");
    let previous = "[env]\nVALUE = 'old'\n";
    let mine = w.folder("mine", &[("folay.toml", previous)]);
    p.folay(&["clone", text(&mine)]);
    p.folay(&["accept", "--yes"]);

    mine.write("folay.toml", "[paths]\nA = { from = 'unknown' }\n");
    assert!(p.folay_fails(&["accept", "--yes"]).contains("unknown provider"));
    assert_eq!(p.read(".git/folay/accepted/mine.toml"), previous);
    assert_eq!(p.status().0["offers"], json!(["mine"]));
    assert_eq!(p.folay(&["config", "env.VALUE"]), "old");

    mine.write("folay.toml", "[env]\nVALUE = 'fixed'\n");
    p.folay(&["accept", "--yes"]);
    assert_eq!(p.folay(&["config", "env.VALUE"]), "fixed");
}

#[test]
fn a_broken_auto_offer_does_not_prevent_recovery() {
    let w = World::new();
    let p = w.project("app");
    let mine = w.folder("mine", &[("folay.toml", "[env]\nVALUE = 'old'\n")]);
    p.folay(&["clone", text(&mine), "--accept", "auto"]);
    mine.write("folay.toml", "[paths]\nA = { from = 'unknown' }\n");
    assert!(p.folay_fails(&["pull"]).contains("unknown provider"));
    assert_eq!(p.status().0["offers"], json!(["mine"]));
    assert_eq!(p.folay(&["config", "env.VALUE"]), "old");
    mine.write("folay.toml", "[env]\nVALUE = 'fixed'\n");
    p.folay(&["pull"]);
    assert_eq!(p.folay(&["config", "env.VALUE"]), "fixed");
}

#[test]
fn a_new_layer_with_a_reused_name_does_not_inherit_settings() {
    let w = World::new();
    let p = w.project("app");
    let mine = w.folder("mine", &[("folay.toml", "[env]\nVALUE = 'old'\n")]);
    let other = w.folder("other", &[("folay.toml", "[env]\nVALUE = 'other'\n")]);
    p.folay(&["clone", text(&mine), "--accept", "auto"]);
    p.folay(&["rm", "--layer", "mine"]);
    p.folay(&["clone", text(&other), "--name", "mine"]);
    assert_eq!(p.folay(&["env", "--json"]), "{}");
    assert_eq!(p.status().0["offers"], json!(["mine"]));
}

#[test]
fn failed_registration_leaves_no_authority_for_the_next_clone() {
    let w = World::new();
    let bad = w.folder("bad", &[("folay.toml", "stack = ['missing', 'mine']\n")]);
    let other = w.folder("other", &[("folay.toml", "[env]\nMODE = 'other'\n")]);
    for destination in ["local", "user", "personal"] {
        let p = w.project(destination);
        if destination != "local" {
            let personal = w.folder("overlay", &[("folay.toml", "[env]\nKEY = 'personal'\n")]);
            p.folay(&["clone", text(&personal), "--name", "personal", "--accept", "auto"]);
        }
        let local = ".git/folay/config.toml";
        let original = p.exists(local).then(|| p.read(local));
        let error = p.folay_fails(&["clone", text(&bad), "--accept", "auto", "--name", "mine", "--to", destination]);
        assert!(error.contains("missing"), "{error}");
        assert_eq!(p.exists(local).then(|| p.read(local)), original);
        assert!(!p.exists(".git/folay/accepted/mine.toml"));
        assert!(!w.path("home/config/folay/config.toml").exists());
        assert_eq!(p.status().0["offers"], json!([]));

        p.folay(&["clone", text(&other), "--name", "mine"]);
        assert_eq!(p.status().0["offers"], json!(["mine"]));
        assert!(!p.folay(&["env", "--json"]).contains("MODE"));
    }
}

#[test]
fn removing_a_retargeted_layer_keeps_its_previous_clone() {
    let w = World::new();
    let p = w.project("app");
    let url = w.remote("mine", &[("A", "original")]);
    let folder = w.folder("other", &[]);
    p.folay(&["clone", &url, "--place", "copy"]);
    p.write("A", "mine");
    p.folay(&["git", "commit", "-qam", "unpushed"]);
    p.folay(&["config", "--to", "local", "layer.mine.from", text(&folder)]);
    let message = p.folay(&["rm", "--layer", "mine"]);
    assert!(message.contains("kept in"), "{message}");
    assert_eq!(p.at(".git/folay/layers/mine").git(&["show", "HEAD:A"]), "mine");
}

#[test]
fn removing_a_layer_keeps_staged_work_outside_its_folder() {
    let w = World::new();
    let p = w.project("app");
    let url = w.remote("mine", &[("app/A", "original")]);
    p.folay(&["clone", &url, "--dir", "app"]);
    let clone = p.at(".git/folay/layers/mine");
    clone.write("other", "staged");
    clone.git(&["-c", "core.sparseCheckout=false", "add", "other"]);
    let message = p.folay(&["rm", "--layer", "mine"]);
    assert!(message.contains("kept in"), "{message}");
    assert_eq!(clone.git(&["show", ":other"]), "staged");
}

#[test]
fn removing_a_user_layer_or_path_affects_only_the_current_project() {
    let w = World::new();
    let first = w.project("first");
    let second = w.project("second");
    let shared = w.folder("shared", &[("A", "a"), ("B", "b")]);
    first.folay(&["clone", text(&shared), "--to", "user"]);
    first.folay(&["config", "--to", "user", "paths.A", "true"]);
    second.folay(&["pull"]);
    first.folay(&["rm", "--keep", "A"]);
    assert_eq!(second.folay(&["config", "paths.A"]), "true");
    first.folay(&["rm", "--layer", "shared"]);
    assert_eq!(first.status().0["layers"], json!([]));
    assert!(!first.exists("B"));
    second.folay(&["pull"]);
    assert_eq!(second.read("B"), "b");
}

#[test]
fn registering_a_user_layer_also_updates_an_explicit_project_stack() {
    for tracked in [false, true] {
        let w = World::new();
        let p = w.project("app");
        let mine = w.folder("mine", &[("folay.toml", "[env]\nMODE = 'mine'\n")]);
        let expected = if tracked {
            w.folder("team", &[("team-notes", "shared")]);
            p.write("folay.toml", "stack = ['team']\n[layer.team]\nfrom = '../team'\n");
            p.git(&["add", "folay.toml"]);
            p.git(&["commit", "-qm", "project defaults"]);
            p.folay(&["accept", "--yes"]);
            json!(["mine", "team"])
        } else {
            p.local("stack = []\n");
            json!(["mine"])
        };
        p.folay(&["clone", text(&mine), "--to", "user", "--accept", "auto"]);
        let config: serde_json::Value = serde_json::from_str(&p.folay(&["config", "--json"])).unwrap();
        assert_eq!(config["stack"], expected);
        assert_eq!(p.folay(&["config", "env.MODE"]), "mine");
        assert_eq!(w.project("other").folay(&["config", "stack"]), "[\"mine\"]");
    }
}

#[test]
fn a_stack_override_cannot_leave_an_inactive_user_registration() {
    let w = World::new();
    let p = w.project("app");
    let mine = w.folder("mine", &[("folay.toml", "[env]\nMODE = 'mine'\n")]);
    let error = p.folay_fails(&["-c", "stack=[]", "clone", text(&mine), "--to", "user", "--accept", "auto"]);
    assert!(error.contains("stack"), "{error}");
    assert!(!w.path("home/config/folay/config.toml").exists());
    assert!(!p.exists(".git/folay/accepted/mine.toml"));
    assert_eq!(w.project("other").folay(&["env", "--json"]), "{}");
}
