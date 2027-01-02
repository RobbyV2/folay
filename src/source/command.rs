use std::path::Path;
use std::process::{Command, Output};

use anyhow::{Context, Result, bail, ensure};

use crate::config::{Provider, ProviderOutput};
use crate::template::Engine;

/// Runs a `stdout` provider and returns its raw output bytes.
pub fn run_stdout(
    root: &Path,
    name: &str,
    provider: &Provider,
    engine: &Engine,
    path: Option<&str>,
    args: &[String],
) -> Result<Vec<u8>> {
    ensure!(
        provider.output == ProviderOutput::Stdout,
        "provider {name} writes to a path (`output = \"path\"`) and cannot supply text here"
    );
    ensure!(!provider.get.is_empty(), "provider {name} has no `get` command");
    let output = exec(root, &provider.get, engine, path, args)?;
    ensure_ok(name, "get", &output)?;
    Ok(output.stdout)
}

/// Runs a `stdout` provider as a template function: trims a single trailing line ending like shell substitution.
pub fn run_function(root: &Path, name: &str, provider: &Provider, engine: &Engine, args: &[String]) -> Result<String> {
    let bytes = run_stdout(root, name, provider, engine, None, args)?;
    let text = String::from_utf8(bytes).with_context(|| format!("provider {name} printed bytes that are not UTF-8"))?;
    Ok(text.strip_suffix("\r\n").or_else(|| text.strip_suffix('\n')).unwrap_or(&text).to_owned())
}

/// Checks whether a `path` provider's file is up to date. Returns `None` if the provider has no `check` command.
pub fn check_path(
    root: &Path,
    provider: &Provider,
    engine: &Engine,
    path: &str,
    args: &[String],
) -> Result<Option<bool>> {
    if provider.check.is_empty() {
        return Ok(None);
    }
    let output = exec(root, &provider.check, engine, Some(path), args)?;
    Ok(Some(output.status.success()))
}

/// Runs a `path` provider's `get` command in the project root.
pub fn get_path(
    root: &Path,
    name: &str,
    provider: &Provider,
    engine: &Engine,
    path: &str,
    args: &[String],
) -> Result<()> {
    ensure!(provider.output == ProviderOutput::Path, "provider {name} does not write to a path");
    ensure!(!provider.get.is_empty(), "provider {name} has no `get` command");
    let output = exec(root, &provider.get, engine, Some(path), args)?;
    ensure_ok(name, "get", &output)
}

/// Runs all commands of a provider's `put` in order in the project root.
pub fn put_path(
    root: &Path,
    name: &str,
    provider: &Provider,
    engine: &Engine,
    path: &str,
    args: &[String],
) -> Result<()> {
    ensure!(!provider.put.0.is_empty(), "provider {name} has no `put` command");
    for command in &provider.put.0 {
        let output = exec(root, command, engine, Some(path), args)?;
        ensure_ok(name, "put", &output)?;
    }
    Ok(())
}

/// Renders `command` elements through `engine` and executes the command directly with no shell.
fn exec(root: &Path, command: &[String], engine: &Engine, path: Option<&str>, args: &[String]) -> Result<Output> {
    // Path rules hold templates. Arguments passed by template functions are already values.
    let rendered_args;
    let args = match path {
        Some(_) => {
            rendered_args = args.iter().map(|arg| engine.render(arg, path, None)).collect::<Result<Vec<_>>>()?;
            rendered_args.as_slice()
        }
        None => args,
    };
    let rendered: Vec<String> =
        command.iter().map(|part| engine.render(part, path, Some(args))).collect::<Result<Vec<_>>>()?;
    let (program, rest) = rendered.split_first().context("provider command is empty")?;
    Command::new(program).args(rest).current_dir(root).output().with_context(|| format!("cannot run {program}"))
}

fn ensure_ok(name: &str, step: &str, output: &Output) -> Result<()> {
    if output.status.success() {
        return Ok(());
    }
    // Report stderr only so a failing secret provider's partial stdout is never echoed into errors.
    let stderr = String::from_utf8_lossy(&output.stderr).trim().to_owned();
    if stderr.is_empty() {
        bail!("provider {name} ({step}) failed with {}", output.status);
    }
    bail!("provider {name} ({step}): {stderr}");
}

/// Renders a provider's auxiliary metadata file templates for one target path.
pub fn meta_files(provider: &Provider, engine: &Engine, path: &str) -> Result<Vec<String>> {
    provider.files.iter().map(|template| engine.render(template, Some(path), None)).collect()
}

/// Supply the same command functions to layers and maintenance operations.
pub fn with_providers(engine: Engine, root: &Path, providers: &std::collections::BTreeMap<String, Provider>) -> Engine {
    let providers = providers.clone();
    let stdout_names =
        providers.iter().filter(|(_, p)| p.output == ProviderOutput::Stdout).map(|(name, _)| name.clone()).collect();
    let root = root.to_owned();
    engine.with_providers(stdout_names, move |provider_name, args, arguments| {
        let provider = providers.get(provider_name).with_context(|| format!("unknown provider {provider_name:?}"))?;
        run_function(&root, provider_name, provider, arguments, args)
    })
}
