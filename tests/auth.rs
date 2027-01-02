use crate::world::World;

#[test]
fn a_layer_can_reset_and_order_helpers_or_choose_one_by_url() {
    let w = World::new();
    let p = w.project("app");
    let url = w.remote("mine", &[("N", "local")]);
    p.git(&["config", "--global", "credential.helper", "inherited"]);
    p.folay(&["clone", &url]);
    let helpers = || p.folay(&["git", "config", "--get-all", "credential.helper"]);
    assert_eq!(helpers(), "inherited");
    let key = r#"layer.mine.git."credential.helper""#;
    p.folay(&["config", "--to", "local", key, r#"["", "{{ project }}-helper", "second"]"#]);
    assert_eq!(helpers().lines().collect::<Vec<_>>(), ["inherited", "", "app-helper", "second"]);
    let scoped = r#"layer.mine.git."credential.https://example.org.helper""#;
    p.folay(&["config", "--to", "local", scoped, "other"]);
    assert_eq!(p.folay(&["git", "config", "--get-urlmatch", "credential.helper", "https://example.org"]), "other");
    assert_eq!(p.git(&["config", "--get-all", "credential.helper"]), "inherited");
    p.folay(&["config", "--to", "local", "--unset", key]);
    assert_eq!(helpers(), "inherited");
}

#[cfg(unix)]
#[test]
fn an_external_transport_gets_the_layer_settings_during_clone_and_unattended_sync() {
    use std::os::unix::fs::PermissionsExt;

    let w = World::new();
    let p = w.project("app");
    let url = w.remote("mine", &[("N", "first")]);
    let peer = w.checkout(&url, "peer");
    let transport = r#"#!/bin/sh
set -eu
test "$SSH_AUTH_SOCK" = "app-agent"
if test -e "$HOME/used"; then
    test "$GIT_TERMINAL_PROMPT" = 0
    test -z "$GIT_ASKPASS"
    test "$SSH_ASKPASS" = false
fi
case "$*" in
    *git-upload-pack*) tool=git-upload-pack ;;
    *git-receive-pack*) tool=git-receive-pack ;;
    *) exit 1 ;;
esac
echo "$tool" >> "$HOME/log"
exec "$tool" "$HOME/../mine.git"
"#;
    let home = w.folder("home", &[("transport", transport)]);
    let transport = home.path().join("transport");
    std::fs::set_permissions(&transport, std::fs::Permissions::from_mode(0o755)).unwrap();
    p.local(&format!(
        r#"[layer.mine.env]
GIT_SSH_VARIANT = 'ssh'
SSH_AUTH_SOCK = '{{{{ project }}}}-agent'
[layer.mine.git]
"core.sshCommand" = '"{}"'
"#,
        transport.display()
    ));
    p.folay(&["clone", "ssh://host/mine.git", "--name", "mine"]);
    assert_eq!(p.read("N"), "first");
    assert!(home.read("log").contains("git-upload-pack"));
    home.write("log", "");
    home.write("used", "");
    peer.write("N", "from another device");
    peer.publish("update");
    p.folay(&["sync"]);
    assert_eq!(p.read("N"), "from another device");
    p.write("N", "back");
    p.folay(&["sync"]);
    assert_eq!(w.checkout(&url, "after").read("N"), "back");
    let log = home.read("log");
    assert!(log.contains("git-upload-pack") && log.contains("git-receive-pack"), "{log}");
}
