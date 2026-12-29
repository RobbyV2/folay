use std::ffi::OsStr;
use std::fs;
use std::io::Write;
use std::path::{Path, PathBuf};
use std::process::{Command, Output, Stdio};

use tempfile::TempDir;

/// A temporary folder with its own home, user config and git identity.
pub struct World {
    root: TempDir,
}

impl World {
    pub fn new() -> Self {
        let world = Self { root: tempfile::tempdir().unwrap() };
        fs::create_dir(world.path("home")).unwrap();
        fs::write(
            world.path("home/.gitconfig"),
            "[user]\nname = Test\nemail = test@example.test\n[init]\ndefaultBranch = main\n[protocol \"file\"]\nallow = always\n[uploadpack]\nallowFilter = true\n",
        )
        .unwrap();
        world
    }

    pub fn path(&self, rel: &str) -> PathBuf {
        self.root.path().join(rel)
    }

    fn dir(&self, path: PathBuf) -> Dir {
        fs::create_dir_all(&path).unwrap();
        Dir { home: self.path("home"), path }
    }

    pub fn folder(&self, name: &str, files: &[(&str, &str)]) -> Dir {
        let dir = self.dir(self.path(name));
        for (path, text) in files {
            dir.write(path, text);
        }
        dir
    }

    /// A bare repository with the files on `main`, or without a commit if there are none. Returns its address.
    pub fn remote(&self, name: &str, files: &[(&str, &str)]) -> String {
        let bare = self.folder(&format!("{name}.git"), &[]);
        bare.init(&["--bare"]);
        let url = self.url(name);
        if !files.is_empty() {
            let work = self.checkout(&url, &format!("{name}-first"));
            work.git(&["symbolic-ref", "HEAD", "refs/heads/main"]);
            for (path, text) in files {
                work.write(path, text);
            }
            work.publish("first");
        }
        url
    }

    pub fn url(&self, name: &str) -> String {
        let path = self.path(&format!("{name}.git")).to_str().unwrap().replace('\\', "/");
        format!("file://{}{path}", if path.starts_with('/') { "" } else { "/" })
    }

    pub fn checkout(&self, url: &str, name: &str) -> Dir {
        self.folder("home", &[]).git(&["clone", "-q", url, self.path(name).to_str().unwrap()]);
        self.folder(name, &[])
    }

    /// A `PATH` where this shell script is git. In it `git` is the usual one.
    #[cfg(unix)]
    pub fn path_with_git(&self, script: &str) -> std::ffi::OsString {
        let bin = self.folder("bin", &[("git", &format!("#!/bin/sh\nPATH=${{PATH#*:}}\n{script}\n"))]);
        fs::set_permissions(bin.path.join("git"), std::os::unix::fs::PermissionsExt::from_mode(0o755)).unwrap();
        let path = std::env::var_os("PATH").unwrap();
        std::env::join_paths(std::iter::once(bin.path).chain(std::env::split_paths(&path))).unwrap()
    }

    pub fn user_config(&self, toml: &str) {
        self.folder("home/config/folay", &[("user.toml", toml)]);
    }

    /// A repository on `main` whose origin is `https://example.test/me/<last part of name>.git`.
    pub fn project(&self, name: &str) -> Dir {
        let dir = self.folder(name, &[("main.rs", "fn main() {}\n")]);
        dir.init(&[]);
        dir.git(&["add", "."]);
        dir.git(&["commit", "-qm", "project"]);
        let last = name.rsplit('/').next().unwrap();
        dir.git(&["remote", "add", "origin", &format!("https://example.test/me/{last}.git")]);
        dir
    }
}

/// A folder in a [`World`], and the commands that run in it.
pub struct Dir {
    home: PathBuf,
    path: PathBuf,
}

impl Dir {
    pub fn path(&self) -> &Path {
        &self.path
    }

    pub fn at(&self, rel: &str) -> Self {
        Self { home: self.home.clone(), path: self.path.join(rel) }
    }

    /// Writes through a file that exists, as `>` does.
    pub fn write(&self, rel: &str, text: &str) {
        let path = self.path.join(rel);
        fs::create_dir_all(path.parent().unwrap()).unwrap();
        fs::write(path, text).unwrap();
    }

    /// Commits everything and pushes it.
    pub fn publish(&self, message: &str) {
        self.git(&["add", "-A"]);
        self.git(&["commit", "-qm", message]);
        self.git(&["push", "-q", "origin", "HEAD"]);
    }

    /// Writes a new file and moves it over the old one, as many editors save.
    pub fn replace(&self, rel: &str, text: &str) {
        self.write("replacement", text);
        fs::rename(self.path.join("replacement"), self.path.join(rel)).unwrap();
    }

    pub fn exists(&self, rel: &str) -> bool {
        self.path.join(rel).symlink_metadata().is_ok()
    }

    pub fn read(&self, rel: &str) -> String {
        fs::read_to_string(self.path.join(rel)).unwrap_or_else(|error| panic!("{rel}: {error}"))
    }

    /// Writes the project's local folay config.
    pub fn local(&self, toml: &str) {
        self.write(".git/folay/config.toml", toml);
    }

    fn command(&self, program: &OsStr, args: &[&str], env: &[(&str, &OsStr)]) -> Command {
        let bin = Path::new(env!("CARGO_BIN_EXE_folay")).parent().unwrap().to_owned();
        let inherited = std::env::var_os("PATH").unwrap();
        let path = std::iter::once(bin).chain(std::env::split_paths(&inherited));
        let mut command = Command::new(program);
        command
            .args(args)
            .current_dir(&self.path)
            .env("PATH", std::env::join_paths(path).unwrap())
            .env("HOME", &self.home)
            .env("USERPROFILE", &self.home)
            .env("APPDATA", self.home.join("config"))
            .env("XDG_CONFIG_HOME", self.home.join("config"))
            .env_remove("DBUS_SESSION_BUS_ADDRESS")
            .env_remove("XDG_RUNTIME_DIR")
            .env_remove("GIT_CONFIG_GLOBAL")
            .env("GIT_CONFIG_NOSYSTEM", "1")
            .envs(env.iter().copied());
        command
    }

    fn output(&self, program: &OsStr, args: &[&str], env: &[(&str, &OsStr)]) -> Output {
        self.command(program, args, env).output().unwrap()
    }

    /// Makes a repository on `main`. Git before 2.28 cannot be told the branch any other way.
    fn init(&self, args: &[&str]) {
        self.git(&[&["init", "-q"], args].concat());
        self.git(&["symbolic-ref", "HEAD", "refs/heads/main"]);
    }

    #[cfg(unix)]
    pub fn program(&self, name: &str, args: &[&str]) -> String {
        succeeded(name, args, &self.output(OsStr::new(name), args, &[]))
    }

    pub fn git(&self, args: &[&str]) -> String {
        succeeded("git", args, &self.output(OsStr::new("git"), args, &[]))
    }

    /// Runs git, expects it to fail and returns what it wrote to stderr.
    pub fn git_fails(&self, args: &[&str]) -> String {
        let output = self.output(OsStr::new("git"), args, &[]);
        assert!(!output.status.success(), "git {args:?} succeeded");
        String::from_utf8(output.stderr).unwrap()
    }

    pub fn folay(&self, args: &[&str]) -> String {
        self.folay_env(args, &[])
    }

    /// Runs folay and returns what it wrote to stderr.
    pub fn folay_notes(&self, args: &[&str]) -> String {
        let output = self.output(OsStr::new(env!("CARGO_BIN_EXE_folay")), args, &[]);
        succeeded("folay", args, &output);
        String::from_utf8(output.stderr).unwrap()
    }

    pub fn status(&self) -> Status {
        Status(serde_json::from_str(&self.folay(&["status", "--json"])).unwrap())
    }

    /// Spawns `folay` in the background with this directory's isolated environment. What it says goes to `home/log`.
    pub fn spawn_folay(&self, args: &[&str], env: &[(&str, &OsStr)]) -> std::process::Child {
        let log = fs::File::options().create(true).append(true).open(self.home.join("log")).unwrap();
        let mut command = self.command(OsStr::new(env!("CARGO_BIN_EXE_folay")), args, env);
        command.stdout(log.try_clone().unwrap()).stderr(log).spawn().unwrap()
    }

    pub fn secretspec(&self, frames: &[impl std::fmt::Display]) -> Vec<serde_json::Value> {
        let mut child = self
            .command(OsStr::new(env!("CARGO_BIN_EXE_folay")), &["secretspec"], &[])
            .stdin(Stdio::piped())
            .stdout(Stdio::piped())
            .stderr(Stdio::piped())
            .spawn()
            .unwrap();
        let mut stdin = child.stdin.take().unwrap();
        for frame in frames {
            writeln!(stdin, "{frame}").unwrap();
        }
        drop(stdin);
        let output = child.wait_with_output().unwrap();
        succeeded("folay", &["secretspec"], &output).lines().map(|line| serde_json::from_str(line).unwrap()).collect()
    }

    pub fn folay_env(&self, args: &[&str], env: &[(&str, &OsStr)]) -> String {
        succeeded("folay", args, &self.output(OsStr::new(env!("CARGO_BIN_EXE_folay")), args, env))
    }

    /// Runs folay, expects it to fail and returns what it wrote to stderr.
    pub fn folay_fails(&self, args: &[&str]) -> String {
        let output = self.output(OsStr::new(env!("CARGO_BIN_EXE_folay")), args, &[]);
        assert!(!output.status.success(), "folay {args:?} succeeded");
        String::from_utf8(output.stderr).unwrap()
    }
}

/// What `folay status --json` prints.
pub struct Status(pub serde_json::Value);

impl Status {
    /// One field of one path, `null` if the path is not listed.
    pub fn of(&self, path: &str, field: &str) -> serde_json::Value {
        let paths = self.0["paths"].as_array().unwrap();
        paths.iter().find(|entry| entry["path"] == path).map_or(serde_json::Value::Null, |entry| entry[field].clone())
    }
}

fn succeeded(program: &str, args: &[&str], output: &Output) -> String {
    let error = String::from_utf8_lossy(&output.stderr);
    assert!(output.status.success(), "{program} {args:?} failed: {error}");
    String::from_utf8(output.stdout.clone()).unwrap().trim().to_owned()
}
