#![allow(clippy::unwrap_used, clippy::indexing_slicing)]

mod audit;
mod auth;
mod auto;
mod cleanup;
mod config;
mod devices;
mod e2e;
mod edits;
mod folder;
mod git_command;
mod inplace;
mod integrations;
mod links;
mod offers;
mod plain;
mod project;
mod providers;
mod relative;
mod remotes;
mod retention;
mod robust;
mod safety;
mod sparse;
mod speed;
mod story;
mod tracked;
mod tree;
mod working;
mod world;

use world::World;

#[test]
fn the_fixture_is_isolated() {
    let w = World::new();
    let p = w.project("app");
    assert_eq!(p.git(&["config", "user.name"]), "Test");
    assert_eq!(p.git(&["remote", "get-url", "origin"]), "https://example.test/me/app.git");
    assert_eq!(p.git(&["status", "--porcelain"]), "");
    assert_eq!(p.folay(&["--version"]), concat!("folay ", env!("CARGO_PKG_VERSION")));
}
