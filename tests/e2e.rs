use std::ffi::OsStr;
#[cfg(unix)]
use std::fs;
#[cfg(unix)]
use std::os::unix::fs::PermissionsExt;

use serde_json::{Value, json};

use crate::world::World;

#[test]
fn env_var_triggers_shorthand_rule_promotion_and_unknown_accept() {
    let w = World::new();
    let mine = w.folder("mine", &[("A", "1")]);
    let p = w.project("app");
    p.local(&format!(
        "stack = [\"mine\"]\n\
         [layer.mine]\nfrom = '{}'\n\
         [paths]\n\"A\" = true\n",
        mine.path().display()
    ));

    // FOLAY_LAYER__MINE__PULL parses comma-separated triggers cleanly.
    let status = p.folay_env(&["status", "--json"], &[("FOLAY_LAYER__MINE__PULL", OsStr::new("checkout,15m"))]);
    let parsed: Value = serde_json::from_str(&status).unwrap();
    assert_eq!(parsed["layers"][0]["name"], "mine");

    // Promoting shorthand `paths."A" = true` when setting a sub-key like `conflict`.
    p.folay(&["config", "--to", "local", "paths.\"A\".conflict", "mine"]);
    assert_eq!(p.folay(&["config", "paths.\"A\".conflict"]), "mine");

    // `folay accept <unknown>` fails clearly instead of exiting 0 silently.
    let err = p.folay_fails(&["accept", "nonexistent", "--yes"]);
    assert!(err.contains("no pending settings"), "{err}");
}

#[test]
fn secretspec_protocol_error_handling_and_reflection() {
    let w = World::new();
    let mine = w.folder("mine", &[("notes.txt", "hello")]);
    let p = w.project("app");
    p.local(&format!("stack = [\"mine\"]\n[layer.mine]\nfrom = '{}'\n[env]\nTOKEN = \"abc\"\n", mine.path().display()));
    p.folay(&["pull"]);

    let init = json!({
        "jsonrpc": "2.0", "id": 1, "method": "rpc.initialize",
        "_meta": { "deadline_unix_ms": 9_999_999_999_999u64 },
        "params": {
            "protocol": "secretspec.provider", "versions": [1],
            "client": { "name": "test", "version": "1.0" },
            "limits": { "max_frame_bytes": 4096, "max_in_flight": 1 },
            "application": {
                "scheme": "folay", "uri": "folay://",
                "context": { "project": "app", "profile": "dev", "base_dir": p.path(), "reason": null }
            }
        }
    });
    let frames = [
        // Bad jsonrpc version -> -32600.
        serde_json::to_string(&json!({"jsonrpc": "1.0", "id": 10, "method": "rpc.initialize", "params": {}})).unwrap(),
        // Valid init.
        serde_json::to_string(&init).unwrap(),
        // Duplicate init -> -32600.
        serde_json::to_string(&json!({
            "jsonrpc": "2.0", "id": 2, "method": "rpc.initialize", "params": init["params"]
        }))
        .unwrap(),
        // Reflect includes both [env] and overlay files.
        serde_json::to_string(&json!({
            "jsonrpc": "2.0", "id": 3, "method": "provider.reflect",
            "params": { "project": "app", "profile": "dev" }
        }))
        .unwrap(),
        // Oversized frame (> 4096 negotiated limit) -> -32009.
        format!("{{\"jsonrpc\":\"2.0\",\"id\":4,\"method\":\"provider.exists\",\"pad\":\"{}\"}}", "x".repeat(5000)),
        // Unknown method -> -32601.
        serde_json::to_string(&json!({"jsonrpc": "2.0", "id": 5, "method": "provider.nope", "params": {}})).unwrap(),
        // Clean shutdown.
        serde_json::to_string(&json!({"jsonrpc": "2.0", "id": 6, "method": "rpc.shutdown", "params": {}})).unwrap(),
    ];

    let resps = p.secretspec(&frames);
    assert_eq!(resps.len(), 7);
    assert_eq!(resps[0]["error"]["code"], -32600);
    assert_eq!(resps[1]["result"]["version"], 1);
    assert_eq!(resps[2]["error"]["code"], -32600);
    assert!(resps[3]["result"]["declarations"].get("TOKEN").is_some());
    assert!(resps[3]["result"]["declarations"].get("notes.txt").is_some());
    assert_eq!(resps[4]["error"]["code"], -32009);
    assert_eq!(resps[5]["error"]["code"], -32601);
    assert_eq!(resps[6]["result"], json!({}));
}

#[cfg(unix)]
#[test]
fn full_e2e_multi_layer_provider_hooks_protocols_and_second_machine() {
    let w = World::new();
    let corp_url = w.remote(
        "corp",
        &[
            ("GUIDE.md", "line1\nline2\nline3\n"),
            ("app.conf", "host={{ env.HOST }}\nsecret={{ secret('db') }}\n"),
            ("run.sh", "#!/bin/sh\necho ok\n"),
        ],
    );
    let mine_url = w.remote("mine", &[]);
    let secret_bin = w.path("secret-provider.sh");
    fs::write(&secret_bin, "#!/bin/sh\nprintf 'val-%s\\n' \"$1\"\n").unwrap();
    fs::set_permissions(&secret_bin, PermissionsExt::from_mode(0o755)).unwrap();

    w.user_config(&format!("[provider.secret]\nget = ['{}', '{{{{ args[0] }}}}']\n", secret_bin.display()));

    // Machine 1: clone personal monorepo (`dir`), clone corp beneath it, configure env, generated files, access, hooks.
    let p1 = w.project("app");
    p1.folay(&["clone", &mine_url, "--name", "mine", "--dir", "{{ owner }}/{{ project }}", "--accept", "auto"]);
    p1.folay(&["clone", &corp_url, "--name", "corp"]);
    p1.folay(&["config", "env.HOST", "api.internal"]);
    p1.folay(&["config", "paths.\".env\"", "{ text = \"{{ env | dotenv }}\" }"]);
    p1.folay(&["config", "paths.\"app.conf\"", "{ template = true }"]);
    p1.folay(&["config", "paths.\"run.sh\"", "{ access = { mode = \"0750\" } }"]);
    p1.folay(&["config", "layer.corp.pull", "[\"checkout\"]"]);

    // Override line 3 of corp's GUIDE.md in mine, and push.
    p1.write("GUIDE.md", "line1\nline2\nMINE3\n");
    p1.folay(&["push"]);

    // Verify Machine 1 state: clean project git, private .env, 0750 run.sh, rendered app.conf, env & compose.
    assert_eq!(p1.git(&["status", "--porcelain"]), "");
    assert_eq!(p1.read(".env"), "HOST=api.internal\n");
    assert_eq!(p1.read("app.conf"), "host=api.internal\nsecret=val-db\n");
    assert_eq!(fs::metadata(p1.path().join(".env")).unwrap().permissions().mode() & 0o777, 0o600);
    assert_eq!(fs::metadata(p1.path().join("run.sh")).unwrap().permissions().mode() & 0o777, 0o750);
    let compose = p1.folay(&["compose", "--project-name", "e2e", "up", "--raw=true", "app"]);
    assert_eq!(
        serde_json::from_str::<Value>(&compose).unwrap(),
        json!({"type": "rawsetenv", "message": "HOST=api.internal"})
    );

    // Corp updates line 1 of GUIDE.md independently.
    let corp_work = w.checkout(&corp_url, "corp-work");
    corp_work.write("GUIDE.md", "CORP1\nline2\nline3\n");
    corp_work.publish("corp update");

    // The personal layer carries the team layer and its rules to a second machine.
    let p2 = w.project("m2/app");
    p2.folay(&["clone", &mine_url, "--name", "mine", "--dir", "{{ owner }}/{{ project }}", "--accept", "auto"]);
    p2.folay(&["pull"]);
    assert_eq!(p2.read("GUIDE.md"), "CORP1\nline2\nMINE3\n");
    assert_eq!(p2.read(".env"), "HOST=api.internal\n");
    assert_eq!(p2.read("app.conf"), "host=api.internal\nsecret=val-db\n");
    assert_eq!(fs::metadata(p2.path().join("run.sh")).unwrap().permissions().mode() & 0o777, 0o750);
    assert_eq!(p2.git(&["status", "--porcelain"]), "");
}
