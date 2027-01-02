/// Every line that folay says goes through [`sync::with_name`], which can tell projects apart.
macro_rules! println {
    ($($text:tt)*) => { std::println!("{}", $crate::sync::with_name(&format!($($text)*))) };
}
macro_rules! eprintln {
    ($($text:tt)*) => { std::eprintln!("{}", $crate::sync::with_name(&format!($($text)*))) };
}

mod access;
mod cleanup;
mod cli;
mod commands;
mod config;
mod edits;
mod env;
mod files;
mod git;
mod hide;
mod hooks;
mod links;
mod path;
mod place;
mod plan;
mod project;
mod remove;
mod service;
mod session;
mod source;
mod sparse;
mod state;
mod status;
mod sync;
mod template;
mod watch;
mod working;

use std::io::Write;
use std::path::PathBuf;
use std::process::ExitCode;

use anyhow::{Result, bail, ensure};
use clap::Parser;

use cli::{Cli, Command, ConfigArgs, Overlay};
use config::{Flow, LayerName, Loaded, Places};
use env::EnvFormat;
use git::Git;
use path::RelPath;
use project::Project;
use session::Session;
use source::PullMode;
use sync::{Due, Via};

fn main() -> ExitCode {
    match run(&Cli::parse()) {
        Ok(code) => code,
        Err(error) => {
            if error.chain().any(|e| {
                e.downcast_ref::<std::io::Error>().is_some_and(|io| io.kind() == std::io::ErrorKind::BrokenPipe)
            }) {
                return ExitCode::SUCCESS;
            }
            eprintln!("folay: {error:#}");
            ExitCode::FAILURE
        }
    }
}

fn run(cli: &Cli) -> Result<ExitCode> {
    match &cli.command {
        Command::Clean { names, on, all } => cleanup::clean(cli, names, on.as_deref(), *all)?,
        Command::Init => Project::init(&Git::find()?, &cli.folder, cli.dry_run)?,
        Command::Filter { side, path } => {
            let git = Git::find()?;
            hide::filter(&git, &Project::find(&git, &cli.folder)?, *side, path)?;
        }
        Command::Hook { event, args } => hooks::hook(cli, *event, args),
        Command::Sync { paths, on, remote } => {
            let due = on.as_ref().map_or(Due::Everything, |on| Due::Fired(on.iter().copied().collect()));
            sync::sync_all(cli, paths, &due, &Via::parse(remote.as_deref())?)?;
        }
        Command::Watch { paths, debounce_ms } => watch::watch(cli, paths, *debounce_ms)?,
        Command::Service { action } => service::service(cli, action)?,
        Command::Compose { action, .. } => env::compose(cli, action)?,
        Command::Secretspec => env::secretspec(cli)?,
        Command::Overlay(Overlay::Config(args @ ConfigArgs { value: None, unset: false, .. })) => show(cli, args)?,
        Command::Overlay(command) => return work(cli, command),
    }
    Ok(ExitCode::SUCCESS)
}

fn work(cli: &Cli, command: &Overlay) -> Result<ExitCode> {
    let mut session = Session::open(cli)?;
    let mut code = ExitCode::SUCCESS;
    match command {
        Overlay::Status { paths, verbose, json } => {
            let selected =
                paths.iter().map(|path| session.path(&cli.folder, path, true)).collect::<Result<Vec<_>>>()?;
            let status = session.status(&selected)?;
            let text = if *json {
                serde_json::to_string(&status)? + "\n"
            } else if *verbose || !selected.is_empty() {
                format!("{status:#}")
            } else {
                status.to_string()
            };
            std::io::stdout().write_all(text.as_bytes())?;
            return Ok(code);
        }
        Overlay::Clone(args) => session.clone_layer(&cli.folder, args)?,
        Overlay::Add { paths, to, from, place } => {
            let layer = to.as_deref().map(LayerName::parse).transpose()?;
            session.add(&relative(&session, cli, paths)?, layer.as_ref(), from.as_deref(), *place)?;
        }
        Overlay::Rm { layer: Some(layer), .. } => session.rm_layer(&LayerName::parse(layer)?)?,
        Overlay::Rm { paths, keep, .. } => session.rm(&relative(&session, cli, paths)?, *keep)?,
        Overlay::Pull { layers, remote } => {
            let chosen = session.select(&names(layers)?, &Via::parse(remote.as_deref())?, Flow::Pull)?;
            session.pull(&chosen, layers.is_empty() && remote.is_none(), PullMode::Manual)?;
        }
        Overlay::Push { layers, message, remote } => {
            let chosen = session.select(&names(layers)?, &Via::parse(remote.as_deref())?, Flow::Push)?;
            let is_all = layers.is_empty() && remote.is_none();
            session.push(&chosen, is_all, message.as_deref(), PullMode::Manual)?;
        }
        Overlay::Git { layer, args } => {
            let status = session.git(&cli.folder, layer.as_deref(), args)?;
            code = ExitCode::from(status.code().and_then(|code| u8::try_from(code).ok()).unwrap_or(1));
        }
        Overlay::Path { path } => {
            let rel = session.path(&cli.folder, path, true)?;
            let file = session.working_path(&rel)?;
            writeln!(std::io::stdout(), "{}", file.display())?;
            return Ok(code);
        }
        Overlay::Get { path, layer, json } => {
            let rel = session.path(&cli.folder, path, true)?;
            let layer = layer.as_deref().map(LayerName::parse).transpose()?;
            let bytes = env::get_path_bytes(&session, &rel, layer.as_ref())?;
            let mut out = std::io::stdout();
            if *json {
                let text = String::from_utf8(bytes)?;
                let result = match layer {
                    Some(layer) => serde_json::json!({ "path": rel, "content": text, "layer": layer }),
                    None => serde_json::json!({ "path": rel, "content": text }),
                };
                writeln!(out, "{result}")?;
            } else {
                out.write_all(&bytes)?;
            }
            return Ok(code);
        }
        Overlay::Env { format, json } => {
            let values = env::resolve(&session)?;
            let format = if *json { EnvFormat::Json } else { *format };
            std::io::stdout().write_all(env::format(&values, format)?.as_bytes())?;
            return Ok(code);
        }
        Overlay::Accept { layer, yes } => session.accept(layer.as_deref(), *yes)?,
        Overlay::Config(ConfigArgs { key, value, to, .. }) => {
            let to = session.location(to.as_deref())?;
            session.set(&to, &[(key.as_deref().unwrap_or_default(), value.as_deref())])?;
        }
    }
    session.settle()?;
    for notice in session.notices() {
        eprintln!("{notice}");
    }
    let troubles = session.troubles();
    ensure!(troubles.is_empty(), "{}", troubles.join("\n"));
    Ok(code)
}

fn names(layers: &[String]) -> Result<Vec<LayerName>> {
    layers.iter().map(|layer| LayerName::parse(layer)).collect()
}

fn relative(session: &Session, cli: &Cli, paths: &[PathBuf]) -> Result<Vec<RelPath>> {
    paths.iter().map(|path| session.path(&cli.folder, path, false)).collect()
}

fn show(cli: &Cli, args: &ConfigArgs) -> Result<()> {
    // Open a session first when possible so local edits to root `folay.toml` are saved and accepted before reading.
    let loaded = match Session::open(cli) {
        Ok(session) => session.config,
        Err(_) => {
            let places = Places::of(&Project::find(&Git::find()?, &cli.folder)?)?;
            Loaded::new(&places, &cli.set)?
        }
    };
    let mut out = std::io::stdout().lock();
    if args.json {
        writeln!(out, "{}", loaded.json()?)?;
        return Ok(());
    }
    let key = args.key.as_deref().map(config::normal_key).transpose()?;
    let mut found = false;
    for setting in loaded.settings()? {
        let below = |key: &String| setting.key.strip_prefix(key).is_some_and(|rest| rest.starts_with('.'));
        let exact = key.as_ref() == Some(&setting.key);
        if !exact && !key.as_ref().is_none_or(below) {
            continue;
        }
        found = true;
        match (&setting.value, args.origin) {
            (serde_json::Value::String(text), false) if exact => writeln!(out, "{text}")?,
            (value, false) if exact => writeln!(out, "{value}")?,
            (value, false) => writeln!(out, "{} = {value}", setting.key)?,
            (value, true) => writeln!(out, "{} = {value}  # {}", setting.key, setting.from)?,
        }
    }
    match key {
        Some(key) if !found => bail!("{key} is not set"),
        _ => Ok(()),
    }
}
