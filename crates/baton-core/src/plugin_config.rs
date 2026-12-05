//! The plug-in slots of the user config. They are read by their own loader and never by `UserConfig`,
//! so a typo in one cannot stop capture, and the repo config has no type that could hold one: nothing
//! that arrives with `git clone` can name a command.

use crate::error::{Error, IoContext, Result};
use crate::plugin::CommandSpec;
use crate::rules::{RuleConfig, RuleSet};
use crate::schema::Class;
use serde::Deserialize;
use std::collections::BTreeMap;
use std::path::{Component, Path, PathBuf};
use std::time::Duration;

const CLASSIFY_TIMEOUT: Duration = Duration::from_secs(10);
const DECIDE_TIMEOUT: Duration = Duration::from_secs(30);
const NOTIFY_TIMEOUT: Duration = Duration::from_secs(5);
const LENS_TIMEOUT: Duration = Duration::from_secs(5);
const ADAPTER_TIMEOUT: Duration = Duration::from_secs(2);
const LONGEST_TIMEOUT: Duration = Duration::from_secs(600);

/// `"500ms"`, `"10s"` or `"2m"`. A bare number is refused, since it could mean seconds or milliseconds.
pub fn parse_duration(text: &str) -> Result<Duration> {
    let bad = || {
        Error::invalid(
            "timeout",
            format!("{text:?} is not a duration like \"500ms\", \"10s\" or \"2m\""),
        )
    };
    let split = text.find(|c: char| !c.is_ascii_digit()).ok_or_else(bad)?;
    let (digits, unit) = text.split_at(split);
    let n: u64 = digits.parse().map_err(|_| bad())?;
    let duration = match unit {
        "ms" => Duration::from_millis(n),
        "s" => Duration::from_secs(n),
        "m" => Duration::from_secs(n.saturating_mul(60)),
        _ => return Err(bad()),
    };
    if duration.is_zero() || duration > LONGEST_TIMEOUT {
        return Err(Error::invalid(
            "timeout",
            format!("{text:?} is not between 1ms and 10m"),
        ));
    }
    Ok(duration)
}

fn timeout_or(text: Option<&str>, default: Duration) -> Result<Duration> {
    Ok(text.map(parse_duration).transpose()?.unwrap_or(default))
}

const DEFAULT_POCKET_BIN: &str = "pocket-box";

#[derive(Clone, Copy, Debug, PartialEq, Eq, Deserialize)]
#[serde(rename_all = "lowercase")]
pub enum SandboxKind {
    Pocket,
}

struct PocketPlugin {
    sandbox: Option<SandboxKind>,
    script: Option<PathBuf>,
    pocket_bin: Option<String>,
    allow_urls: Vec<String>,
    header_env: Vec<String>,
    ca_cert: Option<PathBuf>,
    allow_classical_tls: bool,
    max_fuel: Option<u64>,
}

fn is_env_name(name: &str) -> bool {
    let mut chars = name.chars();
    chars
        .next()
        .is_some_and(|c| c.is_ascii_alphabetic() || c == '_')
        && chars.all(|c| c.is_ascii_alphanumeric() || c == '_')
}

fn is_header_name(name: &str) -> bool {
    !name.is_empty()
        && name
            .chars()
            .all(|c| c.is_ascii_alphanumeric() || c == '-' || c == '_')
}

fn prefix_covers(allowed: &str, prefix: &str) -> bool {
    let base = allowed.trim_end_matches('/');
    prefix == base
        || prefix
            .strip_prefix(base)
            .is_some_and(|rest| rest.starts_with('/'))
}

fn check_header_env(entry: &str, allow_urls: &[String]) -> Result<()> {
    let bad = |why: &str| Error::invalid("header_env", format!("{entry:?}: {why}"));
    let (prefix, rest) = entry
        .split_once('=')
        .ok_or_else(|| bad("expected <url-prefix>=<header-name>:<ENV_VAR>"))?;
    let (header, env) = rest
        .split_once(':')
        .ok_or_else(|| bad("expected <url-prefix>=<header-name>:<ENV_VAR>"))?;
    if !is_env_name(env) {
        return Err(bad(
            "the part after `:` is not an environment variable name",
        ));
    }
    if !is_header_name(header) {
        return Err(bad(
            "the header name is empty or has a character a header cannot",
        ));
    }
    if !allow_urls
        .iter()
        .any(|allowed| prefix_covers(allowed, prefix))
    {
        return Err(bad("the url prefix is not under any `allow_urls` entry"));
    }
    Ok(())
}

fn absolute(what: &'static str, path: &Path) -> Result<String> {
    if !path.is_absolute() {
        return Err(Error::invalid(
            what,
            format!("{} must be an absolute path", path.display()),
        ));
    }
    path.to_str()
        .map(str::to_owned)
        .ok_or_else(|| Error::invalid(what, "is not valid UTF-8"))
}

impl PocketPlugin {
    fn is_sandboxed(&self) -> bool {
        self.sandbox.is_some()
    }

    fn check_unused(&self) -> Result<()> {
        let set = self.script.is_some()
            || self.pocket_bin.is_some()
            || !self.allow_urls.is_empty()
            || !self.header_env.is_empty()
            || self.ca_cert.is_some()
            || self.allow_classical_tls
            || self.max_fuel.is_some();
        if set {
            return Err(Error::invalid(
                "sandbox",
                "script, pocket_bin, allow_urls, header_env, ca_cert, allow_classical_tls and max_fuel need `sandbox = \"pocket\"`",
            ));
        }
        Ok(())
    }

    fn spec(self, timeout: Duration) -> Result<CommandSpec> {
        let Some(SandboxKind::Pocket) = self.sandbox else {
            return Err(Error::invalid("sandbox", "is not set"));
        };
        let script = self
            .script
            .ok_or_else(|| Error::invalid("sandbox", "\"pocket\" needs a `script`"))?;
        for url in &self.allow_urls {
            if !url.starts_with("https://") {
                return Err(Error::invalid(
                    "allow_urls",
                    format!("{url:?} is not an https:// prefix"),
                ));
            }
        }
        for entry in &self.header_env {
            check_header_env(entry, &self.allow_urls)?;
        }
        if self.max_fuel == Some(0) {
            return Err(Error::invalid("max_fuel", "must be positive"));
        }
        let mut command = vec![
            self.pocket_bin
                .unwrap_or_else(|| DEFAULT_POCKET_BIN.to_owned()),
            "plugin".to_owned(),
            "--script".to_owned(),
            absolute("script", &script)?,
        ];
        for url in self.allow_urls {
            command.extend(["--allow-url".to_owned(), url]);
        }
        for entry in self.header_env {
            command.extend(["--header-env".to_owned(), entry]);
        }
        if let Some(ca) = &self.ca_cert {
            command.extend(["--ca-cert".to_owned(), absolute("ca_cert", ca)?]);
        }
        if self.allow_classical_tls {
            command.push("--allow-classical-tls".to_owned());
        }
        if let Some(fuel) = self.max_fuel {
            command.extend(["--max-fuel".to_owned(), fuel.to_string()]);
        }
        CommandSpec::new(command, timeout).map(|spec| CommandSpec {
            command: [
                spec.command,
                vec!["--timeout-ms".to_owned(), spec.timeout_ms.to_string()],
            ]
            .concat(),
            ..spec
        })
    }
}

fn command_spec(
    command: Option<Vec<String>>,
    pocket: PocketPlugin,
    timeout: Duration,
) -> Result<CommandSpec> {
    match (command, pocket.is_sandboxed()) {
        (Some(_), true) => Err(Error::invalid(
            "sandbox",
            "\"pocket\" runs a `script`, so `command` would never apply",
        )),
        (command, false) => {
            pocket.check_unused()?;
            CommandSpec::new(command.unwrap_or_default(), timeout)
        }
        (None, true) => pocket.spec(timeout),
    }
}

macro_rules! slot {
    ($(#[$meta:meta])* struct $name:ident { $($(#[$fmeta:meta])* $field:ident: $ty:ty,)* }) => {
        $(#[$meta])*
        #[derive(Debug, Default, Deserialize)]
        #[serde(deny_unknown_fields)]
        struct $name {
            command: Option<Vec<String>>,
            timeout: Option<String>,
            sandbox: Option<SandboxKind>,
            script: Option<PathBuf>,
            pocket_bin: Option<String>,
            #[serde(default)]
            allow_urls: Vec<String>,
            #[serde(default)]
            header_env: Vec<String>,
            ca_cert: Option<PathBuf>,
            #[serde(default)]
            allow_classical_tls: bool,
            max_fuel: Option<u64>,
            $($(#[$fmeta])* $field: $ty,)*
        }

        impl $name {
            fn pocket(&mut self) -> PocketPlugin {
                PocketPlugin {
                    sandbox: self.sandbox.take(),
                    script: self.script.take(),
                    pocket_bin: self.pocket_bin.take(),
                    allow_urls: std::mem::take(&mut self.allow_urls),
                    header_env: std::mem::take(&mut self.header_env),
                    ca_cert: self.ca_cert.take(),
                    allow_classical_tls: self.allow_classical_tls,
                    max_fuel: self.max_fuel.take(),
                }
            }

            fn build(&mut self, default: Duration) -> Result<CommandSpec> {
                let timeout = timeout_or(self.timeout.as_deref(), default)?;
                command_spec(self.command.take(), self.pocket(), timeout)
            }
        }
    };
}

slot! { struct RawCommand {} }

slot! {
    struct RawClassify {
        mode: Option<Mode>,
        defaults: Option<bool>,
        #[serde(default)]
        rule: Vec<RuleConfig>,
    }
}

slot! {
    struct RawNotify {
        on: Vec<Class>,
    }
}

slot! {
    struct RawLens {
        file: Option<String>,
    }
}

#[derive(Debug, Default, Deserialize)]
struct RawPlugins {
    classify: Option<RawClassify>,
    decide: Option<RawCommand>,
    #[serde(default)]
    notify: Vec<RawNotify>,
    lens: Option<RawLens>,
    #[serde(default)]
    agents: BTreeMap<String, RawCommand>,
}
/// Whether verdicts are made, and whether notifiers run on them.
#[derive(Clone, Copy, Debug, Default, PartialEq, Eq, Deserialize)]
#[serde(rename_all = "lowercase")]
pub enum Mode {
    /// No classification at all.
    Off,
    /// Verdicts are stored; no notifier runs.
    #[default]
    Shadow,
    Live,
}

pub enum Classifier {
    Rules(RuleSet),
    Command(CommandSpec),
}

pub struct Notify {
    pub on: Vec<Class>,
    pub command: CommandSpec,
}

pub enum Lens {
    /// Relative to the repository root, and never above it.
    File(PathBuf),
    Command(CommandSpec),
}

pub struct Plugins {
    pub mode: Mode,
    pub classifier: Classifier,
    pub decide: Option<CommandSpec>,
    pub notify: Vec<Notify>,
    pub lens: Option<Lens>,
    pub agents: BTreeMap<String, CommandSpec>,
}

impl Default for Plugins {
    fn default() -> Self {
        Self {
            mode: Mode::Shadow,
            classifier: Classifier::Rules(RuleSet::defaults()),
            decide: None,
            notify: Vec::new(),
            lens: None,
            agents: BTreeMap::new(),
        }
    }
}

fn lens_file(raw: &str) -> Result<PathBuf> {
    let path = PathBuf::from(raw);
    let climbs = path
        .components()
        .any(|c| !matches!(c, Component::Normal(_) | Component::CurDir));
    if raw.is_empty() || climbs {
        return Err(Error::invalid(
            "lens file",
            format!("{raw:?} must be a path inside the repository"),
        ));
    }
    Ok(path)
}

impl Plugins {
    /// The plug-in slots of the user config file at `path`. A file that is absent means the defaults.
    pub fn load(path: &Path) -> Result<Self> {
        let text = match std::fs::read_to_string(path) {
            Ok(text) => text,
            Err(e) if e.kind() == std::io::ErrorKind::NotFound => return Ok(Self::default()),
            Err(e) => return Err(e).ctx(|| format!("reading {}", path.display())),
        };
        Self::parse(&text).map_err(|e| Error::Config {
            path: path.to_owned(),
            reason: e.to_string(),
        })
    }

    pub fn parse(text: &str) -> Result<Self> {
        let raw: RawPlugins = toml::from_str(text).map_err(|e| Error::invalid("plug-ins", e))?;
        let mut plugins = Self::default();

        if let Some(mut classify) = raw.classify {
            plugins.mode = classify.mode.unwrap_or_default();
            let runs_command = classify.command.is_some() || classify.sandbox.is_some();
            plugins.classifier = match runs_command {
                true => {
                    if !classify.rule.is_empty() || classify.defaults.is_some() {
                        return Err(Error::invalid(
                            "classify",
                            "names a command, so rule and defaults would never apply",
                        ));
                    }
                    Classifier::Command(classify.build(CLASSIFY_TIMEOUT)?)
                }
                false => {
                    classify.pocket().check_unused()?;
                    let base = if classify.defaults.unwrap_or(true) {
                        RuleSet::defaults()
                    } else {
                        RuleSet::empty()
                    };
                    Classifier::Rules(base.with(&classify.rule)?)
                }
            };
        }
        plugins.decide = raw
            .decide
            .map(|mut c| c.build(DECIDE_TIMEOUT))
            .transpose()?;
        for mut notify in raw.notify {
            if notify.on.is_empty() {
                return Err(Error::invalid("notify", "`on` names no class"));
            }
            plugins.notify.push(Notify {
                on: std::mem::take(&mut notify.on),
                command: notify.build(NOTIFY_TIMEOUT)?,
            });
        }
        plugins.lens = match raw.lens {
            None => None,
            Some(mut lens) => {
                let runs_command = lens.command.is_some() || lens.sandbox.is_some();
                match (lens.file.take(), runs_command) {
                    (Some(file), false) if lens.timeout.is_none() => {
                        lens.pocket().check_unused()?;
                        Some(Lens::File(lens_file(&file)?))
                    }
                    (None, true) => Some(Lens::Command(lens.build(LENS_TIMEOUT)?)),
                    _ => {
                        return Err(Error::invalid(
                            "lens",
                            "needs exactly one of `file` and `command` or a `sandbox` (and `timeout` only with a command)",
                        ));
                    }
                }
            }
        };
        for (name, mut command) in raw.agents {
            plugins.agents.insert(name, command.build(ADAPTER_TIMEOUT)?);
        }
        Ok(plugins)
    }
}
