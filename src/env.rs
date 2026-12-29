use std::collections::BTreeMap;
use std::fmt::Write as _;
use std::io::{BufRead, BufReader, Read, Write};
use std::path::PathBuf;

use anyhow::{Context, Result, bail};
use clap::ValueEnum;
use serde_json::{Value, json};

use crate::cli::{Cli, ComposeAction};
use crate::config::{Flow, LayerName};
use crate::files::Content;
use crate::path::RelPath;
use crate::plan::{Entry, Generator, TemplateSource};
use crate::session::Session;
use crate::source::command;
use crate::sync::Via;
use crate::template::{self, Engine};

/// Output formats of `folay env`.
#[derive(Debug, Clone, Copy, Default, PartialEq, Eq, ValueEnum)]
pub enum EnvFormat {
    #[default]
    Sh,
    Fish,
    Pwsh,
    Dotenv,
    Json,
}

pub fn resolve(session: &Session) -> Result<BTreeMap<String, String>> {
    if session.config.config.env.is_empty() {
        return Ok(BTreeMap::new());
    }
    session.full_engine()?.values()
}

/// Formats resolved environment values for the chosen consumer. Keys are validated as identifiers by [`crate::config::EnvKey`].
pub fn format(values: &BTreeMap<String, String>, as_format: EnvFormat) -> Result<String> {
    let mut out = String::new();
    match as_format {
        EnvFormat::Sh => {
            for (k, v) in values {
                let _ = writeln!(out, "export {k}='{}'", v.replace('\'', "'\\''"));
            }
        }
        EnvFormat::Fish => {
            for (k, v) in values {
                let _ = writeln!(out, "set -gx {k} '{}';", v.replace('\\', "\\\\").replace('\'', "\\'"));
            }
        }
        EnvFormat::Pwsh => {
            for (k, v) in values {
                // PowerShell treats curly/typographic single quotes as string delimiters too.
                let escaped = v
                    .replace('\'', "''")
                    .replace('\u{2018}', "\u{2018}\u{2018}")
                    .replace('\u{2019}', "\u{2019}\u{2019}")
                    .replace('\u{201A}', "\u{201A}\u{201A}")
                    .replace('\u{201B}', "\u{201B}\u{201B}");
                let _ = writeln!(out, "$env:{k} = '{escaped}'");
            }
        }
        EnvFormat::Dotenv => return Ok(template::format_dotenv(values)),
        EnvFormat::Json => return Ok(serde_json::to_string_pretty(values)? + "\n"),
    }
    Ok(out)
}

/// Computes the bytes of a generated entry (`text`, `template`, or `stdout` provider) without writing to disk.
pub fn render_generated(session: &Session, path: &RelPath, generator: &Generator, engine: &Engine) -> Result<Content> {
    let bytes = match generator {
        Generator::Text(text) => engine.render(text, Some(path.as_str()), None)?.into_bytes(),
        Generator::Template(source) => {
            let raw = match source {
                TemplateSource::Own(layer) => {
                    session.version(layer, path)?.with_context(|| format!("layer {layer} has no {path}"))?
                }
                TemplateSource::File(file) => match session.shown(file)? {
                    Some(content) => content,
                    None => {
                        session.files.read(file)?.with_context(|| format!("template file {file} does not exist"))?
                    }
                },
            };
            let Content::File { bytes, executable, .. } = raw else {
                bail!("template for {path} is a link, not a file");
            };
            let text = String::from_utf8(bytes).with_context(|| format!("template for {path} is not UTF-8"))?;
            let rendered = engine.render(&text, Some(path.as_str()), None)?;
            return Ok(Content::File { bytes: rendered.into_bytes(), executable, private: true });
        }
        Generator::Provider { name, args, .. } => {
            let provider =
                session.config.config.provider.get(name).with_context(|| format!("unknown provider {name:?}"))?;
            command::run_stdout(&session.project.root, name, provider, engine, Some(path.as_str()), args)?
        }
    };
    Ok(Content::File { bytes, executable: false, private: true })
}

/// Reads the content of any path in the plan without placing it on disk (`folay get`).
pub fn get_path_bytes(session: &Session, path: &RelPath, layer: Option<&LayerName>) -> Result<Vec<u8>> {
    if let Some(layer) = layer {
        let opened = session.layer(layer)?;
        if let Some(problem) = &opened.problem {
            bail!("{layer}: {problem}");
        }
        // A checkout can contain ignored files that are not in the layer.
        let known = opened.files.contains(path) || session.state.edit(&opened.holder, path).is_some();
        let content = if known { session.version(layer, path)? } else { None };
        let content = content.with_context(|| format!("{layer} has no {path}"))?;
        return Ok(file_bytes(content));
    }
    read_path(session, path, || session.full_engine())
}

fn file_bytes(content: Content) -> Vec<u8> {
    match content {
        Content::File { bytes, .. } => bytes,
        Content::Link(target) => target.to_string_lossy().into_owned().into_bytes(),
    }
}

fn read_path(session: &Session, path: &RelPath, engine: impl FnOnce() -> Result<Engine>) -> Result<Vec<u8>> {
    let entry = session.plan.entries.get(path).with_context(|| format!("{path} is not part of the overlay"))?;
    match entry {
        Entry::Generated { generator, .. } if generator.is_path_provider() => {
            if path.join_to(&session.project.root).symlink_metadata().is_ok_and(|m| m.is_dir()) {
                bail!("{path} is a directory, not a file");
            }
            let content = session
                .files
                .read(path)?
                .with_context(|| format!("{path} has not been fetched yet; run `folay pull`"))?;
            let Content::File { bytes, .. } = content else {
                bail!("{path} is a link, not a file");
            };
            Ok(bytes)
        }
        Entry::Generated { generator, .. } => {
            let content =
                render_generated(session, path, generator, &engine()?).with_context(|| format!("in {path}"))?;
            let Content::File { bytes, .. } = content else {
                bail!("{path} did not produce a file");
            };
            Ok(bytes)
        }
        Entry::Linked { .. } | Entry::Separate { .. } => {
            let content = session.shown(path)?.with_context(|| format!("{path} is missing from its layer"))?;
            Ok(file_bytes(content))
        }
    }
}

/// Runs the Docker Compose provider protocol (`folay compose metadata|up|down`).
pub fn compose(cli: &Cli, action: &ComposeAction) -> Result<()> {
    match action {
        ComposeAction::Metadata => {
            let metadata = json!({
                "description": "Provide resolved folay environment variables to Compose services",
                "up": {
                    "parameters": [
                        {
                            "name": "raw",
                            "description": "Inject environment variable names without service prefix",
                            "required": false,
                            "type": "boolean"
                        },
                        {
                            "name": "pull",
                            "description": "Pull overlay layers before resolving environment variables",
                            "required": false,
                            "type": "boolean"
                        }
                    ]
                },
                "down": { "parameters": [] }
            });
            println!("{}", serde_json::to_string_pretty(&metadata)?);
            Ok(())
        }
        ComposeAction::Down { .. } => Ok(()),
        ComposeAction::Up { args } => {
            match parse_compose_up_args(args).and_then(|(raw, pull)| compose_up(cli, raw, pull)) {
                Ok(()) => Ok(()),
                Err(error) => {
                    println!("{}", json!({ "type": "error", "message": format!("{error:#}") }));
                    Err(error)
                }
            }
        }
    }
}

fn parse_compose_up_args(args: &[String]) -> Result<(bool, bool)> {
    let (mut raw, mut pull) = (false, false);
    let mut iter = args.iter().peekable();
    while let Some(arg) = iter.next() {
        if arg == "--" {
            break;
        }
        if arg == "--raw" {
            raw = take_optional_bool(&mut iter);
        } else if let Some(val) = arg.strip_prefix("--raw=") {
            raw = parse_compose_bool("--raw", val)?;
        } else if arg == "--pull" {
            pull = take_optional_bool(&mut iter);
        } else if let Some(val) = arg.strip_prefix("--pull=") {
            pull = parse_compose_bool("--pull", val)?;
        }
    }
    Ok((raw, pull))
}

fn take_optional_bool(iter: &mut std::iter::Peekable<std::slice::Iter<'_, String>>) -> bool {
    if let Some(&next) = iter.peek() {
        if next.eq_ignore_ascii_case("true") {
            iter.next();
            return true;
        }
        if next.eq_ignore_ascii_case("false") {
            iter.next();
            return false;
        }
    }
    true
}

fn parse_compose_bool(flag: &str, val: &str) -> Result<bool> {
    if val.eq_ignore_ascii_case("true") {
        Ok(true)
    } else if val.eq_ignore_ascii_case("false") {
        Ok(false)
    } else {
        bail!("invalid boolean value {val:?} for {flag}")
    }
}

fn compose_up(cli: &Cli, raw: bool, pull: bool) -> Result<()> {
    let msg_type = if raw { "rawsetenv" } else { "setenv" };
    if let Ok(supported) = std::env::var("COMPOSE_PROVIDER_MESSAGES")
        && !supported.split(',').any(|m| m.trim() == msg_type)
    {
        bail!("this Docker Compose version does not advertise `{msg_type}` support");
    }
    let mut session = Session::open(cli)?;
    session.quiet = true;
    if pull {
        let chosen = session.select(&[], &Via::All, Flow::Pull)?;
        session.pull(&chosen, true, crate::source::PullMode::Manual)?;
        session.settle()?;
        let troubles = session.troubles();
        if !troubles.is_empty() {
            bail!("{}", troubles.join("\n"));
        }
    }
    let values = resolve(&session)?;
    for (key, value) in values {
        println!("{}", json!({ "type": msg_type, "message": format!("{key}={value}") }));
    }
    Ok(())
}

const MAX_FRAME_BYTES: usize = 1_048_576;

/// Runs the `SecretSpec` `secretspec.provider/1` NDJSON JSON-RPC 2.0 protocol on stdin/stdout.
pub fn secretspec(cli: &Cli) -> Result<()> {
    let stdin = std::io::stdin();
    let mut stdout = std::io::stdout();
    let mut reader = BufReader::new(stdin.lock());
    let mut state: Option<SecretSpecState> = None;
    let mut max_frame = MAX_FRAME_BYTES;

    loop {
        let Some(frame) = read_bounded_frame(&mut reader, max_frame)? else { break };
        if frame.len() > max_frame {
            write_rpc(&mut stdout, &rpc_error(None, -32009, "message_too_large", "frame exceeds limit"), max_frame)?;
            continue;
        }
        let Ok(trimmed) = std::str::from_utf8(&frame) else {
            write_rpc(&mut stdout, &rpc_error(None, -32700, "parse_error", "frame is not UTF-8"), max_frame)?;
            continue;
        };
        if trimmed.is_empty() {
            write_rpc(&mut stdout, &rpc_error(None, -32700, "parse_error", "empty frame"), max_frame)?;
            continue;
        }
        let Ok(msg) = serde_json::from_str::<Value>(trimmed) else {
            write_rpc(&mut stdout, &rpc_error(None, -32700, "parse_error", "invalid JSON"), max_frame)?;
            continue;
        };
        let id = msg.get("id").cloned();
        if msg.get("jsonrpc").and_then(Value::as_str) != Some("2.0") {
            write_rpc(
                &mut stdout,
                &rpc_error(id.as_ref(), -32600, "invalid_request", "jsonrpc must be \"2.0\""),
                max_frame,
            )?;
            continue;
        }
        let Some(method) = msg.get("method").and_then(Value::as_str) else {
            write_rpc(&mut stdout, &rpc_error(id.as_ref(), -32600, "invalid_request", "missing method"), max_frame)?;
            continue;
        };
        let params = msg.get("params").cloned().unwrap_or_else(|| json!({}));

        if id.is_none() {
            continue;
        }
        let response = match method {
            "rpc.initialize" => {
                if state.is_some() {
                    Err((-32600, "invalid_request", "session is already initialized".to_owned()))
                } else {
                    handle_ss_init(cli, &params, &mut state, &mut max_frame)
                }
            }
            "rpc.shutdown" => {
                write_rpc(&mut stdout, &rpc_ok(id.as_ref(), &json!({})), max_frame)?;
                break;
            }
            "rpc.cancel" => Ok(json!({})),
            _ => match state.as_ref() {
                None => Err((-32600, "invalid_request", "session is not initialized".to_owned())),
                Some(ss) => handle_ss_method(ss, method, &params),
            },
        };
        let out = match response {
            Ok(result) => rpc_ok(id.as_ref(), &result),
            Err((code, kind, message)) => rpc_error(id.as_ref(), code, kind, &message),
        };
        write_rpc(&mut stdout, &out, max_frame)?;
    }
    Ok(())
}

/// Reads one LF-delimited frame bounded to `limit + 1` bytes so oversized input cannot exhaust memory.
fn read_bounded_frame(reader: &mut impl BufRead, limit: usize) -> Result<Option<Vec<u8>>> {
    let mut buf = Vec::new();
    let n = reader.take((limit + 2) as u64).read_until(b'\n', &mut buf)?;
    if n == 0 {
        return Ok(None);
    }
    if buf.last() == Some(&b'\n') {
        buf.pop();
        if buf.last() == Some(&b'\r') {
            buf.pop();
        }
    } else if buf.len() > limit {
        // Drain the rest of the oversized line without buffering it.
        let mut discard = Vec::new();
        loop {
            discard.clear();
            let got = reader.take(8192).read_until(b'\n', &mut discard)?;
            if got == 0 || discard.last() == Some(&b'\n') {
                break;
            }
        }
    }
    Ok(Some(buf))
}

struct SecretSpecState {
    folder: PathBuf,
    set: Vec<String>,
}

impl SecretSpecState {
    /// Opens the project on dry-run copies so read-only RPCs never mutate `.git/folay` or `.git/info`.
    fn open_session(&self) -> Result<Session> {
        let mut session =
            Session::open_at(std::sync::Arc::new(crate::git::Git::find()?), &self.folder, &self.set, true)?;
        session.quiet = true;
        Ok(session)
    }
}

type RpcResult = std::result::Result<Value, (i32, &'static str, String)>;

fn op_err(error: &anyhow::Error) -> (i32, &'static str, String) {
    (-32008, "operation_failed", format!("{error:#}"))
}

fn lookup_in_session(session: &Session, engine: &Engine, key: &str) -> Result<Option<String>> {
    if let Some(value) = engine.value(key)? {
        return Ok(Some(value));
    }
    if let Ok(rel) = RelPath::parse(key)
        && session.plan.entries.contains_key(&rel)
    {
        let bytes = read_path(session, &rel, || Ok(engine.clone()))?;
        let text = String::from_utf8(bytes).with_context(|| format!("{key} is not UTF-8"))?;
        return Ok(Some(text));
    }
    Ok(None)
}

fn handle_ss_init(cli: &Cli, params: &Value, state: &mut Option<SecretSpecState>, max_frame: &mut usize) -> RpcResult {
    let protocol = params.get("protocol").and_then(Value::as_str).unwrap_or_default();
    if protocol != "secretspec.provider" {
        return Err((-32602, "invalid_params", format!("unsupported protocol {protocol:?}")));
    }
    let versions = params.get("versions").and_then(Value::as_array);
    if !versions.is_some_and(|v| v.iter().any(|n| n.as_u64() == Some(1))) {
        return Err((-32000, "unsupported_version", "only version 1 is supported".to_owned()));
    }
    let base_dir = params
        .pointer("/application/context/base_dir")
        .and_then(Value::as_str)
        .filter(|s| !s.is_empty())
        .map_or_else(|| cli.folder.clone(), PathBuf::from);
    let uri = params.pointer("/application/uri").and_then(Value::as_str).unwrap_or("folay://").to_owned();
    let negotiated_frame = params
        .pointer("/limits/max_frame_bytes")
        .and_then(Value::as_u64)
        .and_then(|n| usize::try_from(n).ok())
        .map_or(MAX_FRAME_BYTES, |n| n.clamp(4096, MAX_FRAME_BYTES));
    let max_in_flight = params.pointer("/limits/max_in_flight").and_then(Value::as_u64).map_or(1, |n| n.min(1));

    let ss = SecretSpecState { folder: base_dir, set: cli.set.clone() };
    let session = ss.open_session().map_err(|e| op_err(&e))?;
    let storage_id = format!("folay:{}", session.project.root.display());
    *max_frame = negotiated_frame;
    *state = Some(ss);

    Ok(json!({
        "protocol": "secretspec.provider",
        "version": 1,
        "server": { "name": "folay", "version": env!("CARGO_PKG_VERSION") },
        "methods": [
            "provider.resolve_address",
            "provider.get",
            "provider.get_many",
            "provider.exists",
            "provider.reflect"
        ],
        "capabilities": {},
        "limits": {
            "max_frame_bytes": negotiated_frame,
            "max_in_flight": max_in_flight
        },
        "application": {
            "provider": {
                "name": "folay",
                "display_uri": uri,
                "supported_coordinates": [],
                "generated_value_persistence": "ephemeral",
                "prompted_value_persistence": "ephemeral",
                "storage_identity": storage_id,
                "entry_container_identity": storage_id,
                "physical_store_path": null
            }
        }
    }))
}

fn handle_ss_method(ss: &SecretSpecState, method: &str, params: &Value) -> RpcResult {
    match method {
        "provider.resolve_address" => {
            let item = ss_address_key(params.get("address"))?;
            Ok(json!({ "coordinates": { "item": item } }))
        }
        "provider.get" => {
            let key = ss_address_key(params.get("address"))?;
            let session = ss.open_session().map_err(|e| op_err(&e))?;
            let engine = session.build_engine(true).map_err(|e| op_err(&e))?;
            match lookup_in_session(&session, &engine, &key).map_err(|e| op_err(&e))? {
                Some(value) => Ok(json!({ "status": "found", "value": value, "expires_at_unix_ms": null })),
                None => Ok(json!({ "status": "missing" })),
            }
        }
        "provider.get_many" => {
            let requests = params
                .get("requests")
                .and_then(Value::as_array)
                .ok_or_else(|| (-32602, "invalid_params", "missing requests array".to_owned()))?;
            let session = ss.open_session().map_err(|e| op_err(&e))?;
            let engine = session.build_engine(true).map_err(|e| op_err(&e))?;
            let mut results = Vec::with_capacity(requests.len());
            for req in requests {
                let name = req
                    .get("name")
                    .and_then(Value::as_str)
                    .ok_or_else(|| (-32602, "invalid_params", "missing request name".to_owned()))?;
                let key = ss_address_key(req.get("address"))?;
                match lookup_in_session(&session, &engine, &key).map_err(|e| op_err(&e))? {
                    Some(value) => {
                        results.push(
                            json!({ "name": name, "status": "found", "value": value, "expires_at_unix_ms": null }),
                        );
                    }
                    None => results.push(json!({ "name": name, "status": "missing" })),
                }
            }
            Ok(json!({ "results": results }))
        }
        "provider.exists" => {
            let key = ss_address_key(params.get("address"))?;
            let session = ss.open_session().map_err(|e| op_err(&e))?;
            let exists = session.config.config.env.keys().any(|k| k.as_str() == key)
                || RelPath::parse(&key).is_ok_and(|rel| session.plan.entries.contains_key(&rel));
            Ok(json!({ "exists": exists }))
        }
        "provider.reflect" => {
            let session = ss.open_session().map_err(|e| op_err(&e))?;
            let mut declarations = serde_json::Map::new();
            for key in session.config.config.env.keys() {
                declarations.insert(
                    key.as_str().to_owned(),
                    json!({
                        "description": format!("folay env.{key}"),
                        "required": false,
                        "ref": { "item": key.as_str() }
                    }),
                );
            }
            for path in session.plan.entries.keys() {
                declarations.entry(path.as_str().to_owned()).or_insert_with(|| {
                    json!({
                        "description": format!("folay file {path}"),
                        "required": false,
                        "ref": { "item": path.as_str() }
                    })
                });
            }
            Ok(json!({ "schema_version": 1, "declarations": declarations }))
        }
        _ => Err((-32601, "method_not_found", format!("unknown method {method:?}"))),
    }
}

fn ss_address_key(address: Option<&Value>) -> std::result::Result<String, (i32, &'static str, String)> {
    let address = address.ok_or_else(|| (-32602, "invalid_params", "missing address".to_owned()))?;
    match address.get("kind").and_then(Value::as_str) {
        Some("convention") => address
            .get("key")
            .and_then(Value::as_str)
            .map(str::to_owned)
            .ok_or_else(|| (-32602, "invalid_params", "missing address.key".to_owned())),
        Some("native") => address
            .pointer("/coordinates/item")
            .and_then(Value::as_str)
            .map(str::to_owned)
            .ok_or_else(|| (-32602, "invalid_params", "missing address.coordinates.item".to_owned())),
        _ => Err((-32602, "invalid_params", "invalid address kind".to_owned())),
    }
}

fn rpc_ok(id: Option<&Value>, result: &Value) -> Value {
    json!({ "jsonrpc": "2.0", "id": id, "result": result })
}

fn rpc_error(id: Option<&Value>, code: i32, kind: &str, message: &str) -> Value {
    let truncated: String = message.chars().take(240).collect();
    json!({
        "jsonrpc": "2.0",
        "id": id,
        "error": {
            "code": code,
            "message": truncated,
            "data": { "kind": kind, "retryable": false }
        }
    })
}

fn write_rpc(stdout: &mut std::io::Stdout, value: &Value, max_frame: usize) -> Result<()> {
    let serialized = serde_json::to_string(value)?;
    if serialized.len() > max_frame {
        let id = value.get("id");
        let err = rpc_error(id, -32009, "message_too_large", "response exceeds frame limit");
        writeln!(stdout, "{}", serde_json::to_string(&err)?)?;
    } else {
        writeln!(stdout, "{serialized}")?;
    }
    stdout.flush()?;
    Ok(())
}
