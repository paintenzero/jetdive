use anyhow::{bail, Context, Result};
use serde::Deserialize;
use std::path::Path;

#[derive(Clone, Copy, Deserialize)]
#[serde(rename_all = "lowercase")]
pub enum ReasoningEffort {
    Minimal,
    Low,
    Medium,
    High,
    XHigh,
    Max,
}

impl ReasoningEffort {
    pub fn as_str(self) -> &'static str {
        match self {
            Self::Minimal => "minimal",
            Self::Low => "low",
            Self::Medium => "medium",
            Self::High => "high",
            Self::XHigh => "xhigh",
            Self::Max => "max",
        }
    }
}

/// App settings, loaded from config.toml.
#[derive(Clone, Deserialize)]
#[serde(default)]
pub struct Config {
    /// Base URL of the JetKVM device, for example "http://jetkvm.local".
    pub url: String,
    pub dexter_url: String,
    pub dexter_api_key: String,
    pub llm_base_url: String,
    pub llm_api_key: String,
    pub openai_api_key: String,
    pub tavily_api_key: String,
    pub llm_model: String,
    pub llm_thinking: bool,
    pub llm_reasoning_effort: ReasoningEffort,
    pub llm_input_usd_per_million: Option<f64>,
    pub llm_output_usd_per_million: Option<f64>,
    pub agent_max_steps: usize,
    pub agent_screenshot_width: u32,
    pub agent_settle_ms: u64,
    /// Password of the local web interface. Empty if no password is set.
    pub password: String,
    pub window_title: String,
    pub window_width: u32,
    pub window_height: u32,
    pub accept_invalid_certs: bool,
    pub reconnect_delay_ms: u64,
}

impl Default for Config {
    fn default() -> Self {
        Self {
            url: "http://jetkvm.local".to_string(),
            dexter_url: "ws://192.168.2.50:8765/ws".into(),
            dexter_api_key: String::new(),
            llm_base_url: "https://openrouter.ai/api/v1".into(),
            llm_api_key: String::new(),
            openai_api_key: String::new(),
            tavily_api_key: String::new(),
            llm_model: "meta/muse-ember-1.1".into(),
            llm_thinking: false,
            llm_reasoning_effort: ReasoningEffort::Medium,
            llm_input_usd_per_million: None,
            llm_output_usd_per_million: None,
            agent_max_steps: 50,
            agent_screenshot_width: 1440,
            agent_settle_ms: 450,
            password: String::new(),
            window_title: "JetKVM Remote".to_string(),
            window_width: 1280,
            window_height: 720,
            accept_invalid_certs: false,
            reconnect_delay_ms: 3000,
        }
    }
}

impl Config {
    pub fn uses_openrouter(&self) -> bool {
        reqwest::Url::parse(&self.llm_base_url)
            .is_ok_and(|url| url.host_str() == Some("openrouter.ai"))
    }

    pub fn planner_effort(&self) -> &'static str {
        if self.llm_thinking {
            return self.llm_reasoning_effort.as_str();
        }
        // OpenRouter marks Muse Ember 1.1 reasoning as mandatory.
        if self.uses_openrouter() && self.llm_model == "meta/muse-ember-1.1" {
            "minimal"
        } else {
            "none"
        }
    }

    pub fn load(path: &Path) -> Result<Self> {
        let text = std::fs::read_to_string(path)
            .with_context(|| format!("cannot read config file {}", path.display()))?;
        let mut cfg: Config = toml::from_str(&text)
            .with_context(|| format!("cannot parse config file {}", path.display()))?;
        if let Ok(key) = std::env::var("DEXTER_API_KEY") {
            cfg.dexter_api_key = key;
        }
        if let Ok(key) = std::env::var("LLM_API_KEY") {
            cfg.llm_api_key = key;
        }
        if let Ok(key) = std::env::var("OPENAI_API_KEY") {
            cfg.openai_api_key = key;
        }
        if let Ok(key) = std::env::var("TAVILY_API_KEY") {
            cfg.tavily_api_key = key;
        }
        cfg.url = cfg.url.trim_end_matches('/').to_string();
        if !(cfg.url.starts_with("http://") || cfg.url.starts_with("https://")) {
            bail!(
                "config: url must start with http:// or https:// (got {:?})",
                cfg.url
            );
        }
        if cfg.window_width < 160 || cfg.window_height < 120 {
            bail!("config: window_width and window_height are too small");
        }
        Ok(cfg)
    }
}
