use std::ffi::OsStr;

use crate::world::World;

#[test]
fn later_places_win_and_say_where_they_are() {
    let w = World::new();
    let p = w.project("app");
    w.user_config(
        r#"
        stack = ["mine"]
        [layer.mine]
        from = "/o"
        place = "symlink"
        [paths]
        "CLAUDE.md" = true
        "#,
    );
    p.local("[layer.mine]\nplace = \"copy\"\n[paths]\n\"CLAUDE.md\" = [\"mine\"]\n");
    assert_eq!(p.folay(&["config", "layer.mine.place"]), "copy");
    assert_eq!(p.folay(&["config", "layer.mine.from"]), "/o");
    assert_eq!(p.folay(&["-c", "layer.mine.place=hardlink", "config", "layer.mine.place"]), "hardlink");

    let all = p.folay(&["config", "--origin"]).replace('\\', "/");
    let line = |start: &str| all.lines().find(|line| line.starts_with(start)).unwrap_or_default().to_owned();
    assert!(line("layer.mine.place = \"copy\"").ends_with("folay/config.toml"), "{all}");
    assert!(line("layer.mine.from = \"/o\"").ends_with("user.toml"), "{all}");
    assert!(line("paths.\"CLAUDE.md\" = [\"mine\"]").ends_with("folay/config.toml"), "{all}");
}

#[test]
fn the_environment_ranks_above_files() {
    let w = World::new();
    let p = w.project("app");
    p.local("stack = [\"mine\"]\n[layer.mine]\nplace = \"symlink\"\n");
    let env = [("FOLAY_LAYER__MINE__PLACE", OsStr::new("copy")), ("FOLAY_STACK", OsStr::new("corp,mine"))];
    assert_eq!(p.folay_env(&["config", "layer.mine.place"], &env), "copy");
    assert_eq!(p.folay_env(&["config", "stack"], &env), "[\"corp\",\"mine\"]");
}

#[test]
fn json_holds_the_whole_configuration() {
    let w = World::new();
    let p = w.project("app");
    p.local("stack = [\"mine\"]\n[paths]\n\"a.b/\" = false\n");
    let json: serde_json::Value = serde_json::from_str(&p.folay(&["config", "--json"])).unwrap();
    assert_eq!(json["stack"], serde_json::json!(["mine"]));
    assert_eq!(json["paths"], serde_json::json!({"a.b/": false}));
    assert_eq!(json["provider"]["dvc"]["output"], "path");
}

#[test]
fn setting_a_value_keeps_comments() {
    let w = World::new();
    let p = w.project("app");
    p.local("# mine\nstack = [] # none yet\n");
    p.folay(&["config", "--to", "local", "paths.\".claude/\"", "true"]);
    w.folder("home/overlays", &[]);
    p.folay(&["config", "--to", "local", "layer.mine.from", "~/overlays"]);
    p.folay(&["config", "--to", "local", "stack", "[\"mine\"]"]);
    let text = p.read(".git/folay/config.toml");
    assert!(text.starts_with("# mine\nstack = [\"mine\"] # none yet\n"), "{text}");
    assert!(text.contains("[paths]\n\".claude/\" = true\n"), "{text}");
    assert!(text.contains("[layer.mine]\nfrom = \"~/overlays\"\n"), "{text}");
}

#[test]
fn an_unknown_key_is_named_with_its_file() {
    let w = World::new();
    let p = w.project("app");
    p.local("stak = []\n");
    let error = p.folay_fails(&["status"]);
    assert!(error.contains("stak") && error.contains("config.toml"), "{error}");
}

#[test]
fn a_value_that_makes_no_sense_is_not_written() {
    let w = World::new();
    let p = w.project("app");
    p.local("stack = []\n");
    assert!(p.folay_fails(&["config", "--to", "local", "layer.mine.place", "sideways"]).contains("sideways"));
    assert_eq!(p.read(".git/folay/config.toml"), "stack = []\n");
}

#[test]
fn installer_and_git_hook_variables_are_not_settings() {
    let w = World::new();
    let p = w.project("app");
    let env = [
        ("FOLAY_VERSION", OsStr::new("0.1.0")),
        ("FOLAY_INSTALL_DIR", OsStr::new("bin")),
        ("FOLAY_LOCKED_REPOS", OsStr::new("layer")),
        ("FOLAY_ENV__PORT", OsStr::new("3210")),
    ];
    assert_eq!(p.folay_env(&["config", "env.PORT"], &env), "3210");
}

#[test]
fn string_settings_accept_raw_text_and_quoted_toml() {
    let w = World::new();
    let p = w.project("app");
    p.folay(&["config", "env.RAW", "true"]);
    p.folay(&["config", "env.QUOTED", "\"two words\""]);
    let values: serde_json::Value =
        serde_json::from_str(&p.folay(&["-c", "env.PORT='8080'", "env", "--json"])).unwrap();
    assert_eq!(values, serde_json::json!({"RAW": "true", "QUOTED": "two words", "PORT": "8080"}));
}

#[cfg(unix)]
#[test]
fn new_settings_files_are_private_and_existing_modes_are_preserved() {
    use std::os::unix::fs::PermissionsExt;

    let w = World::new();
    let p = w.project("app");
    let file = w.path("home/config/folay/config.toml");
    p.folay(&["config", "--to", "user", "env.KEY", "one"]);
    let mode = || file.metadata().unwrap().permissions().mode() & 0o777;
    assert_eq!(mode(), 0o600);
    std::fs::set_permissions(&file, std::fs::Permissions::from_mode(0o640)).unwrap();
    p.folay(&["config", "--to", "user", "env.KEY", "two"]);
    assert_eq!(mode(), 0o640);
}
