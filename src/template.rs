use std::collections::BTreeMap;
use std::sync::{Arc, Mutex, PoisonError};

use anyhow::{Context, Result, bail};
use minijinja::syntax::SyntaxConfig;
use minijinja::{Environment, Error, ErrorKind, UndefinedBehavior, Value};

use crate::config::EnvKey;

fn new_env() -> Environment<'static> {
    let mut env = Environment::new();
    // Template source and render context can both contain private values.
    env.set_debug(false);
    env.set_undefined_behavior(UndefinedBehavior::Strict);
    if let Ok(syntax) = SyntaxConfig::builder().keep_trailing_newline(true).build() {
        env.set_syntax(syntax);
    }
    env
}

/// Let `MiniJinja` request dependencies as it evaluates the template. This includes
/// computed subscripts, provider arguments and only the branches actually taken.
#[derive(Default)]
struct Variables {
    pending: BTreeMap<String, String>,
    values: BTreeMap<String, String>,
    current: Option<String>,
    needed: Option<String>,
}

impl Variables {
    fn lookup(&mut self, key: &str) -> Option<Value> {
        if self.pending.contains_key(key) {
            self.needed = Some(key.to_owned());
            // An unresolved key must stop evaluation even inside a `default` filter.
            return Some(Error::from(ErrorKind::UndefinedError).into());
        }
        self.values.get(key).map(Value::from)
    }

    fn keys(&self) -> Vec<Value> {
        // A value such as `{{ env | dotenv }}` summarizes the other entries.
        let mut keys: Vec<_> =
            self.values.keys().chain(self.pending.keys()).filter(|k| self.current.as_ref() != Some(*k)).collect();
        keys.sort_unstable();
        keys.into_iter().map(Value::from).collect()
    }
}

/// Reads a UTF-8 file from a named layer.
pub type LayerReader = dyn Fn(&str, &str) -> Result<String> + Send + Sync;

#[derive(Clone)]
pub struct Engine {
    environment: Environment<'static>,
    context: BTreeMap<String, Value>,
    variables: Option<Arc<Mutex<Variables>>>,
}

impl Engine {
    pub fn new(names: &BTreeMap<&str, String>, raw: &BTreeMap<EnvKey, String>) -> Self {
        let mut environment = new_env();
        environment.add_filter("dotenv", dotenv_filter);
        let pending = raw.iter().map(|(key, text)| (key.as_str().to_owned(), text.clone())).collect();
        let vars = Arc::new(Mutex::new(Variables { pending, ..Variables::default() }));
        let env = Value::make_object_map(
            vars.clone(),
            |vars| Box::new(vars.lock().unwrap_or_else(PoisonError::into_inner).keys().into_iter()),
            |vars, key| vars.lock().unwrap_or_else(PoisonError::into_inner).lookup(key.as_str()?),
        );
        let mut context: BTreeMap<String, Value> =
            names.iter().map(|(k, v)| ((*k).to_owned(), Value::from(v.as_str()))).collect();
        context.insert("env".to_owned(), env);
        Self { environment, context, variables: Some(vars) }
    }

    pub fn with_layer_reader(mut self, reader: Arc<LayerReader>) -> Self {
        self.environment.add_function("layer", move |name: String, file: String| {
            reader(&name, &file).map_err(|err| Error::new(ErrorKind::InvalidOperation, format!("{err:#}")))
        });
        self
    }

    pub fn with_providers(
        mut self,
        names: Vec<String>,
        run: impl Fn(&str, &[String], &Self) -> Result<String> + Send + Sync + 'static,
    ) -> Self {
        // The outer render resolves dependencies in provider arguments before the command runs.
        let arguments = Arc::new(Self { variables: None, ..self.clone() });
        let run = Arc::new(run);
        for name in names {
            let run = run.clone();
            let arguments = arguments.clone();
            let cache = Mutex::new(BTreeMap::<Vec<String>, String>::new());
            self.environment.add_function(name.clone(), move |args: &[Value]| -> Result<String, Error> {
                let args: Vec<String> = args.iter().map(Value::to_string).collect();
                if let Some(hit) = cache.lock().unwrap_or_else(PoisonError::into_inner).get(&args) {
                    return Ok(hit.clone());
                }
                let out = run(&name, &args, &arguments)
                    .map_err(|err| Error::new(ErrorKind::InvalidOperation, format!("{err:#}")))?;
                cache.lock().unwrap_or_else(PoisonError::into_inner).insert(args, out.clone());
                Ok(out)
            });
        }
        self
    }

    /// Only an environment export needs every key. Other templates resolve on demand.
    pub fn values(&self) -> Result<BTreeMap<String, String>> {
        let vars = self.variables.as_ref().context("no environment to export")?;
        loop {
            let state = vars.lock().unwrap_or_else(PoisonError::into_inner);
            let Some(key) = state.pending.keys().next().cloned() else { return Ok(state.values.clone()) };
            drop(state);
            self.resolve(vars, key)?;
        }
    }

    pub fn value(&self, key: &str) -> Result<Option<String>> {
        let vars = self.variables.as_ref().context("no environment to query")?;
        if vars.lock().unwrap_or_else(PoisonError::into_inner).pending.contains_key(key) {
            self.resolve(vars, key.to_owned())?;
        }
        Ok(vars.lock().unwrap_or_else(PoisonError::into_inner).values.get(key).cloned())
    }

    fn resolve(&self, vars: &Mutex<Variables>, first: String) -> Result<()> {
        let mut stack = vec![first];
        while let Some(key) = stack.last().cloned() {
            let mut state = vars.lock().unwrap_or_else(PoisonError::into_inner);
            let expr = state.pending.get(&key).context("missing expression in [env]")?.clone();
            state.current = Some(key.clone());
            drop(state);
            let value = self.render_once(&expr, None, None);
            let mut state = vars.lock().unwrap_or_else(PoisonError::into_inner);
            state.current = None;
            if let Some(dep) = state.needed.take() {
                if let Some(start) = stack.iter().position(|item| *item == dep) {
                    let chain = stack.get(start..).unwrap_or_default().join(" -> ");
                    bail!("circular dependency in [env]: {chain} -> {dep}");
                }
                stack.push(dep);
            } else {
                let value = value.with_context(|| format!("in env.{key}"))?;
                stack.pop();
                state.pending.remove(&key);
                state.values.insert(key, value);
            }
        }
        Ok(())
    }

    pub fn render(&self, text: &str, path: Option<&str>, args: Option<&[String]>) -> Result<String> {
        loop {
            let value = self.render_once(text, path, args);
            let Some(vars) = &self.variables else { return value };
            let needed = vars.lock().unwrap_or_else(PoisonError::into_inner).needed.take();
            let Some(key) = needed else { return value };
            self.resolve(vars, key)?;
        }
    }

    fn render_once(&self, text: &str, path: Option<&str>, args: Option<&[String]>) -> Result<String> {
        if !text.contains('{') {
            return Ok(text.to_owned());
        }
        let mut ctx = self.context.clone();
        if let Some(path) = path {
            ctx.insert("path".to_owned(), Value::from(path));
        }
        if let Some(args) = args {
            ctx.insert("args".to_owned(), Value::from(args.to_vec()));
        }
        self.environment.render_str(text, Value::from(ctx)).context("cannot render template")
    }
}

/// Formats a mapping of environment variables as `.env` lines, sorted by key.
pub fn format_dotenv(map: &BTreeMap<String, String>) -> String {
    let mut out = String::new();
    for (key, value) in map {
        out.push_str(key);
        out.push('=');
        out.push_str(&quote_dotenv(value));
        out.push('\n');
    }
    out
}

fn dotenv_filter(value: &Value) -> std::result::Result<String, Error> {
    let mut map = BTreeMap::new();
    let iter = value.try_iter().map_err(|_| Error::new(ErrorKind::InvalidOperation, "dotenv expects a map"))?;
    for key in iter {
        let val = value.get_item(&key)?;
        map.insert(key.to_string(), val.to_string());
    }
    Ok(format_dotenv(&map))
}

fn quote_dotenv(value: &str) -> String {
    let plain = !value.is_empty()
        && value.bytes().all(|b| b.is_ascii_alphanumeric() || matches!(b, b'_' | b'-' | b'.' | b'/' | b':'));
    if plain {
        return value.to_owned();
    }
    // Single quotes avoid `$VAR` and backslash misparsing in dotenv readers such as Node's when no `'` or newline exists.
    if !value.contains(['\'', '\n', '\r']) {
        return format!("'{value}'");
    }
    let mut quoted = String::with_capacity(value.len() + 2);
    quoted.push('"');
    for ch in value.chars() {
        match ch {
            '\\' => quoted.push_str("\\\\"),
            '"' => quoted.push_str("\\\""),
            '\n' => quoted.push_str("\\n"),
            '\r' => quoted.push_str("\\r"),
            '$' => quoted.push_str("\\$"),
            c => quoted.push(c),
        }
    }
    quoted.push('"');
    quoted
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn names_are_filled_in_and_unknown_ones_are_errors() {
        let names = BTreeMap::from([("owner", "me".to_owned()), ("project", "app".to_owned())]);
        let engine = Engine::new(&names, &BTreeMap::new());
        assert_eq!(engine.render("{{ owner }}/{{ project }}", None, None).unwrap(), "me/app");
        assert!(engine.render("{{ host }}", None, None).is_err());
    }

    #[test]
    fn dotenv_quotes_special_values() {
        let map = BTreeMap::from([
            ("A".to_owned(), "plain".to_owned()),
            ("B".to_owned(), "two words".to_owned()),
            ("C".to_owned(), "line1\nline2".to_owned()),
            ("D".to_owned(), "$secret\\x".to_owned()),
        ]);
        assert_eq!(format_dotenv(&map), "A=plain\nB='two words'\nC=\"line1\\nline2\"\nD='$secret\\x'\n");
    }
}
