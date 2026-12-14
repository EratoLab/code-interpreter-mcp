use std::{
    collections::{BTreeMap, HashSet},
    env, fs,
    path::{Path, PathBuf},
};

use anyhow::{Context, Result, bail};
use facet::Facet;
use serde::Deserialize;

use crate::input_limits::{InputLimitsConfig, validate_relative_path};

const DEFAULT_BIND_ADDRESS: &str = "127.0.0.1:8000";
const DEFAULT_MAX_WORKERS: usize = 2;
const DEFAULT_QUEUE_CAPACITY: usize = 8;
const DEFAULT_PREWARMED_WORKERS: usize = 1;
const DEFAULT_MEMORY_LIMIT_MB: usize = 512;
const BYTES_PER_MB: usize = 1024 * 1024;

#[derive(Debug, Clone, Deserialize, Facet)]
pub struct AppConfig {
    #[serde(default = "default_bind_address")]
    pub bind_addr: String,
    #[serde(default)]
    pub allowed_hosts: Vec<String>,
    #[serde(default)]
    pub http_allowed_hosts: Vec<String>,
    #[serde(default)]
    pub skip_host_header_verification: bool,
    pub asset_dir: Option<PathBuf>,
    #[serde(default)]
    pub preinstall_packages: Vec<String>,
    #[serde(default = "default_runtime_package_installation")]
    pub runtime_package_installation: bool,
    #[serde(default = "default_runtime_package_installation_allowed_hosts")]
    pub runtime_package_installation_allowed_hosts: Vec<String>,
    #[serde(default)]
    pub workers: WorkersConfig,
    pub package_cache_dir: Option<PathBuf>,
    #[serde(default)]
    pub code_snippets: CodeSnippetsConfig,
    #[serde(default)]
    pub master_files: MasterFilesConfig,
    #[serde(default)]
    pub search: SearchConfig,
    #[serde(default)]
    pub input_limits: InputLimitsConfig,
    #[serde(default)]
    pub integrations: IntegrationsConfig,
}

#[derive(Debug, Clone, Default, Deserialize, Facet)]
#[serde(default)]
pub struct IntegrationsConfig {
    pub prometheus: PrometheusConfig,
}

#[derive(Debug, Clone, Deserialize, Facet)]
#[serde(default)]
pub struct PrometheusConfig {
    pub enabled: bool,
    pub host: String,
    pub port: i64,
}

impl Default for PrometheusConfig {
    fn default() -> Self {
        Self {
            enabled: false,
            host: "127.0.0.1".into(),
            port: 3131,
        }
    }
}

impl PrometheusConfig {
    pub fn apply_env(&mut self, get: impl Fn(&str) -> Option<String>) -> Result<()> {
        if let Some(value) = get("CODE_INTERPRETER_MCP_PROMETHEUS_ENABLED") {
            self.enabled = value
                .parse()
                .context("CODE_INTERPRETER_MCP_PROMETHEUS_ENABLED must be true or false")?;
        }
        if let Some(value) = get("CODE_INTERPRETER_MCP_PROMETHEUS_HOST") {
            self.host = value;
        }
        if let Some(value) = get("CODE_INTERPRETER_MCP_PROMETHEUS_PORT") {
            self.port = value
                .parse()
                .context("CODE_INTERPRETER_MCP_PROMETHEUS_PORT must be an integer in 1–65535")?;
        }
        Ok(())
    }

    pub fn listen_address(&self, bind_addr: &str) -> Result<Option<std::net::SocketAddr>> {
        if !self.enabled {
            return Ok(None);
        }
        let host: std::net::IpAddr = self
            .host
            .parse()
            .context("integrations.prometheus.host must be an IPv4 or IPv6 address")?;
        let port = u16::try_from(self.port)
            .ok()
            .filter(|port| *port != 0)
            .context("integrations.prometheus.port must be in 1–65535")?;
        let main: std::net::SocketAddr = bind_addr.parse().context("invalid bind_addr")?;
        if port == main.port() {
            bail!("integrations.prometheus.port must differ from the bind_addr port");
        }
        Ok(Some(std::net::SocketAddr::new(host, port)))
    }
}

#[derive(Debug, Clone, Deserialize, Facet)]
#[serde(default)]
pub struct SearchConfig {
    /// Minimum number of ranked snippets to return, capped by the visible catalog size.
    pub min_hits: usize,
}

impl Default for SearchConfig {
    fn default() -> Self {
        Self { min_hits: 3 }
    }
}

#[derive(Debug, Clone, Deserialize, Facet)]
#[serde(default)]
pub struct WorkersConfig {
    #[serde(default = "default_max_workers")]
    pub max_workers: usize,
    #[serde(default = "default_queue_capacity")]
    pub queue_capacity: usize,
    #[serde(default = "default_prewarmed_workers")]
    pub prewarmed_workers: usize,
    /// Per-isolate V8 heap budget in MB (1 MB = 1,048,576 bytes), default 512.
    pub memory_limit_mb: usize,
}

#[derive(Debug, Clone, Deserialize, Facet)]
#[serde(default)]
pub struct CodeSnippetsConfig {
    #[serde(default = "default_code_snippets_enabled")]
    pub enabled: bool,
    pub snippets: BTreeMap<String, CodeSnippet>,
    pub include_snippet_ids: Vec<String>,
    pub include_snippet_tags: Vec<String>,
    pub exclude_snippet_ids: Vec<String>,
}

fn default_code_snippets_enabled() -> bool {
    true
}

#[derive(Debug, Clone, Deserialize, Facet)]
pub struct CodeSnippet {
    pub title: String,
    #[serde(alias = "descripton")]
    pub description: String,
    #[serde(default)]
    pub required_python_packages: Vec<String>,
    #[serde(default)]
    pub tags: Vec<String>,
    pub code_snippet: String,
}

#[derive(Debug, Clone, Default, Deserialize, Facet)]
#[serde(default)]
pub struct MasterFilesConfig {
    pub enabled: bool,
    pub include_master_file_ids: Vec<String>,
    pub include_master_file_tags: Vec<String>,
    pub exclude_master_file_ids: Vec<String>,
    pub files: BTreeMap<String, MasterFile>,
}

#[derive(Debug, Clone, Deserialize, Facet)]
pub struct MasterFile {
    pub title: String,
    pub path: String,
    pub description: Option<String>,
    pub usage_instructions: Option<String>,
    #[serde(default)]
    pub tags: Vec<String>,
}

impl MasterFile {
    pub fn basename(&self) -> &str {
        self.path.rsplit('/').next().unwrap_or_default()
    }
}

impl MasterFilesConfig {
    fn validate(&self) -> Result<()> {
        for (id, file) in &self.files {
            if file.title.trim().is_empty() {
                bail!("master file {id:?} must have a nonblank title");
            }
            let basename = file.basename();
            if !file.path.starts_with('/')
                || !Path::new(&file.path).is_absolute()
                || file.path.contains('\0')
                || validate_relative_path(basename).is_err()
                // Erato also requires these characters to be absent in output filenames.
                || basename.contains(':')
                || basename.chars().any(char::is_control)
            {
                bail!("master file {id:?} must have an absolute path with a valid input filename");
            }
        }
        Ok(())
    }

    pub fn visible_files(&self) -> BTreeMap<String, MasterFile> {
        if !self.enabled {
            return BTreeMap::new();
        }
        let include_all =
            self.include_master_file_ids.is_empty() && self.include_master_file_tags.is_empty();
        self.files
            .iter()
            .filter(|(id, file)| {
                !self.exclude_master_file_ids.contains(id)
                    && (include_all
                        || self.include_master_file_ids.contains(id)
                        || file
                            .tags
                            .iter()
                            .any(|tag| self.include_master_file_tags.contains(tag)))
            })
            .map(|(id, file)| (id.clone(), file.clone()))
            .collect()
    }
}

fn default_runtime_package_installation() -> bool {
    true
}

/// Trimmed and lowercased, without blank entries.
fn normalize_hosts(hosts: &[String]) -> HashSet<String> {
    hosts
        .iter()
        .map(|host| host.trim().to_ascii_lowercase())
        .filter(|host| !host.is_empty())
        .collect()
}

fn default_runtime_package_installation_allowed_hosts() -> Vec<String> {
    ["cdn.jsdelivr.net", "pypi.org", "files.pythonhosted.org"]
        .map(str::to_owned)
        .into()
}

fn default_max_workers() -> usize {
    DEFAULT_MAX_WORKERS
}

fn default_queue_capacity() -> usize {
    DEFAULT_QUEUE_CAPACITY
}

fn default_prewarmed_workers() -> usize {
    DEFAULT_PREWARMED_WORKERS
}

fn default_bind_address() -> String {
    DEFAULT_BIND_ADDRESS.to_owned()
}

impl AppConfig {
    pub fn load() -> Result<Self> {
        let explicit_paths = parse_config_args(env::args().skip(1))?;
        let paths = match explicit_paths {
            Some(paths) => paths,
            None => discover_config_files(Path::new("."))?,
        };
        let mut config = Self::from_files(&paths)?;
        if let Ok(value) = env::var("CODE_INTERPRETER_MCP_BIND_ADDR") {
            config.bind_addr = value;
        }
        config.apply_download_host_env(|key| env::var(key).ok());
        if let Some(value) = env::var_os("CODE_INTERPRETER_MCP_ASSET_DIR") {
            config.asset_dir = Some(PathBuf::from(value));
        }
        if let Some(value) = env::var_os("CODE_INTERPRETER_MCP_PACKAGE_CACHE_DIR") {
            config.package_cache_dir = Some(PathBuf::from(value));
        }
        if let Ok(value) = env::var("CODE_INTERPRETER_MCP_MAX_WORKERS") {
            config.workers.max_workers = value
                .parse()
                .context("CODE_INTERPRETER_MCP_MAX_WORKERS must be a positive integer")?;
        }
        if let Ok(value) = env::var("CODE_INTERPRETER_MCP_QUEUE_CAPACITY") {
            config.workers.queue_capacity = value
                .parse()
                .context("CODE_INTERPRETER_MCP_QUEUE_CAPACITY must be a positive integer")?;
        }
        if let Ok(value) = env::var("CODE_INTERPRETER_MCP_PREWARMED_WORKERS") {
            config.workers.prewarmed_workers = value
                .parse()
                .context("CODE_INTERPRETER_MCP_PREWARMED_WORKERS must be a non-negative integer")?;
        }
        if let Ok(value) = env::var("CODE_INTERPRETER_MCP_HTTP_ALLOWED_HOSTS") {
            config.http_allowed_hosts = value
                .split(',')
                .map(str::trim)
                .filter(|host| !host.is_empty())
                .map(str::to_owned)
                .collect();
        }
        if let Ok(value) = env::var("CODE_INTERPRETER_MCP_SKIP_HOST_HEADER_VERIFICATION") {
            config.skip_host_header_verification = value.parse().context(
                "CODE_INTERPRETER_MCP_SKIP_HOST_HEADER_VERIFICATION must be true or false",
            )?;
        }
        if let Ok(value) = env::var("CODE_INTERPRETER_MCP_MAX_FILE_KB") {
            config.input_limits.max_file_kb = value.parse().context(
                "CODE_INTERPRETER_MCP_MAX_FILE_KB must be a positive integer in KB (1 KB = 1024 bytes)",
            )?;
        }
        if let Ok(value) = env::var("CODE_INTERPRETER_MCP_MAX_TOTAL_FILE_KB") {
            config.input_limits.max_total_file_kb = value.parse().context(
                "CODE_INTERPRETER_MCP_MAX_TOTAL_FILE_KB must be a positive integer in KB (1 KB = 1024 bytes)",
            )?;
        }
        config
            .integrations
            .prometheus
            .apply_env(|key| env::var(key).ok())?;
        config
            .integrations
            .prometheus
            .listen_address(&config.bind_addr)?;
        config.input_limits.validate()?;
        Ok(config)
    }

    fn apply_download_host_env(&mut self, get: impl Fn(&str) -> Option<String>) {
        for (key, hosts) in [
            (
                "CODE_INTERPRETER_MCP_ALLOWED_HOSTS",
                &mut self.allowed_hosts,
            ),
            (
                "CODE_INTERPRETER_MCP_RUNTIME_PACKAGE_INSTALLATION_ALLOWED_HOSTS",
                &mut self.runtime_package_installation_allowed_hosts,
            ),
        ] {
            if let Some(value) = get(key) {
                *hosts = value
                    .split(',')
                    .map(str::trim)
                    .filter(|host| !host.is_empty())
                    .map(str::to_owned)
                    .collect();
            }
        }
    }

    pub fn package_cache_dir(&self) -> PathBuf {
        self.package_cache_dir
            .clone()
            .unwrap_or_else(|| PathBuf::from(".code-interpreter-mcp-package-cache"))
    }

    /// Hosts that package initialization may download from.
    pub fn package_download_hosts(&self) -> HashSet<String> {
        normalize_hosts(&self.runtime_package_installation_allowed_hosts)
    }

    /// Hosts that Python run by `run_python_code` may download from:
    /// `allowed_hosts`, plus the package hosts while runtime package
    /// installation is on. Empty means user code cannot reach the network.
    pub fn user_download_hosts(&self) -> HashSet<String> {
        let mut hosts = normalize_hosts(&self.allowed_hosts);
        if self.runtime_package_installation {
            hosts.extend(self.package_download_hosts());
        }
        hosts
    }

    pub fn validate_worker_settings(&self) -> Result<()> {
        self.workers.memory_limit_bytes()?;
        if self.workers.max_workers == 0 {
            bail!("max_workers must be greater than zero");
        }
        if self.workers.queue_capacity == 0 {
            bail!("queue_capacity must be greater than zero");
        }
        if self.workers.prewarmed_workers > self.workers.max_workers {
            bail!("prewarmed_workers must not exceed max_workers");
        }
        Ok(())
    }

    fn from_files(paths: &[PathBuf]) -> Result<Self> {
        let mut merged = toml::Value::Table(Default::default());
        for path in paths {
            let source = fs::read_to_string(path)
                .with_context(|| format!("failed to read config file {}", path.display()))?;
            let value = toml::from_str::<toml::Value>(&source)
                .with_context(|| format!("invalid TOML in {}", path.display()))?;
            merge(&mut merged, value);
        }
        let config: Self = merged
            .try_into()
            .context("invalid code-interpreter-mcp configuration")?;
        config.master_files.validate()?;
        Ok(config)
    }
}

impl Default for WorkersConfig {
    fn default() -> Self {
        Self {
            max_workers: default_max_workers(),
            queue_capacity: default_queue_capacity(),
            prewarmed_workers: default_prewarmed_workers(),
            memory_limit_mb: DEFAULT_MEMORY_LIMIT_MB,
        }
    }
}

impl WorkersConfig {
    pub fn memory_limit_bytes(&self) -> Result<usize> {
        if self.memory_limit_mb == 0 {
            bail!("workers.memory_limit_mb must be greater than zero");
        }
        self.memory_limit_mb.checked_mul(BYTES_PER_MB).context(
            "workers.memory_limit_mb is too large: conversion to bytes overflows (1 MB = 1,048,576 bytes)",
        )
    }
}

impl Default for CodeSnippetsConfig {
    fn default() -> Self {
        Self {
            enabled: true,
            snippets: BTreeMap::new(),
            include_snippet_ids: Vec::new(),
            include_snippet_tags: Vec::new(),
            exclude_snippet_ids: Vec::new(),
        }
    }
}

fn parse_config_args(args: impl IntoIterator<Item = String>) -> Result<Option<Vec<PathBuf>>> {
    let mut paths = Vec::new();
    let mut args = args.into_iter();
    while let Some(arg) = args.next() {
        if arg == "--config" {
            let path = args.next().context("--config requires a file path")?;
            if path.is_empty() || path.starts_with("--") {
                bail!("--config requires a file path");
            }
            paths.push(PathBuf::from(path));
        } else if let Some(path) = arg.strip_prefix("--config=") {
            if path.is_empty() {
                bail!("--config requires a file path");
            }
            paths.push(PathBuf::from(path));
        } else {
            bail!("unrecognized argument: {arg}");
        }
    }
    Ok((!paths.is_empty()).then_some(paths))
}

fn discover_config_files(directory: &Path) -> Result<Vec<PathBuf>> {
    let mut paths = Vec::new();
    for entry in fs::read_dir(directory)
        .with_context(|| format!("failed to list {}", directory.display()))?
    {
        let entry = entry?;
        if !entry.file_type()?.is_file() {
            continue;
        }
        let filename = entry.file_name();
        let filename = filename.to_string_lossy();
        if filename == "code-interpreter-mcp.toml"
            || filename.ends_with(".auto.code-interpreter-mcp.toml")
        {
            paths.push(entry.path());
        }
    }
    paths.sort();
    Ok(paths)
}

fn merge(base: &mut toml::Value, incoming: toml::Value) {
    match (base, incoming) {
        (toml::Value::Table(base), toml::Value::Table(incoming)) => {
            for (key, value) in incoming {
                match base.get_mut(&key) {
                    Some(existing) => merge(existing, value),
                    None => {
                        base.insert(key, value);
                    }
                }
            }
        }
        (base, incoming) => *base = incoming,
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn master_files_merge_catalog_and_replace_filters() {
        assert!(!AppConfig::from_files(&[]).unwrap().master_files.enabled);
        let directory = env::temp_dir().join(format!("ermcp-master-config-{}", std::process::id()));
        fs::create_dir(&directory).unwrap();
        let base = directory.join("base.toml");
        let deployment = directory.join("deployment.toml");
        fs::write(
            &base,
            r#"
            [master_files]
            enabled = true
            include_master_file_ids = ["case_mismatch"]
            include_master_file_tags = ["obsolete"]
            [master_files.files.by_tag]
            title = "Base title"
            path = "/assets/deck.pptx"
            description = "Inherited description"
            tags = ["obsolete"]
            [master_files.files.excluded]
            title = "Excluded"
            path = "/assets/excluded.pptx"
            tags = ["presentation"]
            [master_files.files.case_mismatch]
            title = "Case mismatch"
            path = "/assets/hidden.pptx"
            tags = ["Presentation"]
            "#,
        )
        .unwrap();
        fs::write(
            &deployment,
            r#"
            [master_files]
            include_master_file_ids = ["by_id", "excluded", "CASE_MISMATCH", "unknown"]
            include_master_file_tags = ["presentation"]
            exclude_master_file_ids = ["excluded", "unknown"]
            [master_files.files.by_tag]
            title = "Deployment title"
            tags = ["presentation"]
            usage_instructions = "Start here."
            [master_files.files.by_id]
            title = "By ID"
            path = "/assets/manual.potx"
            "#,
        )
        .unwrap();

        let mut config = AppConfig::from_files(&[base, deployment])
            .unwrap()
            .master_files;
        let visible = config.visible_files();
        assert_eq!(
            visible.keys().map(String::as_str).collect::<Vec<_>>(),
            ["by_id", "by_tag"]
        );
        let by_tag = &visible["by_tag"];
        assert_eq!(by_tag.title, "Deployment title");
        assert_eq!(by_tag.path, "/assets/deck.pptx");
        assert_eq!(by_tag.description.as_deref(), Some("Inherited description"));
        assert_eq!(by_tag.usage_instructions.as_deref(), Some("Start here."));
        assert_eq!(by_tag.tags, ["presentation"]);
        assert!(visible["by_id"].tags.is_empty());

        let clear = directory.join("clear.toml");
        fs::write(
            &clear,
            "[master_files]\ninclude_master_file_ids = []\ninclude_master_file_tags = []\n",
        )
        .unwrap();
        let cleared = AppConfig::from_files(&[
            directory.join("base.toml"),
            directory.join("deployment.toml"),
            clear,
        ])
        .unwrap()
        .master_files;
        assert_eq!(
            cleared.visible_files().into_keys().collect::<Vec<_>>(),
            ["by_id", "by_tag", "case_mismatch"]
        );
        config.enabled = false;
        assert!(config.visible_files().is_empty());
        fs::remove_dir_all(directory).unwrap();
    }

    #[test]
    fn master_files_validate_required_fields_and_path_syntax() {
        for (entry, error) in [
            ("path = '/assets/x.pptx'", "missing field `title`"),
            ("title = 'Deck'", "missing field `path`"),
            ("title = '  '\npath = '/assets/x.pptx'", "nonblank title"),
            ("title = 'Deck'\npath = 'x.pptx'", "valid input filename"),
            ("title = 'Deck'\npath = '/assets/'", "valid input filename"),
            ("title = 'Deck'\npath = '/assets/.'", "valid input filename"),
            (
                "title = 'Deck'\npath = '/assets/..'",
                "valid input filename",
            ),
            (
                "title = 'Deck'\npath = '/assets/bad:name.pptx'",
                "valid input filename",
            ),
            (
                r#"title = "Deck"
path = "/assets/bad\nname.pptx""#,
                "valid input filename",
            ),
            (
                r"title = 'Deck'
path = '/assets/bad\name.pptx'",
                "valid input filename",
            ),
            (
                r#"title = "Deck"
path = "/bad\u0000dir/x.pptx""#,
                "valid input filename",
            ),
        ] {
            let path = env::temp_dir().join(format!(
                "ermcp-invalid-master-config-{}.toml",
                std::process::id()
            ));
            fs::write(&path, format!("[master_files.files.sample]\n{entry}")).unwrap();
            let result = AppConfig::from_files(std::slice::from_ref(&path));
            fs::remove_file(path).unwrap();
            let message = format!("{:#}", result.unwrap_err());
            assert!(message.contains(error), "{message}");
        }
    }

    #[test]
    fn prometheus_defaults_merge_environment_and_validation() {
        let mut base: toml::Value =
            toml::from_str("[integrations.prometheus]\nenabled = true\nhost = '::1'").unwrap();
        merge(
            &mut base,
            toml::from_str("[integrations.prometheus]\nport = 4000").unwrap(),
        );
        let config: AppConfig = base.try_into().unwrap();
        let mut prometheus = config.integrations.prometheus;
        assert_eq!(
            prometheus
                .listen_address("127.0.0.1:8000")
                .unwrap()
                .unwrap()
                .to_string(),
            "[::1]:4000"
        );
        prometheus
            .apply_env(|key| match key {
                "CODE_INTERPRETER_MCP_PROMETHEUS_ENABLED" => Some("true".into()),
                "CODE_INTERPRETER_MCP_PROMETHEUS_HOST" => Some("0.0.0.0".into()),
                "CODE_INTERPRETER_MCP_PROMETHEUS_PORT" => Some("5000".into()),
                _ => None,
            })
            .unwrap();
        assert_eq!(
            prometheus
                .listen_address("127.0.0.1:8000")
                .unwrap()
                .unwrap()
                .to_string(),
            "0.0.0.0:5000"
        );
        assert!(prometheus.listen_address("[::1]:5000").is_err());
        for port in [-1, 0, 65536] {
            prometheus.port = port;
            assert!(prometheus.listen_address("127.0.0.1:8000").is_err());
        }
        prometheus.port = 3131;
        prometheus.host = "localhost".into();
        assert!(prometheus.listen_address("127.0.0.1:8000").is_err());
        prometheus.enabled = false;
        assert!(prometheus.listen_address("invalid").unwrap().is_none());
        for (key, value) in [
            ("CODE_INTERPRETER_MCP_PROMETHEUS_ENABLED", "yes"),
            ("CODE_INTERPRETER_MCP_PROMETHEUS_PORT", "abc"),
        ] {
            assert!(
                prometheus
                    .apply_env(|name| (name == key).then(|| value.into()))
                    .is_err()
            );
        }
        for source in [
            "",
            "[integrations]",
            "[integrations.prometheus]",
            "[integrations.prometheus]\nenabled = false",
        ] {
            let config: AppConfig = toml::from_str(source).unwrap();
            let p = config.integrations.prometheus;
            assert!(!p.enabled);
            assert_eq!(p.host, "127.0.0.1");
            assert_eq!(p.port, 3131);
        }
    }

    #[test]
    fn worker_memory_limit_defaults_and_overrides() {
        for source in ["", "[workers]", "[workers]\nmax_workers = 4"] {
            let config: AppConfig = toml::from_str(source).unwrap();
            assert_eq!(config.workers.memory_limit_mb, 512);
            assert_eq!(
                config.workers.memory_limit_bytes().unwrap(),
                512 * 1024 * 1024
            );
            config.validate_worker_settings().unwrap();
        }
        let mut base: toml::Value =
            toml::from_str("[workers]\nmemory_limit_mb = 512\nmax_workers = 4").unwrap();
        merge(
            &mut base,
            toml::from_str("[workers]\nmemory_limit_mb = 1024").unwrap(),
        );
        let config: AppConfig = base.try_into().unwrap();
        assert_eq!(config.workers.memory_limit_mb, 1024);
        assert_eq!(
            config.workers.memory_limit_bytes().unwrap(),
            1024 * 1024 * 1024
        );
        assert_eq!(config.workers.max_workers, 4);
        config.validate_worker_settings().unwrap();
        assert!(
            crate::config_reference::generate_config_reference()
                .get("workers.memory_limit_mb")
                .is_some()
        );
    }

    #[test]
    fn worker_memory_limit_rejects_invalid_values_and_overflow() {
        for value in ["-1", "1.5", "'512'", "true", "18446744073709551616"] {
            let error =
                toml::from_str::<AppConfig>(&format!("[workers]\nmemory_limit_mb = {value}"))
                    .unwrap_err();
            assert!(error.to_string().contains("memory_limit_mb"), "{error}");
        }
        for value in [0, usize::MAX / BYTES_PER_MB + 1] {
            let config: AppConfig =
                toml::from_str(&format!("[workers]\nmemory_limit_mb = {value}")).unwrap();
            let error = config.validate_worker_settings().unwrap_err();
            assert!(error.to_string().contains("workers.memory_limit_mb"));
            assert!(error.to_string().contains(if value == 0 {
                "greater than zero"
            } else {
                "overflows"
            }));
        }
        for value in [1, usize::MAX / BYTES_PER_MB] {
            let workers = WorkersConfig {
                memory_limit_mb: value,
                ..WorkersConfig::default()
            };
            assert_eq!(workers.memory_limit_bytes().unwrap(), value * BYTES_PER_MB);
        }
    }

    #[test]
    fn input_limits_default_parse_merge_and_validate() {
        let defaults = AppConfig::from_files(&[]).unwrap();
        assert_eq!(defaults.input_limits.max_file_kb, 10 * 1024);
        assert_eq!(defaults.input_limits.max_total_file_kb, 50 * 1024);
        let mut base: toml::Value =
            toml::from_str("[input_limits]\nmax_file_kb = 40960\nmax_total_file_kb = 81920")
                .unwrap();
        merge(
            &mut base,
            toml::from_str("[input_limits]\nmax_file_kb = 51200").unwrap(),
        );
        let config: AppConfig = base.try_into().unwrap();
        assert_eq!(config.input_limits.max_file_kb, 51200);
        assert_eq!(config.input_limits.max_total_file_kb, 81920);
        assert!(config.input_limits.validate().is_ok());
        assert_eq!(
            toml::from_str::<AppConfig>("[input_limits]\nmax_file_kb = 1")
                .unwrap()
                .input_limits
                .max_total_file_kb,
            50 * 1024
        );
        for value in ["-1", "1.5", "'3'", "true"] {
            assert!(
                toml::from_str::<AppConfig>(&format!("[input_limits]\nmax_file_kb = {value}"))
                    .is_err()
            );
        }
        for key in ["input_limits.max_file_kb", "input_limits.max_total_file_kb"] {
            assert!(
                crate::config_reference::generate_config_reference()
                    .get(key)
                    .is_some()
            );
        }
    }

    #[test]
    fn search_min_hits_defaults_and_validates() {
        assert_eq!(AppConfig::from_files(&[]).unwrap().search.min_hits, 3);
        assert_eq!(
            toml::from_str::<AppConfig>("[search]")
                .unwrap()
                .search
                .min_hits,
            3
        );
        for min_hits in [0, 1, 3, 100] {
            let config: AppConfig =
                toml::from_str(&format!("[search]\nmin_hits = {min_hits}")).unwrap();
            assert_eq!(config.search.min_hits, min_hits);
        }
        for value in ["-1", "1.5", "'3'", "true"] {
            assert!(toml::from_str::<AppConfig>(&format!("[search]\nmin_hits = {value}")).is_err());
        }
        assert!(
            crate::config_reference::generate_config_reference()
                .get("search.min_hits")
                .is_some()
        );
    }

    #[test]
    fn host_header_settings_default_and_merge_independently_of_package_hosts() {
        let defaults = AppConfig::from_files(&[]).unwrap();
        assert!(defaults.http_allowed_hosts.is_empty());
        assert!(!defaults.skip_host_header_verification);
        let mut base = toml::from_str::<toml::Value>(
            "allowed_hosts = ['pypi.org']\nhttp_allowed_hosts = ['old.example.com']",
        )
        .unwrap();
        merge(
            &mut base,
            toml::from_str(
                "http_allowed_hosts = ['mcp.example.com:8000']\nskip_host_header_verification = true",
            )
            .unwrap(),
        );
        let config: AppConfig = base.try_into().unwrap();
        assert_eq!(config.allowed_hosts, ["pypi.org"]);
        assert_eq!(config.http_allowed_hosts, ["mcp.example.com:8000"]);
        assert!(config.skip_host_header_verification);
        assert!(toml::from_str::<AppConfig>("http_allowed_hosts = 'example.com'").is_err());
        assert!(toml::from_str::<AppConfig>("skip_host_header_verification = 'true'").is_err());
    }

    #[test]
    fn package_policy_defaults_and_overrides() {
        let defaults = AppConfig::from_files(&[]).unwrap();
        assert!(defaults.runtime_package_installation);
        assert!(defaults.preinstall_packages.is_empty());
        assert!(defaults.allowed_hosts.is_empty());
        assert_eq!(
            defaults.runtime_package_installation_allowed_hosts,
            ["cdn.jsdelivr.net", "pypi.org", "files.pythonhosted.org"]
        );
        let mut base: toml::Value = toml::from_str(
            "preinstall_packages = ['numpy', 'pandas']
             allowed_hosts = ['downloads.example']
             runtime_package_installation_allowed_hosts = ['mirror.example']
             runtime_package_installation = true",
        )
        .unwrap();
        let config: AppConfig = base.clone().try_into().unwrap();
        assert_eq!(
            config.runtime_package_installation_allowed_hosts,
            ["mirror.example"]
        );
        merge(
            &mut base,
            toml::from_str(
                "preinstall_packages = ['snowballstemmer==3.0.1']
             runtime_package_installation_allowed_hosts = []
             runtime_package_installation = false",
            )
            .unwrap(),
        );
        let config: AppConfig = base.try_into().unwrap();
        assert!(!config.runtime_package_installation);
        assert_eq!(config.preinstall_packages, ["snowballstemmer==3.0.1"]);
        assert_eq!(config.allowed_hosts, ["downloads.example"]);
        assert!(config.runtime_package_installation_allowed_hosts.is_empty());
        assert!(toml::from_str::<AppConfig>("runtime_package_installation = 'false'").is_err());
    }

    #[test]
    fn download_host_environment_overrides_are_independent() {
        let mut config: AppConfig = toml::from_str(
            "allowed_hosts = ['downloads.example']
             runtime_package_installation_allowed_hosts = ['mirror.example']",
        )
        .unwrap();
        config.apply_download_host_env(|key| match key {
            "CODE_INTERPRETER_MCP_ALLOWED_HOSTS" => Some(" , files.example, data.example, ".into()),
            _ => None,
        });
        assert_eq!(config.allowed_hosts, ["files.example", "data.example"]);
        assert_eq!(
            config.runtime_package_installation_allowed_hosts,
            ["mirror.example"]
        );

        config.apply_download_host_env(|key| match key {
            "CODE_INTERPRETER_MCP_ALLOWED_HOSTS" => Some(String::new()),
            "CODE_INTERPRETER_MCP_RUNTIME_PACKAGE_INSTALLATION_ALLOWED_HOSTS" => {
                Some("pypi.example, cdn.example".into())
            }
            _ => None,
        });
        assert!(config.allowed_hosts.is_empty());
        assert_eq!(
            config.runtime_package_installation_allowed_hosts,
            ["pypi.example", "cdn.example"]
        );

        config.apply_download_host_env(|key| match key {
            "CODE_INTERPRETER_MCP_RUNTIME_PACKAGE_INSTALLATION_ALLOWED_HOSTS" => {
                Some(String::new())
            }
            _ => None,
        });
        assert!(config.runtime_package_installation_allowed_hosts.is_empty());
    }

    #[test]
    fn merges_nested_tables_and_replaces_values() {
        let mut base: toml::Value =
            toml::from_str("[subscription]\nname = 'base'\nshared = 'yes'\n").unwrap();
        let override_value = toml::from_str("[subscription]\nname = 'override'\n").unwrap();
        merge(&mut base, override_value);
        assert_eq!(base["subscription"]["name"].as_str(), Some("override"));
        assert_eq!(base["subscription"]["shared"].as_str(), Some("yes"));
    }

    #[test]
    fn explicit_paths_preserve_order() {
        let paths = parse_config_args(
            ["--config", "first.toml", "--config=second.toml"].map(str::to_owned),
        )
        .unwrap()
        .unwrap();
        assert_eq!(
            paths,
            [PathBuf::from("first.toml"), PathBuf::from("second.toml")]
        );
    }

    #[test]
    fn discovers_and_loads_multiple_files() {
        let directory = env::temp_dir().join(format!(
            "code-interpreter-mcp-config-test-{}",
            std::process::id()
        ));
        fs::create_dir(&directory).unwrap();
        fs::write(
            directory.join("code-interpreter-mcp.toml"),
            "bind_addr = '127.0.0.1:8000'\n",
        )
        .unwrap();
        fs::write(
            directory.join("zz.auto.code-interpreter-mcp.toml"),
            "bind_addr = '127.0.0.1:9000'\nallowed_hosts = ['example.com']\n",
        )
        .unwrap();
        fs::write(
            directory.join("ignored.toml"),
            "bind_addr = '127.0.0.1:7000'\n",
        )
        .unwrap();

        let paths = discover_config_files(&directory).unwrap();
        assert_eq!(paths.len(), 2);
        let config = AppConfig::from_files(&paths).unwrap();
        assert_eq!(config.bind_addr, "127.0.0.1:9000");
        assert_eq!(config.allowed_hosts, ["example.com"]);

        fs::remove_dir_all(directory).unwrap();
    }
}
