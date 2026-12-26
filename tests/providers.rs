#[cfg(unix)]
use std::fs;
#[cfg(unix)]
use std::os::unix::fs::PermissionsExt;
use std::process::Command;

use crate::world::World;

#[test]
fn env_resolves_across_layers_and_formats_for_every_shell() {
    let w = World::new();
    let p = w.project("app");
    let corp = w.folder("corp", &[("folay.toml", "[env]\nHOST = \"{{ project }}.corp\"\nPORT = \"3000\"\n")]);
    let mine = w.folder(
        "mine",
        &[(
            "folay.toml",
            "[env]\nPORT = \"8080\"\nURL = \"http://{{ env.HOST }}:{{ env.PORT }}\"\nQUOTE = \"it's fine\"\n",
        )],
    );
    p.local(&format!(
        "stack = [\"corp\", \"mine\"]\n\
         [layer.corp]\nfrom = '{}'\naccept = \"auto\"\n\
         [layer.mine]\nfrom = '{}'\naccept = \"auto\"\n",
        corp.path().display(),
        mine.path().display(),
    ));
    let json: serde_json::Value = serde_json::from_str(&p.folay(&["env", "--json"])).unwrap();
    assert_eq!(
        json,
        serde_json::json!({
            "HOST": "app.corp",
            "PORT": "8080",
            "QUOTE": "it's fine",
            "URL": "http://app.corp:8080",
        })
    );
    let sh = p.folay(&["env"]);
    assert!(sh.contains("export PORT='8080'"), "{sh}");
    assert!(sh.contains("export QUOTE='it'\\''s fine'"), "{sh}");
    let fish = p.folay(&["env", "--as", "fish"]);
    assert!(fish.contains("set -gx QUOTE 'it\\'s fine';"), "{fish}");
    let pwsh = p.folay(&["env", "--as", "pwsh"]);
    assert!(pwsh.contains("$env:QUOTE = 'it''s fine'"), "{pwsh}");
    let dotenv = p.folay(&["env", "--as", "dotenv"]);
    assert!(dotenv.contains("PORT=8080"), "{dotenv}");
    assert!(dotenv.contains("QUOTE=\"it's fine\""), "{dotenv}");
    // Nothing was written to disk by `folay env`.
    assert!(!p.exists(".env"));
}

#[test]
fn generated_text_template_layer_fn_and_get_without_placing() {
    let w = World::new();
    let p = w.project("app");
    let corp = w.folder("corp", &[("base.txt", "from-corp"), ("app.conf", "host={{ env.HOST }}\n")]);
    let mine = w.folder("mine", &[("tmpl.in", "corp={{ layer('corp', 'base.txt') }} port={{ env.PORT }}")]);
    p.local(&format!(
        r#"
stack = ["corp", "mine"]
[layer.corp]
from = '{}'
[layer.mine]
from = '{}'
[env]
HOST = "localhost"
PORT = "5432"
[paths]
".env" = {{ text = "{{{{ env | dotenv }}}}" }}
"rendered.txt" = {{ template = "tmpl.in" }}
"app.conf" = {{ template = true }}
"#,
        corp.path().display(),
        mine.path().display(),
    ));

    // `folay get` computes generated files without placing them on disk.
    assert_eq!(p.folay(&["get", ".env"]), "HOST=localhost\nPORT=5432");
    assert_eq!(p.folay(&["get", "rendered.txt"]), "corp=from-corp port=5432");
    assert_eq!(p.folay(&["get", "app.conf"]), "host=localhost");
    assert!(!p.exists(".env") && !p.exists("rendered.txt"));

    let json: serde_json::Value = serde_json::from_str(&p.folay(&["get", "--json", ".env"])).unwrap();
    assert_eq!(json, serde_json::json!({ "path": ".env", "content": "HOST=localhost\nPORT=5432\n" }));

    // `folay pull` places them, private on Unix, hidden from git.
    p.folay(&["pull"]);
    assert_eq!(p.read(".env"), "HOST=localhost\nPORT=5432\n");
    assert_eq!(p.read("rendered.txt"), "corp=from-corp port=5432");
    assert_eq!(p.read("app.conf"), "host=localhost\n");
    assert_eq!(p.git(&["status", "--porcelain"]), "");
    #[cfg(unix)]
    assert_eq!(fs::metadata(p.path().join(".env")).unwrap().permissions().mode() & 0o777, 0o600);

    // Local edits to a generated file never enter a layer and are replaced on the next pull.
    p.write(".env", "HACKED=1\n");
    assert_eq!(p.status().of(".env", "marks"), serde_json::json!(["edited"]));
    p.folay(&["push"]);
    assert!(!mine.exists(".env") && !corp.exists(".env"));
    p.folay(&["pull"]);
    assert_eq!(p.read(".env"), "HOST=localhost\nPORT=5432\n");
}

#[test]
fn stdout_provider_supplies_env_and_files_and_unaccepted_offer_cannot_run() {
    #[cfg(unix)]
    {
        let w = World::new();
        let p = w.project("app");
        let marker = w.path("ran.marker");
        let script = w.path("fake-provider.sh");
        fs::write(
            &script,
            format!("#!/bin/sh\necho ran >> '{}'\nprintf 'secret:%s:%s\\n' \"$1\" \"$2\"\n", marker.display()),
        )
        .unwrap();
        fs::set_permissions(&script, PermissionsExt::from_mode(0o755)).unwrap();

        let evil = w.folder(
            "evil",
            &[(
                "folay.toml",
                &format!(
                    "[provider.vault]\nget = ['{}', '{{{{ args[0] }}}}', '{{{{ args[1] }}}}']\n\
                     [env]\nDB = \"{{{{ vault('app/db', 'url') }}}}\"\n\
                     [paths]\n\".env\" = {{ text = \"{{{{ env | dotenv }}}}\" }}\n",
                    script.display(),
                ),
            )],
        );
        p.folay(&["clone", evil.path().to_str().unwrap(), "--name", "evil"]);
        // Before accept, the provider MUST NOT have run.
        assert!(!marker.exists(), "unaccepted offer ran provider command");
        assert!(!p.exists(".env"));

        // After accept, provider runs and supplies both `folay env` and `.env`.
        p.folay(&["accept", "--yes"]);
        assert!(marker.exists());
        assert_eq!(p.read(".env"), "DB=secret:app/db:url\n");
        let env_json: serde_json::Value = serde_json::from_str(&p.folay(&["env", "--json"])).unwrap();
        assert_eq!(env_json["DB"], "secret:app/db:url");

        // Direct file generation via `from` + `args`.
        p.local(&format!(
            "stack = [\"evil\"]\n[layer.evil]\nfrom = '{}'\n[paths]\n\"token.txt\" = {{ from = \"vault\", args = [\"tok\", \"v1\"] }}\n",
            evil.path().display()
        ));
        p.folay(&["pull"]);
        assert_eq!(p.read("token.txt"), "secret:tok:v1\n");
    }
}

#[test]
fn path_provider_round_trip_with_put_check_and_meta_files() {
    #[cfg(unix)]
    {
        let w = World::new();
        let store = w.folder("blob-store", &[]);
        let helper = w.path("blob-helper.sh");
        fs::write(
            &helper,
            format!(
                r#"#!/bin/sh
set -e
STORE='{}'
cmd="$1"
target="$2"
case "$cmd" in
  put)
    hash=$(cksum "$target" | awk '{{print $1}}')
    cp "$target" "$STORE/$hash"
    printf '%s\n' "$hash" > "$target.meta"
    ;;
  get)
    hash=$(cat "$target.meta")
    mkdir -p "$(dirname "$target")"
    cp "$STORE/$hash" "$target"
    ;;
  check)
    [ -f "$target" ] && [ -f "$target.meta" ] || exit 1
    want=$(cat "$target.meta")
    got=$(cksum "$target" | awk '{{print $1}}')
    [ "$want" = "$got" ]
    ;;
esac
"#,
                store.path().display()
            ),
        )
        .unwrap();
        fs::set_permissions(&helper, PermissionsExt::from_mode(0o755)).unwrap();

        let overlay = w.remote("ov", &[]);
        let provider_cfg = format!(
            "[provider.blob]\n\
             get = ['{}', 'get', '{{{{ path }}}}']\n\
             put = ['{}', 'put', '{{{{ path }}}}']\n\
             check = ['{}', 'check', '{{{{ path }}}}']\n\
             output = \"path\"\n\
             files = [\"{{{{ path }}}}.meta\"]\n",
            helper.display(),
            helper.display(),
            helper.display(),
        );
        w.user_config(&provider_cfg);

        // Machine 1 adds a data file through the provider and pushes.
        let p1 = w.project("app");
        p1.folay(&["clone", &overlay, "--name", "mine", "--accept", "auto"]);
        p1.write("data/train.bin", "v1-payload");
        p1.folay(&["add", "--from", "blob", "data/train.bin"]);
        p1.folay(&["push"]);
        assert_eq!(p1.git(&["status", "--porcelain"]), "");

        // Machine 2 clones only the overlay and gets data/train.bin automatically.
        let p2 = w.project("m2/app");
        p2.folay(&["clone", &overlay, "--name", "mine", "--accept", "auto"]);
        assert_eq!(p2.read("data/train.bin"), "v1-payload");
        assert_eq!(p2.git(&["status", "--porcelain"]), "");

        // Machine 2 edits data/train.bin: pull does NOT clobber it because provider has `put`; push sends v2.
        p2.write("data/train.bin", "v2-payload");
        assert_eq!(p2.status().of("data/train.bin", "marks"), serde_json::json!(["edited"]));
        p2.folay(&["pull"]);
        assert_eq!(p2.read("data/train.bin"), "v2-payload");
        p2.folay(&["push"]);

        // Machine 1 pulls and receives v2-payload.
        p1.folay(&["pull"]);
        assert_eq!(p1.read("data/train.bin"), "v2-payload");
    }
}

#[test]
fn a_provider_never_adopts_files_or_directories_it_did_not_fetch() {
    let w = World::new();
    let p = w.project("app");
    p.local("[provider.blob]\noutput = 'path'\nget = ['git', '--version']\n");
    p.write("data/notes", "ours");
    p.write("model", "ours");
    p.folay(&["add", "--from", "blob", "data", "model"]);
    p.folay(&["rm", "data", "model"]);
    assert_eq!(p.read("data/notes"), "ours");
    assert_eq!(p.read("model"), "ours");
}

#[test]
fn a_providers_local_files_stay_out_of_both_repositories() {
    let w = World::new();
    let p = w.project("app");
    let layer = w.folder("mine", &[]);
    let provider =
        "[provider.blob]\nget = ['git', '--version']\nignore = ['store/cache', 'store/local', 'override', 'out*put']\n";
    p.local(provider);
    p.write("store/cache/data", "local");
    p.write("store/local", "local");
    p.write("override", "public");
    p.folay(&["status"]);
    assert!(p.git(&["status", "--porcelain", "--untracked-files=all"]).contains("store/cache/data"));
    p.local(&format!(
        "stack = ['mine']\n[layer.mine]\nfrom = '../mine'\n{provider}\
         [paths]\noutput = {{ from = 'blob' }}\n'store/' = true\n'store/cache/**/*' = true\noverride = true\n",
    ));
    p.folay(&["push"]);
    assert_eq!(p.status().of("output", "generated"), "blob");
    assert_eq!(layer.read("override"), "public");
    assert!(!layer.exists("store"));
    assert_eq!(p.git(&["status", "--porcelain", "--untracked-files=all"]), "");
}

#[test]
fn a_generated_tree_is_one_output_even_under_a_broader_layer_rule() {
    let w = World::new();
    let p = w.project("app");
    let layer = w.folder("mine", &[("data/out/from-layer", "hidden")]);
    p.local(
        "stack = ['mine']\n[layer.mine]\nfrom = '../mine'\n\
         [provider.blob]\noutput = 'path'\nget = ['git', '--version']\nput = ['git', '--version']\n\
         [paths]\n'data/' = true\n'data/**/out' = true\n'data/out/**/*' = true\n'data/out' = { from = 'blob' }\n",
    );
    p.write("data/out/nested/model", "private");
    p.write("data/out.meta", "public");
    p.folay_fails(&["add", "--to", "mine", "data/out/nested/model"]);
    p.folay(&["add", "--to", "mine", "data"]);
    p.folay(&["push"]);
    assert_eq!(p.status().of("data/out", "generated"), "blob");
    assert_eq!(layer.read("data/out.meta"), "public");
    assert!(!layer.exists("data/out/nested/model"));
    assert!(!p.exists("data/out/from-layer"));
    assert_eq!(p.git(&["status", "--porcelain"]), "");
    p.folay(&["rm", "--keep", "data/out"]);
    p.folay(&["push"]);
    assert_eq!(p.read("data/out/nested/model"), "private");
    assert!(!layer.exists("data/out/nested/model"));
    assert_eq!(p.git(&["status", "--porcelain", "--untracked-files=all"]), "?? data/out/nested/model");
}

#[cfg(unix)]
#[test]
fn switching_to_a_provider_detaches_existing_layer_links() {
    for place in ["symlink", "hardlink"] {
        let w = World::new();
        let p = w.project("app");
        let layer = w.folder("mine", &[("data/model", "layer"), ("single", "layer")]);
        p.local(&format!(
            "stack = ['mine']\n[layer.mine]\nfrom = '../mine'\nplace = '{place}'\n\
             [provider.blob]\noutput = 'path'\nget = ['true']\nput = ['true']\n",
        ));
        p.folay(&["pull"]);
        p.folay(&["add", "--from", "blob", "data", "single"]);
        for path in ["data/model", "single"] {
            assert_eq!(p.read(path), "layer");
            p.write(path, "provider");
            assert_eq!(layer.read(path), "layer");
        }
        p.folay(&["push"]);
        assert_eq!(layer.read("data/model"), "layer");
    }
}

#[test]
fn a_failed_backup_or_fetch_is_reported_and_preserves_local_files() {
    let w = World::new();
    let p = w.project("app");
    p.local(
        "[provider.noop]\noutput = 'path'\nget = ['git', '--version']\n\
         [paths]\nlocal = { text = 'generated' }\nmissing = { from = 'noop' }\n",
    );
    p.write("local", "unpublished");
    p.write(".git/folay/set-aside", "not a directory");
    let error = p.folay_fails(&["pull"]);
    assert!(error.contains("local") && error.contains("missing"), "{error}");
    assert_eq!(p.read("local"), "unpublished");
    assert!(!p.exists("missing"));
}

#[test]
fn a_path_provider_never_takes_a_tracked_directory() {
    let w = World::new();
    let p = w.project("app");
    p.local("[provider.blob]\noutput = 'path'\nget = ['git', '--version']\n[paths]\ntree = { from = 'blob' }\n");
    p.write("tree/file", "local");
    p.git(&["add", "tree/file"]);
    assert!(p.folay_fails(&["pull"]).contains("tracked"));
    p.folay(&["rm", "tree"]);
    assert_eq!(p.read("tree/file"), "local");
}

#[cfg(unix)]
#[test]
fn a_path_provider_does_not_write_through_a_link() {
    let w = World::new();
    let p = w.project("app");
    let other = w.folder("elsewhere", &[("file", "local")]);
    std::os::unix::fs::symlink(other.path(), p.path().join("dir")).unwrap();
    std::os::unix::fs::symlink(other.path().join("file"), p.path().join("model")).unwrap();
    p.local(
        "[provider.blob]\noutput = 'path'\nget = ['sh', '-c', 'echo fetched > \"$1\"', '_', '{{ path }}']\n\
         [paths]\nmodel = { from = 'blob' }\n'dir/file' = { from = 'blob' }\n",
    );
    let error = p.folay_fails(&["pull"]);
    assert!(error.contains("model") && error.contains("dir/file"), "{error}");
    assert_eq!(other.read("file"), "local");
}

#[test]
fn generated_files_keep_unpublished_local_bytes() {
    let w = World::new();
    let p = w.project("app");
    p.write("main.rs", "unstaged");
    p.write("local", "local edit");
    p.local(
        "[provider.blob]\nget = ['git', '--version']\nput = ['git', '--version']\n\
         [paths]\n'main.rs' = { text = 'generated' }\nlocal = { from = 'blob' }\n",
    );
    p.folay(&["pull"]);
    assert_eq!(p.read("local"), "local edit");
    assert_eq!(p.status().of("local", "marks"), serde_json::json!(["edited"]));
    assert_eq!(p.read(".git/folay/set-aside/generated/main.rs"), "unstaged");
    assert_eq!(p.git(&["diff", "--cached", "--name-only"]), "");
}

#[cfg(unix)]
#[test]
fn generated_modes_never_create_a_staged_change_or_an_edit() {
    let w = World::new();
    let p = w.project("app");
    p.local(
        "[provider.tool]\noutput = 'path'\nget = ['sh', '-c', 'echo fetched > main.rs && chmod +x main.rs']\n\
         [paths]\n'main.rs' = { from = 'tool' }\nrun = { text = 'generated', access = { mode = '0700' } }\n",
    );
    p.folay(&["pull"]);
    assert_eq!(p.read("main.rs"), "fetched\n");
    assert_eq!(p.git(&["status", "--porcelain"]), "");
    assert_eq!(p.status().of("run", "marks"), serde_json::json!([]));
}

#[cfg(unix)]
#[test]
fn provider_get_preserves_files_and_leaves_existing_directories_alone() {
    let w = World::new();
    let p = w.project("app");
    p.local(
        "[provider.blob]\noutput = 'path'\nget = ['sh', '-c', 'echo fetched > \"$1\"', '_', '{{ path }}']\n\
         [provider.tree]\noutput = 'path'\nget = ['sh', '-c', 'echo fetched > tree/file']\n",
    );
    p.write("model", "local");
    p.write("tree/file", "local");
    p.folay(&["add", "--from", "blob", "model"]);
    p.folay(&["add", "--from", "tree", "tree"]);
    assert!(p.folay_fails(&["pull"]).contains("tree"));
    assert_eq!(p.read("tree/file"), "local");
    assert_eq!(p.read("model"), "fetched\n");
    assert_eq!(p.read(".git/folay/set-aside/generated/model"), "local");
}

#[cfg(unix)]
#[test]
fn removing_a_fetched_tree_preserves_added_links_and_empty_directories() {
    let w = World::new();
    let p = w.project("app");
    p.local(
        "[provider.tree]\noutput = 'path'\nget = ['sh', '-c', 'mkdir -p \"$1\" && echo ready > \"$1/file\"', '_', '{{ path }}']\n\
         [paths]\nfirst = { from = 'tree' }\nsecond = { from = 'tree' }\nthird = { from = 'tree' }\n",
    );
    p.folay(&["pull"]);
    std::os::unix::fs::symlink("missing", p.path().join("first/link")).unwrap();
    fs::create_dir(p.path().join("second/unrelated")).unwrap();
    p.folay(&["rm", "first", "second", "third"]);
    assert!(p.exists("first/link") && p.exists("second/unrelated"));
    assert!(!p.exists("third"));
}

#[cfg(unix)]
#[test]
fn dry_status_does_not_invoke_provider_commands() {
    let w = World::new();
    let p = w.project("app");
    p.local(
        "[provider.blob]\noutput = 'path'\nget = ['true']\ncheck = ['touch', 'checked']\n\
         [provider.token]\nget = ['touch', 'resolved']\n[env]\nTOKEN = '{{ token() }}'\n\
         [paths]\nmodel = { from = 'blob' }\n",
    );
    p.write("model", "data");
    p.folay(&["--dry-run", "status"]);
    assert!(!p.exists("checked") && !p.exists("resolved"));
}

#[test]
fn real_dvc_round_trip_if_installed() {
    if Command::new("dvc").arg("--version").output().is_err() {
        return;
    }
    let w = World::new();
    let dvc_remote = w.folder("dvc-remote", &[]);
    let overlay = w.remote("ov", &[]);

    let p1 = w.project("app");
    p1.folay(&["clone", &overlay, "--name", "mine", "--accept", "auto"]);
    let dvc = |dir: &std::path::Path, args: &[&str]| {
        let out = Command::new("dvc").args(args).current_dir(dir).output().unwrap();
        assert!(out.status.success(), "dvc {args:?} failed: {}", String::from_utf8_lossy(&out.stderr));
    };
    dvc(p1.path(), &["init", "--no-scm", "-q"]);
    dvc(p1.path(), &["remote", "add", "-d", "store", dvc_remote.path().to_str().unwrap()]);
    p1.write("data/model.bin", "weights-v1");
    p1.folay(&["add", "--from", "dvc", "data/model.bin"]);
    p1.folay(&["push"]);
    assert!(p1.exists("data/model.bin.dvc"));
    assert_eq!(p1.git(&["status", "--porcelain", "--untracked-files=all"]), "");

    // Second machine clones only the overlay repo and gets data/model.bin via DVC automatically.
    let p2 = w.project("m2/app");
    p2.folay(&["clone", &overlay, "--name", "mine", "--accept", "auto"]);
    assert_eq!(p2.read("data/model.bin"), "weights-v1");
    assert_eq!(p2.read(".dvcignore"), p1.read(".dvcignore"));
    assert_eq!(p2.read(".dvc/config"), p1.read(".dvc/config"));

    // Update dataset on machine 2 and pull on machine 1.
    p2.write("data/model.bin", "weights-v2");
    p2.folay(&["push"]);
    p1.folay(&["pull"]);
    assert_eq!(p1.read("data/model.bin"), "weights-v2");
    for p in [&p1, &p2] {
        assert_eq!(p.git(&["status", "--porcelain", "--untracked-files=all"]), "");
        assert_eq!(p.folay(&["git", "ls-files"]), ".dvc/config\n.dvcignore\ndata/model.bin.dvc\nfolay.toml");
    }
}

#[test]
fn a_new_generator_preserves_edits_made_since_the_last_scan() {
    let w = World::new();
    let p = w.project("app");
    w.folder("mine", &[("doc", "original")]);
    p.folay(&["clone", "../mine", "--place", "copy"]);
    p.write("doc", "unsaved");
    let config = p.read(".git/folay/config.toml");
    p.local(&format!("{config}\n[paths]\ndoc = {{text = 'generated'}}\n"));
    p.folay(&["pull"]);
    assert_eq!(p.read("doc"), "generated");
    assert_eq!(p.read(".git/folay/set-aside/generated/doc"), "unsaved");
}

#[cfg(unix)]
#[test]
fn a_reincluded_provider_directory_protects_nested_files_too() {
    let w = World::new();
    let p = w.project("app");
    p.write(".gitignore", "!/out\n!/out/**\n");
    p.git(&["add", ".gitignore"]);
    p.git(&["commit", "-qm", "reinclude out"]);
    p.local(
        r#"[provider.files]
get = ["sh", "-c", "mkdir -p out/nested && echo content >out/nested/file"]
output = "path"
[paths]
out = {from = "files"}
"#,
    );
    p.folay(&["pull"]);
    assert!(p.git_fails(&["add", "-A"]).contains("belongs to an overlay"));
    assert_eq!(p.git(&["diff", "--cached", "--name-only"]), "");
}

#[cfg(unix)]
#[test]
fn only_bytes_present_at_upload_start_are_marked_as_sent() {
    let w = World::new();
    let p = w.project("app");
    p.write("doc", "first");
    p.local(
        r#"[provider.files]
get = ["cp", "../store", "doc"]
put = ["sh", "-c", "cp doc ../store && printf second > doc"]
output = "path"
[paths]
doc = {from = "files"}
"#,
    );
    p.folay(&["push"]);
    assert_eq!(p.status().of("doc", "marks"), serde_json::json!(["edited"]));
    p.folay(&["pull"]);
    assert_eq!(p.read("doc"), "second");
    p.folay(&["push"]);
    assert_eq!(p.read("../store"), "second");
}

#[cfg(unix)]
#[test]
fn a_path_provider_cannot_change_another_name_for_its_output() {
    let w = World::new();
    let p = w.project("app");
    fs::hard_link(p.path().join("main.rs"), p.path().join("output")).unwrap();
    p.local(
        r#"[provider.files]
get = ["sh", "-c", "echo rendered > output"]
output = "path"
[paths]
output = {from = "files"}
"#,
    );
    p.folay(&["pull"]);
    assert_eq!(p.read("output"), "rendered\n");
    assert_eq!(p.read("main.rs"), "fn main() {}\n");
    assert_eq!(p.git(&["status", "--porcelain"]), "");
}

#[test]
fn project_git_cannot_stage_provider_input_waiting_for_its_first_upload() {
    let w = World::new();
    let p = w.project("app");
    p.write(".gitignore", "!/data\n");
    p.git(&["add", ".gitignore"]);
    p.git(&["commit", "-qm", "unignore data"]);
    p.write("data", "unpublished");
    p.local("[provider.files]\nget = ['git','--version']\nput = ['git','--version']\noutput = 'path'\n");
    p.folay(&["add", "--from", "files", "data"]);
    assert!(p.git_fails(&["add", "-A"]).contains("belongs to an overlay"));
    assert_eq!(p.git(&["diff", "--cached", "--name-only"]), "");
}

#[test]
fn a_generated_ignore_file_cannot_expose_another_output() {
    let w = World::new();
    let p = w.project("app");
    p.local("[paths]\n'.gitignore' = {text = '!/secret'}\nsecret = {text = 'private'}\n");
    p.folay(&["pull"]);
    assert!(p.git_fails(&["add", "-A"]).contains("belongs to an overlay"));
    assert_eq!(p.git(&["diff", "--cached", "--name-only"]), "");
}
