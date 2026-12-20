//! Provider configuration (`~/.config/kmscua/providers.toml`), `provider/model`
//! selector resolution, and `cua providers` inspection.

use std::collections::BTreeMap;
use std::ffi::OsString;
use std::io::ErrorKind;
use std::os::unix::fs::MetadataExt;
use std::path::{Path, PathBuf};

use anyhow::{bail, ensure, Context, Result};
use serde::{Deserialize, Serialize};

const VALID_PLANNER_APIS: &[&str] = &["openai-compat", "responses", "anthropic", "gemini"];
const VALID_DECISION_APIS: &[&str] = &["gemini", "openai"];
const BUILTIN_NAMES: &[&str] = &["gemini", "openai", "responses", "openai-compat", "anthropic"];

#[derive(Debug, Default, Clone, Deserialize)]
#[serde(deny_unknown_fields)]
pub(crate) struct ProvidersFile {
    #[serde(default)]
    pub roles: Roles,
    #[serde(default)]
    pub providers: BTreeMap<String, ProviderEntry>,
}

#[derive(Debug, Default, Clone, Deserialize, Serialize, PartialEq, Eq)]
#[serde(deny_unknown_fields)]
pub(crate) struct Roles {
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub planner: Option<String>,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub decider: Option<String>,
}

#[derive(Debug, Default, Clone, Deserialize)]
#[serde(deny_unknown_fields)]
pub(crate) struct ProviderEntry {
    #[serde(default)]
    pub api: Option<String>,
    #[serde(default, alias = "endpoint")]
    pub base_url: Option<String>,
    #[serde(default)]
    pub api_key_env: Option<String>,
    #[serde(default)]
    pub api_key: Option<String>,
    #[serde(default)]
    pub default_model: Option<String>,
    #[serde(default)]
    pub decision_api: Option<String>,
    #[serde(default)]
    pub decision_endpoint: Option<String>,
    #[serde(default)]
    pub decision_model: Option<String>,
}

#[derive(Debug, Clone)]
pub(crate) struct EffectiveProvider {
    pub name: String,
    pub from_config: bool,
    pub overrides_builtin: bool,
    pub api: Option<String>,
    pub base_url: Option<String>,
    pub api_key_env: Option<String>,
    pub api_key: Option<String>,
    pub default_model: Option<String>,
    pub decision_api: Option<String>,
    pub decision_endpoint: Option<String>,
    pub decision_model: Option<String>,
}

#[derive(Debug, Clone)]
pub(crate) struct LoadedConfig {
    pub path: Option<PathBuf>,
    pub loaded_from_file: bool,
    pub roles: Roles,
    pub providers: BTreeMap<String, EffectiveProvider>,
}

#[derive(Debug, Clone, PartialEq, Eq)]
pub(crate) struct ResolvedPlanner {
    pub provider_name: String,
    pub api: String,
    pub model: String,
    pub endpoint: Option<String>,
    pub api_key: Option<OsString>,
}

#[derive(Debug, Clone, PartialEq, Eq)]
pub(crate) struct ResolvedDecider {
    pub provider_name: String,
    pub decision_api: String,
    pub model: Option<String>,
    pub endpoint: Option<String>,
    pub api_key: Option<OsString>,
}

#[derive(clap::Args, Debug)]
pub(crate) struct ProvidersOptions {
    /// Path to providers.toml (or KMSCUA_CONFIG).
    #[arg(long, env = "KMSCUA_CONFIG", value_name = "PATH")]
    pub config: Option<PathBuf>,
    /// Print provider configuration as JSON.
    #[arg(long)]
    pub json: bool,
}

#[derive(Debug, Serialize)]
struct ProviderReport {
    name: String,
    source: &'static str,
    #[serde(skip_serializing_if = "Option::is_none")]
    api: Option<String>,
    #[serde(skip_serializing_if = "Option::is_none")]
    base_url: Option<String>,
    #[serde(skip_serializing_if = "Option::is_none")]
    default_model: Option<String>,
    #[serde(skip_serializing_if = "Option::is_none")]
    decision_api: Option<String>,
    #[serde(skip_serializing_if = "Option::is_none")]
    decision_endpoint: Option<String>,
    #[serde(skip_serializing_if = "Option::is_none")]
    decision_model: Option<String>,
    key_status: String,
}

#[derive(Debug, Serialize)]
struct ProvidersReport {
    config_path: Option<String>,
    config_loaded: bool,
    roles: Roles,
    providers: Vec<ProviderReport>,
}

fn builtin_entry(name: &str) -> Option<ProviderEntry> {
    match name {
        "gemini" => Some(ProviderEntry {
            api: Some("gemini".into()),
            decision_api: Some("gemini".into()),
            ..Default::default()
        }),
        "openai" => Some(ProviderEntry {
            api: Some("responses".into()),
            decision_api: Some("openai".into()),
            ..Default::default()
        }),
        "responses" => Some(ProviderEntry {
            api: Some("responses".into()),
            ..Default::default()
        }),
        "openai-compat" => Some(ProviderEntry {
            api: Some("openai-compat".into()),
            ..Default::default()
        }),
        "anthropic" => Some(ProviderEntry {
            api: Some("anthropic".into()),
            ..Default::default()
        }),
        _ => None,
    }
}

fn default_planner_envs(api: &str) -> &'static [&'static str] {
    match api {
        "gemini" => &["GEMINI_API_KEY", "GOOGLE_AI_API_KEY"],
        "anthropic" => &["ANTHROPIC_API_KEY"],
        "responses" | "openai-compat" => &["OPENAI_API_KEY"],
        _ => &[],
    }
}

fn default_decision_envs(decision_api: &str) -> &'static [&'static str] {
    match decision_api {
        "gemini" => &["GEMINI_API_KEY", "GOOGLE_AI_API_KEY"],
        "openai" => &["OPENAI_API_KEY"],
        _ => &[],
    }
}

fn first_nonempty_env(
    names: &[&str],
    lookup: &impl Fn(&str) -> Option<OsString>,
) -> Option<OsString> {
    names
        .iter()
        .find_map(|name| lookup(name).filter(|v| !v.is_empty()))
}

fn nonempty_opt(s: Option<&str>) -> Option<String> {
    s.map(str::trim)
        .filter(|v| !v.is_empty())
        .map(str::to_owned)
}

fn default_config_path(lookup: &impl Fn(&str) -> Option<OsString>) -> Option<PathBuf> {
    if let Some(xdg) = lookup("XDG_CONFIG_HOME").filter(|v| !v.is_empty()) {
        return Some(PathBuf::from(xdg).join("kmscua").join("providers.toml"));
    }
    lookup("HOME")
        .filter(|v| !v.is_empty())
        .map(|home| PathBuf::from(home).join(".config").join("kmscua").join("providers.toml"))
}

fn has_literal_secret(entry: &ProviderEntry) -> bool {
    entry
        .api_key
        .as_deref()
        .is_some_and(|s| !s.is_empty() && !s.starts_with('$'))
}

fn validate_file(file: &ProvidersFile, path_label: &str) -> Result<()> {
    for (name, entry) in &file.providers {
        ensure!(
            !name.trim().is_empty() && !name.contains('/'),
            "{path_label}: invalid provider name {name:?}"
        );
        if let Some(api) = &entry.api {
            ensure!(
                VALID_PLANNER_APIS.contains(&api.as_str()),
                "{path_label}: provider {name:?} has invalid api {api:?} (expected one of {})",
                VALID_PLANNER_APIS.join(", ")
            );
        }
        if let Some(dapi) = &entry.decision_api {
            ensure!(
                VALID_DECISION_APIS.contains(&dapi.as_str()),
                "{path_label}: provider {name:?} has invalid decision_api {dapi:?} (expected one of {})",
                VALID_DECISION_APIS.join(", ")
            );
        }
        ensure!(
            !(entry.api_key.is_some() && entry.api_key_env.is_some()),
            "{path_label}: provider {name:?} cannot set both api_key and api_key_env"
        );
        if let Some(env_name) = &entry.api_key_env {
            let trimmed = env_name.trim();
            ensure!(
                !trimmed.is_empty() && !trimmed.starts_with('$'),
                "{path_label}: provider {name:?} api_key_env must be an env var name, not {env_name:?}"
            );
        }
        if let Some(raw_key) = &entry.api_key {
            if let Some(env_ref) = raw_key.strip_prefix('$') {
                ensure!(
                    !env_ref.trim().is_empty(),
                    "{path_label}: provider {name:?} api_key \"$...\" reference cannot be empty"
                );
            }
        }
    }
    Ok(())
}

fn merge_providers(file: ProvidersFile) -> BTreeMap<String, EffectiveProvider> {
    let mut map = BTreeMap::new();
    for &name in BUILTIN_NAMES {
        let base = builtin_entry(name).expect("builtin exists");
        map.insert(
            name.to_owned(),
            EffectiveProvider {
                name: name.to_owned(),
                from_config: false,
                overrides_builtin: false,
                api: base.api,
                base_url: base.base_url,
                api_key_env: base.api_key_env,
                api_key: base.api_key,
                default_model: base.default_model,
                decision_api: base.decision_api,
                decision_endpoint: base.decision_endpoint,
                decision_model: base.decision_model,
            },
        );
    }
    for (name, entry) in file.providers {
        if let Some(existing) = map.get_mut(&name) {
            existing.from_config = true;
            existing.overrides_builtin = true;
            if entry.api.is_some() {
                existing.api = entry.api;
            }
            if entry.base_url.is_some() {
                existing.base_url = nonempty_opt(entry.base_url.as_deref());
            }
            if entry.api_key_env.is_some() {
                existing.api_key_env = nonempty_opt(entry.api_key_env.as_deref());
                existing.api_key = None;
            }
            if entry.api_key.is_some() {
                existing.api_key = entry.api_key;
                existing.api_key_env = None;
            }
            if entry.default_model.is_some() {
                existing.default_model = nonempty_opt(entry.default_model.as_deref());
            }
            if entry.decision_api.is_some() {
                existing.decision_api = entry.decision_api;
            }
            if entry.decision_endpoint.is_some() {
                existing.decision_endpoint = nonempty_opt(entry.decision_endpoint.as_deref());
            }
            if entry.decision_model.is_some() {
                existing.decision_model = nonempty_opt(entry.decision_model.as_deref());
            }
        } else {
            map.insert(
                name.clone(),
                EffectiveProvider {
                    name,
                    from_config: true,
                    overrides_builtin: false,
                    api: entry.api,
                    base_url: nonempty_opt(entry.base_url.as_deref()),
                    api_key_env: nonempty_opt(entry.api_key_env.as_deref()),
                    api_key: entry.api_key,
                    default_model: nonempty_opt(entry.default_model.as_deref()),
                    decision_api: entry.decision_api,
                    decision_endpoint: nonempty_opt(entry.decision_endpoint.as_deref()),
                    decision_model: nonempty_opt(entry.decision_model.as_deref()),
                },
            );
        }
    }
    map
}

impl LoadedConfig {
    /// Load provider config from explicit `--config`/`KMSCUA_CONFIG` or default
    /// `$XDG_CONFIG_HOME/kmscua/providers.toml` / `$HOME/.config/kmscua/providers.toml`.
    pub fn load(explicit: Option<&Path>) -> Result<Self> {
        Self::load_with_env(explicit, &|name| std::env::var_os(name))
    }

    pub fn load_with_env(
        explicit: Option<&Path>,
        lookup: &impl Fn(&str) -> Option<OsString>,
    ) -> Result<Self> {
        let explicit = explicit.filter(|p| !p.as_os_str().is_empty());
        let (path, required) = match explicit {
            Some(p) => (Some(p.to_path_buf()), true),
            None => (default_config_path(lookup), false),
        };

        let Some(cfg_path) = path else {
            return Ok(Self {
                path: None,
                loaded_from_file: false,
                roles: Roles::default(),
                providers: merge_providers(ProvidersFile::default()),
            });
        };

        let raw = match std::fs::read_to_string(&cfg_path) {
            Ok(s) => s,
            Err(e) if e.kind() == ErrorKind::NotFound && !required => {
                return Ok(Self {
                    path: Some(cfg_path),
                    loaded_from_file: false,
                    roles: Roles::default(),
                    providers: merge_providers(ProvidersFile::default()),
                });
            }
            Err(e) => {
                return Err(e).with_context(|| {
                    format!("read provider config {}", cfg_path.display())
                });
            }
        };

        let parsed: ProvidersFile = toml::from_str(&raw)
            .with_context(|| format!("parse provider config {}", cfg_path.display()))?;
        validate_file(&parsed, &cfg_path.display().to_string())?;

        if parsed.providers.values().any(has_literal_secret) {
            if let Ok(meta) = std::fs::metadata(&cfg_path) {
                let mode = meta.mode();
                if mode & 0o077 != 0 {
                    eprintln!(
                        "warning: {} contains a literal api_key with mode {:04o}; run `chmod 600` or use `api_key_env`",
                        cfg_path.display(),
                        mode & 0o777
                    );
                }
            }
        }

        Ok(Self {
            path: Some(cfg_path),
            loaded_from_file: true,
            roles: parsed.roles.clone(),
            providers: merge_providers(parsed),
        })
    }

    pub fn has_provider(&self, name: &str) -> bool {
        self.providers.contains_key(name)
    }

    /// Split a `provider/model` selector on the first `/` ONLY when the prefix
    /// matches a configured `[providers.<prefix>]` or a built-in provider name.
    pub fn split_selector<'a>(&self, selector: &'a str) -> (Option<&'a str>, &'a str) {
        if let Some((prefix, rest)) = selector.split_once('/') {
            if !rest.is_empty() && self.has_provider(prefix) {
                return (Some(prefix), rest);
            }
        }
        (None, selector)
    }

    fn resolve_provider_key_explicit(
        entry: &EffectiveProvider,
        lookup: &impl Fn(&str) -> Option<OsString>,
    ) -> (bool, Option<OsString>) {
        if let Some(env_name) = &entry.api_key_env {
            return (true, lookup(env_name).filter(|v| !v.is_empty()));
        }
        if let Some(raw_key) = &entry.api_key {
            if let Some(env_ref) = raw_key.strip_prefix('$') {
                return (true, lookup(env_ref.trim()).filter(|v| !v.is_empty()));
            }
            if raw_key.is_empty() {
                return (true, None);
            }
            return (true, Some(OsString::from(raw_key)));
        }
        (false, None)
    }

    /// Resolve planner wire provider, model, endpoint, and API key.
    pub fn resolve_planner(
        &self,
        cli_provider: Option<&str>,
        cli_model: Option<&str>,
        cli_endpoint: Option<&str>,
    ) -> Result<ResolvedPlanner> {
        self.resolve_planner_with_env(cli_provider, cli_model, cli_endpoint, &|name| {
            std::env::var_os(name)
        })
    }

    pub fn resolve_planner_with_env(
        &self,
        cli_provider: Option<&str>,
        cli_model: Option<&str>,
        cli_endpoint: Option<&str>,
        lookup: &impl Fn(&str) -> Option<OsString>,
    ) -> Result<ResolvedPlanner> {
        let cli_provider = cli_provider.map(str::trim).filter(|s| !s.is_empty());
        let cli_model = cli_model.map(str::trim).filter(|s| !s.is_empty());
        let cli_endpoint = cli_endpoint.map(str::trim).filter(|s| !s.is_empty());

        let (provider_name, model) = match (cli_provider, cli_model) {
            (Some(p), Some(m)) => (p.to_owned(), m.to_owned()),
            (None, Some(m)) => {
                let (prefix, rest) = self.split_selector(m);
                if let Some(p) = prefix {
                    (p.to_owned(), rest.to_owned())
                } else {
                    let fallback_prov = self
                        .roles
                        .planner
                        .as_deref()
                        .and_then(|r| {
                            let (p, _) = self.split_selector(r.trim());
                            p.or_else(|| self.has_provider(r.trim()).then_some(r.trim()))
                        })
                        .unwrap_or("openai-compat");
                    (fallback_prov.to_owned(), m.to_owned())
                }
            }
            (Some(p), None) => {
                let entry = self.providers.get(p).with_context(|| {
                    format!("unknown provider {p:?} (run `cua providers` to inspect)")
                })?;
                let default_m = entry.default_model.clone().or_else(|| {
                    self.roles.planner.as_deref().and_then(|r| {
                        let (rp, rm) = self.split_selector(r.trim());
                        (rp == Some(p)).then(|| rm.to_owned())
                    })
                });
                let model = default_m.with_context(|| {
                    format!("--model is required (provider {p:?} has no default_model)")
                })?;
                (p.to_owned(), model)
            }
            (None, None) => {
                let role = self
                    .roles
                    .planner
                    .as_deref()
                    .map(str::trim)
                    .filter(|s| !s.is_empty())
                    .context("--model is required (or configure [roles].planner in providers.toml)")?;
                let (prefix, rest) = self.split_selector(role);
                if let Some(p) = prefix {
                    (p.to_owned(), rest.to_owned())
                } else if let Some(entry) = self.providers.get(role) {
                    let model = entry.default_model.clone().with_context(|| {
                        format!(
                            "[roles].planner={role:?} names a provider without default_model; use \"{role}/<model>\""
                        )
                    })?;
                    (role.to_owned(), model)
                } else {
                    bail!(
                        "invalid [roles].planner {role:?}: prefix does not match any configured or built-in provider"
                    );
                }
            }
        };

        let entry = self.providers.get(&provider_name).with_context(|| {
            format!("unknown provider {provider_name:?} (run `cua providers` to inspect)")
        })?;
        let api = entry.api.clone().with_context(|| {
            format!(
                "provider {provider_name:?} has no planner `api` configured (cannot use as planner)"
            )
        })?;
        let endpoint = cli_endpoint
            .map(str::to_owned)
            .or_else(|| entry.base_url.clone());

        let api_key = if let Some(k) = first_nonempty_env(&["KMSCUA_API_KEY"], lookup) {
            Some(k)
        } else {
            let (explicit, val) = Self::resolve_provider_key_explicit(entry, lookup);
            if explicit {
                val
            } else {
                first_nonempty_env(default_planner_envs(&api), lookup)
            }
        };

        Ok(ResolvedPlanner {
            provider_name,
            api,
            model,
            endpoint,
            api_key,
        })
    }

    /// Resolve decider wire protocol, model, endpoint, and API key.
    pub fn resolve_decider(
        &self,
        cli_provider: Option<&str>,
        cli_model: Option<&str>,
        cli_endpoint: Option<&str>,
    ) -> Result<ResolvedDecider> {
        self.resolve_decider_with_env(cli_provider, cli_model, cli_endpoint, &|name| {
            std::env::var_os(name)
        })
    }

    pub fn resolve_decider_with_env(
        &self,
        cli_provider: Option<&str>,
        cli_model: Option<&str>,
        cli_endpoint: Option<&str>,
        lookup: &impl Fn(&str) -> Option<OsString>,
    ) -> Result<ResolvedDecider> {
        let cli_provider = cli_provider.map(str::trim).filter(|s| !s.is_empty());
        let cli_model = cli_model.map(str::trim).filter(|s| !s.is_empty());
        let cli_endpoint = cli_endpoint.map(str::trim).filter(|s| !s.is_empty());

        let (provider_name, explicit_model) = match (cli_provider, cli_model) {
            (Some(raw_p), m) => {
                let (prefix, rest) = self.split_selector(raw_p);
                if let Some(p) = prefix {
                    (p.to_owned(), m.map(str::to_owned).or_else(|| Some(rest.to_owned())))
                } else {
                    (raw_p.to_owned(), m.map(str::to_owned))
                }
            }
            (None, Some(m)) => {
                let (prefix, rest) = self.split_selector(m);
                if let Some(p) = prefix {
                    (p.to_owned(), Some(rest.to_owned()))
                } else {
                    let fallback_prov = self
                        .roles
                        .decider
                        .as_deref()
                        .map(str::trim)
                        .filter(|s| !s.is_empty())
                        .map(|r| {
                            let (p, _) = self.split_selector(r);
                            p.unwrap_or(r)
                        })
                        .unwrap_or("gemini");
                    (fallback_prov.to_owned(), Some(m.to_owned()))
                }
            }
            (None, None) => {
                if let Some(role) = self
                    .roles
                    .decider
                    .as_deref()
                    .map(str::trim)
                    .filter(|s| !s.is_empty())
                {
                    let (prefix, rest) = self.split_selector(role);
                    if let Some(p) = prefix {
                        (p.to_owned(), Some(rest.to_owned()))
                    } else {
                        (role.to_owned(), None)
                    }
                } else {
                    ("gemini".to_owned(), None)
                }
            }
        };

        let entry = self.providers.get(&provider_name).with_context(|| {
            format!("unknown decider provider {provider_name:?} (run `cua providers` to inspect)")
        })?;
        let decision_api = entry.decision_api.clone().with_context(|| {
            format!(
                "provider {provider_name:?} has no `decision_api` configured (expected gemini or openai)"
            )
        })?;
        let model = explicit_model.or_else(|| entry.decision_model.clone());
        let endpoint = cli_endpoint
            .map(str::to_owned)
            .or_else(|| entry.decision_endpoint.clone());

        let api_key = if let Some(k) = first_nonempty_env(&["KMSCUA_DECISION_API_KEY"], lookup) {
            Some(k)
        } else {
            let (explicit, val) = Self::resolve_provider_key_explicit(entry, lookup);
            if explicit {
                val
            } else {
                first_nonempty_env(default_decision_envs(&decision_api), lookup)
            }
        };

        Ok(ResolvedDecider {
            provider_name,
            decision_api,
            model,
            endpoint,
            api_key,
        })
    }

    fn key_status(
        entry: &EffectiveProvider,
        lookup: &impl Fn(&str) -> Option<OsString>,
    ) -> String {
        if let Some(env_name) = &entry.api_key_env {
            let state = if lookup(env_name).is_some_and(|v| !v.is_empty()) {
                "set"
            } else {
                "missing"
            };
            return format!("env:{env_name} ({state})");
        }
        if let Some(raw_key) = &entry.api_key {
            if let Some(env_ref) = raw_key.strip_prefix('$') {
                let var = env_ref.trim();
                let state = if lookup(var).is_some_and(|v| !v.is_empty()) {
                    "set"
                } else {
                    "missing"
                };
                return format!("env:{var} ({state})");
            }
            return if raw_key.is_empty() {
                "literal (empty)".into()
            } else {
                "literal (set)".into()
            };
        }
        let defaults: &[&str] = if let Some(api) = &entry.api {
            default_planner_envs(api)
        } else if let Some(dapi) = &entry.decision_api {
            default_decision_envs(dapi)
        } else {
            &[]
        };
        if defaults.is_empty() {
            return "none".into();
        }
        if let Some(found) = defaults
            .iter()
            .find(|name| lookup(name).is_some_and(|v| !v.is_empty()))
        {
            format!("default:{found} (set)")
        } else {
            format!("default:{} (missing)", defaults.join("|"))
        }
    }

    fn build_report(&self, lookup: &impl Fn(&str) -> Option<OsString>) -> ProvidersReport {
        let providers = self
            .providers
            .values()
            .map(|p| {
                let source = match (p.from_config, p.overrides_builtin) {
                    (true, true) => "config (overrides built-in)",
                    (true, false) => "config",
                    (false, _) => "built-in",
                };
                ProviderReport {
                    name: p.name.clone(),
                    source,
                    api: p.api.clone(),
                    base_url: p.base_url.clone(),
                    default_model: p.default_model.clone(),
                    decision_api: p.decision_api.clone(),
                    decision_endpoint: p.decision_endpoint.clone(),
                    decision_model: p.decision_model.clone(),
                    key_status: Self::key_status(p, lookup),
                }
            })
            .collect();
        ProvidersReport {
            config_path: self.path.as_ref().map(|p| p.display().to_string()),
            config_loaded: self.loaded_from_file,
            roles: self.roles.clone(),
            providers,
        }
    }
}

pub(crate) fn run_providers(opts: &ProvidersOptions) -> Result<()> {
    let cfg = LoadedConfig::load(opts.config.as_deref())?;
    let report = cfg.build_report(&|name| std::env::var_os(name));
    if opts.json {
        println!("{}", serde_json::to_string_pretty(&report)?);
        return Ok(());
    }
    match &report.config_path {
        Some(p) if report.config_loaded => println!("Config: {p} (loaded)"),
        Some(p) => println!("Config: {p} (not found; using built-in defaults)"),
        None => println!("Config: built-in defaults"),
    }
    println!(
        "Roles: planner={}  decider={}",
        report.roles.planner.as_deref().unwrap_or("(unset)"),
        report.roles.decider.as_deref().unwrap_or("gemini (default)")
    );
    println!();
    for p in &report.providers {
        let mut caps = Vec::new();
        if let Some(api) = &p.api {
            caps.push(format!("api={api}"));
        }
        if let Some(dapi) = &p.decision_api {
            caps.push(format!("decision_api={dapi}"));
        }
        if let Some(m) = &p.default_model {
            caps.push(format!("default_model={m}"));
        }
        if let Some(dm) = &p.decision_model {
            caps.push(format!("decision_model={dm}"));
        }
        if let Some(url) = &p.base_url {
            caps.push(format!("base_url={url}"));
        }
        if let Some(de) = &p.decision_endpoint {
            caps.push(format!("decision_endpoint={de}"));
        }
        println!(
            "{:<15} [{}]  key={}  {}",
            p.name,
            p.source,
            p.key_status,
            caps.join(" ")
        );
    }
    Ok(())
}

#[cfg(test)]
mod tests {
    use super::*;
    use std::collections::HashMap;
    use std::os::unix::fs::PermissionsExt;

    fn tmpfile(tag: &str, content: &str, mode: u32) -> PathBuf {
        let dir = std::env::temp_dir().join(format!(
            "kmscua-cfg-{tag}-{}-{}",
            std::process::id(),
            std::time::SystemTime::now()
                .duration_since(std::time::UNIX_EPOCH)
                .unwrap()
                .as_nanos()
        ));
        std::fs::create_dir_all(&dir).unwrap();
        let path = dir.join("providers.toml");
        std::fs::write(&path, content).unwrap();
        std::fs::set_permissions(&path, std::fs::Permissions::from_mode(mode)).unwrap();
        path
    }

    fn env_map(pairs: &[(&str, &str)]) -> impl Fn(&str) -> Option<OsString> {
        let map: HashMap<String, OsString> = pairs
            .iter()
            .map(|(k, v)| ((*k).to_owned(), OsString::from(v)))
            .collect();
        move |k: &str| map.get(k).cloned()
    }

    #[test]
    fn missing_default_config_uses_builtins_and_explicit_missing_errors() {
        let empty = env_map(&[("XDG_CONFIG_HOME", "/nonexistent-kmscua-xdg")]);
        let cfg = LoadedConfig::load_with_env(None, &empty).unwrap();
        assert!(!cfg.loaded_from_file);
        assert!(cfg.has_provider("gemini"));
        assert!(cfg.has_provider("openai"));
        assert!(cfg.has_provider("anthropic"));

        let err = LoadedConfig::load_with_env(Some(Path::new("/nonexistent-kmscua/providers.toml")), &empty);
        assert!(err.is_err());
    }

    #[test]
    fn denies_unknown_fields_and_invalid_apis_and_dual_key_fields() {
        for (tag, toml_str) in [
            ("unknown-top", "bogus = true\n"),
            ("unknown-prov", "[providers.x]\napi = \"gemini\"\nextra = 1\n"),
            ("bad-api", "[providers.x]\napi = \"weird\"\n"),
            ("bad-dapi", "[providers.x]\ndecision_api = \"anthropic\"\n"),
            (
                "both-keys",
                "[providers.x]\napi = \"openai-compat\"\napi_key = \"a\"\napi_key_env = \"B\"\n",
            ),
        ] {
            let p = tmpfile(tag, toml_str, 0o600);
            let res = LoadedConfig::load_with_env(Some(&p), &env_map(&[]));
            let _ = std::fs::remove_dir_all(p.parent().unwrap());
            assert!(res.is_err(), "{tag} should fail");
        }
    }

    #[test]
    fn splits_selectors_preserving_slashed_model_ids_and_resolves_roles_and_keys() {
        let toml_str = r#"
[roles]
planner = "gemini/gemini-3.8-flash"
decider = "openai/gpt-6-luna"

[providers.redpill]
api = "openai-compat"
endpoint = "https://api.redpill.example/v1/chat/completions"
api_key_env = "REDPILL_API_KEY"
default_model = "phala/deepseek-v4.1-flash"

[providers.dollar]
api = "openai-compat"
base_url = "https://dollar.example/v1/chat/completions"
api_key = "$DOLLAR_TOKEN"

[providers.lit]
api = "openai-compat"
base_url = "https://lit.example/v1/chat/completions"
api_key = "super-secret-literal-value"

[providers.ollama]
api = "openai-compat"
base_url = "http://127.0.0.1:11434/v1/chat/completions"
api_key = ""
"#;
        let p = tmpfile("full", toml_str, 0o600);
        let cfg = LoadedConfig::load_with_env(Some(&p), &env_map(&[])).unwrap();

        // First-slash split only on known providers.
        assert_eq!(
            cfg.split_selector("redpill/phala/deepseek-v4.1-flash"),
            (Some("redpill"), "phala/deepseek-v4.1-flash")
        );
        assert_eq!(
            cfg.split_selector("phala/deepseek-v4.1-flash"),
            (None, "phala/deepseek-v4.1-flash")
        );

        let env = env_map(&[
            ("REDPILL_API_KEY", "rp-secret"),
            ("DOLLAR_TOKEN", "dl-secret"),
            ("GOOGLE_AI_API_KEY", "g-secret"),
            ("OPENAI_API_KEY", "o-secret"),
        ]);

        // Roles default planner & decider.
        let plan = cfg.resolve_planner_with_env(None, None, None, &env).unwrap();
        assert_eq!(plan.provider_name, "gemini");
        assert_eq!(plan.api, "gemini");
        assert_eq!(plan.model, "gemini-3.8-flash");
        assert_eq!(plan.api_key, Some(OsString::from("g-secret")));

        let dec = cfg.resolve_decider_with_env(None, None, None, &env).unwrap();
        assert_eq!(dec.provider_name, "openai");
        assert_eq!(dec.decision_api, "openai");
        assert_eq!(dec.model.as_deref(), Some("gpt-6-luna"));
        assert_eq!(dec.api_key, Some(OsString::from("o-secret")));

        // Custom provider with slashed model ID and alias `endpoint`.
        let rp = cfg
            .resolve_planner_with_env(None, Some("redpill/phala/deepseek-v4.1-flash"), None, &env)
            .unwrap();
        assert_eq!(rp.provider_name, "redpill");
        assert_eq!(rp.api, "openai-compat");
        assert_eq!(rp.model, "phala/deepseek-v4.1-flash");
        assert_eq!(
            rp.endpoint.as_deref(),
            Some("https://api.redpill.example/v1/chat/completions")
        );
        assert_eq!(rp.api_key, Some(OsString::from("rp-secret")));

        // Explicit --provider + slashed model starting with a built-in name stays intact.
        let rp2 = cfg
            .resolve_planner_with_env(Some("redpill"), Some("openai/gpt-4o"), None, &env)
            .unwrap();
        assert_eq!(rp2.provider_name, "redpill");
        assert_eq!(rp2.model, "openai/gpt-4o");

        // $VAR api_key reference.
        let dl = cfg
            .resolve_planner_with_env(Some("dollar"), Some("m1"), None, &env)
            .unwrap();
        assert_eq!(dl.api_key, Some(OsString::from("dl-secret")));

        // Literal api_key vs KMSCUA_API_KEY override precedence.
        let lit = cfg
            .resolve_planner_with_env(Some("lit"), Some("m1"), None, &env)
            .unwrap();
        assert_eq!(
            lit.api_key,
            Some(OsString::from("super-secret-literal-value"))
        );
        let override_env = env_map(&[("KMSCUA_API_KEY", "override-key")]);
        let lit_override = cfg
            .resolve_planner_with_env(Some("lit"), Some("m1"), None, &override_env)
            .unwrap();
        assert_eq!(lit_override.api_key, Some(OsString::from("override-key")));

        // Explicit empty literal suppresses OPENAI_API_KEY fallback (local Ollama).
        let oll = cfg
            .resolve_planner_with_env(Some("ollama"), Some("qwen"), None, &env)
            .unwrap();
        assert_eq!(oll.api_key, None);

        // Decider inline `provider/model` selector and KMSCUA_DECISION_API_KEY override.
        let dec_override_env = env_map(&[
            ("KMSCUA_DECISION_API_KEY", "dec-override"),
            ("GEMINI_API_KEY", "g-ignored"),
        ]);
        let dec2 = cfg
            .resolve_decider_with_env(Some("gemini/gemini-decision-2"), None, None, &dec_override_env)
            .unwrap();
        assert_eq!(dec2.decision_api, "gemini");
        assert_eq!(dec2.model.as_deref(), Some("gemini-decision-2"));
        assert_eq!(dec2.api_key, Some(OsString::from("dec-override")));

        // Report JSON never leaks any secret values!
        let report_json = serde_json::to_string(&cfg.build_report(&env)).unwrap();
        for secret in [
            "super-secret-literal-value",
            "rp-secret",
            "dl-secret",
            "g-secret",
            "o-secret",
        ] {
            assert!(!report_json.contains(secret), "leaked secret {secret}");
        }
        assert!(report_json.contains("literal (set)"));
        assert!(report_json.contains("env:REDPILL_API_KEY (set)"));

        // Invalid provider errors clearly.
        assert!(cfg
            .resolve_planner_with_env(Some("nonexistent"), Some("m"), None, &env)
            .is_err());

        let _ = std::fs::remove_dir_all(p.parent().unwrap());
    }
}
