use std::ffi::OsStr;
#[cfg(unix)]
use std::os::unix::fs::PermissionsExt;
#[cfg(unix)]
use std::process::Command;

use serde_json::{Value, json};

use crate::world::World;

#[test]
fn templates_distinguish_the_device_and_checkout_from_the_git_origin() {
    let w = World::new();
    let p = w.project("home/local name");
    p.git(&["remote", "set-url", "origin", "https://example.test/org/repo.git"]);
    p.write("sub/file", "");
    p.local(
        r#"[env]
ORIGIN = "{{ host }}/{{ owner }}/{{ project }}"
ROOT = "{{ root }}"
FOLDER = "{{ folder }}"
MACHINE = "{{ hostname | default('') }}"
PLATFORM = "{{ os }}/{{ arch }}"
HOME_DIR = "{{ home }}"
CONFIG = "{{ config_dir }}"
DATA = "{{ data_dir }}"
CACHE = "{{ cache_dir }}"
STATE = "{{ state_dir | default('') }}"
RUNTIME = "{{ runtime_dir | default('') }}"
"#,
    );
    let values: Value = serde_json::from_str(&p.at("sub").folay(&["env", "--json"])).unwrap();
    assert_eq!(values["ORIGIN"], "example.test/org/repo");
    assert_eq!(values["FOLDER"], "local name");
    assert_eq!(values["MACHINE"], hostname::get().unwrap_or_default().to_str().unwrap_or_default());
    assert_eq!(values["PLATFORM"], format!("{}/{}", std::env::consts::OS, std::env::consts::ARCH));
    let path = |key: &str| std::path::Path::new(values[key].as_str().unwrap());
    assert_eq!(path("ROOT").canonicalize().unwrap(), p.path().canonicalize().unwrap());
    assert_eq!(path("HOME_DIR"), w.path("home"));
    for key in ["CONFIG", "DATA", "CACHE"] {
        assert!(path(key).is_absolute(), "{values}");
    }
    #[cfg(target_os = "linux")]
    {
        assert_eq!(path("CONFIG"), w.path("home/config"));
        assert!(path("STATE").is_absolute());
        assert_eq!(values["RUNTIME"], "");
    }
}

#[test]
fn project_lists_use_device_and_user_values_before_discovery() {
    let w = World::new();
    let base = w.project("home/base");
    base.local("");
    let selected = w.project(&format!("home/{}/chosen", std::env::consts::ARCH));
    selected.local("");
    w.project("home/literal{braces}").local("");
    w.user_config(
        r#"projects = ["{{ home }}/{{ arch }}/{{ env.SLOT }}", "~/literal{braces}", "{{ env.OPTIONAL | default('') }}"]
[env]
SLOT = "chosen"
UNUSED = "{{ missing }}"
"#,
    );
    let preview = base.folay(&["--dry-run", "watch"]);
    assert!(preview.contains("chosen (debounce") && preview.contains("literal{braces} (debounce"), "{preview}");
    assert!(!preview.contains("base (debounce"), "{preview}");
    assert!(!selected.folay(&["--dry-run", "service", "install"]).contains("Would add"));
    let other = base.folay_env(&["--dry-run", "watch"], &[("FOLAY_ENV__SLOT", OsStr::new("absent"))]);
    assert!(!other.contains("chosen (debounce"), "{other}");
    w.user_config(r#"projects = ["{% if false %}~/base{% endif %}"]"#);
    assert_eq!(base.folay(&["--dry-run", "watch"]), "Would watch no projects");
}

#[test]
fn get_from_a_checkout_reads_only_listed_files_and_saved_edits() {
    let w = World::new();
    let p = w.project("app");
    let url = w.remote("ov", &[(".gitignore", "ignored\n"), ("listed", "value")]);
    let checkout = w.checkout(&url, "mine");
    checkout.write("ignored", "local only");
    p.folay(&["clone", checkout.path().to_str().unwrap(), "--name", "mine", "--place", "copy"]);
    assert_eq!(p.folay(&["get", "-l", "mine", "listed"]), "value");
    for path in [".git/config", "ignored", "../mine/listed"] {
        p.folay_fails(&["get", "-l", "mine", path]);
    }
    p.write("new", "pending");
    p.folay(&["add", "new"]);
    assert_eq!(p.folay(&["get", "-l", "mine", "new"]), "pending");
}

#[test]
fn layer_settings_and_provider_arguments_use_the_project_context() {
    let w = World::new();
    let p = w.project("app");
    let overlay = w.remote("mine", &[("dev/item", "here")]);
    p.local(
        r#"[env]
FOLDER = "{{ env['TEAM'] }}"
TEAM = "dev"
UNRELATED = "{{ unused() }}"
[provider.unused]
get = ["does-not-exist"]
[layer.mine.git]
"folay.example" = "{{ project }}/{{ env.FOLDER }}"
[layer.mine.env]
GIT_AUTHOR_NAME = "{{ project }}-{{ env.TEAM }}"
"#,
    );
    p.folay(&["clone", &overlay, "--dir", "{{ env.FOLDER }}"]);
    assert_eq!(p.read("item"), "here");
    assert_eq!(p.folay(&["git", "config", "--get", "folay.example"]), "app/dev");
    assert!(p.folay(&["git", "var", "GIT_AUTHOR_IDENT"]).starts_with("app-dev <"));

    p.local(
        r#"[env]
FOLDER = "dev"
UNRELATED = "{{ unused() }}"
[provider.unused]
get = ["does-not-exist"]
[provider.echo]
get = ["git", "-c", "folay.value={{ args[0] }}", "config", "--get", "folay.value"]
[paths]
"out" = { from = "echo", args = ["{{ project }}/{{ env.FOLDER }}/{{ path }}"] }
"literal" = { text = "{{ echo('{{ project }}') }}" }
"#,
    );
    assert_eq!(p.folay(&["get", "out"]), "app/dev/out");
    assert_eq!(p.folay(&["get", "literal"]), "{{ project }}");
}

#[cfg(unix)]
#[test]
fn only_live_source_lookups_run_referenced_providers() {
    let w = World::new();
    let p = w.project("app");
    w.folder("files/dev", &[("item", "here")]);
    p.local(
        r#"stack = ["mine"]
[layer.mine]
from = "../files"
dir = "{{ env.TEAM }}"
[env]
TEAM = "{{ choose() }}"
UNRELATED = "{{ ignored() }}"
[provider.choose]
get = ["sh", "-c", "touch ran && echo dev"]
[provider.ignored]
get = ["sh", "-c", "touch unrelated"]
"#,
    );
    p.folay(&["--dry-run", "status"]);
    assert!(!p.exists("ran") && !p.exists("unrelated"));
    p.folay(&["pull"]);
    assert_eq!(p.read("item"), "here");
    assert!(p.exists("ran") && !p.exists("unrelated"));
}

#[test]
fn env_uses_the_keys_each_expression_reads() {
    let w = World::new();
    let p = w.project("app");
    p.local(
        r#"[env]
A = "{{ env['B'] | default('wrong') }}"
B = "{{ env[env.KEY] }}"
C = "{{ env.A }}"
KEY = "Z"
Z = "{{ 'yes' if true else env.A }}"
[paths]
"out" = { text = "{{ env.C }}" }
"#,
    );
    let values: Value = serde_json::from_str(&p.folay(&["env", "--json"])).unwrap();
    assert_eq!(values, json!({"A":"yes","B":"yes","C":"yes","KEY":"Z","Z":"yes"}));
    assert_eq!(p.folay(&["get", "out"]), "yes");
    assert!(!p.exists("out"));
    p.local("[env]\nA = \"{{ env['B'] }}\"\nB = \"{{ env['A'] }}\"\n");
    let error = p.folay_fails(&["env"]);
    assert!(error.contains("circular dependency") && error.contains("A -> B -> A"), "{error}");
}

#[test]
fn provider_arguments_and_dotenv_read_the_same_values_as_get() {
    let w = World::new();
    let p = w.project("app");
    p.local(
        r#"[provider.echo]
get = ["git", "-c", "folay.value={{ env['Z'] }}", "config", "--get", "folay.value"]
[env]
ALL = "{{ env | dotenv }}"
OUT = "{{ echo() }}"
Z = "value"
[paths]
"out" = { text = "{{ env.ALL }}" }
"#,
    );
    let json: Value = serde_json::from_str(&p.folay(&["get", "out", "--json"])).unwrap();
    assert_eq!(json["content"], "OUT=value\nZ=value\n");
    p.folay(&["pull"]);
    assert_eq!(json["content"], p.read("out"));
}

#[test]
#[cfg(unix)]
fn repeated_provider_calls_share_one_value_during_rendering() {
    let w = World::new();
    let p = w.project("app");
    p.local(
        r#"[provider.next]
get = ["sh", "-c", "printf x >> calls && cat calls"]
[env]
A = "{{ next() }}{{ env.B }}"
B = "{{ next() }}"
[paths]
"out" = { text = "{{ env.A }}{{ next() }}" }
"#,
    );
    assert_eq!(p.folay(&["get", "out"]), "xxx");
    assert_eq!(p.read("calls"), "x");
}

#[test]
fn template_errors_omit_literal_values() {
    let w = World::new();
    let p = w.project("app");
    p.local("[env]\nTOKEN = \"private-literal-{{ missing }}\"\n");
    let error = p.folay_fails(&["env"]);
    assert!(error.contains("env.TOKEN") && !error.contains("private-literal"), "{error}");
    p.local("[paths]\nkey = { text = \"private-literal-{{ missing }}\" }\n");
    let error = p.folay_fails(&["get", "key"]);
    assert!(error.contains("undefined") && !error.contains("private-literal"), "{error}");
}

#[test]
fn merging_into_overrides_between_git_layers_and_across_machines() {
    let w = World::new();
    let corp_url = w.remote("corp", &[("NOTES.md", "line1\nline2\nline3\nline4\nline5\n")]);
    let mine_url = w.remote("mine", &[]);
    let p1 = w.project("app");
    p1.local(&format!(
        "stack = [\"corp\", \"mine\"]\n\
         [layer.corp]\nfrom = \"{corp_url}\"\nplace = \"copy\"\n\
         [layer.mine]\nfrom = \"{mine_url}\"\nplace = \"copy\"\n"
    ));
    p1.folay(&["pull"]);
    assert_eq!(p1.read("NOTES.md"), "line1\nline2\nline3\nline4\nline5\n");

    // User overrides line 5 in `mine` and pushes (records Folay-Base trailer in commit).
    p1.write("NOTES.md", "line1\nline2\nline3\nline4\nMINE5\n");
    p1.folay(&["push"]);

    // Corp updates line 1 independently.
    let corp_work = w.checkout(&corp_url, "corp-work");
    corp_work.write("NOTES.md", "CORP1\nline2\nline3\nline4\nline5\n");
    corp_work.publish("corp update");

    // Second machine clones corp + mine and pulls: 3-way merge brings CORP1 into mine's override via trailer!
    let p2 = w.project("m2/app");
    p2.local(&format!(
        "stack = [\"corp\", \"mine\"]\n\
         [layer.corp]\nfrom = \"{corp_url}\"\nplace = \"copy\"\n\
         [layer.mine]\nfrom = \"{mine_url}\"\nplace = \"copy\"\n"
    ));
    p2.folay(&["pull"]);
    assert_eq!(p2.read("NOTES.md"), "CORP1\nline2\nline3\nline4\nMINE5\n");
    assert_eq!(p2.status().of("NOTES.md", "marks"), json!(["edited"]));
    p2.folay(&["push"]);

    // Clashing override: both corp and mine change line 1; mine's version stays and status reports clash.
    p2.write("NOTES.md", "MINE1\nline2\nline3\nline4\nMINE5\n");
    p2.folay(&["push"]);
    corp_work.write("NOTES.md", "CORP1_CLASH\nline2\nline3\nline4\nline5\n");
    corp_work.publish("corp clash");

    p2.folay(&["pull"]);
    assert_eq!(p2.read("NOTES.md"), "MINE1\nline2\nline3\nline4\nMINE5\n");
    assert_eq!(p2.status().of("NOTES.md", "marks"), json!(["clash"]));
    assert_eq!(p2.status().of("NOTES.md", "below_changed"), json!(["corp"]));
}

#[test]
fn non_git_lower_layer_change_is_reported_in_status() {
    let w = World::new();
    let corp = w.folder("corp", &[("A", "v1\n")]);
    let mine = w.folder("mine", &[]);
    let p = w.project("app");
    p.local(&format!(
        "stack = [\"corp\", \"mine\"]\n\
         [layer.corp]\nfrom = '{}'\nplace = \"copy\"\n\
         [layer.mine]\nfrom = '{}'\nplace = \"copy\"\n",
        corp.path().display(),
        mine.path().display(),
    ));
    p.folay(&["pull"]);
    p.write("A", "override\n");
    p.folay(&["push"]);
    assert_eq!(p.status().of("A", "below_changed"), json!(null));

    corp.write("A", "v2\n");
    assert_eq!(p.status().of("A", "below_changed"), json!(["corp"]));
}

#[test]
fn upstream_fork_in_subfolder_merges_upstream_and_keeps_equal_files() {
    let w = World::new();
    let up_url = w.remote("up", &[("A", "line1\nline2\nline3\n")]);
    let fork_url = w.remote("fork", &[("me/app/A", "line1\nline2\nline3\n")]);

    let p = w.project("app");
    p.local(&format!(
        "stack = [\"mine\"]\n\
         [layer.mine]\nfrom = \"{fork_url}\"\ndir = \"me/app\"\nupstream = \"{up_url}\"\nplace = \"copy\"\n"
    ));
    p.folay(&["pull"]);
    assert_eq!(p.read("A"), "line1\nline2\nline3\n");

    // Edit line 3 in fork, while upstream edits line 1 and adds B.
    p.write("A", "line1\nline2\nFORK3\n");
    p.folay(&["push"]);

    let up_work = w.checkout(&up_url, "up-work");
    up_work.write("A", "UP1\nline2\nline3\n");
    up_work.write("B", "from-upstream\n");
    up_work.publish("upstream change");

    p.folay(&["pull"]);
    assert_eq!(p.read("A"), "UP1\nline2\nFORK3\n");
    assert_eq!(p.read("B"), "from-upstream\n");

    // Files equal to a lower layer are kept in a layer that has `upstream` set.
    let base = w.folder("base", &[("C", "same\n")]);
    p.local(&format!(
        "stack = [\"base\", \"mine\"]\n\
         [layer.base]\nfrom = '{}'\nplace = \"copy\"\n\
         [layer.mine]\nfrom = \"{fork_url}\"\ndir = \"me/app\"\nupstream = \"{up_url}\"\nplace = \"copy\"\n",
        base.path().display(),
    ));
    p.folay(&["pull"]);
    p.write("C", "temp\n");
    p.folay(&["push"]);
    p.write("C", "same\n");
    p.folay(&["push"]);
    let verify = w.checkout(&fork_url, "verify");
    assert_eq!(verify.read("me/app/C"), "same\n");
}

#[cfg(unix)]
#[test]
fn access_mode_private_acl_and_inplace_reapply() {
    let w = World::new();
    let ov_url = w.remote("ov", &[("run.sh", "#!/bin/sh\necho hi\n"), ("secret.txt", "top\n")]);
    let p = w.project("app");
    let user = std::env::var("USER").unwrap_or_default();
    let acl_line = if !user.is_empty() && Command::new("setfacl").arg("--version").output().is_ok() {
        format!("acl = [\"user:{user}:rw\"]")
    } else {
        String::new()
    };
    p.local(&format!(
        "stack = [\"mine\"]\n\
             [layer.mine]\nfrom = \"{ov_url}\"\n\
             [paths]\n\
             \"run.sh\" = {{ access = {{ mode = \"0750\" }} }}\n\
             \"secret.txt\" = {{ access = \"private\" }}\n\
             \"shared.txt\" = {{ text = \"hi\\n\", access = {{ mode = \"0640\", {acl_line} }} }}\n"
    ));
    p.folay(&["pull"]);
    assert_eq!(std::fs::metadata(p.path().join("run.sh")).unwrap().permissions().mode() & 0o777, 0o750);
    assert_eq!(std::fs::metadata(p.path().join("secret.txt")).unwrap().permissions().mode() & 0o777, 0o600);
    if !acl_line.is_empty() {
        let out = Command::new("getfacl").arg("-p").arg(p.path().join("shared.txt")).output().unwrap();
        let text = String::from_utf8_lossy(&out.stdout);
        assert!(text.contains(&format!("user:{user}:rw-")), "{text}");
    }

    // Inplace layer updates re-apply declared `access` after git replaces the file.
    let other = w.checkout(&ov_url, "other");
    other.write("run.sh", "#!/bin/sh\necho v2\n");
    other.publish("v2");
    p.folay(&["pull"]);
    assert_eq!(p.read("run.sh"), "#!/bin/sh\necho v2\n");
    assert_eq!(std::fs::metadata(p.path().join("run.sh")).unwrap().permissions().mode() & 0o777, 0o750);

    // Explicitly combining link placement with `access` is rejected.
    let err = p.folay_fails(&["-c", "paths.\"run.sh\"={ place = \"symlink\", access = \"private\" }", "status"]);
    assert!(err.contains("access"), "{err}");
}

#[test]
fn docker_compose_provider_protocol() {
    let w = World::new();
    let p = w.project("app");
    p.local("[env]\nPORT = \"8080\"\nHOST = \"{{ project }}.local\"\n");

    let meta: Value = serde_json::from_str(&p.folay(&["compose", "metadata"])).unwrap();
    assert!(meta["up"]["parameters"].as_array().is_some());

    let up_out = p.folay(&["compose", "--project-name", "demo", "up", "cfg"]);
    let msgs: Vec<Value> = up_out.lines().map(|l| serde_json::from_str(l).unwrap()).collect();
    assert_eq!(
        msgs,
        vec![json!({"type": "setenv", "message": "HOST=app.local"}), json!({"type": "setenv", "message": "PORT=8080"}),]
    );

    let raw_out = p.folay_env(
        &["compose", "--project-name", "demo", "up", "--raw", "cfg"],
        &[("COMPOSE_PROVIDER_MESSAGES", OsStr::new("error,info,setenv,rawsetenv"))],
    );
    let raw_msgs: Vec<Value> = raw_out.lines().map(|l| serde_json::from_str(l).unwrap()).collect();
    assert_eq!(raw_msgs[0], json!({"type": "rawsetenv", "message": "HOST=app.local"}));

    // Down succeeds cleanly.
    p.folay(&["compose", "--project-name", "demo", "down", "cfg"]);

    p.local("stack = [\"offline\"]\n[layer.offline]\nfrom = \"../missing\"\n[env]\nPORT = \"8080\"\n");
    assert!(p.folay_fails(&["compose", "up", "--pull"]).contains("offline"));
}

#[test]
fn secretspec_provider_v1_protocol() {
    let w = World::new();
    let mine = w.folder("mine", &[("key.pem", "PEM-DATA")]);
    let p = w.project("app");
    p.local(&format!(
        "stack = [\"mine\"]\n\
         [layer.mine]\nfrom = '{}'\n\
         [env]\nAPI_KEY = \"tok-{{{{ project }}}}\"\nUNRELATED = \"{{{{ missing() }}}}\"\n",
        mine.path().display()
    ));

    let requests = [
        json!({
            "jsonrpc": "2.0", "id": 1, "method": "rpc.initialize",
            "_meta": { "deadline_unix_ms": 9_999_999_999_999u64 },
            "params": {
                "protocol": "secretspec.provider",
                "versions": [1],
                "client": { "name": "test", "version": "1.0" },
                "limits": { "max_frame_bytes": 1_048_576, "max_in_flight": 1 },
                "application": {
                    "scheme": "folay",
                    "uri": "folay://",
                    "context": { "project": "app", "profile": "dev", "base_dir": p.path(), "reason": null }
                }
            }
        }),
        json!({
            "jsonrpc": "2.0", "id": 2, "method": "provider.resolve_address",
            "_meta": { "deadline_unix_ms": 9_999_999_999_999u64 },
            "params": { "address": { "kind": "convention", "project": "app", "profile": "dev", "key": "API_KEY" } }
        }),
        json!({
            "jsonrpc": "2.0", "id": 3, "method": "provider.get",
            "_meta": { "deadline_unix_ms": 9_999_999_999_999u64 },
            "params": { "address": { "kind": "convention", "project": "app", "profile": "dev", "key": "API_KEY" } }
        }),
        json!({
            "jsonrpc": "2.0", "id": 4, "method": "provider.get_many",
            "_meta": { "deadline_unix_ms": 9_999_999_999_999u64 },
            "params": { "requests": [
                { "name": "k1", "address": { "kind": "convention", "project": "app", "profile": "dev", "key": "key.pem" } },
                { "name": "k2", "address": { "kind": "convention", "project": "app", "profile": "dev", "key": "NOPE" } }
            ] }
        }),
        json!({
            "jsonrpc": "2.0", "id": 5, "method": "provider.exists",
            "_meta": { "deadline_unix_ms": 9_999_999_999_999u64 },
            "params": { "address": { "kind": "native", "coordinates": { "item": "API_KEY" } } }
        }),
        json!({
            "jsonrpc": "2.0", "id": 6, "method": "provider.reflect",
            "_meta": { "deadline_unix_ms": 9_999_999_999_999u64 },
            "params": { "project": "app", "profile": "dev" }
        }),
        json!({
            "jsonrpc": "2.0", "id": 7, "method": "rpc.shutdown",
            "_meta": { "deadline_unix_ms": 9_999_999_999_999u64 },
            "params": {}
        }),
    ];

    let responses = p.secretspec(&requests);
    assert_eq!(responses.len(), 7);
    assert_eq!(responses[0]["result"]["protocol"], "secretspec.provider");
    assert_eq!(responses[0]["result"]["version"], 1);
    assert_eq!(responses[1]["result"]["coordinates"]["item"], "API_KEY");
    assert_eq!(responses[2]["result"]["status"], "found");
    assert_eq!(responses[2]["result"]["value"], "tok-app");
    assert_eq!(responses[3]["result"]["results"][0]["status"], "found");
    assert_eq!(responses[3]["result"]["results"][0]["value"], "PEM-DATA");
    assert_eq!(responses[3]["result"]["results"][1]["status"], "missing");
    assert_eq!(responses[4]["result"]["exists"], true);
    assert_eq!(responses[5]["result"]["declarations"]["API_KEY"]["ref"]["item"], "API_KEY");
    assert_eq!(responses[6]["result"], json!({}));
}

#[test]
fn a_missing_upstream_branch_cannot_name_local_work() {
    let w = World::new();
    let own = w.remote("own", &[("A", "original")]);
    let up = w.remote("up", &[("A", "original")]);
    let c = w.checkout(&own, "overlay");
    c.git(&["switch", "-qc", "notes"]);
    c.write("draft", "unpublished");
    c.git(&["add", "draft"]);
    c.git(&["commit", "-qm", "local"]);
    c.git(&["switch", "-q", "main"]);
    let p = w.project("project");
    p.local(&format!(
        "stack=['mine']\n[layer.mine]\nfrom='../overlay'\nupstream='up'\n[layer.up]\nfrom='{up}'\nref='notes'\n"
    ));
    assert!(p.folay_fails(&["sync"]).contains("notes"));
    assert!(!p.exists("draft"));
    assert_eq!(w.folder("own.git", &[]).git(&["ls-tree", "main", "draft"]), "");
}

#[test]
fn the_last_complete_fetch_belongs_to_its_remote() {
    let w = World::new();
    let first = w.remote("one", &[("A", "shared")]);
    let second = w.remote("two", &[]);
    let c = w.folder("overlay", &[]);
    c.git(&["clone", "-q", "-c", "protocol.version=2", "--filter=blob:none", &first, "."]);
    c.git(&["remote", "add", "work", &second]);
    c.git(&["push", "-q", "work", "main"]);
    c.git(&["branch", "other", "--track", "work/main"]);
    let peer = w.checkout(&first, "peer");
    peer.write("draft", "unpublished in work");
    peer.publish("for one");
    let p = w.project("project");
    p.local("stack=['mine']\n[layer.mine]\nfrom='../overlay'\n");
    p.folay(&["sync"]);
    assert_eq!(p.read("draft"), "unpublished in work");
    c.git(&["switch", "-q", "other"]);
    std::fs::rename(w.path("two.git"), w.path("away")).unwrap();
    p.folay_fails(&["sync"]);
    assert_eq!(c.git(&["ls-tree", "HEAD", "draft"]), "");
    std::fs::rename(w.path("away"), w.path("two.git")).unwrap();
    p.folay(&["sync"]);
    assert_eq!(w.folder("two.git", &[]).git(&["ls-tree", "main", "draft"]), "");
}

#[test]
fn compressed_layers_keep_the_right_override_base_for_a_fresh_clone() {
    let w = World::new();
    let lower = w.remote("corp", &[("old", "irrelevant")]);
    let corp = w.checkout(&lower, "corp-work");
    corp.write("my notes", "one\ntwo\nthree\nfour\nfive\n");
    corp.publish("base");
    let base = corp.git(&["rev-parse", "HEAD"]);
    corp.write("my notes", "company\ntwo\nthree\nfour\nfive\n");
    corp.publish("new first line");
    let new = corp.git(&["rev-parse", "HEAD"]);

    let upper = w.remote("mine", &[]);
    let mine = w.checkout(&upper, "mine-work");
    mine.git(&["symbolic-ref", "HEAD", "refs/heads/main"]);
    mine.write("app/my notes", "one\ntwo\nthree\nfour\nmine\n");
    mine.publish(&format!("Override\n\nFolay-Base: my notes corp {base}"));
    mine.write("other/my notes", "another override\n");
    mine.publish(&format!("Same name in another project\n\nFolay-Base: my notes corp {new}"));
    mine.write("unrelated", "latest");
    mine.publish("later");
    for (dir, keep) in [(&corp, 1), (&mine, 0)] {
        dir.local(&format!(
            "[cleanup.trim]\nhistory = {{ project = true, branch = 'main', keep = {keep}, push = ['origin'] }}"
        ));
        dir.folay(&["clean", "trim"]);
    }
    let carried = mine.git(&["log", "-1", "--format=%B"]);
    assert!(carried.contains(&format!("Folay-Base: /app/my notes corp {base}")), "{carried}");
    assert!(carried.contains(&format!("Folay-Base: /other/my notes corp {new}")), "{carried}");
    let config = format!(
        "stack = ['corp', 'mine']\n[layer.corp]\nfrom = '{lower}'\nplace = 'copy'\n\
         [layer.mine]\nfrom = '{upper}'\ndir = 'app'\nplace = 'copy'\n"
    );
    let fresh = w.project("fresh");
    fresh.local(&config);
    fresh.folay(&["pull"]);
    assert_eq!(fresh.read("my notes"), "company\ntwo\nthree\nfour\nmine\n");
    assert_eq!(fresh.status().of("my notes", "marks"), json!(["edited"]));

    corp.folay(&["-c", "cleanup.trim.history.keep=0", "clean", "trim"]);
    let missing = w.project("missing");
    missing.local(&config);
    let error = missing.folay_fails(&["pull"]);
    assert!(error.contains("override base") && error.contains("unavailable"), "{error}");
    assert_eq!(missing.read("my notes"), "one\ntwo\nthree\nfour\nmine\n");
    assert_eq!(missing.status().of("my notes", "marks"), json!(["clash"]));
    missing.write("my notes", "reviewed by hand\n");
    missing.folay(&["push"]);
    assert_eq!(missing.read("my notes"), "reviewed by hand\n");
    missing.folay(&["pull"]);
    assert_eq!(missing.read("my notes"), "reviewed by hand\n");
}
