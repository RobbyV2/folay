use std::path::PathBuf;
use std::process::Command;

use anyhow::{Context, Result, ensure};
#[cfg(target_os = "linux")]
use etcetera::BaseStrategy as _;

use crate::cli::Cli;
use crate::config::{Places, write_text};
use crate::files;
use crate::git::Git;
use crate::project::Project;
use crate::watch::find_projects;

#[derive(clap::Subcommand)]
pub enum ServiceAction {
    /// Add projects to `projects` in user config, and start watching now and at login
    Install {
        /// Projects, folders to search or quoted globs. The current project if none is listed yet
        paths: Vec<PathBuf>,
    },
    /// Stop watching at login. The list of projects stays
    Remove,
    /// Show whether the watcher runs, and its projects
    Status,
}

/// How a system starts a program at login.
struct System {
    /// Where it is registered, for the user to look at.
    place: String,
    /// What it is doing. `None` if it is not registered.
    state: Option<String>,
    file: Option<(PathBuf, String)>,
    /// Run after the file changed or went away.
    reload: Vec<Vec<String>>,
    start: Vec<Vec<String>>,
    stop: Vec<Vec<String>>,
    /// What else the user has to know after an installation.
    notes: Vec<&'static str>,
}

pub fn service(cli: &Cli, action: &ServiceAction) -> Result<()> {
    let system = system(&files::program()?.display().to_string())?;
    let place = &system.place;
    match action {
        ServiceAction::Install { paths } => {
            ensure!(cli.set.is_empty(), "the service does not get settings of -c. Write them with folay config");
            let added = unlisted(cli, paths)?;
            if cli.dry_run {
                for path in added {
                    println!("Would add {path} to projects");
                }
                println!("Would install {place}");
                if let Some((_, text)) = &system.file {
                    print!("{text}");
                }
                for command in &system.start {
                    println!("Would run {}", command.join(" "));
                }
                return Ok(());
            }
            Places::list_projects(&added)?;
            if let Some((file, text)) = &system.file {
                write_text(file, text)?;
            }
            system.reload.iter().chain(&system.start).try_for_each(|command| run(command))?;
            println!("Installed {place}");
            for note in system.notes {
                println!("{note}");
            }
        }
        ServiceAction::Remove if system.state.is_none() => println!("Service is not installed"),
        ServiceAction::Remove if cli.dry_run => println!("Would remove {place}"),
        ServiceAction::Remove => {
            system.stop.iter().try_for_each(|command| run(command))?;
            if let Some((file, _)) = &system.file {
                std::fs::remove_file(file).with_context(|| format!("cannot remove {}", file.display()))?;
            }
            system.reload.iter().try_for_each(|command| run(command))?;
            println!("Removed {place}");
        }
        ServiceAction::Status => {
            match &system.state {
                Some(state) => println!("{state} ({place})"),
                None => println!("not installed"),
            }
            let git = Git::find()?;
            for listed in Places::listed_projects()? {
                let roots = find_projects(&git, &cli.folder, [&listed]);
                if roots.is_empty() {
                    println!("  {listed}: no project there");
                }
                for root in roots.keys() {
                    println!("  {}", root.display());
                }
            }
        }
    }
    Ok(())
}

/// The paths to add to the list. Without any that is the current project, if the list does not cover it.
fn unlisted(cli: &Cli, paths: &[PathBuf]) -> Result<Vec<String>> {
    let portable = |text: &str| files::portable(&cli.folder, text);
    let mut listed = Places::listed_projects()?.iter().map(|text| portable(text)).collect::<Result<Vec<_>>>()?;
    let mut paths: Vec<_> = paths.iter().map(|path| path.display().to_string()).collect();
    if paths.is_empty() {
        let git = Git::find()?;
        match Project::find(&git, &cli.folder) {
            Ok(current) if !find_projects(&git, &cli.folder, &listed).contains_key(&current.root) => {
                paths.push(current.root.display().to_string());
            }
            Err(error) if listed.is_empty() => {
                return Err(error).context("name a project, list `projects` in the user config, or run inside one");
            }
            _ => {}
        }
    }
    let known = listed.len();
    for path in paths {
        let path = portable(&path)?;
        if !listed.contains(&path) {
            listed.push(path);
        }
    }
    Ok(listed.split_off(known))
}

#[cfg(any(target_os = "macos", windows))]
fn command<const N: usize>(words: [&str; N]) -> Vec<String> {
    words.map(str::to_owned).to_vec()
}

fn output(command: &[String]) -> Result<std::process::Output> {
    let (program, args) = command.split_first().context("a command has a program")?;
    Command::new(program).args(args).output().with_context(|| format!("cannot run {program}"))
}

fn run(command: &[String]) -> Result<()> {
    let output = output(command)?;
    let error = String::from_utf8_lossy(&output.stderr);
    ensure!(output.status.success(), "{} failed: {}", command.join(" "), error.trim());
    Ok(())
}

/// What the service takes over from the shell. Git, its ssh helpers and providers can be in folders that only the shell
/// knows, and so can the user config with the projects.
#[cfg(any(target_os = "linux", target_os = "macos"))]
fn environment(line: impl Fn(&str, &str) -> String) -> String {
    ["PATH", "XDG_CONFIG_HOME"].into_iter().filter_map(|name| Some(line(name, &std::env::var(name).ok()?))).collect()
}

#[cfg(target_os = "linux")]
fn system(program: &str) -> Result<System> {
    let quoted = |text: &str| {
        let escaped = text.replace('\\', "\\\\").replace('"', "\\\"").replace('%', "%%");
        format!("\"{}\"", escaped.replace('\n', "\\n").replace('\r', "\\r"))
    };
    let environment = environment(|name, value| format!("Environment={}\n", quoted(&format!("{name}={value}"))));
    // The ':' keeps systemd from expanding dollar signs in the path.
    let text = format!(
        "[Unit]\nDescription=folay automatic overlay watcher\n\n\
         [Service]\nExecStart=:{} watch\n{environment}KillMode=mixed\nRestart=on-failure\nRestartSec=5\n\n\
         [Install]\nWantedBy=default.target\n",
        quoted(program),
    );
    let unit = etcetera::choose_base_strategy()?.config_dir().join("systemd/user/folay.service");
    let is_set = |name| std::env::var_os(name).is_some_and(|value| !value.is_empty());
    let has_session = is_set("DBUS_SESSION_BUS_ADDRESS") || is_set("XDG_RUNTIME_DIR");
    let systemctl = |lines: &[&str]| -> Vec<Vec<String>> {
        let words = |line| format!("systemctl --user {line}").split(' ').map(str::to_owned).collect();
        lines.iter().filter(|_| has_session).map(words).collect()
    };
    let state = systemctl(&["is-active folay.service"]).first().and_then(|command| output(command).ok());
    let state = state
        .map_or_else(|| "installed".to_owned(), |output| String::from_utf8_lossy(&output.stdout).trim().to_owned());
    let mut notes = Vec::new();
    if !has_session {
        notes.push("There is no user session. Run `systemctl --user enable --now folay.service` after login");
    }
    let lingers = uzers::get_current_username()
        .is_some_and(|user| std::path::Path::new("/var/lib/systemd/linger").join(user).exists());
    if !lingers {
        notes.push("On a machine without a login session it takes `loginctl enable-linger` to run");
    }
    Ok(System {
        place: unit.display().to_string(),
        state: unit.is_file().then_some(state),
        file: Some((unit, text)),
        reload: systemctl(&["daemon-reload"]),
        start: systemctl(&["enable folay.service", "restart folay.service"]),
        stop: systemctl(&["disable --now folay.service"]),
        notes,
    })
}

#[cfg(target_os = "macos")]
fn system(program: &str) -> Result<System> {
    let escaped = |text: &str| text.replace('&', "&amp;").replace('<', "&lt;").replace('>', "&gt;");
    let environment = environment(|name, value| format!("<key>{name}</key><string>{}</string>", escaped(value)));
    let text = format!(
        "<?xml version=\"1.0\" encoding=\"UTF-8\"?>\n\
         <plist version=\"1.0\">\n<dict>\n\
         <key>Label</key><string>dev.folay.watch</string>\n\
         <key>ProgramArguments</key><array><string>{}</string><string>watch</string></array>\n\
         <key>EnvironmentVariables</key><dict>{environment}</dict>\n\
         <key>RunAtLoad</key><true/>\n\
         <key>KeepAlive</key><true/>\n\
         </dict>\n</plist>\n",
        escaped(program),
    );
    let plist = etcetera::home_dir()?.join("Library/LaunchAgents/dev.folay.watch.plist");
    let place = plist.display().to_string();
    let is_active = output(&command(["launchctl", "list", "dev.folay.watch"]))?.status.success();
    let stop: Vec<_> = is_active.then(|| command(["launchctl", "unload", "-w", &place])).into_iter().collect();
    Ok(System {
        state: plist.is_file().then(|| if is_active { "active" } else { "installed" }.to_owned()),
        file: Some((plist, text)),
        reload: Vec::new(),
        start: [stop.clone(), vec![command(["launchctl", "load", "-w", &place])]].concat(),
        stop,
        notes: Vec::new(),
        place,
    })
}

#[cfg(windows)]
fn system(program: &str) -> Result<System> {
    const KEY: &str = r"HKCU\Software\Microsoft\Windows\CurrentVersion\Run";
    let value = format!("\"{program}\" watch");
    Ok(System {
        place: format!(r"{KEY}\folay"),
        state: output(&command(["reg", "query", KEY, "/v", "folay"]))?.status.success().then(|| "installed".to_owned()),
        file: None,
        reload: Vec::new(),
        start: vec![command(["reg", "add", KEY, "/v", "folay", "/t", "REG_SZ", "/d", &value, "/f"])],
        stop: vec![command(["reg", "delete", KEY, "/v", "folay", "/f"])],
        notes: vec!["It starts at the next login. Until then run `folay watch`"],
    })
}

#[cfg(not(any(target_os = "linux", target_os = "macos", windows)))]
fn system(_: &str) -> Result<System> {
    anyhow::bail!("no service manager on this operating system. Run `folay watch` under your supervisor")
}
